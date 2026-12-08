//! What the gateway keeps on its own disk for the drives: the read-ahead block cache in front
//! of the storage drivers, and the staging files of the files being written.

pub mod read_ahead;
pub mod staging;
pub mod store;

pub use read_ahead::{
    BlockCache, CacheConfig, CachedDriverFactory, ReadAheadCache, DEFAULT_BLOCK_SIZE,
    DEFAULT_CAPACITY_BYTES, DEFAULT_IDENTITY_TTL, DEFAULT_READ_AHEAD,
};
pub use staging::{sweep_leftovers, Staged, Staging, StagingConfig, StagingFile, NO_ROOM};
pub use store::BlockStore;
