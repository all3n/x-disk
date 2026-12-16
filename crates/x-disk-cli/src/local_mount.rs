//! Host local directory mount controller wired into `x-disk serve` (`vfs-semantics.md`, section 17).
//!
//! Runs a single background local mount sharing the server's live `VfsService` namespace so any
//! drive added or updated through the control plane is visible immediately inside the mounted
//! directory (defaulting to `~/x-disk`).

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::sync::{oneshot, Mutex};
use tracing::{error, info, warn};
use x_disk_core::{LocalMountController, VfsService};
use x_disk_proto_fuse::{self as fuse, FuseOptions, MountOptions};
use x_disk_spec::{
    LocalMountState, LocalMountStatus, LocalMountVia, StartLocalMountRequest, VfsError, VfsResult,
};

#[cfg(target_os = "macos")]
use super::{proto_mount, Via};

const FUSE_STARTUP_GRACE: Duration = Duration::from_millis(250);
const UNMOUNT_GRACE: Duration = Duration::from_secs(6);
const FUSE_ENV_CACHE_TTL: Duration = Duration::from_secs(300);

const FORBIDDEN_UNIX_TARGETS: &[&str] = &[
    "/",
    "/System",
    "/Library",
    "/Applications",
    "/Users",
    "/Volumes",
    "/bin",
    "/sbin",
    "/usr",
    "/etc",
    "/var",
    "/opt",
    "/private",
    "/dev",
    "/proc",
    "/sys",
    "/home",
    "/root",
    "/tmp",
];

#[derive(Debug, Clone)]
struct StatusSnapshot {
    generation: u64,
    state: LocalMountState,
    default_target: String,
    target: Option<String>,
    configured_via: Option<LocalMountVia>,
    effective_via: Option<LocalMountVia>,
    read_only: bool,
    allow_other: bool,
    mounted_at_ms: Option<u64>,
    last_error: Option<String>,
}

struct ActiveHandle {
    generation: u64,
    target: String,
    stop_tx: Option<oneshot::Sender<()>>,
    done_rx: oneshot::Receiver<()>,
}

#[derive(Clone)]
struct CachedFuseEnv {
    allow_other: bool,
    checked_at: Instant,
    env: fuse::Environment,
}

/// Manages the lifecycle of the optional host local directory mount inside `x-disk serve`.
pub(crate) struct LocalMountManager {
    vfs: Arc<VfsService>,
    default_target: PathBuf,
    snapshot: Arc<StdMutex<StatusSnapshot>>,
    active: Mutex<Option<ActiveHandle>>,
    op_lock: Mutex<()>,
    fuse_env_cache: Mutex<Option<CachedFuseEnv>>,
}

impl LocalMountManager {
    /// Creates a new manager using `explicit_default` (if configured) or `~/x-disk`.
    pub(crate) fn new(vfs: Arc<VfsService>, explicit_default: Option<PathBuf>) -> Self {
        let default_target = resolve_default_target_path(explicit_default);
        let default_display = default_target.to_string_lossy().into_owned();
        let snapshot = StatusSnapshot {
            generation: 0,
            state: LocalMountState::Unmounted,
            default_target: default_display,
            target: None,
            configured_via: None,
            effective_via: None,
            read_only: false,
            allow_other: false,
            mounted_at_ms: None,
            last_error: None,
        };
        Self {
            vfs,
            default_target,
            snapshot: Arc::new(StdMutex::new(snapshot)),
            active: Mutex::new(None),
            op_lock: Mutex::new(()),
            fuse_env_cache: Mutex::new(None),
        }
    }

    /// Gracefully unmounts any active host directory mount before server exit.
    pub(crate) async fn shutdown(&self) {
        if let Err(err) = self.unmount().await {
            warn!(error = %err, "failed to stop host local mount cleanly on shutdown");
        }
    }

    async fn fuse_environment(&self, allow_other: bool, force_refresh: bool) -> fuse::Environment {
        let mut cache = self.fuse_env_cache.lock().await;
        if !force_refresh {
            if let Some(entry) = cache.as_ref() {
                if entry.allow_other == allow_other
                    && entry.checked_at.elapsed() < FUSE_ENV_CACHE_TTL
                {
                    return entry.env.clone();
                }
            }
        }
        let env = fuse::check_environment(allow_other).await;
        *cache = Some(CachedFuseEnv {
            allow_other,
            checked_at: Instant::now(),
            env: env.clone(),
        });
        env
    }

    async fn build_status(&self) -> LocalMountStatus {
        let snap = self.snapshot.lock().unwrap().clone();
        let env = self.fuse_environment(snap.allow_other, false).await;
        LocalMountStatus {
            supported: true,
            state: snap.state,
            default_target: snap.default_target,
            target: snap.target,
            configured_via: snap.configured_via,
            effective_via: snap.effective_via,
            read_only: snap.read_only,
            allow_other: snap.allow_other,
            supported_vias: supported_vias(),
            fuse_ready: env.ready,
            fuse_summary: Some(env.summary),
            fuse_hint: env.hint,
            mounted_at_ms: snap.mounted_at_ms,
            last_error: snap.last_error,
        }
    }
}

#[async_trait]
impl LocalMountController for LocalMountManager {
    async fn status(&self) -> VfsResult<LocalMountStatus> {
        Ok(self.build_status().await)
    }

    async fn mount(&self, request: StartLocalMountRequest) -> VfsResult<LocalMountStatus> {
        let _op = self.op_lock.lock().await;

        // Clean up any stale finished handle first.
        {
            let mut active = self.active.lock().await;
            let state = self.snapshot.lock().unwrap().state;
            if matches!(state, LocalMountState::Unmounted | LocalMountState::Error) {
                active.take();
            } else if active.is_some()
                || matches!(state, LocalMountState::Mounting | LocalMountState::Mounted)
            {
                return Err(VfsError::AlreadyExists(
                    "宿主机本地目录已处于挂载或挂载中状态，请先卸载后再重新挂载".to_string(),
                ));
            }
        }

        let target_path = resolve_and_prepare_target(
            request.target.as_deref(),
            &self.default_target,
            host_home_dir().as_deref(),
        )?;
        let target_display = target_path.to_string_lossy().into_owned();

        let configured_via = request.via.unwrap_or(LocalMountVia::Auto);
        let env = self
            .fuse_environment(request.allow_other, configured_via == LocalMountVia::Fuse)
            .await;
        let effective_via = resolve_effective_via(configured_via, &env)?;

        if effective_via != LocalMountVia::Fuse && request.allow_other {
            return Err(VfsError::InvalidPath(format!(
                "allow_other 仅适用于 FUSE 挂载，{} 协议挂载不支持此选项",
                via_label(effective_via)
            )));
        }

        let generation = {
            let mut snap = self.snapshot.lock().unwrap();
            snap.generation += 1;
            snap.state = LocalMountState::Mounting;
            snap.target = Some(target_display.clone());
            snap.configured_via = Some(configured_via);
            snap.effective_via = Some(effective_via);
            snap.read_only = request.read_only;
            snap.allow_other = request.allow_other;
            snap.mounted_at_ms = None;
            snap.last_error = None;
            snap.generation
        };

        let start_result = if effective_via == LocalMountVia::Fuse {
            start_fuse_background(
                Arc::clone(&self.vfs),
                &target_path,
                &target_display,
                request.read_only,
                request.allow_other,
                generation,
                Arc::clone(&self.snapshot),
            )
            .await
        } else {
            start_protocol_background(
                Arc::clone(&self.vfs),
                &target_path,
                &target_display,
                effective_via,
                request.read_only,
                generation,
                Arc::clone(&self.snapshot),
            )
            .await
        };

        match start_result {
            Ok(handle) => {
                {
                    let mut snap = self.snapshot.lock().unwrap();
                    if snap.generation == generation {
                        snap.state = LocalMountState::Mounted;
                        snap.mounted_at_ms = Some(now_ms());
                        snap.last_error = None;
                    }
                }
                *self.active.lock().await = Some(handle);
                Ok(self.build_status().await)
            }
            Err(err) => {
                {
                    let mut snap = self.snapshot.lock().unwrap();
                    if snap.generation == generation {
                        snap.state = LocalMountState::Error;
                        snap.target = None;
                        snap.mounted_at_ms = None;
                        snap.last_error = Some(err.to_string());
                    }
                }
                Err(err)
            }
        }
    }

    async fn unmount(&self) -> VfsResult<LocalMountStatus> {
        let _op = self.op_lock.lock().await;
        let handle = self.active.lock().await.take();
        if let Some(mut handle) = handle {
            if let Some(tx) = handle.stop_tx.take() {
                let _ = tx.send(());
            }
            match tokio::time::timeout(UNMOUNT_GRACE, handle.done_rx).await {
                Ok(_) => {}
                Err(_) => {
                    warn!(
                        target = %handle.target,
                        "host local mount did not finish stopping within timeout"
                    );
                }
            }
            let mut snap = self.snapshot.lock().unwrap();
            if snap.generation == handle.generation {
                snap.state = LocalMountState::Unmounted;
                snap.target = None;
                snap.configured_via = None;
                snap.effective_via = None;
                snap.read_only = false;
                snap.allow_other = false;
                snap.mounted_at_ms = None;
                snap.last_error = None;
            }
        } else {
            let mut snap = self.snapshot.lock().unwrap();
            snap.state = LocalMountState::Unmounted;
            snap.target = None;
            snap.configured_via = None;
            snap.effective_via = None;
            snap.read_only = false;
            snap.allow_other = false;
            snap.mounted_at_ms = None;
        }
        Ok(self.build_status().await)
    }
}

async fn start_fuse_background(
    vfs: Arc<VfsService>,
    target_path: &Path,
    target_display: &str,
    read_only: bool,
    allow_other: bool,
    generation: u64,
    snapshot: Arc<StdMutex<StatusSnapshot>>,
) -> VfsResult<ActiveHandle> {
    #[cfg(unix)]
    let fuse_options = FuseOptions {
        read_only,
        ..FuseOptions::owner_of(target_path)
    };
    #[cfg(not(unix))]
    let fuse_options = FuseOptions {
        read_only,
        ..FuseOptions::default()
    };
    let mount_options = MountOptions { allow_other };

    info!(
        target = %target_display,
        drives = vfs.mounts().len(),
        read_only,
        allow_other,
        "starting control-plane host FUSE mount"
    );

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let (startup_tx, startup_rx) = oneshot::channel::<Result<(), String>>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let target_buf = target_path.to_path_buf();
    let target_log = target_display.to_string();

    tokio::spawn(async move {
        let mut startup_tx = Some(startup_tx);
        let mut signalled_stop = false;
        let outcome = {
            let mounting = fuse::mount(vfs, &target_buf, &fuse_options, &mount_options);
            tokio::pin!(mounting);
            tokio::pin!(stop_rx);

            loop {
                tokio::select! {
                    res = &mut mounting => {
                        break res;
                    }
                    _ = &mut stop_rx, if !signalled_stop => {
                        signalled_stop = true;
                        break Ok(());
                    }
                    _ = tokio::time::sleep(FUSE_STARTUP_GRACE), if startup_tx.is_some() => {
                        if let Some(tx) = startup_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                    }
                }
            }
        };

        // The inner block dropped `mounting` above, triggering platform FUSE session unmount.
        if signalled_stop {
            let _ = super::unmounted_by_signal().await;
        }

        if let Some(tx) = startup_tx.take() {
            let err = match &outcome {
                Ok(()) => "FUSE 会话在启动阶段即退出".to_string(),
                Err(msg) => msg.clone(),
            };
            let _ = tx.send(Err(err));
        } else if !signalled_stop {
            let mut snap = snapshot.lock().unwrap();
            if snap.generation == generation
                && matches!(
                    snap.state,
                    LocalMountState::Mounting | LocalMountState::Mounted
                )
            {
                match outcome {
                    Ok(()) => {
                        info!(target = %target_log, "control-plane host FUSE mount unmounted");
                        snap.state = LocalMountState::Unmounted;
                        snap.target = None;
                        snap.configured_via = None;
                        snap.effective_via = None;
                        snap.mounted_at_ms = None;
                    }
                    Err(err) => {
                        error!(target = %target_log, error = %err, "control-plane host FUSE mount exited with error");
                        snap.state = LocalMountState::Error;
                        snap.target = None;
                        snap.mounted_at_ms = None;
                        snap.last_error = Some(err);
                    }
                }
            }
        }
        let _ = done_tx.send(());
    });

    match startup_rx.await {
        Ok(Ok(())) => Ok(ActiveHandle {
            generation,
            target: target_display.to_string(),
            stop_tx: Some(stop_tx),
            done_rx,
        }),
        Ok(Err(err)) => Err(VfsError::Backend(err)),
        Err(_) => Err(VfsError::Backend("FUSE 启动任务意外终止".to_string())),
    }
}

#[cfg(target_os = "macos")]
async fn start_protocol_background(
    vfs: Arc<VfsService>,
    target_path: &Path,
    target_display: &str,
    effective_via: LocalMountVia,
    read_only: bool,
    generation: u64,
    snapshot: Arc<StdMutex<StatusSnapshot>>,
) -> VfsResult<ActiveHandle> {
    let via = to_cli_via(effective_via);
    let active = proto_mount::start_protocol_mount(Arc::clone(&vfs), target_path, via, read_only)
        .await
        .map_err(VfsError::Backend)?;

    info!(
        target = %active.target().display(),
        via = %via,
        read_only,
        drives = vfs.mounts().len(),
        "started control-plane host protocol mount"
    );

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let target_log = target_display.to_string();

    tokio::spawn(async move {
        let externally_unmounted = tokio::select! {
            _ = active.wait_external_unmount() => true,
            _ = stop_rx => false,
        };
        if externally_unmounted {
            info!(target = %target_log, "host protocol mount unmounted externally");
            {
                let mut snap = snapshot.lock().unwrap();
                if snap.generation == generation {
                    snap.state = LocalMountState::Unmounted;
                    snap.target = None;
                    snap.configured_via = None;
                    snap.effective_via = None;
                    snap.mounted_at_ms = None;
                }
            }
            active.stop_gateways().await;
        } else {
            let _ = active.unmount_os().await;
            active.stop_gateways().await;
        }
        let _ = done_tx.send(());
    });

    Ok(ActiveHandle {
        generation,
        target: target_display.to_string(),
        stop_tx: Some(stop_tx),
        done_rx,
    })
}

#[cfg(not(target_os = "macos"))]
async fn start_protocol_background(
    _vfs: Arc<VfsService>,
    _target_path: &Path,
    _target_display: &str,
    effective_via: LocalMountVia,
    _read_only: bool,
    _generation: u64,
    _snapshot: Arc<StdMutex<StatusSnapshot>>,
) -> VfsResult<ActiveHandle> {
    Err(VfsError::Unsupported(format!(
        "当前操作系统暂不支持通过 {} 挂载到本地目录，请使用 FUSE",
        via_label(effective_via)
    )))
}

fn supported_vias() -> Vec<LocalMountVia> {
    #[cfg(target_os = "macos")]
    {
        vec![
            LocalMountVia::Auto,
            LocalMountVia::Fuse,
            LocalMountVia::Webdav,
            LocalMountVia::Smb,
            LocalMountVia::Nfs,
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![LocalMountVia::Auto, LocalMountVia::Fuse]
    }
}

fn resolve_effective_via(
    configured: LocalMountVia,
    fuse_env: &fuse::Environment,
) -> VfsResult<LocalMountVia> {
    match configured {
        LocalMountVia::Auto => {
            if fuse_env.ready {
                Ok(LocalMountVia::Fuse)
            } else {
                #[cfg(target_os = "macos")]
                {
                    if let Some(fallback) = proto_mount::fallback() {
                        return Ok(from_cli_via(fallback));
                    }
                }
                Err(VfsError::Backend(fuse_env.describe()))
            }
        }
        LocalMountVia::Fuse => {
            if fuse_env.ready {
                Ok(LocalMountVia::Fuse)
            } else {
                Err(VfsError::Backend(fuse_env.describe()))
            }
        }
        via => {
            if supported_vias().contains(&via) {
                Ok(via)
            } else {
                Err(VfsError::Unsupported(format!(
                    "当前平台不支持通过 {} 挂载到本地目录",
                    via_label(via)
                )))
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn to_cli_via(via: LocalMountVia) -> Via {
    match via {
        LocalMountVia::Auto => Via::Auto,
        LocalMountVia::Fuse => Via::Fuse,
        LocalMountVia::Webdav => Via::Webdav,
        LocalMountVia::Smb => Via::Smb,
        LocalMountVia::Nfs => Via::Nfs,
    }
}

#[cfg(target_os = "macos")]
fn from_cli_via(via: Via) -> LocalMountVia {
    match via {
        Via::Auto => LocalMountVia::Auto,
        Via::Fuse => LocalMountVia::Fuse,
        Via::Webdav => LocalMountVia::Webdav,
        Via::Smb => LocalMountVia::Smb,
        Via::Nfs => LocalMountVia::Nfs,
    }
}

fn via_label(via: LocalMountVia) -> &'static str {
    match via {
        LocalMountVia::Auto => "auto",
        LocalMountVia::Fuse => "fuse",
        LocalMountVia::Webdav => "webdav",
        LocalMountVia::Smb => "smb",
        LocalMountVia::Nfs => "nfs",
    }
}

/// Where the user's home directory is on this host.
pub(crate) fn host_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(profile));
        }
        if let (Some(drive), Some(path)) =
            (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
        {
            let mut combined = PathBuf::from(drive);
            combined.push(path);
            return Some(combined);
        }
        None
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn resolve_default_target_path(explicit: Option<PathBuf>) -> PathBuf {
    let home = host_home_dir();
    if let Some(raw) = explicit {
        let text = raw.to_string_lossy();
        if let Ok(expanded) = expand_home_path(text.trim(), home.as_deref()) {
            if expanded.is_absolute() {
                return expanded;
            }
        }
    }
    home.unwrap_or_else(std::env::temp_dir).join("x-disk")
}

fn expand_home_path(raw: &str, home: Option<&Path>) -> VfsResult<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath("挂载目标目录不能为空".to_string()));
    }
    if trimmed == "~" {
        return Err(VfsError::InvalidPath(
            "不能直接挂载到用户主目录 (~)，请使用子目录（如 ~/x-disk）".to_string(),
        ));
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let home = home.ok_or_else(|| {
            VfsError::InvalidPath("无法解析当前用户主目录以展开 ~/ 路径".to_string())
        })?;
        let suffix = rest.trim_start_matches(['/', '\\']);
        if suffix.is_empty() {
            return Err(VfsError::InvalidPath(
                "不能直接挂载到用户主目录 (~)，请使用子目录（如 ~/x-disk）".to_string(),
            ));
        }
        return Ok(home.join(suffix));
    }
    Ok(PathBuf::from(trimmed))
}

fn normalize_clean_path(path: &Path) -> VfsResult<PathBuf> {
    if !path.is_absolute() {
        return Err(VfsError::InvalidPath(format!(
            "挂载目标必须是绝对路径或以 ~/ 开头: {}",
            path.display()
        )));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(VfsError::InvalidPath(format!(
                    "挂载路径不允许包含 '..': {}",
                    path.display()
                )));
            }
        }
    }
    Ok(normalized)
}

fn is_forbidden_mount_target(path: &Path, home: Option<&Path>) -> bool {
    if path.parent().is_none() {
        return true;
    }
    if let Some(home_dir) = home {
        if let Ok(clean_home) = normalize_clean_path(home_dir) {
            if path == clean_home {
                return true;
            }
        }
    }
    let display = path.to_string_lossy();
    let trimmed = display.trim_end_matches('/');
    FORBIDDEN_UNIX_TARGETS
        .iter()
        .any(|forbidden| *forbidden == display || *forbidden == trimmed)
}

pub(crate) fn resolve_and_prepare_target(
    requested: Option<&str>,
    default_target: &Path,
    home: Option<&Path>,
) -> VfsResult<PathBuf> {
    let raw_path = match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => expand_home_path(custom, home)?,
        None => default_target.to_path_buf(),
    };
    let clean_path = normalize_clean_path(&raw_path)?;
    if is_forbidden_mount_target(&clean_path, home) {
        return Err(VfsError::InvalidPath(format!(
            "不允许挂载到系统根目录或用户主目录本身: {}",
            clean_path.display()
        )));
    }

    match std::fs::symlink_metadata(&clean_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(VfsError::InvalidPath(format!(
                    "挂载目标不能是符号链接: {}",
                    clean_path.display()
                )));
            }
            if !meta.is_dir() {
                return Err(VfsError::InvalidPath(format!(
                    "挂载目标已存在且不是目录: {}",
                    clean_path.display()
                )));
            }
            // Windows 上 WinFsp 要求挂载点目录还不存在（它自己创建、卸载时删除）。
            #[cfg(windows)]
            {
                return Err(VfsError::InvalidPath(format!(
                    "Windows 上挂载点目录必须不存在（WinFsp 会自己创建并在卸载时删除）: {}",
                    clean_path.display()
                )));
            }
            #[cfg(not(windows))]
            {
                // 目录存在即可，是否为空交给 check_mount_point。
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // Windows 上保持不存在，交给 WinFsp 创建；其余平台就地建好空目录。
            #[cfg(not(windows))]
            {
                std::fs::create_dir_all(&clean_path).map_err(|create_err| {
                    VfsError::InvalidPath(format!(
                        "无法创建挂载目标目录 {}: {create_err}",
                        clean_path.display()
                    ))
                })?;
            }
        }
        Err(err) => {
            return Err(VfsError::InvalidPath(format!(
                "无法访问挂载目标目录 {}: {err}",
                clean_path.display()
            )));
        }
    }

    fuse::check_mount_point(&clean_path).map_err(VfsError::InvalidPath)?;
    Ok(clean_path)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_and_prepare_target_expands_tilde_creates_default_and_blocks_unsafe_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_home = tmp.path().join("alice");
        std::fs::create_dir_all(&fake_home).unwrap();
        let default_target = fake_home.join("x-disk");

        // 1. Default None resolves to ~/x-disk. Unix creates it in place; Windows leaves it
        //    absent, because WinFsp creates the mount-point directory itself.
        let resolved_default =
            resolve_and_prepare_target(None, &default_target, Some(&fake_home)).unwrap();
        assert_eq!(resolved_default, default_target);
        #[cfg(not(windows))]
        assert!(resolved_default.is_dir());
        #[cfg(windows)]
        assert!(!resolved_default.exists());

        // 2. ~/custom expands to <fake_home>/custom, on the same terms.
        let resolved_tilde =
            resolve_and_prepare_target(Some(" ~/custom-mount "), &default_target, Some(&fake_home))
                .unwrap();
        assert_eq!(resolved_tilde, fake_home.join("custom-mount"));
        #[cfg(not(windows))]
        assert!(resolved_tilde.is_dir());
        #[cfg(windows)]
        assert!(!resolved_tilde.exists());

        // 3. Rejects root, ~, $HOME, /System, relative paths, and '..' traversal.
        for bad in [
            "/",
            "~",
            "~/",
            "/System",
            "/Users",
            "relative/dir",
            "/tmp/../etc",
        ] {
            let err = resolve_and_prepare_target(Some(bad), &default_target, Some(&fake_home))
                .expect_err(&format!("path '{bad}' should be rejected"));
            assert!(matches!(err, VfsError::InvalidPath(_)));
        }
        let home_str = fake_home.to_string_lossy().into_owned();
        assert!(
            resolve_and_prepare_target(Some(&home_str), &default_target, Some(&fake_home)).is_err()
        );

        // 4. Rejects non-empty existing directory.
        let non_empty = fake_home.join("busy");
        std::fs::create_dir_all(&non_empty).unwrap();
        std::fs::write(non_empty.join("file.txt"), b"hello").unwrap();
        assert!(resolve_and_prepare_target(
            Some(&non_empty.to_string_lossy()),
            &default_target,
            Some(&fake_home)
        )
        .is_err());
    }
}
