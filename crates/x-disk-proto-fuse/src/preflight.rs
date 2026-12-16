//! What the host needs for a mount, checked before the platform is asked for one.
//!
//! A missing kernel driver must not look like a hang: on macOS the helper waits half a minute
//! for a kernel extension that cannot load, and the error it prints says nothing about why.
//! The checks follow what `rfuse3` itself relies on, so "ready" means exactly what it needs.

#[cfg(target_os = "macos")]
use std::path::PathBuf;

/// The outcome of examining the host.
#[derive(Debug, Clone)]
pub struct Environment {
    /// Whether a mount can be attempted.
    pub ready: bool,
    /// What was found, in one line.
    pub summary: String,
    /// What to do when a mount cannot work.
    pub hint: Option<String>,
}

impl Environment {
    /// The check as it is shown to the user.
    #[must_use]
    pub fn describe(&self) -> String {
        if self.ready {
            return self.summary.clone();
        }
        let mut text = format!("cannot mount: {}", self.summary);
        if let Some(hint) = &self.hint {
            text.push('.');
            text.push('\n');
            text.push_str(hint);
            text.push('.');
        }
        text.push_str(
            "\nThe WebDAV gateway and the web console do not need it: `x-disk serve` works as before.",
        );
        text
    }
}

/// Checks whether the platform can mount a filesystem.
pub async fn check_environment(allow_other: bool) -> Environment {
    tokio::task::spawn_blocking(move || probe(allow_other))
        .await
        .unwrap_or_else(|err| {
            missing(
                format!("the host could not be examined: {err}"),
                "run the command again",
            )
        })
}

fn missing(summary: impl Into<String>, hint: impl Into<String>) -> Environment {
    Environment {
        ready: false,
        summary: summary.into(),
        hint: Some(hint.into()),
    }
}

#[cfg(target_os = "macos")]
fn probe(allow_other: bool) -> Environment {
    use std::{
        os::unix::fs::PermissionsExt,
        process::Command,
        time::{Duration, Instant},
    };

    /// How long the kernel extension gets to publish its device after it was asked to load.
    const SETTLE: Duration = Duration::from_secs(5);
    /// The one piece of macFUSE `rfuse3` talks to, and the one that loads its kernel extension.
    const HELPER: &str = "/Library/Filesystems/macfuse.fs/Contents/Resources/mount_macfuse";
    const LOADER: &str = "/Library/Filesystems/macfuse.fs/Contents/Resources/load_macfuse";

    let _ = allow_other;
    match std::fs::metadata(HELPER) {
        Err(_) => {
            return missing(
                "macFUSE is not installed",
                "install it from https://macfuse.github.io/ (`brew install --cask macfuse`), \
                 then run the command again",
            );
        }
        // Mounting is root's business; the helper may only do it for the user because it is setuid.
        Ok(meta) if meta.permissions().mode() & 0o4000 == 0 => {
            return missing(
                "macFUSE's mount helper is not setuid, so it cannot mount",
                "install macFUSE again (https://macfuse.github.io/); if the bit keeps going \
                 away, a security tool strips it from setuid programs",
            );
        }
        Ok(_) => {}
    }
    if macfuse_device().is_none() {
        // Loading the kernel extension is the first step of every macFUSE mount; doing it here
        // spares half a minute of waiting when it cannot load.
        let _ = Command::new(LOADER).status();
        let settle = Instant::now() + SETTLE;
        while macfuse_device().is_none() && Instant::now() < settle {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    match macfuse_device() {
        Some(device) => Environment {
            ready: true,
            summary: format!("macFUSE is loaded ({})", device.display()),
            hint: None,
        },
        None => missing(
            "macFUSE is installed, but its kernel extension is not loaded: \
             there is no /dev/macfuse* device",
            "on Apple Silicon Macs the extension needs the startup security set to allow \
             third-party kernel extensions (Recovery Mode > Startup Security Utility), followed \
             by a restart; until then the drives can be reached through `x-disk serve`",
        ),
    }
}

/// The device macFUSE's kernel extension publishes once it is loaded.
#[cfg(target_os = "macos")]
fn macfuse_device() -> Option<PathBuf> {
    use std::ffi::OsStr;

    let mut devices: Vec<PathBuf> = std::fs::read_dir("/dev")
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            name == "fuse" || name.starts_with("macfuse") || name.starts_with("osxfuse")
        })
        .collect();
    devices.sort();
    devices.into_iter().next()
}

#[cfg(target_os = "linux")]
fn probe(allow_other: bool) -> Environment {
    use std::path::Path;

    /// `rfuse3` always mounts through this setuid helper, root or not, and unmounts with it too.
    const HELPER: &str = "fusermount3";
    const DEVICE: &str = "/dev/fuse";

    if !Path::new(DEVICE).exists() {
        return missing(
            "there is no /dev/fuse",
            "install FUSE 3 (`apt install fuse3`, `dnf install fuse3`, ...); in a container, \
             start it with `--device /dev/fuse --cap-add SYS_ADMIN`",
        );
    }
    if let Err(err) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(DEVICE)
    {
        return missing(
            format!("/dev/fuse cannot be opened: {err}"),
            "join the group that owns the device (`fuse` on most distributions) and sign in \
             again, or run as root",
        );
    }
    if !findable(HELPER) {
        return missing(
            format!("{HELPER} is not in the search path"),
            "install the fuse3 package of your distribution; it ships the helper",
        );
    }
    if allow_other && effective_uid() != Some(0) && !user_allows_other() {
        return missing(
            "--allow-other needs the consent of the mounting user",
            "add the line `user_allow_other` to /etc/fuse.conf",
        );
    }
    Environment {
        ready: true,
        summary: "FUSE 3 is available".to_owned(),
        hint: None,
    }
}

#[cfg(target_os = "linux")]
fn effective_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    // The real, effective, saved and filesystem id follow the label.
    line.split_whitespace().nth(2)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn user_allows_other() -> bool {
    std::fs::read_to_string("/etc/fuse.conf")
        .map(|text| text.lines().any(|line| line.trim() == "user_allow_other"))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn findable(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

#[cfg(windows)]
fn probe(allow_other: bool) -> Environment {
    let _ = allow_other;
    match crate::ensure_winfsp_dll_loaded() {
        Ok(()) => Environment {
            ready: true,
            summary: "WinFsp is installed and its DLL loads".to_owned(),
            hint: None,
        },
        Err(reason) => missing(
            reason,
            "install it from https://winfsp.dev/ and run the command again",
        ),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn probe(allow_other: bool) -> Environment {
    let _ = allow_other;
    missing(
        "this platform has no FUSE support",
        "reach the drives through `x-disk serve`",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_piece_comes_with_its_hint_and_the_way_out() {
        let text = missing("macFUSE is not installed", "install it").describe();
        assert!(text.starts_with("cannot mount: macFUSE is not installed.\n"));
        assert!(text.contains("install it.\n"));
        assert!(text.contains("`x-disk serve` works as before"));
    }

    #[test]
    fn a_ready_host_has_nothing_to_explain() {
        let environment = Environment {
            ready: true,
            summary: "FUSE 3 is available".to_owned(),
            hint: None,
        };
        assert!(environment.ready);
        assert!(!environment.describe().contains('\n'));
    }
}
