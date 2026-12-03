use std::path::Path;
use std::sync::Arc;

use x_disk_core::StorageDriver;
pub use x_disk_spec::builtin_driver_schema_descriptors;
use x_disk_spec::VfsResult;

#[cfg(feature = "local")]
use crate::local::LocalDriver;
use crate::memory::MemoryDriver;

/// Instantiates an in-memory storage driver.
pub fn create_memory_driver(id: impl Into<String>, readonly: bool) -> Arc<dyn StorageDriver> {
    Arc::new(MemoryDriver::new(id, readonly))
}

/// Instantiates a local filesystem storage driver rooted at `root_dir`.
#[cfg(feature = "local")]
pub fn create_local_driver(
    id: impl Into<String>,
    root_dir: impl AsRef<Path>,
    readonly: bool,
) -> VfsResult<Arc<dyn StorageDriver>> {
    Ok(Arc::new(LocalDriver::new(id, root_dir, readonly)?))
}
