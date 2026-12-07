use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Discriminator between regular files and directories inside the VFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Directory,
}

/// Unified metadata record returned by `stat` and `list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct EntryMeta {
    pub path: String,
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    pub etag: Option<String>,
    pub mime_type: Option<String>,
    pub modified_at_ms: Option<i64>,
}

/// Byte range specification for random reads (`length == None` reads through EOF).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct ReadRange {
    pub offset: u64,
    pub length: Option<u64>,
}

impl ReadRange {
    /// Reads the entire object from offset 0.
    pub fn full() -> Self {
        Self {
            offset: 0,
            length: None,
        }
    }

    /// Reads `len` bytes starting at `offset`.
    pub fn slice(offset: u64, len: u64) -> Self {
        Self {
            offset,
            length: Some(len),
        }
    }
}

/// Dual-path read routing decision returned by `VfsService`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ReadRoute {
    DirectUrl {
        url: String,
        expires_in_secs: Option<u64>,
    },
    ProxyStream,
}

/// Capability flags advertised by each storage driver instance.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema,
)]
pub struct DriverCapabilities {
    pub supports_direct_link: bool,
    pub supports_write: bool,
    pub supports_range_read: bool,
    pub case_insensitive: bool,
    /// The drive keeps the modified time a caller set (section 4): `set_mtime` lands on it,
    /// and what is read back says so.
    #[serde(default)]
    pub supports_set_mtime: bool,
}
