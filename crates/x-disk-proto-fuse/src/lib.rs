//! FUSE gateway: exposes a [`VfsService`] namespace as a directory on the local machine.
//!
//! The gateway is a thin translation layer over the VFS (`vfs-semantics.md`, section 11).
//! Reads take the proxy-stream route, so they go through the block cache when one is inserted;
//! writes are staged in a local file and uploaded as a whole when the application flushes or
//! closes the file; the metadata macOS Finder writes next to every file is answered here and
//! never reaches a drive. What is staged is told to the VFS, so every gateway of the process
//! sees a file as its last edit left it, and nothing that is deleted comes back
//! (`vfs-semantics.md`, section 12).
//!
//! The kernel side is `unifuse`: rfuse3 on Linux and macOS, WinFsp on Windows. Without a working
//! FUSE platform [`check_environment`] says what is missing, and the other gateways of x-disk
//! keep running on their own.

pub mod fs;
mod preflight;

pub use fs::{FuseOptions, VfsFuse};
pub use preflight::{check_environment, Environment};
pub use unifuse::{
    DirEntry, FileAttr, FileHandle, FileType, FsError, OpenFlags, UniFuseFilesystem,
};

use std::{path::Path, sync::Arc};

#[cfg(unix)]
use std::time::Duration;

use unifuse::{MountOptions as PlatformOptions, UniFuseHost};
use x_disk_cache::sweep_leftovers;
use x_disk_core::VfsService;

/// The name the platform shows for the mount.
pub const FILESYSTEM_NAME: &str = "x-disk";

/// How long the platform may take to put the filesystem on the mount point. Once it is there
/// the mount lasts until something unmounts it.
#[cfg(unix)]
const MOUNT_TIMEOUT: Duration = Duration::from_secs(45);

/// How often the mount point is looked at while the platform is still working on it.
#[cfg(unix)]
const MOUNT_POLL: Duration = Duration::from_millis(100);

/// Options of the mount that reach the kernel.
#[derive(Debug, Clone, Default)]
pub struct MountOptions {
    /// Let users other than the one mounting reach the files. They then have the same access
    /// as the mounting user.
    pub allow_other: bool,
}

/// Whether `target` can take a mount. FUSE insists on a directory that exists and is empty.
///
/// # Errors
///
/// Returns what is wrong with it otherwise.
pub fn check_mount_point(target: &Path) -> Result<(), String> {
    let not_a_directory = || {
        format!(
            "mount point {} is not a directory; create an empty one first",
            target.display()
        )
    };
    let metadata = std::fs::metadata(target).map_err(|_| not_a_directory())?;
    if !metadata.is_dir() {
        return Err(not_a_directory());
    }
    let empty = std::fs::read_dir(target)
        .map(|mut entries| entries.next().is_none())
        .unwrap_or(false);
    if !empty {
        return Err(format!(
            "mount point {} is not empty; FUSE only mounts on an empty directory",
            target.display()
        ));
    }
    Ok(())
}

/// Mounts `vfs` at `target` and returns once the filesystem is unmounted.
///
/// # Errors
///
/// Returns a message naming what went wrong when `target` cannot take a mount, when the
/// platform cannot mount, or when it never gets as far as putting the filesystem on `target`.
pub async fn mount(
    vfs: Arc<VfsService>,
    target: &Path,
    options: &FuseOptions,
    mounts: &MountOptions,
) -> Result<(), String> {
    check_mount_point(target)?;
    // The mount never hears that it is over (`UniFuseFilesystem::destroy` is not called), so
    // the staging files of mounts that ended are swept here, by the next one.
    sweep_leftovers(&options.spool_dir).await;
    let fs = VfsFuse::new(vfs, options.clone());
    let platform = PlatformOptions {
        fs_name: FILESYSTEM_NAME.to_owned(),
        allow_other: mounts.allow_other,
        read_only: options.read_only,
    };
    let host = UniFuseHost::new(fs);
    let session = host.mount(target, &platform);
    tokio::pin!(session);
    // The platform reports its own failures at once; one that says nothing is not waited on for good.
    #[cfg(unix)]
    let result = {
        let before = device_of(target).await;
        tokio::select! {
            result = &mut session => result,
            mounted = mounted_within(target, before, MOUNT_TIMEOUT) => match mounted {
                Ok(()) => session.await,
                Err(()) => Err(FsError::Other(format!(
                    "the FUSE platform did not put the filesystem on {} within {} seconds",
                    target.display(),
                    MOUNT_TIMEOUT.as_secs()
                ))),
            },
        }
    };
    #[cfg(not(unix))]
    let result = session.await;
    // Staging files go away as handles close; an empty directory is all that can be left.
    let _ = tokio::fs::remove_dir(&options.spool_dir).await;
    result.map_err(|err| format!("mount failed: {err}"))
}

/// Resolves once `target` is no longer the directory it was, which is what mounting on it
/// does: the directory then reports the device of the mounted filesystem.
#[cfg(unix)]
async fn mounted_within(target: &Path, before: Option<u64>, limit: Duration) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if let (Some(now), Some(before)) = (device_of(target).await, before) {
            if now != before {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(());
        }
        tokio::time::sleep(MOUNT_POLL).await;
    }
}

/// The device a path lives on.
#[cfg(unix)]
async fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    tokio::fs::metadata(path).await.ok().map(|meta| meta.dev())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_point_has_to_be_an_existing_empty_directory() {
        let dir = tempfile::TempDir::new().expect("a temp dir");
        let gone = dir.path().join("gone");
        assert_eq!(
            check_mount_point(&gone),
            Err(format!(
                "mount point {} is not a directory; create an empty one first",
                gone.display()
            ))
        );

        let file = dir.path().join("file");
        std::fs::write(&file, b"not a directory").expect("a file");
        assert!(check_mount_point(&file)
            .unwrap_err()
            .starts_with("mount point "));

        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).expect("an empty dir");
        assert_eq!(check_mount_point(&empty), Ok(()));

        std::fs::write(empty.join("left behind"), b"x").expect("a file");
        assert_eq!(
            check_mount_point(&empty),
            Err(format!(
                "mount point {} is not empty; FUSE only mounts on an empty directory",
                empty.display()
            ))
        );
    }

    #[cfg(unix)]
    mod mounted {
        use std::time::Instant;

        use super::*;

        #[tokio::test]
        async fn a_directory_that_stays_what_it_is_is_not_mounted_on() {
            let dir = tempfile::TempDir::new().expect("a temp dir");
            let started = Instant::now();
            let limit = Duration::from_millis(300);
            assert_eq!(
                mounted_within(dir.path(), device_of(dir.path()).await, limit).await,
                Err(())
            );
            assert!(
                started.elapsed() >= limit,
                "the wait lasts as long as allowed"
            );
        }

        #[tokio::test]
        async fn a_directory_on_another_device_than_before_is_mounted_on() {
            let dir = tempfile::TempDir::new().expect("a temp dir");
            let before = device_of(dir.path()).await.map(|dev| dev + 1);
            assert_eq!(
                mounted_within(dir.path(), before, Duration::from_secs(5)).await,
                Ok(())
            );
        }
    }
}
