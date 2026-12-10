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
    /// What the drive said of the credentials it is given; absent for a drive that is given
    /// none (`vfs-semantics.md`, section 15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialStatus>,
}

/// What a mount's drive said of the credentials it is given (`vfs-semantics.md`, section 15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialState {
    /// The drive took them when it was last asked.
    Valid,
    /// It took them, but they run out soon and could not be renewed.
    Expiring,
    /// It would not take them: the mount has to be authorized again.
    Expired,
    /// The drive was not asked yet.
    Unknown,
}

/// The state of a mount's credentials, and what the drive said of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CredentialStatus {
    pub state: CredentialState,
    /// Why the state is not `valid`, in the drive's words, when it said anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the access token runs out, in milliseconds since the Unix epoch, when the drive
    /// said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

impl CredentialStatus {
    /// Nothing was asked of the drive yet.
    pub const UNKNOWN: Self = Self {
        state: CredentialState::Unknown,
        reason: None,
        expires_at_ms: None,
    };
}

/// What the credentials of a mount came to, told on the metrics stream whenever it changes
/// (`vfs-semantics.md`, section 15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CredentialEvent {
    pub mount_path: String,
    /// Absent for a mount whose drive is given no credentials, and for one that is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialStatus>,
}

/// What became of a mount that takes a credential from the secret that was saved
/// (`vfs-semantics.md`, section 15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SecretMountUpdate {
    pub mount_path: String,
    /// Whether the mount now runs on the new value.
    pub rebuilt: bool,
    /// Why the mount was left as it was, in the drive's words, or why the new value could not
    /// be checked before the mount was rebuilt on it all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What saving a secret came to: the secret as it is kept, and what became of each mount that
/// takes a credential from it (`vfs-semantics.md`, section 15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PutSecretResponse {
    #[serde(flatten)]
    pub secret: SecretSummary,
    #[serde(default)]
    pub mounts: Vec<SecretMountUpdate>,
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct MetricsSnapshot {
    pub timestamp_ms: u64,
    pub active_mounts: usize,
    pub cache_entry_count: u64,
    /// Only there while the block read-ahead cache is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_cache: Option<BlockCacheStats>,
    /// What the gateway process and its host are using.
    pub resources: ResourceUsage,
}

/// How, when and from what the gateway binary was built.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BuildInfo {
    /// The version in the workspace `Cargo.toml`.
    pub version: String,
    /// What stands for the build: the tag when the commit has one, else the nearest tag with the
    /// number of commits since it and the commit, else the version with the commit. It ends in
    /// `-dirty` when the tree had changes that were not committed.
    pub display: String,
    /// The abbreviated commit the binary was built from; absent when built outside a checkout.
    #[serde(default)]
    pub commit: Option<String>,
    /// The tag the commit has, or the nearest one before it.
    #[serde(default)]
    pub tag: Option<String>,
    /// How many commits the build is past `tag`.
    #[serde(default)]
    pub commits_since_tag: Option<u64>,
    /// Whether the tree had changes that were not committed when the binary was built.
    pub dirty: bool,
    /// When the binary was built, as an RFC 3339 timestamp in UTC.
    pub built_at: String,
    /// The compiler the binary was built with, as `rustc 1.87.0 (…)`.
    pub rustc: String,
    /// The platform the binary was built for, as `aarch64-apple-darwin`.
    pub target: String,
}

/// The machine the gateway runs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HostInfo {
    /// The operating system as it names itself: `Darwin`, `Ubuntu`, `Windows`.
    pub os_name: String,
    /// The operating system with its version, as `macOS 13.4.1 Ventura` or
    /// `Linux (Ubuntu 24.04)`.
    pub os_version: String,
    /// The version of the kernel, when the system reports one.
    pub kernel_version: Option<String>,
    /// The instruction set, as `arm64` or `x86_64`.
    pub arch: String,
    /// The name of the machine on the network, when it reports one.
    pub hostname: Option<String>,
    /// The processor, as the system names it.
    pub cpu: String,
    /// How many logical processors the machine has.
    pub cpu_cores: usize,
    /// The memory the machine has, in bytes.
    pub memory_total_bytes: u64,
}

/// What the gateway process and its host are using, as of one reading. The processor figures
/// are taken over the time since the reading before, and are in percent of one processor: a
/// process that keeps all of them busy goes past 100.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ResourceUsage {
    /// How long the gateway process has been running, in milliseconds.
    pub uptime_ms: u64,
    /// The memory the gateway process holds in RAM, in bytes.
    pub memory_rss_bytes: u64,
    /// The processor time the gateway process took, in percent.
    pub cpu_percent: f64,
    /// The memory the machine uses, in bytes.
    pub host_memory_used_bytes: u64,
    /// The memory the machine has, in bytes.
    pub host_memory_total_bytes: u64,
    /// The processor time the whole machine took, in percent.
    pub host_cpu_percent: f64,
}

/// The gateway process and the machine it runs on, for `GET /api/v1/system/status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ServerStatus {
    pub build: BuildInfo,
    pub host: HostInfo,
    /// The gateway process.
    pub process: ProcessInfo,
}

/// The gateway process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ProcessInfo {
    pub pid: u32,
    /// When the process started, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// The memory the process has mapped, in bytes.
    pub memory_virtual_bytes: u64,
    /// The processor time the process has taken in all, in milliseconds.
    pub cpu_time_ms: u64,
    /// What it and its host are using right now.
    pub resources: ResourceUsage,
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

/// Transport mechanism used to expose the host local mount directory (`POST /api/v1/local-mount`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocalMountVia {
    #[default]
    Auto,
    Fuse,
    Webdav,
    Smb,
    Nfs,
}

/// Lifecycle state of the host local directory mount managed by `x-disk serve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocalMountState {
    #[default]
    Unmounted,
    Mounting,
    Mounted,
    Error,
}

/// Request payload for `POST /api/v1/local-mount`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StartLocalMountRequest {
    /// Target host directory path (defaults to the server's configured `default_target`, typically `~/x-disk`).
    #[serde(default)]
    pub target: Option<String>,
    /// Preferred mount transport (`auto` by default).
    #[serde(default)]
    pub via: Option<LocalMountVia>,
    /// Mount as read-only when true.
    #[serde(default)]
    pub read_only: bool,
    /// Allow other host OS users to access a FUSE mount (`allow_other`).
    #[serde(default)]
    pub allow_other: bool,
}

/// Current host local directory mount status (`GET` / `POST` / `DELETE /api/v1/local-mount`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LocalMountStatus {
    /// Whether host local mounting is supported by the running server.
    pub supported: bool,
    /// Current lifecycle state.
    pub state: LocalMountState,
    /// Server-configured default mount directory (e.g. `~/x-disk` resolved for the host user).
    pub default_target: String,
    /// Active target directory when mounted or mounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Transport configured for the current mount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_via: Option<LocalMountVia>,
    /// Effective transport actually used (e.g. `fuse` or `webdav` when `auto` resolves).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_via: Option<LocalMountVia>,
    pub read_only: bool,
    pub allow_other: bool,
    /// Transports supported on the current host OS.
    #[serde(default)]
    pub supported_vias: Vec<LocalMountVia>,
    /// Whether the local FUSE environment check passes.
    pub fuse_ready: bool,
    /// Human-readable FUSE environment summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuse_summary: Option<String>,
    /// Actionable hint when FUSE is not ready or unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fuse_hint: Option<String>,
    /// Timestamp (ms since epoch) when the active mount was established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounted_at_ms: Option<u64>,
    /// Last mount error message, if `state == error` or failed to stay mounted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}
