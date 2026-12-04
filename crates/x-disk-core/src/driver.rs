use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use x_disk_spec::{
    DriverCapabilities, DriverConfig, DriverKind, EntryMeta, ProxyProfile, ReadRange, VfsResult,
};

use crate::path::VfsPath;

/// Unified asynchronous storage backend contract implemented by OpenDAL wrappers,
/// native Rust cloud drivers, and WASM Component host adapters.
#[async_trait]
pub trait StorageDriver: Send + Sync {
    /// Stable runtime identifier of this driver instance.
    fn driver_id(&self) -> &str;

    /// Driver implementation family.
    fn driver_kind(&self) -> DriverKind;

    /// Advertised capabilities of this driver instance.
    fn capabilities(&self) -> DriverCapabilities;

    /// Fetches metadata for a file or directory at `path` (relative to the driver's mount root).
    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta>;

    /// Lists direct children of directory `path`.
    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>>;

    /// Reads bytes in `range` from the regular file at `path`.
    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes>;

    /// Optionally returns a pre-signed direct URL for 302 redirect reads.
    async fn direct_link(&self, _path: &VfsPath) -> VfsResult<Option<String>> {
        Ok(None)
    }

    /// Writes (creates or overwrites) a regular file at `path`.
    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta>;

    /// Creates a new directory at `path` (fails with `AlreadyExists` if present).
    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta>;

    /// Deletes a file or directory at `path`.
    async fn delete(&self, path: &VfsPath) -> VfsResult<()>;

    /// Drops any internal metadata / identity caches so subsequent operations revalidate against
    /// the backend. Invoked by the VFS forced-refresh path; stateless drivers may keep the default.
    async fn invalidate_cache(&self) {}
}

/// Abstract factory invoked by the control plane (`x-disk-api`) to instantiate
/// concrete storage drivers without depending on `x-disk-drivers`.
pub trait DriverFactory: Send + Sync {
    /// Builds a [`StorageDriver`] instance from a typed [`DriverConfig`].
    fn build(&self, driver_id: &str, config: &DriverConfig) -> VfsResult<Arc<dyn StorageDriver>>;

    /// Builds a [`StorageDriver`] instance with an optional global [`ProxyProfile`].
    fn build_with_proxy(
        &self,
        driver_id: &str,
        config: &DriverConfig,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Arc<dyn StorageDriver>> {
        let _ = proxy;
        self.build(driver_id, config)
    }
}
