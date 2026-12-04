use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex, RwLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moka::future::Cache;
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, instrument};
use x_disk_spec::{EntryKind, EntryMeta, MountInfo, ReadRange, ReadRoute, VfsError, VfsResult};

use crate::driver::StorageDriver;
use crate::path::VfsPath;

const DEFAULT_METADATA_TTL: Duration = Duration::from_secs(5 * 60);
const STAT_CACHE_CAPACITY: u64 = 10_000;
/// Upper bound on the total number of child entries held across all cached directory listings.
const LIST_CACHE_MAX_ENTRIES: u64 = 100_000;

/// Controls whether cached metadata may be served for a VFS operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMode {
    /// Serve fresh cached metadata; consult the backend only on a miss.
    Use,
    /// Drop cached metadata first so the backend is revalidated on this call.
    Bypass,
}

struct MountEntry {
    driver: Arc<dyn StorageDriver>,
    proxy_id: Option<String>,
}

/// Cached metadata tagged with the moment the backend was consulted, so entries derived from a
/// parent listing never outlive that listing's freshness window.
#[derive(Clone)]
struct CachedEntry {
    fetched_at: Instant,
    meta: EntryMeta,
}

#[derive(Clone)]
struct CachedListing {
    fetched_at: Instant,
    entries: Vec<EntryMeta>,
}

/// Registry of per-key async mutexes used to coalesce concurrent backend fetches for the
/// same path without serialising unrelated paths.
#[derive(Default)]
struct KeyedLocks {
    locks: StdMutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl KeyedLocks {
    async fn acquire(&self, key: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
                existing
            } else {
                locks.retain(|_, weak| weak.strong_count() > 0);
                let created = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key.to_string(), Arc::downgrade(&created));
                created
            }
        };
        lock.lock_owned().await
    }
}

/// Path-first virtual filesystem router with mount table, OS metadata noise interception,
/// and TTL metadata caching.
pub struct VfsService {
    mounts: RwLock<BTreeMap<String, MountEntry>>,
    stat_cache: Cache<String, CachedEntry>,
    list_cache: Cache<String, CachedListing>,
    /// Metadata freshness window shared by `stat` and `list` caches.
    metadata_ttl: Duration,
    /// Bumped on every invalidation; results fetched under an older epoch are never cached.
    epoch: AtomicU64,
    list_locks: KeyedLocks,
    stat_locks: KeyedLocks,
}

impl Default for VfsService {
    fn default() -> Self {
        Self::new()
    }
}

impl VfsService {
    /// Creates an empty `VfsService` with bounded `moka` metadata caches.
    pub fn new() -> Self {
        Self::with_metadata_ttl(DEFAULT_METADATA_TTL)
    }

    fn with_metadata_ttl(metadata_ttl: Duration) -> Self {
        Self {
            mounts: RwLock::new(BTreeMap::new()),
            stat_cache: Cache::builder()
                .max_capacity(STAT_CACHE_CAPACITY)
                .time_to_live(metadata_ttl)
                .build(),
            list_cache: Cache::builder()
                .weigher(|_, listing: &CachedListing| (listing.entries.len() as u32).max(1))
                .max_capacity(LIST_CACHE_MAX_ENTRIES)
                .time_to_live(metadata_ttl)
                .build(),
            metadata_ttl,
            epoch: AtomicU64::new(0),
            list_locks: KeyedLocks::default(),
            stat_locks: KeyedLocks::default(),
        }
    }

    /// Mounts `driver` at canonical `mount_path`. Rejects duplicate mount points.
    pub fn mount(&self, mount_path: VfsPath, driver: Arc<dyn StorageDriver>) -> VfsResult<()> {
        self.mount_with_proxy(mount_path, driver, None)
    }

    /// Mounts `driver` at canonical `mount_path` with an optional bound `proxy_id`.
    pub fn mount_with_proxy(
        &self,
        mount_path: VfsPath,
        driver: Arc<dyn StorageDriver>,
        proxy_id: Option<String>,
    ) -> VfsResult<()> {
        let mut guard = self
            .mounts
            .write()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;
        let key = mount_path.as_str().to_string();
        if guard.contains_key(&key) {
            return Err(VfsError::AlreadyExists(key));
        }
        guard.insert(key, MountEntry { driver, proxy_id });
        drop(guard);

        self.reset_caches();
        Ok(())
    }

    /// Atomically replaces (or inserts) the driver and proxy binding at canonical `mount_path`.
    pub fn remount_with_proxy(
        &self,
        mount_path: VfsPath,
        driver: Arc<dyn StorageDriver>,
        proxy_id: Option<String>,
    ) -> VfsResult<()> {
        let mut guard = self
            .mounts
            .write()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;
        guard.insert(
            mount_path.as_str().to_string(),
            MountEntry { driver, proxy_id },
        );
        drop(guard);

        self.reset_caches();
        Ok(())
    }

    /// Unmounts the driver registered at exact `mount_path`.
    pub fn unmount(&self, mount_path: &VfsPath) -> VfsResult<()> {
        let mut guard = self
            .mounts
            .write()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;
        if guard.remove(mount_path.as_str()).is_none() {
            return Err(VfsError::NotFound(mount_path.to_string()));
        }
        drop(guard);

        self.reset_caches();
        Ok(())
    }

    /// Lists all active mount points and driver capability summaries.
    pub fn mounts(&self) -> Vec<MountInfo> {
        let guard = match self.mounts.read() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        guard
            .iter()
            .map(|(mount_path, entry)| MountInfo {
                mount_path: mount_path.clone(),
                driver_kind: entry.driver.driver_kind(),
                driver_id: entry.driver.driver_id().to_string(),
                proxy_id: entry.proxy_id.clone(),
                capabilities: entry.driver.capabilities(),
            })
            .collect()
    }

    /// Returns approximate total cached metadata entries across `stat` and `list` caches.
    pub fn cache_entry_count(&self) -> u64 {
        self.stat_cache.entry_count() + self.list_cache.entry_count()
    }

    /// Decides whether a read should redirect via a 302 direct URL or stream via `ProxyStream`.
    #[instrument(skip(self), fields(path = %path, allow_direct_link))]
    pub async fn resolve_read_route(
        &self,
        path: &VfsPath,
        allow_direct_link: bool,
    ) -> VfsResult<ReadRoute> {
        ensure_not_os_noise(path)?;

        let (mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if allow_direct_link && driver.capabilities().supports_direct_link {
            if let Some(url) = driver.direct_link(&rel_path).await? {
                debug!(mount = %mount_prefix, "resolved 302 direct link route");
                return Ok(ReadRoute::DirectUrl {
                    url,
                    expires_in_secs: None,
                });
            }
        }
        Ok(ReadRoute::ProxyStream)
    }

    /// Queries metadata for `path`, serving virtual mount ancestors and hitting `stat_cache`.
    #[instrument(skip(self), fields(path = %path))]
    pub async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.stat_with(path, CacheMode::Use).await
    }

    /// Queries metadata for `path` under the given [`CacheMode`].
    pub async fn stat_with(&self, path: &VfsPath, mode: CacheMode) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;

        if mode == CacheMode::Use {
            if let Some(cached) = self.cached_stat(path).await {
                return Ok(cached);
            }
            // The cached parent listing already carries this entry's metadata.
            if let Some(derived) = self.stat_from_parent_listing(path).await {
                return Ok(derived);
            }
        }

        let epoch = match mode {
            CacheMode::Use => self.current_epoch(),
            CacheMode::Bypass => {
                let epoch = self.advance_epoch();
                self.invalidate_entry(path).await;
                self.invalidate_driver_cache(path).await;
                epoch
            }
        };

        // Single-flight: concurrent callers for the same path share one backend stat.
        let _guard = self.stat_locks.acquire(path.as_str()).await;
        if let Some(cached) = self.cached_stat(path).await {
            return Ok(cached);
        }
        let fetched_at = Instant::now();

        // Check if path resolves into a mounted driver; if not, check virtual ancestor dirs.
        match self.resolve_driver(path) {
            Ok((mount_prefix, rel_path, driver)) => {
                // If an exact child mount exists under `path`, `stat` should still succeed
                // via the resolved driver, or as virtual dir if driver returns NotFound while
                // sub-mounts exist under `path`.
                match driver.stat(&rel_path).await {
                    Ok(meta) => {
                        let rewritten = rewrite_meta(&mount_prefix, meta)?;
                        self.cache_stat(path, &rewritten, fetched_at, epoch).await;
                        Ok(rewritten)
                    }
                    Err(VfsError::NotFound(_)) if self.has_descendant_mount(path)? => {
                        let meta = virtual_dir_meta(path);
                        self.cache_stat(path, &meta, fetched_at, epoch).await;
                        Ok(meta)
                    }
                    Err(err) => Err(err),
                }
            }
            Err(VfsError::NotFound(_)) if path.is_root() || self.has_descendant_mount(path)? => {
                let meta = virtual_dir_meta(path);
                self.cache_stat(path, &meta, fetched_at, epoch).await;
                Ok(meta)
            }
            Err(err) => Err(err),
        }
    }

    /// Lists directory contents at `path`, merging virtual child mount points with any driver entries.
    #[instrument(skip(self), fields(path = %path))]
    pub async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        self.list_with(path, CacheMode::Use).await
    }

    /// Lists directory contents at `path` under the given [`CacheMode`].
    pub async fn list_with(&self, path: &VfsPath, mode: CacheMode) -> VfsResult<Vec<EntryMeta>> {
        ensure_not_os_noise(path)?;

        if mode == CacheMode::Use {
            if let Some(cached) = self.cached_list(path).await {
                return Ok(cached);
            }
        }

        let epoch = match mode {
            CacheMode::Use => self.current_epoch(),
            CacheMode::Bypass => {
                let epoch = self.invalidate_subtree(path).await;
                self.invalidate_driver_cache(path).await;
                epoch
            }
        };

        // Single-flight: concurrent callers for the same directory share one backend listing.
        let _guard = self.list_locks.acquire(path.as_str()).await;
        if let Some(cached) = self.cached_list(path).await {
            return Ok(cached);
        }
        let fetched_at = Instant::now();

        let virtual_children = self.direct_child_mounts(path)?;
        let mut merged: BTreeMap<String, EntryMeta> = BTreeMap::new();

        for child_name in &virtual_children {
            let child_path = path.join(child_name)?;
            merged.insert(child_name.clone(), virtual_dir_meta(&child_path));
        }

        match self.resolve_driver(path) {
            Ok((mount_prefix, rel_path, driver)) => match driver.list(&rel_path).await {
                Ok(entries) => {
                    for entry in entries {
                        let rewritten = rewrite_meta(&mount_prefix, entry)?;
                        merged.insert(rewritten.name.clone(), rewritten);
                    }
                }
                Err(VfsError::NotFound(_)) if !virtual_children.is_empty() => {}
                Err(err) => return Err(err),
            },
            Err(VfsError::NotFound(_)) if path.is_root() || !virtual_children.is_empty() => {}
            Err(err) => return Err(err),
        }

        let result: Vec<EntryMeta> = merged.into_values().collect();
        self.cache_listing(path, &result, fetched_at, epoch).await;
        Ok(result)
    }

    /// Reads byte range from `path` via the resolved storage driver.
    #[instrument(skip(self), fields(path = %path, offset = range.offset, length = ?range.length))]
    pub async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        ensure_not_os_noise(path)?;
        let (_mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        driver.read_range(&rel_path, range).await
    }

    /// Writes `data` to `path` and invalidates affected metadata caches.
    #[instrument(skip(self, data), fields(path = %path, bytes = data.len()))]
    pub async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;
        let (mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if !driver.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        let meta = driver.write(&rel_path, data).await?;
        let rewritten = rewrite_meta(&mount_prefix, meta)?;
        self.invalidate_after_mutation(path, false).await;
        Ok(rewritten)
    }

    /// Creates a directory at `path` and invalidates affected metadata caches.
    #[instrument(skip(self), fields(path = %path))]
    pub async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;
        let (mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if !driver.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        let meta = driver.mkdir(&rel_path).await?;
        let rewritten = rewrite_meta(&mount_prefix, meta)?;
        self.invalidate_after_mutation(path, false).await;
        Ok(rewritten)
    }

    /// Deletes a file or directory at `path` and invalidates metadata caches.
    #[instrument(skip(self), fields(path = %path))]
    pub async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        ensure_not_os_noise(path)?;
        let (_mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if !driver.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if rel_path.is_root() {
            return Err(VfsError::PermissionDenied(format!(
                "cannot delete mount root: {path}"
            )));
        }
        driver.delete(&rel_path).await?;
        self.invalidate_after_mutation(path, true).await;
        Ok(())
    }

    fn resolve_driver(
        &self,
        path: &VfsPath,
    ) -> VfsResult<(VfsPath, VfsPath, Arc<dyn StorageDriver>)> {
        let guard = self
            .mounts
            .read()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;

        let mut best: Option<(VfsPath, VfsPath, Arc<dyn StorageDriver>)> = None;
        for (mount_str, entry) in guard.iter() {
            let mount_prefix = VfsPath::parse(mount_str)?;
            if let Some(rel) = path.strip_prefix(&mount_prefix) {
                let replace = match &best {
                    None => true,
                    Some((prev, _, _)) => mount_prefix.as_str().len() > prev.as_str().len(),
                };
                if replace {
                    best = Some((mount_prefix, rel, Arc::clone(&entry.driver)));
                }
            }
        }

        best.ok_or_else(|| VfsError::NotFound(path.to_string()))
    }

    fn has_descendant_mount(&self, path: &VfsPath) -> VfsResult<bool> {
        let guard = self
            .mounts
            .read()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;
        let prefix = if path.is_root() {
            "/".to_string()
        } else {
            format!("{}/", path.as_str())
        };
        Ok(guard
            .keys()
            .any(|m| m != path.as_str() && m.starts_with(&prefix)))
    }

    fn direct_child_mounts(&self, path: &VfsPath) -> VfsResult<BTreeSet<String>> {
        let guard = self
            .mounts
            .read()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;
        let mut children = BTreeSet::new();
        for mount_str in guard.keys() {
            let mount_path = VfsPath::parse(mount_str)?;
            if mount_path == *path {
                continue;
            }
            if let Some(rel) = mount_path.strip_prefix(path) {
                if let Some(first_seg) = rel.segments().next() {
                    children.insert(first_seg.to_string());
                }
            }
        }
        Ok(children)
    }

    fn is_fresh(&self, fetched_at: Instant) -> bool {
        fetched_at.elapsed() < self.metadata_ttl
    }

    fn current_epoch(&self) -> u64 {
        self.epoch.load(AtomicOrdering::SeqCst)
    }

    fn advance_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, AtomicOrdering::SeqCst) + 1
    }

    async fn cached_stat(&self, path: &VfsPath) -> Option<EntryMeta> {
        let entry = self.stat_cache.get(path.as_str()).await?;
        if !self.is_fresh(entry.fetched_at) {
            self.stat_cache.invalidate(path.as_str()).await;
            return None;
        }
        Some(entry.meta)
    }

    async fn cached_list(&self, path: &VfsPath) -> Option<Vec<EntryMeta>> {
        let listing = self.list_cache.get(path.as_str()).await?;
        if !self.is_fresh(listing.fetched_at) {
            self.list_cache.invalidate(path.as_str()).await;
            return None;
        }
        Some(listing.entries)
    }

    /// Serves `stat` for a direct child from the cached listing of its parent directory, which
    /// already carries the child's metadata, and inherits that listing's fetch time.
    async fn stat_from_parent_listing(&self, path: &VfsPath) -> Option<EntryMeta> {
        let parent = path.parent()?;
        let listing = self.list_cache.get(parent.as_str()).await?;
        if !self.is_fresh(listing.fetched_at) {
            return None;
        }
        let meta = listing
            .entries
            .iter()
            .find(|entry| entry.path == path.as_str())?
            .clone();
        self.stat_cache
            .insert(
                path.as_str().to_string(),
                CachedEntry {
                    fetched_at: listing.fetched_at,
                    meta: meta.clone(),
                },
            )
            .await;
        Some(meta)
    }

    /// Caches `meta` unless the VFS was mutated or refreshed while it was being fetched.
    async fn cache_stat(&self, path: &VfsPath, meta: &EntryMeta, fetched_at: Instant, epoch: u64) {
        if self.current_epoch() != epoch {
            return;
        }
        self.stat_cache
            .insert(
                path.as_str().to_string(),
                CachedEntry {
                    fetched_at,
                    meta: meta.clone(),
                },
            )
            .await;
    }

    async fn cache_listing(
        &self,
        path: &VfsPath,
        entries: &[EntryMeta],
        fetched_at: Instant,
        epoch: u64,
    ) {
        if self.current_epoch() != epoch {
            return;
        }
        self.list_cache
            .insert(
                path.as_str().to_string(),
                CachedListing {
                    fetched_at,
                    entries: entries.to_vec(),
                },
            )
            .await;
    }

    fn reset_caches(&self) {
        self.advance_epoch();
        self.stat_cache.invalidate_all();
        self.list_cache.invalidate_all();
    }

    async fn invalidate_entry(&self, path: &VfsPath) {
        self.stat_cache.invalidate(path.as_str()).await;
        self.list_cache.invalidate(path.as_str()).await;
    }

    async fn invalidate_prefixed<V>(&self, cache: &Cache<String, V>, prefix: &str)
    where
        V: Clone + Send + Sync + 'static,
    {
        let keys: Vec<String> = cache
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, _)| key.to_string())
            .collect();
        for key in keys {
            cache.invalidate(&key).await;
        }
    }

    /// Invalidates `path` plus every cached descendant, then advances the epoch so fetches
    /// already in flight against the old state cannot repopulate the cache.
    async fn invalidate_subtree(&self, path: &VfsPath) -> u64 {
        let epoch = self.advance_epoch();
        if path.is_root() {
            self.stat_cache.invalidate_all();
            self.list_cache.invalidate_all();
            return epoch;
        }
        self.invalidate_entry(path).await;
        let prefix = format!("{}/", path.as_str());
        self.invalidate_prefixed(&self.stat_cache, &prefix).await;
        self.invalidate_prefixed(&self.list_cache, &prefix).await;
        epoch
    }

    /// Drops cached metadata touched by a mutation at `path`: the entry itself, its parent
    /// listing and (when `recursive`, i.e. a directory removal) every cached descendant.
    async fn invalidate_after_mutation(&self, path: &VfsPath, recursive: bool) {
        self.advance_epoch();
        self.invalidate_entry(path).await;
        if recursive && !path.is_root() {
            let prefix = format!("{}/", path.as_str());
            self.invalidate_prefixed(&self.stat_cache, &prefix).await;
            self.invalidate_prefixed(&self.list_cache, &prefix).await;
        }
        if let Some(parent) = path.parent() {
            self.list_cache.invalidate(parent.as_str()).await;
        }
    }

    /// Lets the driver backing `path` drop its own internal caches (forced refresh only).
    async fn invalidate_driver_cache(&self, path: &VfsPath) {
        if let Ok((_, _, driver)) = self.resolve_driver(path) {
            driver.invalidate_cache().await;
        }
    }
}

fn ensure_not_os_noise(path: &VfsPath) -> VfsResult<()> {
    if path.is_os_metadata_noise() {
        debug!(path = %path, "intercepted OS metadata probe at VFS boundary");
        return Err(VfsError::NotFound(path.to_string()));
    }
    Ok(())
}

fn virtual_dir_meta(path: &VfsPath) -> EntryMeta {
    let name = path.file_name().unwrap_or("/").to_string();
    EntryMeta {
        path: path.as_str().to_string(),
        name,
        kind: EntryKind::Directory,
        size: 0,
        etag: None,
        mime_type: None,
        modified_at_ms: None,
    }
}

fn rewrite_meta(mount_prefix: &VfsPath, mut meta: EntryMeta) -> VfsResult<EntryMeta> {
    let rel = VfsPath::parse(&meta.path)?;
    let full = if mount_prefix.is_root() {
        rel
    } else if rel.is_root() {
        mount_prefix.clone()
    } else {
        mount_prefix.join(rel.as_str())?
    };
    meta.name = full.file_name().unwrap_or("/").to_string();
    meta.path = full.as_str().to_string();
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use bytes::Bytes;
    use tokio::sync::{oneshot, Notify, RwLock};
    use x_disk_spec::{DriverCapabilities, DriverKind, EntryKind, ReadRange};

    use super::*;

    #[derive(Clone)]
    enum StubNode {
        Dir,
        File(u64),
    }

    /// Mutable in-memory tree whose next `list` can be held in flight through a oneshot gate.
    struct TreeStubDriver {
        nodes: RwLock<BTreeMap<String, StubNode>>,
        list_calls: Arc<AtomicUsize>,
        stat_calls: Arc<AtomicUsize>,
        invalidations: Arc<AtomicUsize>,
        list_gate: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
        list_started: Notify,
    }

    impl TreeStubDriver {
        fn new(nodes: &[(&str, StubNode)]) -> Arc<Self> {
            let mut map = BTreeMap::new();
            map.insert("/".to_string(), StubNode::Dir);
            for (path, node) in nodes {
                map.insert((*path).to_string(), stub_clone(node));
            }
            Arc::new(Self {
                nodes: RwLock::new(map),
                list_calls: Arc::new(AtomicUsize::new(0)),
                stat_calls: Arc::new(AtomicUsize::new(0)),
                invalidations: Arc::new(AtomicUsize::new(0)),
                list_gate: tokio::sync::Mutex::new(None),
                list_started: Notify::new(),
            })
        }

        fn counts(&self) -> (usize, usize, usize) {
            (
                self.list_calls.load(Ordering::SeqCst),
                self.stat_calls.load(Ordering::SeqCst),
                self.invalidations.load(Ordering::SeqCst),
            )
        }
    }

    fn stub_clone(node: &StubNode) -> StubNode {
        match node {
            StubNode::Dir => StubNode::Dir,
            StubNode::File(size) => StubNode::File(*size),
        }
    }

    fn stub_meta(path: &str, node: &StubNode) -> EntryMeta {
        let (kind, size) = match node {
            StubNode::Dir => (EntryKind::Directory, 0),
            StubNode::File(size) => (EntryKind::File, *size),
        };
        EntryMeta {
            path: path.to_string(),
            name: VfsPath::parse(path)
                .unwrap()
                .file_name()
                .unwrap_or("/")
                .to_string(),
            kind,
            size,
            etag: None,
            mime_type: None,
            modified_at_ms: None,
        }
    }

    #[async_trait]
    impl StorageDriver for TreeStubDriver {
        fn driver_id(&self) -> &str {
            "tree-stub"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Memory
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
            }
        }

        async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            self.stat_calls.fetch_add(1, Ordering::SeqCst);
            let nodes = self.nodes.read().await;
            nodes
                .get(path.as_str())
                .map(|node| stub_meta(path.as_str(), node))
                .ok_or_else(|| VfsError::NotFound(path.to_string()))
        }

        async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            // Snapshot first: an in-flight backend request answers with the state it started with.
            let nodes = self.nodes.read().await.clone();
            self.list_started.notify_one();
            if let Some(release) = self.list_gate.lock().await.take() {
                let _ = release.await;
            }
            if !matches!(nodes.get(path.as_str()), Some(StubNode::Dir)) {
                return Err(VfsError::NotFound(path.to_string()));
            }
            let prefix = if path.is_root() {
                "/".to_string()
            } else {
                format!("{}/", path.as_str())
            };
            Ok(nodes
                .iter()
                .filter(|(node_path, _)| {
                    node_path.starts_with(&prefix) && !node_path[prefix.len()..].contains('/')
                })
                .map(|(node_path, node)| stub_meta(node_path, node))
                .collect())
        }

        async fn read_range(&self, path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            Err(VfsError::Unsupported(path.to_string()))
        }

        async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
            let mut nodes = self.nodes.write().await;
            let node = StubNode::File(data.len() as u64);
            nodes.insert(path.as_str().to_string(), stub_clone(&node));
            Ok(stub_meta(path.as_str(), &node))
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            let mut nodes = self.nodes.write().await;
            if nodes.contains_key(path.as_str()) {
                return Err(VfsError::AlreadyExists(path.to_string()));
            }
            nodes.insert(path.as_str().to_string(), StubNode::Dir);
            Ok(stub_meta(path.as_str(), &StubNode::Dir))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            let mut nodes = self.nodes.write().await;
            if !nodes.contains_key(path.as_str()) {
                return Err(VfsError::NotFound(path.to_string()));
            }
            let prefix = format!("{}/", path.as_str());
            nodes.retain(|node_path, _| {
                node_path != path.as_str() && !node_path.starts_with(&prefix)
            });
            Ok(())
        }

        async fn invalidate_cache(&self) {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn sample_tree() -> Arc<TreeStubDriver> {
        TreeStubDriver::new(&[
            ("/d", StubNode::Dir),
            ("/d/a.txt", StubNode::File(11)),
            ("/d/sub", StubNode::Dir),
            ("/d/sub/inner.txt", StubNode::File(22)),
        ])
    }

    fn names(entries: &[EntryMeta]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[tokio::test]
    async fn concurrent_cold_listings_are_coalesced_into_one_backend_call() {
        let driver = sample_tree();
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();
        let (release, held) = oneshot::channel();
        *driver.list_gate.lock().await = Some(held);

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let vfs_ref = Arc::clone(&vfs);
            tasks.push(tokio::spawn(async move {
                vfs_ref.list(&VfsPath::parse("/d").unwrap()).await
            }));
        }
        driver.list_started.notified().await;
        tokio::task::yield_now().await;
        release.send(()).unwrap();

        for task in tasks {
            assert_eq!(names(&task.await.unwrap().unwrap()), vec!["a.txt", "sub"]);
        }
        assert_eq!(driver.counts().0, 1, "all callers must share one listing");

        // Warm hit: no further backend call.
        vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        assert_eq!(driver.counts().0, 1);
    }

    #[tokio::test]
    async fn stat_of_a_listed_child_is_served_from_the_parent_listing() {
        let driver = sample_tree();
        let vfs = VfsService::new();
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();

        vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        let meta = vfs
            .stat(&VfsPath::parse("/d/a.txt").unwrap())
            .await
            .unwrap();
        assert_eq!(meta.size, 11);
        assert_eq!(
            driver.counts(),
            (1, 0, 0),
            "stat must not reach the backend"
        );

        // Unknown children are neither derived nor cached as negative hits.
        assert!(matches!(
            vfs.stat(&VfsPath::parse("/d/missing").unwrap()).await,
            Err(VfsError::NotFound(_))
        ));
        assert!(matches!(
            vfs.stat(&VfsPath::parse("/d/missing").unwrap()).await,
            Err(VfsError::NotFound(_))
        ));
        assert_eq!(driver.counts().1, 2);
    }

    #[tokio::test]
    async fn forced_refresh_starts_a_new_fetch_while_an_older_one_is_in_flight() {
        let driver = sample_tree();
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();
        let (release, held) = oneshot::channel();
        *driver.list_gate.lock().await = Some(held);

        let older = tokio::spawn({
            let vfs = Arc::clone(&vfs);
            async move { vfs.list(&VfsPath::parse("/d").unwrap()).await }
        });
        driver.list_started.notified().await;

        // External change lands while the older listing is still in flight.
        driver
            .nodes
            .write()
            .await
            .insert("/d/b.txt".to_string(), StubNode::File(33));
        let refresh = tokio::spawn({
            let vfs = Arc::clone(&vfs);
            async move {
                vfs.list_with(&VfsPath::parse("/d").unwrap(), CacheMode::Bypass)
                    .await
            }
        });
        tokio::task::yield_now().await;
        release.send(()).unwrap();

        assert_eq!(names(&older.await.unwrap().unwrap()), vec!["a.txt", "sub"]);
        let refreshed = refresh.await.unwrap().unwrap();
        assert_eq!(names(&refreshed), vec!["a.txt", "b.txt", "sub"]);
        assert_eq!(
            driver.counts(),
            (2, 0, 1),
            "refresh must revalidate the backend"
        );

        // The refreshed listing is the one that stays cached.
        vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        assert_eq!(driver.counts().0, 2);
    }

    #[tokio::test]
    async fn mutation_blocks_a_stale_in_flight_listing_from_being_cached() {
        let driver = sample_tree();
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();
        let (release, held) = oneshot::channel();
        *driver.list_gate.lock().await = Some(held);

        let stale = tokio::spawn({
            let vfs = Arc::clone(&vfs);
            async move { vfs.list(&VfsPath::parse("/d").unwrap()).await }
        });
        driver.list_started.notified().await;
        vfs.mkdir(&VfsPath::parse("/d/newdir").unwrap())
            .await
            .unwrap();
        release.send(()).unwrap();
        stale.await.unwrap().unwrap();

        let after = vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        assert_eq!(names(&after), vec!["a.txt", "newdir", "sub"]);
        assert_eq!(
            driver.counts().0,
            2,
            "pre-mutation listing must not be cached"
        );
    }

    #[tokio::test]
    async fn deleting_a_directory_invalidates_all_descendant_metadata() {
        let driver = sample_tree();
        let vfs = VfsService::new();
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();

        vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        vfs.list(&VfsPath::parse("/d/sub").unwrap()).await.unwrap();
        vfs.stat(&VfsPath::parse("/d/sub/inner.txt").unwrap())
            .await
            .unwrap();

        vfs.delete(&VfsPath::parse("/d/sub").unwrap())
            .await
            .unwrap();

        assert!(matches!(
            vfs.list(&VfsPath::parse("/d/sub").unwrap()).await,
            Err(VfsError::NotFound(_))
        ));
        assert!(matches!(
            vfs.stat(&VfsPath::parse("/d/sub/inner.txt").unwrap()).await,
            Err(VfsError::NotFound(_))
        ));
        assert_eq!(
            names(&vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap()),
            vec!["a.txt"]
        );
    }

    #[tokio::test]
    async fn zero_ttl_disables_cached_metadata_and_parent_listing_derivation() {
        let driver = sample_tree();
        let vfs = VfsService::with_metadata_ttl(Duration::ZERO);
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();

        vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap();
        vfs.stat(&VfsPath::parse("/d/a.txt").unwrap())
            .await
            .unwrap();
        assert_eq!(driver.counts(), (2, 1, 0));
    }
}
