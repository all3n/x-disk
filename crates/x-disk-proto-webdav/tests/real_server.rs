//! The gateway over a real listener, the way a system's WebDAV client meets it when a drive
//! is mounted through the protocol (`vfs-semantics.md`, section 14): written, read by range,
//! listed and removed with an HTTP client that is not the gateway's own test stack.

use std::{path::Path, sync::Arc};

use axum::Router;
use x_disk_core::{GatewayAuth, StorageDriver, VfsPath, VfsService};
use x_disk_drivers::LocalDriver;
use x_disk_proto_webdav::{webdav_router, WebDavConfig};

/// Serves a directory of this machine under `/dav`, and returns the address it answers.
async fn served(dir: &Path) -> std::net::SocketAddr {
    let vfs = Arc::new(VfsService::new());
    vfs.mount(
        VfsPath::parse("/site").unwrap(),
        Arc::new(LocalDriver::new("site", dir.join("site"), false).expect("a drive"))
            as Arc<dyn StorageDriver>,
    )
    .unwrap();
    let gateway = webdav_router(
        vfs,
        WebDavConfig {
            // A mount through the protocol keeps its credential in the path; this test's
            // gateway is the open one, and the prefix is the plain one.
            mount_prefix: "/dav".to_owned(),
            allow_direct_link: false,
            auth: GatewayAuth::new(None),
        },
    );
    let router = Router::new().nest_service("/dav", gateway);
    let listener = tokio::net::TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("a port");
    let address = listener.local_addr().expect("named");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    address
}

#[tokio::test]
async fn the_gateway_answers_a_client_that_is_not_its_own_test_stack() {
    let dir = tempfile::tempdir().expect("a temp dir");
    std::fs::create_dir_all(dir.path().join("site")).expect("the site");
    std::fs::write(dir.path().join("site/hello.txt"), "hello from x-disk").expect("seeded");
    let address = served(dir.path()).await;
    let client = reqwest::Client::new();

    // Written.
    let response = client
        .put(format!("http://{address}/dav/site/written.txt"))
        .body("written over the wire")
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        std::fs::read(dir.path().join("site/written.txt")).unwrap(),
        b"written over the wire"
    );

    // Read back whole, and by range.
    let response = client
        .get(format!("http://{address}/dav/site/written.txt"))
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "written over the wire");

    let response = client
        .get(format!("http://{address}/dav/site/hello.txt"))
        .header(reqwest::header::RANGE, "bytes=6-9")
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.text().await.unwrap(), "from");

    // Listed: the seeded file and the written one are in the multistatus.
    let response = client
        .request(
            reqwest::Method::from_bytes(b"PROPFIND").unwrap(),
            format!("http://{address}/dav/site/"),
        )
        .header("Depth", "1")
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::MULTI_STATUS);
    let listing = response.text().await.unwrap();
    assert!(listing.contains("hello.txt"), "{listing}");
    assert!(listing.contains("written.txt"), "{listing}");

    // A name that is not ASCII reaches the same drive.
    let response = client
        .put(format!("http://{address}/dav/site/中文.txt"))
        .body("中文内容")
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        std::fs::read(dir.path().join("site/中文.txt")).unwrap(),
        "中文内容".as_bytes()
    );

    // Removed.
    let response = client
        .delete(format!("http://{address}/dav/site/written.txt"))
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::NO_CONTENT);
    let response = client
        .get(format!("http://{address}/dav/site/written.txt"))
        .send()
        .await
        .expect("answered");
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
}
