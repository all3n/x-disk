use async_trait::async_trait;
use x_disk_spec::{LocalMountStatus, StartLocalMountRequest, VfsResult};

/// Control-plane abstraction for mounting the unified VFS namespace onto a host local directory.
///
/// Implemented by the CLI/daemon runtime (`x-disk-cli`) so `x-disk-api` remains decoupled from
/// host-level FUSE and OS protocol-mount implementations.
#[async_trait]
pub trait LocalMountController: Send + Sync {
    /// Returns the current host local mount status and platform capabilities.
    async fn status(&self) -> VfsResult<LocalMountStatus>;

    /// Starts mounting the unified VFS namespace onto the requested (or default) host directory.
    async fn mount(&self, request: StartLocalMountRequest) -> VfsResult<LocalMountStatus>;

    /// Unmounts the currently active host local directory mount (idempotent when already unmounted).
    async fn unmount(&self) -> VfsResult<LocalMountStatus>;
}
