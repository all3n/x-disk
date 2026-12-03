use bytes::Bytes;
use x_disk_spec::{EntryKind, ReadRange, VfsError};

use crate::driver::StorageDriver;
use crate::path::VfsPath;

/// Reusable `vfs-conformance` test suite that validates every `StorageDriver`
/// against the behavioral contract in `specs/contracts/vfs-semantics.md`.
pub async fn run_conformance_suite(driver: &dyn StorageDriver) {
    let root = VfsPath::root();
    let root_meta = driver.stat(&root).await.expect("stat root must succeed");
    assert_eq!(root_meta.kind, EntryKind::Directory);

    // 1. mkdir & duplicate mkdir -> AlreadyExists
    let dir_path = VfsPath::parse("/conformance-dir").expect("valid dir path");
    let dir_meta = driver.mkdir(&dir_path).await.expect("mkdir must succeed");
    assert_eq!(dir_meta.kind, EntryKind::Directory);

    let dup_err = driver
        .mkdir(&dir_path)
        .await
        .expect_err("duplicate mkdir must fail");
    assert!(matches!(dup_err, VfsError::AlreadyExists(_)));

    // 2. write & stat
    let file_path = dir_path.join("hello.txt").expect("valid file path");
    let payload = Bytes::from_static(b"hello x-disk conformance!");
    let written = driver
        .write(&file_path, payload.clone())
        .await
        .expect("write must succeed");
    assert_eq!(written.kind, EntryKind::File);
    assert_eq!(written.size, payload.len() as u64);

    let stat_meta = driver
        .stat(&file_path)
        .await
        .expect("stat file must succeed");
    assert_eq!(stat_meta.size, payload.len() as u64);

    // 3. read_range full, slice, and out-of-bounds
    let full = driver
        .read_range(&file_path, ReadRange::full())
        .await
        .expect("full read must succeed");
    assert_eq!(full, payload);

    let slice = driver
        .read_range(&file_path, ReadRange::slice(6, 6))
        .await
        .expect("slice read must succeed");
    assert_eq!(slice.as_ref(), b"x-disk");

    let oob_err = driver
        .read_range(&file_path, ReadRange::slice(payload.len() as u64 + 10, 4))
        .await
        .expect_err("out-of-bounds range must fail");
    assert!(matches!(oob_err, VfsError::InvalidRange { .. }));

    // 4. list directory
    let entries = driver.list(&dir_path).await.expect("list must succeed");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "hello.txt");

    // 5. delete file & directory -> NotFound afterwards
    driver
        .delete(&file_path)
        .await
        .expect("delete file must succeed");
    let after_file_del = driver
        .stat(&file_path)
        .await
        .expect_err("stat deleted file must fail");
    assert!(matches!(after_file_del, VfsError::NotFound(_)));

    driver
        .delete(&dir_path)
        .await
        .expect("delete dir must succeed");
    let after_dir_del = driver
        .stat(&dir_path)
        .await
        .expect_err("stat deleted dir must fail");
    assert!(matches!(after_dir_del, VfsError::NotFound(_)));
}
