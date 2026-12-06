use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::driver::{
    DatabaseKind, DriverConfig, DriverKind, DriverSchemaDescriptor, ParsedGoogleOAuth, SecretString,
};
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
    #[serde(default)]
    pub proxy_id: Option<String>,
    pub capabilities: DriverCapabilities,
}

/// Query parameters for `GET /api/v1/fs/list`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
pub struct ListEntriesQuery {
    /// Virtual path to list (defaults to `/`).
    pub path: Option<String>,
    /// When `true`, bypasses the VFS metadata cache and revalidates against the storage backend.
    pub refresh: Option<bool>,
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

/// How the block read-ahead cache in front of the drivers is doing (`vfs-semantics.md`,
/// section 10).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BlockCacheStats {
    /// Whether reads are going through the cache at all.
    pub enabled: bool,
    /// Blocks handed out without a driver read of their own, read-ahead included.
    pub hits: u64,
    /// Blocks that made the cache read from the driver.
    pub misses: u64,
    /// Bytes handed to readers.
    pub bytes_served: u64,
    /// Bytes read from the drivers for cached files.
    pub bytes_read_from_driver: u64,
    /// The part of those read ahead of the block that was asked for.
    pub bytes_read_ahead: u64,
    /// Blocks the store dropped to stay within `capacity_bytes`.
    pub evicted_blocks: u64,
    /// Blocks the store holds right now.
    pub stored_blocks: u64,
    /// The bytes those blocks take on disk.
    pub stored_bytes: u64,
    /// The most the store may hold, in bytes.
    pub capacity_bytes: u64,
    /// Bytes per block.
    pub block_size: u64,
    /// How many blocks a sequential read pulls in beyond the one asked for.
    pub read_ahead_blocks: u32,
    /// Times the cache failed and left the reading to the driver.
    pub errors: u64,
}

/// Real-time telemetry snapshot emitted by `GET /api/v1/metrics/stream`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct MetricsSnapshot {
    pub timestamp_ms: u64,
    pub active_mounts: usize,
    pub cache_entry_count: u64,
    /// Only there while the block read-ahead cache is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_cache: Option<BlockCacheStats>,
}

/// Request payload for `POST /api/v1/mounts` to dynamically mount a storage driver.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateMountRequest {
    pub mount_path: String,
    pub driver_id: Option<String>,
    #[serde(default)]
    pub proxy_id: Option<String>,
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

/// Request payload for parsing a Google OAuth / ADC JSON credential file.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ParseCredentialFileRequest {
    #[schema(value_type = String)]
    pub raw_json: SecretString,
}

/// Parsed fields and OAuth guidance returned after analyzing a credential JSON file.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ParseCredentialFileResponse {
    pub detected_format: String,
    pub project_id: Option<String>,
    pub auth_uri: Option<String>,
    pub token_uri: Option<String>,
    pub redirect_uri: Option<String>,
    pub auth_url: Option<String>,
    pub fields: BTreeMap<String, String>,
    pub missing_fields: Vec<String>,
    pub warnings: Vec<String>,
}

impl fmt::Debug for ParseCredentialFileResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParseCredentialFileResponse")
            .field("detected_format", &self.detected_format)
            .field("project_id", &self.project_id)
            .field("auth_uri", &self.auth_uri)
            .field("token_uri", &self.token_uri)
            .field("redirect_uri", &self.redirect_uri)
            .field("auth_url", &self.auth_url)
            .field("fields_keys", &self.fields.keys().collect::<Vec<&String>>())
            .field("missing_fields", &self.missing_fields)
            .field("warnings", &self.warnings)
            .finish()
    }
}

impl From<ParsedGoogleOAuth> for ParseCredentialFileResponse {
    fn from(parsed: ParsedGoogleOAuth) -> Self {
        let fields = parsed.form_fields();
        Self {
            detected_format: parsed.detected_format,
            project_id: parsed.project_id,
            auth_uri: parsed.auth_uri,
            token_uri: parsed.token_uri,
            redirect_uri: parsed.redirect_uri,
            auth_url: parsed.auth_url,
            fields,
            missing_fields: parsed.missing_fields,
            warnings: parsed.warnings,
        }
    }
}

/// Request payload for exchanging a Google OAuth authorization code for a refresh token.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExchangeGoogleOAuthCodeRequest {
    pub client_id: String,
    #[schema(value_type = String)]
    pub client_secret: SecretString,
    #[schema(value_type = String)]
    pub code: SecretString,
    pub redirect_uri: Option<String>,
    pub token_uri: Option<String>,
    #[serde(default)]
    pub proxy_id: Option<String>,
}

/// Response payload containing the exchanged `refresh_token` and form fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ExchangeGoogleOAuthCodeResponse {
    pub refresh_token: String,
    pub fields: BTreeMap<String, String>,
    pub token_type: Option<String>,
    pub scope: Option<String>,
    pub expires_in: Option<u64>,
}

impl fmt::Debug for ExchangeGoogleOAuthCodeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExchangeGoogleOAuthCodeResponse")
            .field("refresh_token", &"[REDACTED]")
            .field("fields_keys", &self.fields.keys().collect::<Vec<&String>>())
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// Request payload for exchanging a Baidu Netdisk OAuth 2.0 authorization code for a refresh token.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ExchangeBaiduOAuthCodeRequest {
    #[serde(alias = "app_key")]
    pub client_id: String,
    #[serde(alias = "secret_key")]
    #[schema(value_type = String)]
    pub client_secret: SecretString,
    #[schema(value_type = String)]
    pub code: SecretString,
    pub redirect_uri: Option<String>,
    pub token_uri: Option<String>,
    #[serde(default)]
    pub proxy_id: Option<String>,
}

/// Response payload containing the exchanged Baidu Netdisk `refresh_token` and form fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ExchangeBaiduOAuthCodeResponse {
    pub refresh_token: String,
    pub fields: BTreeMap<String, String>,
    pub token_type: Option<String>,
    pub scope: Option<String>,
    pub expires_in: Option<u64>,
}

impl fmt::Debug for ExchangeBaiduOAuthCodeResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExchangeBaiduOAuthCodeResponse")
            .field("refresh_token", &"[REDACTED]")
            .field("fields_keys", &self.fields.keys().collect::<Vec<&String>>())
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// Request payload for `POST /api/v1/auth/login` to issue a browser `HttpOnly` session cookie.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuthLoginRequest {
    #[schema(value_type = String)]
    pub token: SecretString,
}

/// Authentication status returned by `GET /api/v1/auth/status`, `POST /api/v1/auth/login`, and `POST /api/v1/auth/logout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuthStatusResponse {
    pub auth_required: bool,
    pub authenticated: bool,
    pub auth_method: Option<String>,
}

/// Sanitized persisted mount configuration snapshot returned for form pre-filling (`GET /api/v1/mounts/config`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MountConfigSnapshot {
    pub mount_path: String,
    pub driver_id: String,
    pub driver_kind: DriverKind,
    #[serde(default)]
    pub proxy_id: Option<String>,
    #[schema(value_type = Object)]
    pub config: serde_json::Value,
    #[serde(default)]
    pub redacted_secret_fields: Vec<String>,
}
