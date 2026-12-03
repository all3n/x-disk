use std::path::Path;
use std::sync::Arc;

use x_disk_core::{DriverFactory, StorageDriver};
pub use x_disk_spec::builtin_driver_schema_descriptors;
use x_disk_spec::{DriverConfig, VfsResult};

#[cfg(feature = "gdrive")]
use crate::gdrive::build_gdrive_driver;
#[cfg(feature = "local")]
use crate::local::LocalDriver;
use crate::memory::MemoryDriver;
#[cfg(feature = "s3")]
use crate::s3::build_s3_driver;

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

/// Default [`DriverFactory`] bridging `x-disk-spec` [`DriverConfig`] variants to concrete drivers.
#[derive(Debug, Default, Clone, Copy)]
pub struct BuiltinDriverFactory;

impl DriverFactory for BuiltinDriverFactory {
    fn build(&self, driver_id: &str, config: &DriverConfig) -> VfsResult<Arc<dyn StorageDriver>> {
        match config {
            DriverConfig::Memory(cfg) => Ok(create_memory_driver(driver_id, cfg.readonly)),
            DriverConfig::Local(cfg) => {
                #[cfg(feature = "local")]
                {
                    create_local_driver(driver_id, &cfg.root_dir, cfg.readonly)
                }
                #[cfg(not(feature = "local"))]
                {
                    let _ = cfg;
                    Err(x_disk_spec::VfsError::Unsupported(
                        "local driver feature is disabled".to_string(),
                    ))
                }
            }
            DriverConfig::S3(cfg) => {
                #[cfg(feature = "s3")]
                {
                    build_s3_driver(driver_id, cfg)
                }
                #[cfg(not(feature = "s3"))]
                {
                    let _ = cfg;
                    Err(x_disk_spec::VfsError::Unsupported(
                        "s3 driver feature is disabled".to_string(),
                    ))
                }
            }
            DriverConfig::GDrive(cfg) => {
                #[cfg(feature = "gdrive")]
                {
                    build_gdrive_driver(driver_id, cfg)
                }
                #[cfg(not(feature = "gdrive"))]
                {
                    let _ = cfg;
                    Err(x_disk_spec::VfsError::Unsupported(
                        "gdrive driver feature is disabled".to_string(),
                    ))
                }
            }
        }
    }
}
