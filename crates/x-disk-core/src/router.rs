use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use moka::future::Cache;
use tracing::{debug, instrument};
use x_disk_spec::{EntryKind, EntryMeta, MountInfo, ReadRange, ReadRoute, VfsError, VfsResult};

use crate::driver::StorageDriver;
use crate::path::VfsPath;

const STAT_CACHE_CAPACITY: u64 = 10_000;
const LIST_CACHE_CAPACITY: u64 = 2_000;
const STAT_CACHE_TTL: Duration = Duration::from_secs(30);
const LIST_CACHE_TTL: Duration = Duration::from_secs(15);

struct MountEntry {
    driver: Arc<dyn StorageDriver>,
    proxy_id: Option<String>,
}

/// Path-first virtual filesystem router with mount table, OS metadata noise interception,
/// and TTL metadata caching.
pub struct VfsService {
    mounts: RwLock<BTreeMap<String, MountEntry>>,
    stat_cache: Cache<String, EntryMeta>,
    list_cache: Cache<String, Vec<EntryMeta>>,
}

impl Default for VfsService {
    fn default() -> Self {
        Self::new()
    }
}

impl VfsService {
    /// Creates an empty `VfsService` with bounded `moka` metadata caches.
    pub fn new() -> Self {
        Self {
            mounts: RwLock::new(BTreeMap::new()),
            stat_cache: Cache::builder()
                .max_capacity(STAT_CACHE_CAPACITY)
                .time_to_live(STAT_CACHE_TTL)
                .build(),
            list_cache: Cache::builder()
                .max_capacity(LIST_CACHE_CAPACITY)
                .time_to_live(LIST_CACHE_TTL)
                .build(),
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

        self.stat_cache.invalidate_all();
        self.list_cache.invalidate_all();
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

        self.stat_cache.invalidate_all();
        self.list_cache.invalidate_all();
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

        self.stat_cache.invalidate_all();
        self.list_cache.invalidate_all();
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
        ensure_not_os_noise(path)?;

        if let Some(cached) = self.stat_cache.get(path.as_str()).await {
            return Ok(cached);
        }

        // Check if path resolves into a mounted driver; if not, check virtual ancestor dirs.
        match self.resolve_driver(path) {
            Ok((mount_prefix, rel_path, driver)) => {
                // If an exact child mount exists under `path`, `stat` should still succeed
                // via the resolved driver, or as virtual dir if driver returns NotFound while
                // sub-mounts exist under `path`.
                match driver.stat(&rel_path).await {
                    Ok(meta) => {
                        let rewritten = rewrite_meta(&mount_prefix, meta)?;
                        self.stat_cache
                            .insert(path.as_str().to_string(), rewritten.clone())
                            .await;
                        Ok(rewritten)
                    }
                    Err(VfsError::NotFound(_)) if self.has_descendant_mount(path)? => {
                        let meta = virtual_dir_meta(path);
                        self.stat_cache
                            .insert(path.as_str().to_string(), meta.clone())
                            .await;
                        Ok(meta)
                    }
                    Err(err) => Err(err),
                }
            }
            Err(VfsError::NotFound(_)) if path.is_root() || self.has_descendant_mount(path)? => {
                let meta = virtual_dir_meta(path);
                self.stat_cache
                    .insert(path.as_str().to_string(), meta.clone())
                    .await;
                Ok(meta)
            }
            Err(err) => Err(err),
        }
    }

    /// Lists directory contents at `path`, merging virtual child mount points with any driver entries.
    #[instrument(skip(self), fields(path = %path))]
    pub async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        ensure_not_os_noise(path)?;

        if let Some(cached) = self.list_cache.get(path.as_str()).await {
            return Ok(cached);
        }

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
        self.list_cache
            .insert(path.as_str().to_string(), result.clone())
            .await;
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
        self.invalidate_path_and_parent(path).await;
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
        self.invalidate_path_and_parent(path).await;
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
        self.invalidate_path_and_parent(path).await;
        self.list_cache.invalidate(path.as_str()).await;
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

    async fn invalidate_path_and_parent(&self, path: &VfsPath) {
        self.stat_cache.invalidate(path.as_str()).await;
        self.list_cache.invalidate(path.as_str()).await;
        if let Some(parent) = path.parent() {
            self.list_cache.invalidate(parent.as_str()).await;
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
