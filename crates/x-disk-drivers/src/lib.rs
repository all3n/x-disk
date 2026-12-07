//! Pluggable storage driver implementations for `x-disk`.

#[cfg(feature = "baidu")]
pub mod baidu;
#[cfg(feature = "gdrive")]
pub mod gdrive;
#[cfg(feature = "local")]
pub mod local;
pub mod memory;
pub mod opendal_adapter;
pub mod proxy;
#[cfg(feature = "quark")]
pub mod quark;
pub mod registry;
#[cfg(feature = "s3")]
pub mod s3;
mod spool;
#[cfg(test)]
mod test_support;
pub mod token;

#[cfg(feature = "baidu")]
pub use baidu::{build_baidu_driver, build_baidu_driver_with_proxy, BaiduDriver};
#[cfg(feature = "gdrive")]
pub use gdrive::{build_gdrive_driver, build_gdrive_driver_with_proxy, GDriveDriver};
#[cfg(feature = "local")]
pub use local::LocalDriver;
pub use memory::MemoryDriver;
pub use opendal_adapter::OpenDalDriver;
pub use proxy::build_http_client;
#[cfg(feature = "quark")]
pub use quark::{build_quark_driver, build_quark_driver_with_proxy, QuarkDriver};
pub use registry::{builtin_driver_schema_descriptors, create_memory_driver, BuiltinDriverFactory};
#[cfg(feature = "s3")]
pub use s3::{build_s3_driver, build_s3_driver_with_proxy};
pub use token::{TokenManager, TokenProvider, TokenRequest};

#[cfg(feature = "local")]
pub use registry::create_local_driver;
