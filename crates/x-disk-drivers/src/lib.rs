//! Pluggable storage driver implementations for `x-disk`.

#[cfg(feature = "local")]
pub mod local;
pub mod memory;
pub mod registry;

#[cfg(feature = "local")]
pub use local::LocalDriver;
pub use memory::MemoryDriver;
pub use registry::{builtin_driver_schema_descriptors, create_memory_driver};

#[cfg(feature = "local")]
pub use registry::create_local_driver;
