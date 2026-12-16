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

/// Whether `target` can take a mount.
///
/// Unix FUSE insists on a directory that exists and is empty. WinFsp goes the other way: it
/// creates the mount-point directory itself (and removes it again on unmount), so on Windows
/// the target has to **not** exist yet, inside an existing parent.
///
/// # Errors
///
/// Returns what is wrong with it otherwise.
pub fn check_mount_point(target: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if target.exists() {
            return Err(format!(
                "mount point {} already exists; on Windows WinFsp creates the mount point \
                 itself (and removes it on unmount), so the path must not exist yet",
                target.display()
            ));
        }
        if target
            .parent()
            .is_none_or(|parent| !parent.is_dir() || parent == target)
        {
            return Err(format!(
                "mount point {} has no existing parent directory; put it inside one",
                target.display()
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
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
    #[cfg(windows)]
    ensure_winfsp_dll_loaded()?;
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

/// Loads the WinFsp DLL by absolute path, once, before the first platform call.
///
/// The platform entry points are delay-loaded by bare name, and the WinFsp installer does
/// not put its `bin` directory on the `PATH`: left alone, the first platform call fails to
/// find the DLL and Windows answers with a system dialog instead of an error. Loading the
/// DLL through its well-known path first lets the bare-name resolution hit the loaded
/// module. [`check_environment`] calls this too, so a host that passed the check is one
/// whose mount will not die this way.
///
/// # Errors
///
/// Says what is missing when WinFsp is not installed or its DLL cannot be loaded.
#[cfg(windows)]
pub fn ensure_winfsp_dll_loaded() -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::sync::OnceLock;

    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;

    /// The load is checked once and its outcome kept: probing repeatedly would answer the
    /// same thing about an install that does not change while x-disk runs.
    static LOADED: OnceLock<Result<(), String>> = OnceLock::new();

    LOADED
        .get_or_init(|| {
            let Some(path) = unifuse::winfsp_dll_path() else {
                return Err("WinFsp is not installed".to_owned());
            };
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            // The handle is deliberately never released: unloading the DLL would pull the
            // platform out from under the delay-loaded imports and any mounted filesystem.
            let loaded = unsafe { LoadLibraryW(PCWSTR::from_raw(wide.as_ptr())) };
            loaded
                .map(|_| ())
                .map_err(|err| format!("WinFsp DLL {} cannot be loaded: {err}", path.display()))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unix FUSE 只挂在已存在的空目录上；WinFsp 则相反，它自己创建挂载点目录。
    #[cfg(not(windows))]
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

    /// WinFsp 会自己创建挂载点目录（卸载时随 DELETE_ON_CLOSE 删除），所以路径必须还不存在，
    /// 且要落在一个已存在的目录里。
    #[cfg(windows)]
    #[test]
    fn a_windows_mount_point_has_to_be_a_path_yet_to_exist() {
        let dir = tempfile::TempDir::new().expect("a temp dir");

        let fresh = dir.path().join("fresh");
        assert_eq!(check_mount_point(&fresh), Ok(()));

        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).expect("a dir");
        let err = check_mount_point(&existing).unwrap_err();
        assert!(
            err.starts_with(&format!(
                "mount point {} already exists; on Windows",
                existing.display()
            )),
            "{err}"
        );

        let file = dir.path().join("file");
        std::fs::write(&file, b"not a directory").expect("a file");
        assert!(check_mount_point(&file)
            .unwrap_err()
            .contains("already exists"));

        let orphan = dir.path().join("gone").join("deeper");
        let err = check_mount_point(&orphan).unwrap_err();
        assert!(err.contains("no existing parent directory"), "{err}");
    }

    /// A host with WinFsp loads its DLL; one without is told what is missing. The well-known
    /// install path decides which way this goes, the same way the mount itself would.
    #[cfg(windows)]
    #[test]
    fn the_winfsp_dll_loads_exactly_when_it_is_installed() {
        let installed = unifuse::winfsp_dll_path().is_some();
        let outcome = ensure_winfsp_dll_loaded();
        assert_eq!(outcome.is_ok(), installed);
        if !installed {
            assert!(outcome.unwrap_err().contains("WinFsp is not installed"));
        }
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
