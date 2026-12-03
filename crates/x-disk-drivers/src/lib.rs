//! Pluggable storage driver implementations for `x-disk`.

#[cfg(feature = "gdrive")]
pub mod gdrive;
#[cfg(feature = "local")]
pub mod local;
pub mod memory;
pub mod opendal_adapter;
pub mod registry;
#[cfg(feature = "s3")]
pub mod s3;

#[cfg(feature = "gdrive")]
pub use gdrive::{build_gdrive_driver, GDriveDriver, OAuthTokenManager};
#[cfg(feature = "local")]
pub use local::LocalDriver;
pub use memory::MemoryDriver;
pub use opendal_adapter::OpenDalDriver;
pub use registry::{builtin_driver_schema_descriptors, create_memory_driver, BuiltinDriverFactory};
#[cfg(feature = "s3")]
pub use s3::build_s3_driver;

#[cfg(feature = "local")]
pub use registry::create_local_driver;
