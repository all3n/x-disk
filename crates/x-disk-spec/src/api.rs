use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::driver::{DriverKind, DriverSchemaDescriptor};
use crate::vfs::{DriverCapabilities, EntryMeta};

/// Health check response for `GET /api/v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub mount_count: usize,
}

/// Runtime metadata describing an active mount point in the VFS mount router.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MountInfo {
    pub mount_path: String,
    pub driver_kind: DriverKind,
    pub driver_id: String,
    pub capabilities: DriverCapabilities,
}

/// Query parameters for `GET /api/v1/fs/list`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
pub struct ListEntriesQuery {
    /// Virtual path to list (defaults to `/`).
    pub path: Option<String>,
}

/// Directory listing payload for `GET /api/v1/fs/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ListEntriesResponse {
    pub path: String,
    pub entries: Vec<EntryMeta>,
}

/// Schema catalog payload for `GET /api/v1/drivers/schemas`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DriverSchemasResponse {
    pub drivers: Vec<DriverSchemaDescriptor>,
}

/// Real-time telemetry snapshot emitted by `GET /api/v1/metrics/stream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MetricsSnapshot {
    pub timestamp_ms: u64,
    pub active_mounts: usize,
    pub cache_entry_count: u64,
}
