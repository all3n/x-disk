use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::driver::{DatabaseKind, DriverConfig, DriverKind, DriverSchemaDescriptor, SecretString};
use crate::vfs::{DriverCapabilities, EntryMeta};

/// Health check response for `GET /api/v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub mount_count: usize,
    pub database_kind: Option<DatabaseKind>,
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

/// Request payload for `POST /api/v1/mounts` to dynamically mount a storage driver.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateMountRequest {
    pub mount_path: String,
    pub driver_id: Option<String>,
    pub config: DriverConfig,
}

/// Query parameters for `DELETE /api/v1/mounts`.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct UnmountQuery {
    /// Canonical virtual mount path to unmount (e.g. `/s3`).
    pub path: String,
}

/// Metadata summary of a server-managed encrypted secret (never contains the secret value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SecretSummary {
    pub key: String,
    pub description: Option<String>,
    pub updated_at_ms: i64,
}

/// Request payload for `PUT /api/v1/secrets/{key}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PutSecretRequest {
    #[schema(value_type = String)]
    pub value: SecretString,
    pub description: Option<String>,
}

/// Response payload for `GET /api/v1/secrets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SecretListResponse {
    pub database_kind: DatabaseKind,
    pub secrets: Vec<SecretSummary>,
}
