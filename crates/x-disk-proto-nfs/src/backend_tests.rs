//! The file system the clients are handed, over a directory of this machine.

use std::{net::SocketAddr, sync::Arc};

use nfsserve::nfs::{nfsstat3, nfsstring, sattr3, set_size3};
use nfsserve::vfs::{NFSFileSystem, VFSCapabilities};
use x_disk_cache::{Staging, StagingConfig};
use x_disk_core::{StorageDriver, VfsPath, VfsService};
use x_disk_drivers::LocalDriver;
use x_disk_spec::VfsError;

use crate::{backend::map, NfsGateway, NfsOptions, NfsOverVfs};

fn name(what: &str) -> nfsstring {
    nfsstring(what.as_bytes().to_vec())
}

/// The id of the drive's directory under the export root: every mount is a directory there,
/// and what the clients write goes under one of them.
async fn site(fs: &NfsOverVfs) -> u64 {
    fs.lookup(fs.root_dir(), &name("site"))
        .await
        .expect("the drive")
}

/// A server over a fresh directory of this machine, with the drive at `/site` seeded with
/// one file, and the staging table every gateway of the process would share.
async fn served() -> (Arc<VfsService>, Arc<Staging>, tempfile::TempDir, NfsOverVfs) {
    let dir = tempfile::tempdir().expect("a temp dir");
    std::fs::create_dir_all(dir.path().join("site")).expect("the site");
    std::fs::write(dir.path().join("site/hello.txt"), "from the test").expect("seeded");
    let vfs = Arc::new(VfsService::new());
    vfs.mount(
        VfsPath::parse("/site").unwrap(),
        Arc::new(LocalDriver::new("site", dir.path().join("site"), false).expect("a drive"))
            as Arc<dyn StorageDriver>,
    )
    .unwrap();
    let staging = Staging::open(
        Arc::clone(&vfs),
        dir.path().join("staging"),
        StagingConfig::default(),
    )
    .await
    .expect("a staging table");
    let fs = NfsOverVfs::new(Arc::clone(&vfs), Arc::clone(&staging), false);
    (vfs, staging, dir, fs)
}

#[test]
fn each_vfs_error_says_what_the_protocol_should() {
    let said = map;
    assert!(matches!(
        said(VfsError::NotFound("x".to_owned())),
        nfsstat3::NFS3ERR_NOENT
    ));
    assert!(matches!(
        said(VfsError::AlreadyExists("x".to_owned())),
        nfsstat3::NFS3ERR_EXIST
    ));
    assert!(matches!(
        said(VfsError::PermissionDenied("x".to_owned())),
        nfsstat3::NFS3ERR_PERM
    ));
    assert!(matches!(
        said(VfsError::InvalidPath("x".to_owned())),
        nfsstat3::NFS3ERR_ACCES
    ));
    assert!(matches!(
        said(VfsError::Unsupported("x".to_owned())),
        nfsstat3::NFS3ERR_NOTSUPP
    ));
    assert!(matches!(
        said(VfsError::Internal("x".to_owned())),
        nfsstat3::NFS3ERR_IO
    ));
}

#[tokio::test]
async fn the_same_path_is_one_id_and_the_ids_follow_what_happens_to_it() {
    let (_, _, dir, fs) = served().await;
    let _ = &dir;
    let root = fs.root_dir();

    let site = site(&fs).await;
    let (dir, _) = fs
        .mkdir(site, &name("中文 目录"))
        .await
        .expect("a directory");
    assert_ne!(dir, root);
    // Asking twice by different ways lands on the same id.
    let by_lookup = fs
        .lookup(site, &name("中文 目录"))
        .await
        .expect("looked up");
    assert_eq!(by_lookup, dir);
    let listed = fs.readdir(site, 0, 100).await.expect("listed");
    let ids: Vec<_> = listed.entries.iter().map(|entry| entry.fileid).collect();
    // The seeded file and the new directory are there, the drive's directory is not.
    let names: Vec<String> = listed
        .entries
        .iter()
        .map(|entry| String::from_utf8_lossy(&entry.name.0).to_string())
        .collect();
    assert_eq!(names, ["hello.txt", "中文 目录"]);
    assert!(ids.contains(&dir));
    assert!(listed.end);
    // At the export root, the only entry is the mount itself.
    let at_root = fs.readdir(root, 0, 100).await.expect("listed");
    assert_eq!(at_root.entries.len(), 1);
    assert_eq!(String::from_utf8_lossy(&at_root.entries[0].name.0), "site");

    // A rename takes the id with it.
    let (file, _) = fs
        .create(dir, &name("kept.txt"), sattr3::default())
        .await
        .expect("created");
    fs.rename(dir, &name("kept.txt"), dir, &name("renamed.txt"))
        .await
        .expect("renamed");
    let moved = fs
        .lookup(dir, &name("renamed.txt"))
        .await
        .expect("looked up");
    assert_eq!(moved, file);
    assert!(fs.getattr(file).await.is_ok());

    // What is removed takes its id with it: it is stale, or gone for good.
    fs.remove(dir, &name("renamed.txt")).await.expect("removed");
    assert!(matches!(
        fs.getattr(file).await,
        Err(nfsstat3::NFS3ERR_STALE) | Err(nfsstat3::NFS3ERR_NOENT)
    ));

    // The ids below a removed directory are gone with it; whether a directory with
    // something in it goes too is the drive's own call.
    fs.mkdir(dir, &name("nested")).await.expect("a directory");
    fs.remove(site, &name("中文 目录")).await.expect("removed");
    assert!(matches!(
        fs.readdir(dir, 0, 10).await,
        Err(nfsstat3::NFS3ERR_STALE) | Err(nfsstat3::NFS3ERR_NOENT)
    ));
    // On the drive, only what was seeded is left.
    let left = fs.readdir(site, 0, 100).await.expect("listed");
    let names: Vec<String> = left
        .entries
        .iter()
        .map(|entry| String::from_utf8_lossy(&entry.name.0).to_string())
        .collect();
    assert_eq!(names, ["hello.txt"]);
}

#[tokio::test]
async fn a_listing_is_sorted_and_paged_by_the_last_id() {
    // The drive's directory is kept alive by holding its temporary one.
    let (_, _, dir, fs) = served().await;
    let _ = &dir;
    let site = site(&fs).await;
    fs.create(site, &name("b.txt"), sattr3::default())
        .await
        .expect("created");
    fs.create(site, &name("a.txt"), sattr3::default())
        .await
        .expect("created");

    let listed = fs.readdir(site, 0, 100).await.expect("listed");
    let names: Vec<String> = listed
        .entries
        .iter()
        .map(|entry| String::from_utf8_lossy(&entry.name.0).to_string())
        .collect();
    assert_eq!(names, ["a.txt", "b.txt", "hello.txt"]);
    assert!(listed.end);

    // Paging starts after the id given, and says where the listing ends.
    let first = fs.readdir(site, 0, 1).await.expect("listed");
    assert_eq!(first.entries.len(), 1);
    assert!(!first.end);
    let rest = fs
        .readdir(site, first.entries[0].fileid, 100)
        .await
        .expect("listed");
    assert_eq!(rest.entries.len(), 2);
    assert!(rest.end);
}

#[tokio::test]
async fn a_created_file_is_there_at_once_and_what_is_written_reads_back_and_settles() {
    let (_, staging, dir, fs) = served().await;
    let site = site(&fs).await;

    let (id, attr) = fs
        .create(site, &name("written.txt"), sattr3::default())
        .await
        .expect("created");
    assert_eq!(attr.size, 0, "a new file starts empty");
    // The name exists for the drive before anything is written (section 12).
    assert!(dir.path().join("site/written.txt").exists());

    fs.write(id, 0, b"written by the test")
        .await
        .expect("written");
    // The drive is asked before the staged content has gone up: the answer is the staged
    // one (section 12).
    assert_eq!(fs.getattr(id).await.expect("attrs").size, 19);
    let (data, eof) = fs.read(id, 0, 100).await.expect("read");
    assert_eq!(data, b"written by the test");
    assert!(eof);
    // Reading past the end is an empty read, not an error.
    let (data, eof) = fs.read(id, 100, 10).await.expect("read");
    assert!(data.is_empty() && eof);

    // On the drive only after the staging table was told to settle it.
    assert_eq!(
        std::fs::read(dir.path().join("site/written.txt")).unwrap(),
        b""
    );
    staging.settle(&VfsPath::root()).await.expect("settled");
    assert_eq!(
        std::fs::read(dir.path().join("site/written.txt")).unwrap(),
        b"written by the test"
    );

    // A second create says the name is taken.
    assert!(matches!(
        fs.create(site, &name("written.txt"), sattr3::default())
            .await,
        Err(nfsstat3::NFS3ERR_EXIST)
    ));
}

#[tokio::test]
async fn a_truncation_reaches_the_drive_through_the_staged_copy() {
    let (_, staging, dir, fs) = served().await;
    let site = site(&fs).await;
    let (id, _) = fs
        .create(site, &name("short.txt"), sattr3::default())
        .await
        .expect("created");
    fs.write(id, 0, &[b'x'; 100]).await.expect("written");

    fs.setattr(
        id,
        sattr3 {
            size: set_size3::size(10),
            ..sattr3::default()
        },
    )
    .await
    .expect("truncated");
    assert_eq!(fs.getattr(id).await.expect("attrs").size, 10);
    staging.settle(&VfsPath::root()).await.expect("settled");
    assert_eq!(
        std::fs::read(dir.path().join("site/short.txt"))
            .unwrap()
            .len(),
        10
    );
}

#[tokio::test]
async fn a_rename_takes_the_staged_content_across_before_the_name_changes() {
    let (_, _, dir, fs) = served().await;
    let root = fs.root_dir();
    let site = fs.lookup(root, &name("site")).await.expect("the drive");
    let (id, _) = fs
        .create(site, &name("moved.txt"), sattr3::default())
        .await
        .expect("created");
    fs.write(id, 0, b"going across").await.expect("written");

    fs.rename(site, &name("moved.txt"), site, &name("arrived.txt"))
        .await
        .expect("renamed");

    // Nothing was settled by hand: the content went up with the rename (section 12).
    assert_eq!(
        std::fs::read(dir.path().join("site/arrived.txt")).unwrap(),
        b"going across"
    );
    // The id follows the name, wherever it is asked for now.
    let moved = fs
        .lookup(site, &name("arrived.txt"))
        .await
        .expect("looked up");
    assert_eq!(moved, id);
    assert!(matches!(
        fs.lookup(site, &name("moved.txt")).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    ));
}

#[tokio::test]
async fn a_read_only_file_system_asks_to_be_served_read_only() {
    let (_, _, _, fs) = served().await;
    assert!(matches!(fs.capabilities(), VFSCapabilities::ReadWrite));

    let dir = tempfile::tempdir().expect("a temp dir");
    std::fs::create_dir_all(dir.path().join("site")).expect("the site");
    let vfs = Arc::new(VfsService::new());
    vfs.mount(
        VfsPath::parse("/site").unwrap(),
        Arc::new(LocalDriver::new("site", dir.path().join("site"), true).expect("a drive"))
            as Arc<dyn StorageDriver>,
    )
    .unwrap();
    let staging = Staging::open(
        Arc::clone(&vfs),
        dir.path().join("staging"),
        StagingConfig::default(),
    )
    .await
    .expect("a staging table");
    let gated = NfsOverVfs::new(vfs, staging, true);
    assert!(matches!(gated.capabilities(), VFSCapabilities::ReadOnly));
}

#[tokio::test]
async fn a_gateway_binds_serves_and_stops() {
    let (vfs, staging, _dir, _fs) = served().await;
    let gateway = NfsGateway::bind(
        vfs,
        staging,
        ([127, 0, 0, 1], 0).into(),
        &NfsOptions::default(),
    )
    .await
    .expect("bound");
    let address: SocketAddr = gateway.address();
    assert_ne!(address.port(), 0, "a port was chosen");

    let serving = gateway.serve();
    // The port is there for the clients.
    let connected = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect(address),
    )
    .await
    .expect("the port answers")
    .expect("a client gets through");
    drop(connected);

    serving.stop();
    tokio::time::timeout(std::time::Duration::from_secs(5), serving.finished())
        .await
        .expect("it stopped");
}

#[tokio::test]
async fn dir_write_external_delete_bad_cookie_and_staged_mtime_behave_per_nfs() {
    let (vfs, staging, _dir, fs) = served().await;
    let root = fs.root_dir();
    let site = fs.lookup(root, &name("site")).await.expect("the drive");
    let sub = fs.mkdir(site, &name("sub")).await.expect("mkdir").0;
    let (f_id, _) = fs
        .create(sub, &name("child.txt"), sattr3::default())
        .await
        .expect("create");
    fs.write(f_id, 0, b"inside").await.expect("write");
    staging.settle(&VfsPath::root()).await.expect("settled");

    // Renaming a directory onto a non-empty directory returns NFS3ERR_NOTEMPTY.
    let other_dir = fs.mkdir(site, &name("other")).await.expect("mkdir other").0;
    let _ = fs
        .create(other_dir, &name("keep.txt"), sattr3::default())
        .await
        .expect("create in other");
    assert!(matches!(
        fs.rename(site, &name("sub"), site, &name("other")).await,
        Err(nfsstat3::NFS3ERR_NOTEMPTY)
    ));

    // Writing or truncating a directory returns NFS3ERR_ISDIR without staging.
    assert!(matches!(
        fs.write(sub, 0, b"bad").await,
        Err(nfsstat3::NFS3ERR_ISDIR)
    ));
    assert!(matches!(
        fs.setattr(
            sub,
            sattr3 {
                size: nfsserve::nfs::set_size3::size(1),
                ..sattr3::default()
            }
        )
        .await,
        Err(nfsstat3::NFS3ERR_ISDIR)
    ));

    // External delete removes the cached fileid on next lookup.
    vfs.delete(&VfsPath::parse("/site/sub/child.txt").unwrap())
        .await
        .unwrap();
    assert!(matches!(
        fs.lookup(sub, &name("child.txt")).await,
        Err(nfsstat3::NFS3ERR_NOENT)
    ));

    // Bad readdir cookie returns NFS3ERR_BAD_COOKIE instead of restarting at index 0.
    assert!(matches!(
        fs.readdir(site, 999_999, 10).await,
        Err(nfsstat3::NFS3ERR_BAD_COOKIE)
    ));

    // Staged mtime survives settle.
    let (m_id, _) = fs
        .create(site, &name("timed.txt"), sattr3::default())
        .await
        .expect("create timed");
    fs.write(m_id, 0, b"payload").await.expect("write timed");
    fs.setattr(
        m_id,
        sattr3 {
            mtime: nfsserve::nfs::set_mtime::SET_TO_CLIENT_TIME(nfsserve::nfs::nfstime3 {
                seconds: 1_700_000_000,
                nseconds: 0,
            }),
            ..sattr3::default()
        },
    )
    .await
    .expect("setattr mtime");
    staging
        .settle(&VfsPath::root())
        .await
        .expect("settle timed");
    let meta = vfs
        .stat(&VfsPath::parse("/site/timed.txt").unwrap())
        .await
        .unwrap();
    assert_eq!(meta.modified_at_ms, Some(1_700_000_000_000));
}
