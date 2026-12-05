use async_trait::async_trait;
use bytes::Bytes;
use tempfile::tempdir;
use x_disk_core::conformance::{
    run_conformance_suite, run_copy_move_conformance, run_streaming_conformance, verify_conformance,
};
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_drivers::{LocalDriver, MemoryDriver, OpenDalDriver};
use x_disk_spec::{DriverCapabilities, DriverKind, EntryMeta, ReadRange, VfsError, VfsResult};

#[tokio::test]
async fn memory_driver_passes_vfs_conformance() {
    let driver = MemoryDriver::new("mem-conformance", false);
    run_conformance_suite(&driver).await;
}

#[tokio::test]
async fn local_driver_passes_vfs_conformance() {
    let dir = tempdir().expect("create temp dir");
    let driver = LocalDriver::new("local-conformance", dir.path(), false).expect("init local");
    run_conformance_suite(&driver).await;
}

#[tokio::test]
async fn memory_driver_streams_uploads_and_copies_server_side() {
    let driver = MemoryDriver::new("mem-extended", false);
    run_streaming_conformance(&driver).await;
    run_copy_move_conformance(&driver).await;
}

#[tokio::test]
async fn local_driver_streams_uploads_and_copies_server_side() {
    let dir = tempdir().expect("create temp dir");
    let driver = LocalDriver::new("local-extended", dir.path(), false).expect("init local");
    run_streaming_conformance(&driver).await;
    run_copy_move_conformance(&driver).await;
    // The failed upload left no staging file behind.
    let left: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read temp dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(left.is_empty(), "staging leftovers: {left:?}");
}

#[tokio::test]
async fn opendal_memory_driver_streams_uploads() {
    // The in-memory OpenDAL service has no server-side copy or rename; it streams.
    let driver = OpenDalDriver::from_memory("opendal-mem-streaming").expect("init opendal");
    run_streaming_conformance(&driver).await;
}

#[tokio::test]
async fn opendal_memory_driver_passes_vfs_conformance() {
    let driver = OpenDalDriver::from_memory("opendal-mem-conformance").expect("init opendal");
    run_conformance_suite(&driver).await;
}

/// A memory driver with one deliberate contract violation, to prove the suite notices.
struct FaultyDriver {
    inner: MemoryDriver,
    fault: Fault,
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    /// `list` of a file answers an empty directory.
    ListsFilesAsDirectories,
    /// `delete` reports success without touching the backend.
    SkipsDeletes,
    /// `mkdir` over an existing entry reports the wrong error kind.
    MasksAlreadyExists,
    /// Reads drop their first byte.
    TruncatesReads,
}

#[async_trait]
impl StorageDriver for FaultyDriver {
    fn driver_id(&self) -> &str {
        self.inner.driver_id()
    }

    fn driver_kind(&self) -> DriverKind {
        self.inner.driver_kind()
    }

    fn capabilities(&self) -> DriverCapabilities {
        self.inner.capabilities()
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.inner.stat(path).await
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        match (self.fault, self.inner.list(path).await) {
            (Fault::ListsFilesAsDirectories, Err(VfsError::NotADirectory(_))) => Ok(Vec::new()),
            (_, outcome) => outcome,
        }
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let data = self.inner.read_range(path, range).await?;
        Ok(match self.fault {
            Fault::TruncatesReads if !data.is_empty() => data.slice(1..),
            _ => data,
        })
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        self.inner.write(path, data).await
    }

    async fn mkdir(&self, at: &VfsPath) -> VfsResult<EntryMeta> {
        match (self.fault, self.inner.mkdir(at).await) {
            // The root guard stays intact; only plain duplicates are misreported.
            (Fault::MasksAlreadyExists, Err(VfsError::AlreadyExists(path))) if !at.is_root() => {
                Err(VfsError::NotFound(path))
            }
            (_, outcome) => outcome,
        }
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        // The guards for `/` and missing paths stay intact; only real removals are skipped.
        let removable = !path.is_root() && self.inner.stat(path).await.is_ok();
        if matches!(self.fault, Fault::SkipsDeletes) && removable {
            return Ok(());
        }
        self.inner.delete(path).await
    }

    async fn invalidate_cache(&self) {
        self.inner.invalidate_cache().await
    }
}

#[tokio::test]
async fn suite_rejects_a_driver_that_violates_the_contract() {
    let cases = [
        (Fault::ListsFilesAsDirectories, "list of a file"),
        (Fault::SkipsDeletes, "stat of a deleted file"),
        (Fault::MasksAlreadyExists, "duplicate mkdir"),
        (Fault::TruncatesReads, "full read"),
    ];
    for (fault, check) in cases {
        let driver = FaultyDriver {
            inner: MemoryDriver::new("faulty", false),
            fault,
        };
        let failure = verify_conformance(&driver)
            .await
            .expect_err("the suite must reject a faulty driver");
        assert_eq!(failure.check, check, "fault {fault:?}: {failure}");
        assert!(failure.to_string().contains(check));
    }
}
