use tempfile::tempdir;
use x_disk_core::conformance::run_conformance_suite;
use x_disk_drivers::{LocalDriver, MemoryDriver, OpenDalDriver};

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
async fn opendal_memory_driver_passes_vfs_conformance() {
    let driver = OpenDalDriver::from_memory("opendal-mem-conformance").expect("init opendal");
    run_conformance_suite(&driver).await;
}
