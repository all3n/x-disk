//! Read-ahead block cache between the VFS and the storage drivers.

pub mod read_ahead;
pub mod store;

pub use read_ahead::{
    BlockCache, CacheConfig, CachedDriverFactory, ReadAheadCache, DEFAULT_BLOCK_SIZE,
    DEFAULT_CAPACITY_BYTES, DEFAULT_IDENTITY_TTL, DEFAULT_READ_AHEAD,
};
pub use store::BlockStore;
