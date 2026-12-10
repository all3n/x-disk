//! Mounting the drives through a protocol, for a machine that has no kernel driver
//! (`vfs-semantics.md`, section 14): the gateway runs in this process, on the loopback address
//! only, and the system's own client mounts it.

use std::fmt;
#[cfg(any(target_os = "macos", test))]
use std::{net::SocketAddr, process::ExitStatus};
#[cfg(target_os = "macos")]
use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

#[cfg(target_os = "macos")]
use tokio::process::Command;
#[cfg(target_os = "macos")]
use tracing::{error, info, warn};
#[cfg(target_os = "macos")]
use uuid::Uuid;
#[cfg(target_os = "macos")]
use x_disk_cache::{Staging, StagingConfig};
#[cfg(target_os = "macos")]
use x_disk_core::{GatewayAuth, VfsPath, VfsService};
#[cfg(target_os = "macos")]
use x_disk_proto_nfs::{NfsGateway, NfsOptions, NfsServing};
#[cfg(target_os = "macos")]
use x_disk_proto_smb::{Serving, SmbAccount, SmbGateway, SmbOptions};
#[cfg(target_os = "macos")]
use x_disk_proto_webdav::{webdav_router, WebDavConfig};

#[cfg(target_os = "macos")]
use super::assemble;
use super::{MountArgs, Via};

/// How often the mount point is looked at, to notice that it was unmounted.
#[cfg(target_os = "macos")]
const WATCH_EVERY: Duration = Duration::from_millis(500);

/// How long to keep asking a directory that says it is busy right after it was mounted.
#[cfg(target_os = "macos")]
const UNMOUNT_FOR: Duration = Duration::from_secs(5);
#[cfg(target_os = "macos")]
const SETTLE_GRACE: Duration = Duration::from_secs(10);

/// The account the SMB client logs on with.
#[cfg(any(target_os = "macos", test))]
const SMB_USER: &str = "x-disk";

/// The share the SMB client mounts: the namespace root.
#[cfg(any(target_os = "macos", test))]
const SMB_SHARE: &str = "x-disk";

/// The name the NFS client mounts: the namespace root.
#[cfg(any(target_os = "macos", test))]
const NFS_EXPORT: &str = "x-disk";

impl fmt::Display for Via {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Via::Auto => "auto",
            Via::Fuse => "fuse",
            Via::Webdav => "webdav",
            Via::Smb => "smb",
            Via::Nfs => "nfs",
        })
    }
}

/// The route `auto` takes where the machine cannot mount through FUSE: `None` where no protocol
/// can be mounted either.
pub fn fallback() -> Option<Via> {
    cfg!(target_os = "macos").then_some(Via::Smb)
}

/// Mounts the drives at `args.target` through `via`, and returns once the mount is over.
///
/// # Errors
///
/// Returns what is wrong when the machine cannot mount that way, when the system's client
/// refuses to mount, or when the gateway cannot be set up.
pub async fn mount(args: &MountArgs, via: Via) -> Result<(), String> {
    if args.allow_other {
        return Err(format!(
            "--allow-other is for --via fuse: a mount through {via} is the mounting user's alone"
        ));
    }
    mounted(args, via).await
}

#[cfg(target_os = "macos")]
pub(crate) struct ActiveProtocolMount {
    target: std::path::PathBuf,
    before: Option<u64>,
    gateways: Gateways,
}

#[cfg(target_os = "macos")]
impl ActiveProtocolMount {
    pub(crate) fn target(&self) -> &Path {
        &self.target
    }

    pub(crate) async fn is_still_mounted(&self) -> bool {
        device_of(&self.target).await != self.before
    }

    /// Polls until the OS client unmounts `target` externally (e.g. Finder Eject / `umount`).
    pub(crate) async fn wait_external_unmount(&self) {
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            if device_of(&self.target).await == self.before {
                break;
            }
        }
    }

    /// Attempts to unmount the OS client and returns `true` if `target` returned to its previous device.
    pub(crate) async fn unmount_os(&self) -> bool {
        unmount(&self.target, self.before).await;
        device_of(&self.target).await == self.before
    }

    /// Stops all loopback protocol gateways and flushes staged writes.
    pub(crate) async fn stop_gateways(self) {
        self.gateways.stop().await;
    }
}

#[cfg(target_os = "macos")]
pub(crate) async fn start_protocol_mount(
    vfs: Arc<VfsService>,
    target: &Path,
    via: Via,
    read_only: bool,
) -> Result<ActiveProtocolMount, String> {
    x_disk_proto_fuse::check_mount_point(target)?;
    let target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());

    // The credential of this run. It is good for as long as this mount lives, and it never
    // reaches the log: the system's mount command takes it on its command line (section 14).
    let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let mut gateways = Gateways::default();
    let address = match via {
        Via::Webdav => {
            gateways
                .serve_webdav(Arc::clone(&vfs), &secret, read_only)
                .await?
        }
        Via::Smb => {
            gateways
                .serve_smb(Arc::clone(&vfs), &secret, read_only)
                .await?
        }
        Via::Nfs => gateways.serve_nfs(Arc::clone(&vfs), read_only).await?,
        Via::Fuse | Via::Auto => unreachable!("a protocol was chosen to mount through"),
    };
    let before = device_of(&target).await;
    let told = tell_to_mount(via, address, &secret, &target, read_only).await;
    if let Err(refused) = told {
        gateways.stop().await;
        return Err(refused);
    }
    if device_of(&target).await == before {
        gateways.stop().await;
        return Err(format!(
            "the system's mount command went through, but {} is still not a mount",
            target.display()
        ));
    }
    Ok(ActiveProtocolMount {
        target,
        before,
        gateways,
    })
}

#[cfg(target_os = "macos")]
async fn mounted(args: &MountArgs, via: Via) -> Result<(), String> {
    let assembled = assemble(&args.source).await?;
    let vfs = assembled.vfs;
    let active = start_protocol_mount(Arc::clone(&vfs), &args.target, via, args.read_only).await?;
    info!(
        target = %active.target().display(),
        via = %via,
        read_only = args.read_only,
        drives = vfs.mounts().len(),
        "the drives are mounted; stop with Ctrl-C or by unmounting the directory"
    );

    // Ends on a stop signal, or when the directory is unmounted by anything else.
    let signalled = super::until_signalled(active.wait_external_unmount()).await?;
    if signalled.is_none() && !active.unmount_os().await {
        // A mount whose gateway is gone hangs for good, so the gateway stays until the
        // mount does go — or until a second stop signal tells us to quit anyway.
        warn!(
            target = %active.target().display(),
            "the directory could not be unmounted; the gateways keep running until it is (umount -f or press Ctrl-C again)"
        );
        let _ = super::until_signalled(async {
            while active.is_still_mounted().await {
                tokio::time::sleep(WATCH_EVERY).await;
            }
        })
        .await;
    }
    active.stop_gateways().await;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
async fn mounted(_args: &MountArgs, via: Via) -> Result<(), String> {
    Err(format!(
        "mounting through {via} is not supported on this system yet; use --via fuse"
    ))
}

/// The gateways that serve the mount, each told to stop once the mount is over.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Gateways {
    webdav: Option<tokio::task::JoinHandle<()>>,
    smb: Option<Serving>,
    nfs: Option<NfsServing>,
    staging: Option<Arc<Staging>>,
}

#[cfg(target_os = "macos")]
impl Gateways {
    /// Serves `vfs` over WebDAV on the loopback address, under a path only this run knows.
    async fn serve_webdav(
        &mut self,
        vfs: Arc<VfsService>,
        secret: &str,
        read_only: bool,
    ) -> Result<SocketAddr, String> {
        // The system's client cannot be given credentials: it takes them from the keychain
        // or asks for them. So the path is the credential, and nothing is served anywhere
        // else (section 14).
        let prefix = format!("/dav-{secret}");
        let gateway = webdav_router(
            vfs,
            WebDavConfig {
                mount_prefix: prefix.clone(),
                allow_direct_link: false,
                read_only,
                auth: GatewayAuth::new(None),
            },
        );
        let router = axum::Router::new().nest_service(prefix.as_str(), gateway);
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|err| format!("cannot listen for the WebDAV client: {err}"))?;
        let address = listener
            .local_addr()
            .map_err(|err| format!("cannot name the WebDAV gateway's address: {err}"))?;
        self.webdav = Some(tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, router).await {
                error!(error = %err, "the WebDAV gateway of the mount stopped");
            }
        }));
        Ok(address)
    }

    /// Serves `vfs` over SMB on the loopback address, with `secret` as the account's password.
    async fn serve_smb(
        &mut self,
        vfs: Arc<VfsService>,
        secret: &str,
        read_only: bool,
    ) -> Result<SocketAddr, String> {
        let staging = self.staging(&vfs).await?;
        let account = SmbAccount::new(SMB_USER, secret);
        let options = SmbOptions {
            share: SMB_SHARE.to_owned(),
            read_only,
            ..SmbOptions::default()
        };
        let gateway = SmbGateway::bind(
            vfs,
            Arc::clone(&staging),
            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            &account,
            &options,
        )
        .await?;
        let address = gateway.address();
        self.smb = Some(gateway.serve());
        Ok(address)
    }

    /// Serves `vfs` over NFSv3 on the loopback address. There is no credential to hand the
    /// client: NFSv3 has none here, which is why the gateway listens on the loopback alone
    /// (section 16).
    async fn serve_nfs(
        &mut self,
        vfs: Arc<VfsService>,
        read_only: bool,
    ) -> Result<SocketAddr, String> {
        let staging = self.staging(&vfs).await?;
        let gateway = NfsGateway::bind(
            vfs,
            staging,
            (std::net::Ipv4Addr::LOCALHOST, 0).into(),
            &NfsOptions {
                export: NFS_EXPORT.to_owned(),
                read_only,
            },
        )
        .await
        .map_err(|err| format!("cannot bind the NFS gateway: {err}"))?;
        let address = gateway.address();
        self.nfs = Some(gateway.serve());
        Ok(address)
    }

    /// The staging table the writing gateways share, opened once for the mount.
    async fn staging(&mut self, vfs: &Arc<VfsService>) -> Result<Arc<Staging>, String> {
        if let Some(staging) = &self.staging {
            return Ok(Arc::clone(staging));
        }
        let staging_path = super::staging_dir()?;
        let staging = Staging::open(Arc::clone(vfs), staging_path, StagingConfig::default())
            .await
            .map_err(|err| format!("cannot open the staging of the client: {err}"))?;
        self.staging = Some(Arc::clone(&staging));
        Ok(staging)
    }

    /// Stops the gateways. What the clients staged goes up first, so that nothing is lost.
    async fn stop(self) {
        if let Some(webdav) = self.webdav {
            webdav.abort();
        }
        if let Some(nfs) = self.nfs {
            nfs.stop();
            let _ = tokio::time::timeout(super::STOP_GRACE, nfs.finished()).await;
        }
        if let Some(serving) = self.smb {
            serving.stop();
            let _ = tokio::time::timeout(super::STOP_GRACE, serving.finished()).await;
        }
        if let Some(staging) = self.staging {
            match tokio::time::timeout(SETTLE_GRACE, staging.settle(&VfsPath::root())).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(error = %err, "staged client writes could not all finish uploading");
                }
                Err(_) => {
                    warn!("staged client writes did not finish uploading before shutdown grace expired");
                }
            }
        }
    }
}

/// Tells the system's own client to mount the gateway at `target`.
#[cfg(target_os = "macos")]
async fn tell_to_mount(
    via: Via,
    address: SocketAddr,
    secret: &str,
    target: &Path,
    read_only: bool,
) -> Result<(), String> {
    let mut command = Command::new(mount_program(via));
    // Nothing is ever asked of the terminal: the credential is in the address.
    command.stdin(Stdio::null());
    match via {
        // The client takes its options before the address, and insists on a host name in it.
        Via::Webdav => {
            if read_only {
                command.args(["-o", "rdonly"]);
            }
            command.arg(address_of(via, address, secret));
        }
        Via::Smb => {
            command.arg("-N");
            if read_only {
                command.args(["-o", "ro"]);
            }
            command.arg(address_of(via, address, secret));
        }
        // The NFS client takes both ports of the gateway in its options: NFS speaks MOUNT
        // and NFS from one port here, and it takes no credential (section 16).
        Via::Nfs => {
            command.arg("-o");
            command.arg(format!(
                "port={},mountport={},nolocks{}",
                address.port(),
                address.port(),
                if read_only { ",rdonly" } else { "" }
            ));
            command.arg(address_of(via, address, secret));
        }
        Via::Fuse | Via::Auto => {
            return Err(format!(
                "nothing mounts through {via} without the kernel driver"
            ));
        }
    }
    let outcome = command
        .arg(target)
        .output()
        .await
        .map_err(|err| format!("cannot run {}: {err}", mount_program(via)))?;
    if outcome.status.success() {
        return Ok(());
    }
    Err(refused(
        via,
        secret,
        &outcome.stderr,
        &outcome.stdout,
        outcome.status,
    ))
}

/// Why the system's mount command did not mount, in words without the credential.
#[cfg(any(target_os = "macos", test))]
fn refused(via: Via, secret: &str, err: &[u8], out: &[u8], status: ExitStatus) -> String {
    let said = [err, out]
        .iter()
        .map(|stream| String::from_utf8_lossy(stream).trim().to_owned())
        .find(|stream| !stream.is_empty())
        .map_or_else(
            || format!("{} exited with {status}", mount_program(via)),
            |said| {
                format!(
                    "{} failed: {}",
                    mount_program(via),
                    said.replace(secret, "***")
                )
            },
        );
    match via {
        // The WebDAV client says nothing when the gateway does not answer or is not WebDAV
        // to it.
        Via::Webdav => {
            format!("{said}. It needs a host name in the address, and a gateway that answers")
        }
        Via::Smb => format!("{said}. The account and the share are made up for this mount"),
        Via::Nfs => {
            format!("{said}. The mount takes `nolocks`, and the gateway is on the loopback")
        }
        Via::Fuse | Via::Auto => said,
    }
}

/// The address the system's client is told to mount, credential included.
#[cfg(any(target_os = "macos", test))]
fn address_of(via: Via, address: SocketAddr, secret: &str) -> String {
    match via {
        Via::Webdav => format!("http://localhost:{}/dav-{secret}", address.port()),
        Via::Smb => format!(
            "//{SMB_USER}:{secret}@localhost:{}/{SMB_SHARE}",
            address.port()
        ),
        Via::Nfs => format!("127.0.0.1:/{}", NFS_EXPORT),
        Via::Fuse | Via::Auto => String::new(),
    }
}

/// The program of this system that mounts through `via`.
#[cfg(any(target_os = "macos", test))]
fn mount_program(via: Via) -> &'static str {
    match via {
        Via::Webdav => "/sbin/mount_webdav",
        Via::Smb => "/sbin/mount_smbfs",
        Via::Nfs => "/sbin/mount_nfs",
        Via::Fuse | Via::Auto => "/sbin/mount",
    }
}

/// Unmounts `target` the way the system does it. A directory that says it is busy right after
/// it was mounted is asked again, and asked by force in the end.
#[cfg(target_os = "macos")]
async fn unmount(target: &Path, before: Option<u64>) {
    let started = tokio::time::Instant::now();
    while device_of(target).await != before && started.elapsed() < UNMOUNT_FOR {
        let _ = Command::new("/sbin/umount")
            .arg("--")
            .arg(target)
            .output()
            .await;
        if device_of(target).await == before {
            return;
        }
        tokio::time::sleep(WATCH_EVERY).await;
    }
    if device_of(target).await != before {
        let _ = Command::new("/sbin/umount")
            .args(["-f", "--"])
            .arg(target)
            .output()
            .await;
    }
}

/// The device a path lives on: what changes while something is mounted on it.
#[cfg(target_os = "macos")]
async fn device_of(path: &Path) -> Option<u64> {
    // Asked off the runtime's threads: a client that takes its time holds none of them up.
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::MetadataExt;

        std::fs::metadata(path).ok().map(|meta| meta.dev())
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    use crate::{Cli, Commands};

    #[test]
    fn an_address_carries_the_credential_of_the_run() {
        let address: SocketAddr = ([127, 0, 0, 1], 43210).into();
        assert_eq!(
            address_of(Via::Webdav, address, "s3cret"),
            "http://localhost:43210/dav-s3cret"
        );
        assert_eq!(
            address_of(Via::Smb, address, "s3cret"),
            "//x-disk:s3cret@localhost:43210/x-disk"
        );
        // The NFS client takes no credential: the gateway is on the loopback alone.
        assert_eq!(address_of(Via::Nfs, address, "s3cret"), "127.0.0.1:/x-disk");
        assert_eq!(
            [Via::Auto, Via::Fuse, Via::Webdav, Via::Smb, Via::Nfs].map(|via| via.to_string()),
            ["auto", "fuse", "webdav", "smb", "nfs"]
        );
    }

    #[test]
    fn a_refusal_never_repeats_the_credential() {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;

            ExitStatus::from_raw(22 << 8)
        };
        #[cfg(not(unix))]
        let status = ExitStatus::default();

        // The WebDAV client says nothing at all when it is refused.
        let said = refused(Via::Webdav, "s3cret", b"", b"", status);
        assert!(said.starts_with("/sbin/mount_webdav exited with"), "{said}");
        assert!(!said.contains("s3cret"), "{said}");
        // The SMB client may name the address it was given.
        let said = refused(
            Via::Smb,
            "s3cret",
            b"mount_smbfs: server rejected the authentication: //x-disk:s3cret@localhost:1\n",
            b"",
            status,
        );
        assert!(said.contains("//x-disk:***@localhost:1"), "{said}");
        assert!(!said.contains("s3cret"), "{said}");
    }

    #[test]
    fn auto_falls_back_only_where_a_protocol_can_be_mounted() {
        assert_eq!(fallback(), cfg!(target_os = "macos").then_some(Via::Smb));
    }

    #[tokio::test]
    async fn a_protocol_mount_is_the_mounting_user_s_alone() {
        let asked = Cli::parse_from([
            "x-disk",
            "mount",
            "/nowhere",
            "--no-db",
            "--via",
            "smb",
            "--allow-other",
        ]);
        let Commands::Mount(args) = asked.command else {
            unreachable!("mount was asked for");
        };
        let refusal = mount(&args, Via::Smb).await.expect_err("refused");
        assert_eq!(
            refusal,
            "--allow-other is for --via fuse: a mount through smb is the mounting user's alone"
        );
    }
}
