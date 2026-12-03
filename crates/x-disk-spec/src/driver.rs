use std::fmt;

use schemars::schema::{InstanceType, Schema, SchemaObject};
use schemars::{gen::SchemaGenerator, schema_for, JsonSchema};
use serde::{Deserialize, Serialize, Serializer};
use utoipa::ToSchema;

use crate::error::{VfsError, VfsResult};
use crate::vfs::DriverCapabilities;

const REDACTED_PLACEHOLDER: &str = "[REDACTED]";
const SECRET_REF_PREFIX: &str = "secret://";

/// Wrapper for sensitive credentials (tokens, keys, cookies) that never leaks raw values
/// through `Debug` formatting or `Serialize` output.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a sensitive string value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicitly exposes the inner secret only at authenticated driver boundaries.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED_PLACEHOLDER)
    }
}

impl Serialize for SecretString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(REDACTED_PLACEHOLDER)
    }
}

impl JsonSchema for SecretString {
    fn schema_name() -> String {
        "SecretString".to_string()
    }

    fn json_schema(_gen: &mut SchemaGenerator) -> Schema {
        SchemaObject {
            instance_type: Some(InstanceType::String.into()),
            format: Some("password".to_string()),
            ..Default::default()
        }
        .into()
    }
}

/// Supported database backends for server-managed secrets and persisted mounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseKind {
    Sqlite,
    Postgres,
    #[serde(rename = "mysql")]
    MySql,
}

/// Supported built-in and planned storage driver kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DriverKind {
    Memory,
    Local,
    S3,
    GDrive,
    Baidu,
    Quark,
    Wasm,
}

/// Configuration schema for the in-memory driver.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct MemoryDriverConfig {
    #[serde(default)]
    pub readonly: bool,
}

/// Configuration schema for the local filesystem driver.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct LocalDriverConfig {
    pub root_dir: String,
    #[serde(default)]
    pub readonly: bool,
}

/// Configuration schema for S3-compatible / Cloudflare R2 backends.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct S3DriverConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    #[schema(value_type = String)]
    pub secret_access_key: SecretString,
    pub prefix: Option<String>,
    #[serde(default)]
    pub enable_direct_link: bool,
}

/// Configuration schema for Google Drive OAuth 2.0 backends.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct GDriveDriverConfig {
    pub client_id: String,
    #[schema(value_type = String)]
    pub client_secret: SecretString,
    #[schema(value_type = String)]
    pub refresh_token: SecretString,
    pub root_folder_id: Option<String>,
}

/// Tagged runtime configuration union passed to `DriverFactory` and `POST /api/v1/mounts`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DriverConfig {
    Memory(MemoryDriverConfig),
    Local(LocalDriverConfig),
    S3(S3DriverConfig),
    #[serde(rename = "g_drive")]
    GDrive(GDriveDriverConfig),
}

impl DriverConfig {
    /// Returns the `DriverKind` corresponding to this configuration variant.
    pub fn kind(&self) -> DriverKind {
        match self {
            Self::Memory(_) => DriverKind::Memory,
            Self::Local(_) => DriverKind::Local,
            Self::S3(_) => DriverKind::S3,
            Self::GDrive(_) => DriverKind::GDrive,
        }
    }

    /// Serializes this config with raw `SecretString` values exposed.
    ///
    /// ONLY call this immediately prior to AEAD encryption before persisting to a secret store.
    /// Never log or return the resulting JSON over HTTP.
    pub fn to_unredacted_json(&self) -> serde_json::Value {
        match self {
            Self::Memory(cfg) => serde_json::json!({
                "kind": "memory",
                "readonly": cfg.readonly,
            }),
            Self::Local(cfg) => serde_json::json!({
                "kind": "local",
                "root_dir": cfg.root_dir,
                "readonly": cfg.readonly,
            }),
            Self::S3(cfg) => serde_json::json!({
                "kind": "s3",
                "endpoint": cfg.endpoint,
                "bucket": cfg.bucket,
                "region": cfg.region,
                "access_key_id": cfg.access_key_id,
                "secret_access_key": cfg.secret_access_key.expose_secret(),
                "prefix": cfg.prefix,
                "enable_direct_link": cfg.enable_direct_link,
            }),
            Self::GDrive(cfg) => serde_json::json!({
                "kind": "g_drive",
                "client_id": cfg.client_id,
                "client_secret": cfg.client_secret.expose_secret(),
                "refresh_token": cfg.refresh_token.expose_secret(),
                "root_folder_id": cfg.root_folder_id,
            }),
        }
    }

    /// Resolves any `"secret://<key>"` references inside secret fields using `resolver`.
    pub async fn resolve_secrets_with<F, Fut>(&self, resolver: F) -> VfsResult<Self>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = VfsResult<String>>,
    {
        match self {
            Self::Memory(_) | Self::Local(_) => Ok(self.clone()),
            Self::S3(cfg) => {
                let mut cloned = cfg.clone();
                cloned.secret_access_key =
                    resolve_secret_field(&cfg.secret_access_key, &resolver).await?;
                Ok(Self::S3(cloned))
            }
            Self::GDrive(cfg) => {
                let mut cloned = cfg.clone();
                cloned.client_secret = resolve_secret_field(&cfg.client_secret, &resolver).await?;
                cloned.refresh_token = resolve_secret_field(&cfg.refresh_token, &resolver).await?;
                Ok(Self::GDrive(cloned))
            }
        }
    }
}

async fn resolve_secret_field<F, Fut>(
    secret: &SecretString,
    resolver: &F,
) -> VfsResult<SecretString>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = VfsResult<String>>,
{
    let raw = secret.expose_secret();
    let Some(key) = raw.strip_prefix(SECRET_REF_PREFIX) else {
        return Ok(secret.clone());
    };
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath(
            "empty secret reference 'secret://'".to_string(),
        ));
    }
    let resolved = resolver(trimmed.to_string()).await?;
    Ok(SecretString::new(resolved))
}

/// Dynamic driver descriptor consumed by the React + Ant Design form generator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DriverSchemaDescriptor {
    pub kind: DriverKind,
    pub display_name: String,
    pub description: String,
    pub capabilities: DriverCapabilities,
    #[schema(value_type = Object)]
    pub config_schema: serde_json::Value,
}

/// Returns descriptors and JSON Schemas for all built-in driver configurations.
pub fn builtin_driver_schema_descriptors() -> Vec<DriverSchemaDescriptor> {
    vec![
        DriverSchemaDescriptor {
            kind: DriverKind::Memory,
            display_name: "In-Memory VFS".to_string(),
            description: "Ephemeral in-memory driver for demos and conformance testing."
                .to_string(),
            capabilities: DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
            },
            config_schema: serde_json::to_value(schema_for!(MemoryDriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
        DriverSchemaDescriptor {
            kind: DriverKind::Local,
            display_name: "Local Directory".to_string(),
            description: "Maps a host filesystem directory into the x-disk namespace.".to_string(),
            capabilities: DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: cfg!(target_os = "windows") || cfg!(target_os = "macos"),
            },
            config_schema: serde_json::to_value(schema_for!(LocalDriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
        DriverSchemaDescriptor {
            kind: DriverKind::S3,
            display_name: "Cloudflare R2 / S3".to_string(),
            description: "S3-compatible object storage with optional 302 presigned direct links."
                .to_string(),
            capabilities: DriverCapabilities {
                supports_direct_link: true,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
            },
            config_schema: serde_json::to_value(schema_for!(S3DriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
        DriverSchemaDescriptor {
            kind: DriverKind::GDrive,
            display_name: "Google Drive".to_string(),
            description: "Google Drive backend using OAuth 2.0 refresh token rotation.".to_string(),
            capabilities: DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
            },
            config_schema: serde_json::to_value(schema_for!(GDriveDriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
    ]
}

/// Exports all driver JSON Schemas as a single SSOT JSON document (`specs/schemas/driver-config.json`).
pub fn export_driver_schemas_json() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft-07/schema#",
        "version": env!("CARGO_PKG_VERSION"),
        "drivers": builtin_driver_schema_descriptors(),
    })
}
