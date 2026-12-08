//! The gateway the way `serve` uses it: bound, serving, and stopped on request.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use x_disk_cache::{Staging, StagingConfig};
use x_disk_core::VfsService;

use super::*;

/// A staging table over an empty namespace, with the directory it keeps its files in.
async fn staging() -> (Arc<VfsService>, Arc<Staging>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let vfs = Arc::new(VfsService::new());
    let staging = Staging::open(
        Arc::clone(&vfs),
        dir.path().join("staging"),
        StagingConfig::default(),
    )
    .await
    .expect("a staging table");
    (vfs, staging, dir)
}

#[tokio::test]
async fn a_gateway_binds_serves_and_stops() {
    let (vfs, staging, _dir) = staging().await;
    let account = SmbAccount::new("alice", "a password never written down");
    let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
    let gateway = SmbGateway::bind(
        Arc::clone(&vfs),
        Arc::clone(&staging),
        loopback,
        &account,
        &SmbOptions::default(),
    )
    .await
    .expect("bound");
    let address = gateway.address();
    assert_eq!(address.ip(), loopback.ip());
    assert_ne!(address.port(), 0, "a port was chosen");

    // The port is taken: a second gateway on it is refused, and says where.
    let refused = SmbGateway::bind(vfs, staging, address, &account, &SmbOptions::default())
        .await
        .err()
        .expect("the address is taken");
    assert!(refused.contains(&address.to_string()), "{refused}");

    let serving = gateway.serve();
    // The server is there for the clients.
    let connected = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(address),
    )
    .await
    .expect("the port answers")
    .expect("a client gets through");
    drop(connected);

    serving.stop();
    tokio::time::timeout(Duration::from_secs(5), serving.finished())
        .await
        .expect("the gateway stops in time")
        .expect("and cleanly");
    assert!(
        tokio::net::TcpStream::connect(address).await.is_err(),
        "nothing listens there any more"
    );
}

#[tokio::test]
async fn an_account_without_a_name_cannot_be_set_up_and_no_password_is_ever_printed() {
    let (vfs, staging, _dir) = staging().await;
    let address: SocketAddr = ([127, 0, 0, 1], 0).into();
    let nameless = SmbAccount::new("", "swordfish");
    let refused = SmbGateway::bind(
        Arc::clone(&vfs),
        Arc::clone(&staging),
        address,
        &nameless,
        &SmbOptions::default(),
    )
    .await
    .err()
    .expect("a nameless account is refused");
    assert!(refused.contains("user name"), "{refused}");

    let account = SmbAccount::new("alice", "swordfish");
    let shown = format!("{account:?} {account:?}");
    assert!(
        shown.contains("alice") && !shown.contains("swordfish"),
        "{shown}"
    );
}
