//! The gateway against the Samba client, the one independent SMB implementation a Linux CI
//! machine has (`vfs-semantics.md`, section 13): what a client that is not this repository
//! lists, writes, reads and removes through the share.
//!
//! Skipped where there is no `smbclient`; the CI installs it.

use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use x_disk_cache::{Staging, StagingConfig};
use x_disk_core::{StorageDriver, VfsPath, VfsService};
use x_disk_drivers::LocalDriver;
use x_disk_proto_smb::{Serving, SmbAccount, SmbGateway, SmbOptions};

/// How long the gateway has to stop once it was asked to.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Whether the machine has the Samba client.
fn smbclient() -> bool {
    std::process::Command::new("smbclient")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Serves a directory of this machine as the share, and returns where it is reached, the
/// account, the staging that keeps what was written, and what stops it.
async fn served(dir: &Path) -> (SocketAddr, SmbAccount, Arc<Staging>, Serving) {
    let vfs = Arc::new(VfsService::new());
    vfs.mount(
        VfsPath::parse("/site").unwrap(),
        Arc::new(LocalDriver::new("site", dir.join("site"), false).expect("a drive"))
            as Arc<dyn StorageDriver>,
    )
    .unwrap();
    let staging = Staging::open(
        Arc::clone(&vfs),
        dir.join("staging"),
        StagingConfig::default(),
    )
    .await
    .expect("a staging table");
    let account = SmbAccount::new("ci", "the password the test gave");
    let gateway = SmbGateway::bind(
        vfs,
        Arc::clone(&staging),
        ([127, 0, 0, 1], 0).into(),
        &account,
        &SmbOptions::default(),
    )
    .await
    .expect("bound");
    let address = gateway.address();
    (address, account, staging, gateway.serve())
}

/// What the client said to `commands`, or why it was refused. Asked off the runtime's
/// threads: the gateway is served by this very runtime, and a blocking wait would
/// starve it mid-negotiation.
async fn asked(
    address: SocketAddr,
    account: &SmbAccount,
    commands: &str,
) -> Result<String, String> {
    let outcome = tokio::process::Command::new("smbclient")
        .arg(format!("//{}/x-disk", address.ip()))
        .arg("-p")
        .arg(address.port().to_string())
        .arg("-U")
        .arg(format!("{}%{}", account.user, account.password))
        .arg("-c")
        .arg(commands)
        .output()
        .await
        .map_err(|err| format!("cannot run smbclient: {err}"))?;
    let said = String::from_utf8_lossy(&outcome.stdout).to_string()
        + &String::from_utf8_lossy(&outcome.stderr);
    if outcome.status.success() {
        Ok(said)
    } else {
        Err(said)
    }
}

#[tokio::test]
async fn the_samba_client_reads_and_writes_through_the_share() {
    if !smbclient() {
        eprintln!("no smbclient on this machine; the test asks for nothing");
        return;
    }
    let dir = tempfile::tempdir().expect("a temp dir");
    std::fs::create_dir_all(dir.path().join("site")).expect("the site");
    std::fs::write(dir.path().join("site/hello.txt"), "from the test").expect("seeded");
    let (address, account, staging, serving) = served(dir.path()).await;

    // Absolute paths: the client runs wherever the test does, and names no directory of its own.
    let local = dir.path().join("made-up.txt");
    std::fs::write(&local, "kept by the client").expect("a local file");
    let read_back = dir.path().join("read-back.txt");
    let commands = format!(
        "cd \\site; ls; put {} kept.txt; put {} dropped.txt; del dropped.txt; get hello.txt {}; del hello.txt",
        local.display(),
        local.display(),
        read_back.display()
    );
    let said = asked(address, &account, &commands)
        .await
        .expect("the client went through");
    assert!(said.contains("hello.txt"), "the listing was said: {said}");

    // What was read back came through the share from the drive.
    assert_eq!(
        std::fs::read_to_string(&read_back).expect("read back"),
        "from the test"
    );
    // What was removed is gone from the share, and from the drive with it.
    let said = asked(address, &account, "cd \\site; ls")
        .await
        .expect("listed again");
    assert!(!said.contains("hello.txt"), "the removal was told: {said}");
    assert!(said.contains("kept.txt"), "the kept file is listed: {said}");
    assert!(!dir.path().join("site/hello.txt").exists());

    // The gateway stops when it is asked, and what was written goes up before it does.
    serving.stop();
    let _ = tokio::time::timeout(STOP_GRACE, serving.finished()).await;
    staging.settle(&VfsPath::root()).await.expect("settled");

    // The kept write reached the drive; the one removed through the share never did.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("site/kept.txt")).expect("settled"),
        "kept by the client"
    );
    assert!(!dir.path().join("site/dropped.txt").exists());
    assert!(!dir.path().join("site/hello.txt").exists());
}
