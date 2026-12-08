use std::sync::Arc;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::{stream::BoxStream, StreamExt};
use x_disk_spec::{
    BlockCacheStats, CredentialStatus, DriverCapabilities, DriverConfig, DriverKind, EntryMeta,
    ProxyProfile, ReadRange, SecretString, VfsError, VfsResult,
};

use crate::path::VfsPath;

/// Ordered byte chunks of an upload, each `Err` aborting it. The stream owns everything it
/// reads, so drivers can hand it straight to their HTTP client.
pub type ByteStream = BoxStream<'static, VfsResult<Bytes>>;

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

    /// Streams `body` into (creates or overwrites) the file at `path`, with the semantics of
    /// [`write`](Self::write) but without holding the whole object in memory. `size_hint` is
    /// the total length the caller announced, when it knows it. Implementations that cannot
    /// stream keep the default, which buffers the chunks first.
    async fn write_stream(
        &self,
        path: &VfsPath,
        mut body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        let _ = size_hint;
        let mut data = BytesMut::new();
        while let Some(chunk) = body.next().await {
            data.extend_from_slice(&chunk?);
        }
        self.write(path, data.freeze()).await
    }

    /// Copies the file `from` to `to` inside the backend, so the bytes never pass through this
    /// process (`vfs-semantics.md`, section 3). Fails with [`VfsError::Unsupported`] when the
    /// backend cannot, which lets the caller copy through the gateway instead.
    async fn copy(&self, _from: &VfsPath, _to: &VfsPath) -> VfsResult<EntryMeta> {
        Err(VfsError::Unsupported("server-side copy".to_string()))
    }

    /// Moves or renames the file or directory `from` to `to` inside the backend, so the bytes
    /// never pass through this process. Fails with [`VfsError::Unsupported`] when the backend
    /// cannot.
    async fn rename(&self, _from: &VfsPath, _to: &VfsPath) -> VfsResult<EntryMeta> {
        Err(VfsError::Unsupported("server-side rename".to_string()))
    }

    /// Creates a new directory at `path` (fails with `AlreadyExists` if present).
    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta>;

    /// Deletes a file or directory at `path`.
    async fn delete(&self, path: &VfsPath) -> VfsResult<()>;

    /// Drops any internal metadata / identity caches so subsequent operations revalidate against
    /// the backend. Invoked by the VFS forced-refresh path; stateless drivers may keep the default.
    async fn invalidate_cache(&self) {}

    /// Begins what the driver does in the background. The VFS calls it when the driver is
    /// mounted, and nothing calls it for a driver that is only built; what it began ends with
    /// the driver (`vfs-semantics.md`, section 15).
    fn start(&self) {}

    /// Names where the driver hands a credential its drive replaced in place of one it was
    /// built with, for the process to keep. Called before [`start`](Self::start).
    fn set_credential_sink(&self, _sink: Arc<dyn CredentialSink>) {}

    /// What the drive said of the credentials the driver is given, for the control plane;
    /// `None` for a drive that is given none (`vfs-semantics.md`, section 15).
    fn credentials(&self) -> Option<CredentialStatus> {
        None
    }

    /// Sets the modified time of `path`, for the callers that carry it with their content.
    /// The gateways call it only when [`DriverCapabilities::supports_set_mtime`] says the
    /// drive keeps one; what a caller is told when it does not is the gateway's own answer,
    /// which is to accept the request and drop it (section 4).
    async fn set_mtime(&self, path: &VfsPath, modified_at_ms: i64) -> VfsResult<()> {
        let _ = (path, modified_at_ms);
        Err(VfsError::Unsupported(
            "the drive does not keep a modified time that is set".to_string(),
        ))
    }

    /// Asks the drive whether it takes the credentials the driver was built with. The control
    /// plane asks before it puts a freshly built driver in place of a running one
    /// (`vfs-semantics.md`, section 15): a drive that refuses them is `CredentialExpired`, and
    /// a driver that is given none has nothing to ask.
    async fn check_credentials(&self) -> VfsResult<()> {
        Ok(())
    }
}

/// Where a driver hands a credential its drive replaced in place of one it was built with.
pub trait CredentialSink: Send + Sync {
    /// The drive replaced the credential of the mount's configuration field `field` by `value`.
    fn rotated(&self, field: &str, value: SecretString);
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

/// Reports how the block read-ahead cache in front of the drivers is doing. The daemon sets it
/// on the [`VfsService`](crate::VfsService) when it inserts the cache, and the control plane
/// reads it for the metrics stream.
pub trait BlockCacheObserver: Send + Sync {
    fn block_cache_stats(&self) -> BlockCacheStats;
}
