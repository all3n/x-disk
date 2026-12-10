use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex, RwLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{stream, StreamExt};
use moka::future::Cache;
use tokio::sync::OwnedMutexGuard;
use tracing::{debug, instrument};
use x_disk_spec::{
    BlockCacheStats, EntryKind, EntryMeta, MountInfo, ReadRange, ReadRoute, VfsError, VfsResult,
};

#[cfg(test)]
mod staged;
#[cfg(test)]
mod transfer;

use crate::driver::{BlockCacheObserver, ByteStream, StorageDriver};
use crate::path::VfsPath;
use crate::staging::{Sealed, StagedView};

const DEFAULT_METADATA_TTL: Duration = Duration::from_secs(5 * 60);
/// Size of the chunks a gateway copy, move or download moves at a time, bounding the memory a
/// transfer needs whatever the file size (`vfs-semantics.md`, section 3).
pub const GATEWAY_CHUNK: u64 = 8 * 1024 * 1024;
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
    generation: u64,
}

/// Cached metadata tagged with the moment the backend was consulted, so entries derived from a
/// parent listing never outlive that listing's freshness window.
#[derive(Clone)]
struct CachedEntry {
    fetched_at: Instant,
    meta: EntryMeta,
}

/// Where a file copy through the gateway stands: the driver read from, its path there, the next
/// offset and the size announced for the file.
struct CopyState {
    source: Arc<dyn StorageDriver>,
    path: VfsPath,
    offset: u64,
    size: u64,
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
    /// Monotonic counter incremented for each mount or remount operation.
    next_generation: AtomicU64,
    /// Reports the block read-ahead cache in front of the drivers, when one was inserted.
    block_cache: RwLock<Option<Arc<dyn BlockCacheObserver>>>,
    /// What the gateways that stage writes hold, for as long as they live.
    staged: RwLock<Vec<Weak<dyn StagedView>>>,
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
            next_generation: AtomicU64::new(1),
            block_cache: RwLock::new(None),
            staged: RwLock::new(Vec::new()),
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
        // What the driver does in the background, it begins here.
        driver.start();
        let generation = self.next_generation.fetch_add(1, AtomicOrdering::Relaxed);
        guard.insert(
            key,
            MountEntry {
                driver,
                proxy_id,
                generation,
            },
        );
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
        // The driver that was there is dropped with the insert; the new one begins here.
        driver.start();
        let generation = self.next_generation.fetch_add(1, AtomicOrdering::Relaxed);
        guard.insert(
            mount_path.as_str().to_string(),
            MountEntry {
                driver,
                proxy_id,
                generation,
            },
        );
        drop(guard);

        self.reset_caches();
        Ok(())
    }

    /// Atomically replaces the driver and proxy binding at `mount_path` only if its current
    /// mount generation still equals `expected_generation`. Returns `Ok(false)` without starting
    /// `driver` when the mount was removed or replaced in the meantime.
    pub fn remount_if_generation(
        &self,
        mount_path: VfsPath,
        expected_generation: u64,
        driver: Arc<dyn StorageDriver>,
        proxy_id: Option<String>,
    ) -> VfsResult<bool> {
        let mut guard = self
            .mounts
            .write()
            .map_err(|_| VfsError::Internal("mount table lock poisoned".to_string()))?;
        let key = mount_path.as_str();
        if guard.get(key).map(|entry| entry.generation) != Some(expected_generation) {
            return Ok(false);
        }
        driver.start();
        let generation = self.next_generation.fetch_add(1, AtomicOrdering::Relaxed);
        guard.insert(
            key.to_string(),
            MountEntry {
                driver,
                proxy_id,
                generation,
            },
        );
        drop(guard);

        self.reset_caches();
        Ok(true)
    }

    /// Returns the current generation of `mount_path`, or `None` if nothing is mounted there.
    pub fn mount_generation(&self, mount_path: &VfsPath) -> Option<u64> {
        let guard = self.mounts.read().ok()?;
        guard.get(mount_path.as_str()).map(|entry| entry.generation)
    }

    /// Returns all active mount summaries paired with their mount generation under one lock.
    pub fn mount_snapshots(&self) -> Vec<(MountInfo, u64)> {
        let guard = match self.mounts.read() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        guard
            .iter()
            .map(|(mount_path, entry)| {
                (
                    MountInfo {
                        mount_path: mount_path.clone(),
                        driver_kind: entry.driver.driver_kind(),
                        driver_id: entry.driver.driver_id().to_string(),
                        proxy_id: entry.proxy_id.clone(),
                        capabilities: entry.driver.capabilities(),
                        credential: entry.driver.credentials(),
                    },
                    entry.generation,
                )
            })
            .collect()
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

        for view in self.staging_views() {
            view.discard(mount_path);
        }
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
                credential: entry.driver.credentials(),
            })
            .collect()
    }

    /// Returns approximate total cached metadata entries across `stat` and `list` caches.
    pub fn cache_entry_count(&self) -> u64 {
        self.stat_cache.entry_count() + self.list_cache.entry_count()
    }

    /// Lets the block read-ahead cache in front of the drivers report itself through the
    /// metrics stream.
    pub fn set_block_cache(&self, observer: Arc<dyn BlockCacheObserver>) {
        if let Ok(mut slot) = self.block_cache.write() {
            *slot = Some(observer);
        }
    }

    /// The counters of the block read-ahead cache, when one reports to this service.
    pub fn block_cache_stats(&self) -> Option<BlockCacheStats> {
        self.block_cache
            .read()
            .ok()?
            .as_ref()
            .map(|observer| observer.block_cache_stats())
    }

    /// Shows what `view` stages through this service for as long as `view` lives: to every
    /// gateway, a file that one of them is writing is what was staged for it and not what the
    /// drive holds (`vfs-semantics.md`, section 12).
    pub fn show_staging_of<V: StagedView + 'static>(&self, view: &Arc<V>) {
        let view: Arc<dyn StagedView> = view.clone();
        if let Ok(mut views) = self.staged.write() {
            views.push(Arc::downgrade(&view));
        }
    }

    /// The gateways that stage writes and are still alive. Those that are gone are forgotten.
    ///
    /// Asked on every `stat`, `list` and read, so the list is read under the shared lock unless
    /// there is a gateway to forget.
    fn staging_views(&self) -> Vec<Arc<dyn StagedView>> {
        if let Ok(views) = self.staged.read() {
            if views.iter().all(|view| view.strong_count() > 0) {
                return views.iter().filter_map(Weak::upgrade).collect();
            }
        }
        let Ok(mut views) = self.staged.write() else {
            return Vec::new();
        };
        views.retain(|view| view.strong_count() > 0);
        views.iter().filter_map(Weak::upgrade).collect()
    }

    /// What the first gateway that stages `path` has there, by length.
    fn staged_size(&self, path: &VfsPath) -> Option<u64> {
        self.staging_views()
            .into_iter()
            .find_map(|view| view.staged_size(path))
    }

    async fn read_staged(
        &self,
        path: &VfsPath,
        offset: u64,
        size: u64,
    ) -> Option<VfsResult<Bytes>> {
        for view in self.staging_views() {
            if let Some(outcome) = view.read_staged(path, offset, size).await {
                return Some(outcome);
            }
        }
        None
    }

    async fn settle_staged(&self, path: &VfsPath) -> VfsResult<()> {
        for view in self.staging_views() {
            view.settle(path).await?;
        }
        Ok(())
    }

    /// Stops what every gateway stages at `path` and below it, waiting for the uploads in
    /// flight. What comes back gives it all back when it is dropped, and keeps it out for good
    /// once the change that needed it went through.
    async fn seal_staged(&self, path: &VfsPath) -> Vec<Box<dyn Sealed>> {
        let mut sealed = Vec::new();
        for view in self.staging_views() {
            sealed.push(view.seal(path).await);
        }
        sealed
    }

    async fn relocate_staged(&self, from: &VfsPath, to: &VfsPath) {
        for view in self.staging_views() {
            view.relocate(from, to).await;
        }
    }

    /// A directory listing with what the gateways stage in it: a file staged there is as long
    /// as what is staged, and one that is not on the drive yet is listed all the same.
    fn with_staged_children(&self, dir: &VfsPath, mut listed: Vec<EntryMeta>) -> Vec<EntryMeta> {
        let views = self.staging_views();
        if views.is_empty() {
            return listed;
        }
        let mut staged_map: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        for view in &views {
            for (name, size) in view.staged_children(dir) {
                staged_map.entry(name).or_insert(size);
            }
        }
        if staged_map.is_empty() {
            return listed;
        }
        let mut seen = std::collections::HashSet::with_capacity(listed.len());
        for entry in &mut listed {
            seen.insert(entry.name.clone());
            if entry.kind == EntryKind::File {
                if let Some(&size) = staged_map.get(&entry.name) {
                    entry.size = size;
                    entry.etag = None;
                }
            }
        }
        for (name, size) in staged_map {
            if !seen.contains(&name) {
                if let Ok(path) = dir.join(&name) {
                    listed.push(staged_file(&path, size));
                }
            }
        }
        listed
    }

    /// Decides whether a read should redirect via a 302 direct URL or stream via `ProxyStream`.
    #[instrument(skip(self), fields(path = %path, allow_direct_link))]
    pub async fn resolve_read_route(
        &self,
        path: &VfsPath,
        allow_direct_link: bool,
    ) -> VfsResult<ReadRoute> {
        ensure_not_os_noise(path)?;

        // A direct link gives what the drive holds; a file a gateway is writing holds what it
        // staged.
        if self.staged_size(path).is_some() {
            return Ok(ReadRoute::ProxyStream);
        }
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

    /// Whether the drive behind `path` accepts changes at all. A gateway asks before it lets an
    /// application open a file for writing, so that a read-only drive refuses right there.
    pub fn accepts_writes(&self, path: &VfsPath) -> VfsResult<bool> {
        ensure_not_os_noise(path)?;
        Ok(self.resolve_driver(path)?.2.capabilities().supports_write)
    }

    /// Queries metadata for `path`, serving virtual mount ancestors and hitting `stat_cache`.
    #[instrument(skip(self), fields(path = %path))]
    pub async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.stat_with(path, CacheMode::Use).await
    }

    /// Queries metadata for `path` under the given [`CacheMode`].
    pub async fn stat_with(&self, path: &VfsPath, mode: CacheMode) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;

        // What a gateway stages comes before what the drive holds, cached or not.
        if let Some(size) = self.staged_size(path) {
            return Ok(staged_file(path, size));
        }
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
                return Ok(self.with_staged_children(path, cached));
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
            return Ok(self.with_staged_children(path, cached));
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
        Ok(self.with_staged_children(path, result))
    }

    /// Reads byte range from `path`. A file a gateway is writing holds what it staged, within
    /// the bounds of section 3 like any other; the rest is read via the resolved storage driver.
    #[instrument(skip(self), fields(path = %path, offset = range.offset, length = ?range.length))]
    pub async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        ensure_not_os_noise(path)?;
        if let Some(size) = self.staged_size(path) {
            if range.offset > size
                || (size > 0 && range.offset == size && range.length.is_some_and(|len| len > 0))
            {
                return Err(VfsError::InvalidRange {
                    offset: range.offset,
                    size,
                });
            }
            // Nothing staged there any longer means the drive was given the content instead.
            if let Some(outcome) = self
                .read_staged(path, range.offset, range.length.unwrap_or(u64::MAX))
                .await
            {
                return outcome;
            }
        }
        let (_mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        driver.read_range(&rel_path, range).await
    }

    /// Writes `data` to `path` and invalidates affected metadata caches. What a gateway staged
    /// at `path` is replaced and kept from coming back (`vfs-semantics.md`, section 12); the
    /// upload of staged content goes through [`write_back`](Self::write_back).
    #[instrument(skip(self, data), fields(path = %path, bytes = data.len()))]
    pub async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;
        let (mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if !driver.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        // Dropped without being kept out, as when the write fails, it gives the staged content
        // back what it was.
        let sealed = self.seal_staged(path).await;
        let meta = driver.write(&rel_path, data).await?;
        for held in sealed {
            held.keep_out();
        }
        let rewritten = rewrite_meta(&mount_prefix, meta)?;
        self.invalidate_after_mutation(path, false).await;
        Ok(rewritten)
    }

    /// Streams `body` to `path` and invalidates affected metadata caches. A target that is a
    /// directory, or whose parent is missing, is refused before the first byte travels. What a
    /// gateway staged at `path` is replaced and kept from coming back, as for [`write`](Self::write).
    #[instrument(skip(self, body), fields(path = %path, size_hint))]
    pub async fn write_stream(
        &self,
        path: &VfsPath,
        body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;
        let sealed = self.seal_staged(path).await;
        let meta = self.put(path, body, size_hint).await?;
        for held in sealed {
            held.keep_out();
        }
        Ok(meta)
    }

    /// [`write_stream`](Self::write_stream) for the upload of what the caller staged at `path`
    /// itself: what the drive held there is replaced, while what is staged at `path` is left
    /// alone.
    #[instrument(skip(self, body), fields(path = %path, size_hint))]
    pub async fn write_back(
        &self,
        path: &VfsPath,
        body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        self.put(path, body, size_hint).await
    }

    /// What `write_stream` and `write_back` share: the checks, the driver and the invalidation.
    async fn put(
        &self,
        path: &VfsPath,
        body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(path)?;
        if self
            .stat(path)
            .await
            .is_ok_and(|meta| meta.kind == EntryKind::Directory)
        {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        if let Some(parent) = path.parent() {
            if self.stat(&parent).await?.kind != EntryKind::Directory {
                return Err(VfsError::NotADirectory(parent.to_string()));
            }
        }
        let (mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if !driver.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        let meta = driver.write_stream(&rel_path, body, size_hint).await?;
        let rewritten = rewrite_meta(&mount_prefix, meta)?;
        self.invalidate_after_mutation(path, false).await;
        Ok(rewritten)
    }

    /// Copies the file or directory `from` to `to` (`vfs-semantics.md`, section 3): inside the
    /// backend when both sit on one driver that can, otherwise through the gateway in bounded
    /// chunks. A destination directory that exists already receives the children.
    #[instrument(skip(self), fields(from = %from, to = %to))]
    pub async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        self.transfer(from, to, false).await
    }

    /// Moves or renames the file or directory `from` to `to`, routed like [`copy`](Self::copy).
    /// A fallback through the gateway removes the source only once everything arrived.
    #[instrument(skip(self), fields(from = %from, to = %to))]
    pub async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        self.transfer(from, to, true).await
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

    /// Sets the modified time of `path`, for the drivers that keep one. A driver without the
    /// capability has the request accepted and dropped (section 4); a file whose time was set
    /// is asked again rather than answered from the cache.
    pub async fn set_mtime(&self, path: &VfsPath, modified_at_ms: i64) -> VfsResult<()> {
        ensure_not_os_noise(path)?;
        let (_mount_prefix, rel_path, driver) = self.resolve_driver(path)?;
        if !driver.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if !driver.capabilities().supports_set_mtime {
            return Ok(());
        }
        driver.set_mtime(&rel_path, modified_at_ms).await?;
        self.invalidate_after_mutation(path, false).await;
        Ok(())
    }

    /// Deletes a file or directory at `path` and invalidates metadata caches. What a gateway
    /// staged there stops uploading first, and an upload in flight runs out before anything
    /// goes: a file that is deleted does not come back (`vfs-semantics.md`, section 12).
    #[instrument(skip(self), fields(path = %path))]
    pub async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        ensure_not_os_noise(path)?;
        // Asked before anything is stopped, since what is stopped is not shown any longer.
        let staged = self.staged_size(path).is_some();
        let sealed = self.seal_staged(path).await;
        match self.remove(path).await {
            // A file a gateway created is on the drive only once it was uploaded: one that
            // never got there is gone all the same.
            Err(VfsError::NotFound(_)) if staged || sealed.iter().any(|s| s.count() > 0) => {
                self.invalidate_after_delete(path).await;
            }
            // Dropped here, what was stopped gets back what it was.
            Err(err) => return Err(err),
            Ok(()) => {}
        }
        for held in sealed {
            held.keep_out();
        }
        Ok(())
    }

    /// Deletes a file or directory without regard for what gateways stage at `path`: for a
    /// caller that has already stopped it and waits to see how the change goes.
    async fn remove(&self, path: &VfsPath) -> VfsResult<()> {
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
        self.invalidate_after_delete(path).await;
        Ok(())
    }

    /// Copies `from` to `to` and, when `remove_source` is set, drops `from` afterwards.
    async fn transfer(
        &self,
        from: &VfsPath,
        to: &VfsPath,
        remove_source: bool,
    ) -> VfsResult<EntryMeta> {
        ensure_not_os_noise(from)?;
        ensure_not_os_noise(to)?;

        if from == to {
            return self.stat(from).await;
        }
        if to.strip_prefix(from).is_some() {
            return Err(VfsError::InvalidPath(format!("{to} is inside {from}")));
        }
        if self.resolve_driver(from)?.1.is_root() {
            return Err(VfsError::PermissionDenied(format!(
                "cannot move mount root: {from}"
            )));
        }

        // What a gateway staged at the source goes up first: what is copied or moved is what
        // the application ended with.
        self.settle_staged(from).await?;
        // Nothing staged at a path that is being moved uploads while the move is on.
        let moving = if remove_source {
            self.seal_staged(from).await
        } else {
            Vec::new()
        };
        let source = self.stat(from).await?;
        let parent = to
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(to.to_string()))?;
        if self.stat(&parent).await?.kind != EntryKind::Directory {
            return Err(VfsError::NotADirectory(parent.to_string()));
        }
        let existing = match self.stat(to).await {
            Ok(meta) => Some(meta),
            Err(VfsError::NotFound(_)) => None,
            Err(err) => return Err(err),
        };
        match (&existing, source.kind) {
            // A file cannot replace a directory, nor a directory a file.
            (Some(dest), EntryKind::File) if dest.kind == EntryKind::Directory => {
                return Err(VfsError::IsADirectory(to.to_string()));
            }
            (Some(dest), EntryKind::Directory) if dest.kind == EntryKind::File => {
                return Err(VfsError::NotADirectory(to.to_string()));
            }
            _ => {}
        }

        let merges = source.kind == EntryKind::Directory
            && existing.is_some_and(|dest| dest.kind == EntryKind::Directory);
        // A directory merging into an existing one has no backend equivalent: its children are
        // transferred one by one, sealing only overwritten destination files so unrelated staged
        // entries inside `to` are preserved.
        let replaced = if merges {
            Vec::new()
        } else {
            self.seal_staged(to).await
        };
        let (meta, in_backend) = if merges {
            (self.transfer_through_gateway(from, to).await?, false)
        } else {
            match self
                .transfer_in_backend(from, to, source.kind, remove_source)
                .await
            {
                // The backend answered in its own paths, which need the mount prefix back.
                Some(outcome) => (rewrite_meta(&self.resolve_driver(to)?.0, outcome?)?, true),
                None => (self.transfer_through_gateway(from, to).await?, false),
            }
        };
        if remove_source && !in_backend {
            self.remove(from).await?;
        }
        self.invalidate_after_mutation(to, source.kind == EntryKind::Directory)
            .await;
        if remove_source {
            self.invalidate_after_mutation(from, source.kind == EntryKind::Directory)
                .await;
        }
        for held in replaced {
            held.keep_out();
        }
        // What was stopped at the source goes free where the files went: relocate before
        // unsealing so no upload lands back on the old name in between.
        if remove_source {
            self.relocate_staged(from, to).await;
        }
        drop(moving);
        Ok(meta)
    }

    /// Asks the driver that owns both paths to copy or move `from` inside the backend. `None`
    /// when the paths sit on different drivers, or the backend cannot do it.
    async fn transfer_in_backend(
        &self,
        from: &VfsPath,
        to: &VfsPath,
        kind: EntryKind,
        remove_source: bool,
    ) -> Option<VfsResult<EntryMeta>> {
        let (_, from_rel, owner) = self.resolve_driver(from).ok()?;
        let (_, to_rel, other) = self.resolve_driver(to).ok()?;
        if !Arc::ptr_eq(&owner, &other) {
            return None;
        }
        let outcome = match (kind, remove_source) {
            // A moved file is renamed; a copy would leave the source in place.
            (EntryKind::File, true) | (EntryKind::Directory, true) => {
                owner.rename(&from_rel, &to_rel).await
            }
            // Directories have no backend copy; they are walked instead.
            (EntryKind::Directory, false) => return None,
            (EntryKind::File, false) => owner.copy(&from_rel, &to_rel).await,
        };
        match outcome {
            // The backend cannot: the gateway takes over.
            Err(VfsError::Unsupported(_)) => None,
            other => Some(other),
        }
    }

    /// Recreates `from` below `to` through the gateway: directories are listed and created
    /// again, every file is copied one chunk at a time, each on its best route.
    async fn transfer_through_gateway(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if self.stat(from).await?.kind == EntryKind::File {
            return self.copy_file_through_gateway(from, to).await;
        }
        match self.mkdir(to).await {
            // A destination directory that exists already receives the children.
            Err(VfsError::AlreadyExists(_)) => {}
            Err(err) => return Err(err),
            Ok(_) => {}
        }
        let mut pending = vec![(from.clone(), to.clone())];
        while let Some((source_dir, target_dir)) = pending.pop() {
            for child in self.list(&source_dir).await? {
                let child_path = VfsPath::parse(&child.path)?;
                let target_child = target_dir.join(&child.name)?;
                let target_kind = match self.stat(&target_child).await {
                    Ok(meta) => Some(meta.kind),
                    Err(VfsError::NotFound(_)) => None,
                    Err(err) => return Err(err),
                };
                match (child.kind, target_kind) {
                    (EntryKind::File, Some(EntryKind::Directory)) => {
                        return Err(VfsError::IsADirectory(target_child.to_string()));
                    }
                    (EntryKind::Directory, Some(EntryKind::File)) => {
                        return Err(VfsError::NotADirectory(target_child.to_string()));
                    }
                    (EntryKind::File, _) => {
                        let replaced_child = self.seal_staged(&target_child).await;
                        match self
                            .transfer_in_backend(&child_path, &target_child, EntryKind::File, false)
                            .await
                        {
                            Some(outcome) => {
                                outcome?;
                            }
                            None => {
                                self.copy_file_through_gateway(&child_path, &target_child)
                                    .await?;
                            }
                        }
                        for held in replaced_child {
                            held.keep_out();
                        }
                    }
                    (EntryKind::Directory, None) => {
                        self.mkdir(&target_child).await?;
                        pending.push((child_path, target_child));
                    }
                    (EntryKind::Directory, Some(EntryKind::Directory)) => {
                        pending.push((child_path, target_child));
                    }
                }
            }
        }
        self.stat(to).await
    }

    /// Streams one file from `from` to `to`: no more than a gateway chunk is ever in memory.
    /// The stream holds the two drivers themselves rather than this service, which keeps it
    /// free of borrows: a driver may pass it straight on to its HTTP client.
    async fn copy_file_through_gateway(
        &self,
        from: &VfsPath,
        to: &VfsPath,
    ) -> VfsResult<EntryMeta> {
        let (_, from_rel, source) = self.resolve_driver(from)?;
        let (to_prefix, to_rel, target) = self.resolve_driver(to)?;
        if !target.capabilities().supports_write {
            return Err(VfsError::PermissionDenied(to.to_string()));
        }
        let size = source.stat(&from_rel).await?.size;
        let chunks = stream::unfold(
            CopyState {
                source,
                path: from_rel,
                offset: 0,
                size,
            },
            |state| async move {
                if state.offset >= state.size {
                    return None;
                }
                let length = GATEWAY_CHUNK.min(state.size - state.offset);
                let range = ReadRange::slice(state.offset, length);
                let outcome = state.source.read_range(&state.path, range).await;
                // A short read would silently truncate the copy.
                let short = format!("{}: short read at {}", state.path, state.offset);
                // A failure ends the stream; the target sees it as the next chunk.
                let (chunk, next_offset) = match outcome {
                    Ok(chunk) if (chunk.len() as u64) == length => {
                        (Ok(chunk), state.offset + length)
                    }
                    Ok(_) => (Err(VfsError::Backend(short)), state.size),
                    Err(err) => (Err(err), state.size),
                };
                let next = CopyState {
                    offset: next_offset,
                    ..state
                };
                Some((chunk, next))
            },
        );
        let meta = target
            .write_stream(&to_rel, chunks.boxed(), Some(size))
            .await?;
        rewrite_meta(&to_prefix, meta)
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

    /// Updates cached metadata after a delete at `path`: removes `path` and its cached
    /// descendants, and prunes the deleted entry in place from a fresh parent listing so
    /// sequential `rm -rf` / recursive unlinks do not force repeated cloud `list` round-trips.
    async fn invalidate_after_delete(&self, path: &VfsPath) {
        self.advance_epoch();
        self.invalidate_entry(path).await;
        if !path.is_root() {
            let prefix = format!("{}/", path.as_str());
            self.invalidate_prefixed(&self.stat_cache, &prefix).await;
            self.invalidate_prefixed(&self.list_cache, &prefix).await;
        }
        if let Some(parent) = path.parent() {
            let _guard = self.list_locks.acquire(parent.as_str()).await;
            if let Some(mut listing) = self.list_cache.get(parent.as_str()).await {
                if self.is_fresh(listing.fetched_at) {
                    let before = listing.entries.len();
                    listing.entries.retain(|entry| entry.path != path.as_str());
                    if listing.entries.len() < before {
                        self.list_cache
                            .insert(parent.as_str().to_string(), listing)
                            .await;
                    } else if self
                        .resolve_driver(path)
                        .is_ok_and(|(_, _, driver)| driver.capabilities().case_insensitive)
                    {
                        self.list_cache.invalidate(parent.as_str()).await;
                    }
                } else {
                    self.list_cache.invalidate(parent.as_str()).await;
                }
            }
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

/// A file as a gateway stages it: as long as what is staged, with nothing known about it
/// that the drive would know.
fn staged_file(path: &VfsPath, size: u64) -> EntryMeta {
    EntryMeta {
        path: path.as_str().to_owned(),
        name: path.file_name().unwrap_or("/").to_owned(),
        kind: EntryKind::File,
        size,
        etag: None,
        mime_type: None,
        modified_at_ms: None,
    }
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
                supports_set_mtime: false,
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
    async fn deleting_children_updates_parent_listing_in_place_without_extra_backend_lists() {
        let driver = sample_tree();
        let vfs = VfsService::new();
        vfs.mount(VfsPath::parse("/").unwrap(), driver.clone())
            .unwrap();

        assert_eq!(
            names(&vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap()),
            vec!["a.txt", "sub"]
        );
        let initial_lists = driver.counts().0;
        assert_eq!(initial_lists, 1);

        vfs.delete(&VfsPath::parse("/d/a.txt").unwrap())
            .await
            .unwrap();

        // Sibling stat and parent listing both remain served from the pruned parent cache.
        assert_eq!(
            vfs.stat(&VfsPath::parse("/d/sub").unwrap())
                .await
                .unwrap()
                .kind,
            EntryKind::Directory
        );
        assert_eq!(
            names(&vfs.list(&VfsPath::parse("/d").unwrap()).await.unwrap()),
            vec!["sub"]
        );
        assert_eq!(
            driver.counts(),
            (initial_lists, 0, 0),
            "deleting a child must prune parent listing in place without extra backend list/stat"
        );

        vfs.delete(&VfsPath::parse("/d/sub").unwrap())
            .await
            .unwrap();
        assert!(vfs
            .list(&VfsPath::parse("/d").unwrap())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(driver.counts(), (initial_lists, 0, 0));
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
