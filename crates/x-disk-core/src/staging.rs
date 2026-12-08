//! What a gateway stages for writing, as the VFS shows it to every gateway
//! (`vfs-semantics.md`, section 12).
//!
//! An object store replaces whole objects, so a gateway lets an application edit a file in a
//! local staging copy and uploads the result as a whole. Until then the drive holds something
//! else, or nothing. A gateway reports what it stages through [`StagedView`], and the
//! [`VfsService`](crate::VfsService) makes that come before what the drive holds for whoever
//! asks, and keeps it from coming back once its file is deleted or replaced.

use async_trait::async_trait;
use bytes::Bytes;
use x_disk_spec::VfsResult;

use crate::path::VfsPath;

/// What a gateway stages for writing. The service holds a view weakly, so it shows what is
/// staged for as long as the gateway lives.
#[async_trait]
pub trait StagedView: Send + Sync {
    /// How long the file staged at `path` is, when the drive does not hold what is staged there.
    fn staged_size(&self, path: &VfsPath) -> Option<u64>;

    /// The files staged directly inside `dir` that the drive may not hold yet, by name and
    /// length.
    fn staged_children(&self, dir: &VfsPath) -> Vec<(String, u64)>;

    /// Reads what is staged at `path`: at most `size` bytes from `offset`, cut at the end of
    /// what is staged. `None` when nothing is staged there.
    async fn read_staged(&self, path: &VfsPath, offset: u64, size: u64)
        -> Option<VfsResult<Bytes>>;

    /// Uploads what is staged at `path` and below it, each upload waiting for one in flight.
    async fn settle(&self, path: &VfsPath) -> VfsResult<()>;

    /// Stops what is staged at `path` and below it from being uploaded until the change that
    /// needs that is over, and waits for the uploads in flight.
    ///
    /// Dropped before anything else happens to it, what is returned gives the files back what
    /// they were, whether it is dropped on purpose or because the caller was cancelled.
    async fn seal(&self, path: &VfsPath) -> Box<dyn Sealed>;

    /// Moves what is staged at `from` and below it to `to`, so that whatever is uploaded from
    /// there lands under the new name.
    async fn relocate(&self, from: &VfsPath, to: &VfsPath);

    /// Discards staged entries under `prefix` when the mount is unmounted so they are no
    /// longer surfaced or retried.
    fn discard(&self, _prefix: &VfsPath) {}
}

/// The staged files of a path that is leaving the namespace or being replaced, stopped by
/// [`StagedView::seal`].
///
/// Dropped as it is, it gives the files back what they were, so a change that was refused costs
/// them nothing.
pub trait Sealed: Send {
    /// How many staged files were stopped.
    fn count(&self) -> usize;

    /// The change went through: what was stopped is dropped for good and never uploaded.
    fn keep_out(self: Box<Self>);
}
