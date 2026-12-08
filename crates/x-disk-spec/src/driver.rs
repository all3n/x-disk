use std::collections::BTreeMap;
use std::fmt;

use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use schemars::schema::{InstanceType, Schema, SchemaObject};
use schemars::{gen::SchemaGenerator, schema_for, JsonSchema};
use serde::{Deserialize, Serialize, Serializer};
use utoipa::ToSchema;

use crate::error::{VfsError, VfsResult};
use crate::vfs::DriverCapabilities;

const REDACTED_PLACEHOLDER: &str = "[REDACTED]";
pub const SECRET_REF_PREFIX: &str = "secret://";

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
    /// 是否设为只读模式（开启后禁止写入与删除）
    #[serde(default)]
    pub readonly: bool,
}

/// Configuration schema for the local filesystem driver.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct LocalDriverConfig {
    /// 宿主机本地目录绝对路径或相对路径
    pub root_dir: String,
    /// 是否设为只读模式（防止误删宿主机文件）
    #[serde(default)]
    pub readonly: bool,
}

/// Configuration schema for S3-compatible / Cloudflare R2 backends.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct S3DriverConfig {
    /// S3 兼容服务端点，如 https://<ACCOUNT_ID>.r2.cloudflarestorage.com 或 http://127.0.0.1:9000
    pub endpoint: String,
    /// 目标存储桶（Bucket）名称
    pub bucket: String,
    /// 区域标识（Cloudflare R2 填 auto，AWS S3 填对应区域）
    pub region: String,
    /// 具备目标 Bucket 读写权限的 Access Key ID
    pub access_key_id: String,
    /// 对应的 Secret Access Key（建议托管至密钥库后填写 secret://<key>）
    #[schema(value_type = String)]
    pub secret_access_key: SecretString,
    /// 可选桶内子路径前缀，强烈建议填专用测试前缀以隔离数据
    pub prefix: Option<String>,
    /// 开启后 WebDAV GET/HEAD 优先返回 302 预签名直链
    #[serde(default)]
    pub enable_direct_link: bool,
}

/// Configuration schema for Google Drive OAuth 2.0 backends.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct GDriveDriverConfig {
    /// Google Cloud Console 创建的 OAuth 2.0 Client ID
    pub client_id: String,
    /// OAuth 2.0 Client Secret（建议填写 secret://<key>）
    #[schema(value_type = String)]
    pub client_secret: SecretString,
    /// 具备 Drive 读写权限的 Refresh Token（建议填写 secret://<key>）
    #[schema(value_type = String)]
    pub refresh_token: SecretString,
    /// 可选专用文件夹 Folder ID，用于隔离测试根目录
    pub root_folder_id: Option<String>,
}

/// Configuration schema for Baidu Netdisk (xpan OAuth 2.0 + concurrent Range proxy).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct BaiduDriverConfig {
    /// 百度网盘开放平台应用 AppKey
    pub app_key: String,
    /// 百度网盘开放平台应用 SecretKey（建议通过 secret://<key> 引用）
    #[schema(value_type = String)]
    pub secret_key: SecretString,
    /// OAuth 2.0 Refresh Token（百度控制台不直接提供，可通过界面内置 OAuth 助手一键扫码换取，或通过 secret://<key> 引用）
    #[schema(value_type = String)]
    pub refresh_token: SecretString,
    /// 网盘挂载根目录（例如 /apps/x-disk，留空默认为 /）
    pub root_path: Option<String>,
    /// 代理拉取固定 User-Agent（默认 pan.baidu.com）
    pub user_agent: Option<String>,
    /// 分块并发拉取块大小（字节，建议 4–8 MB，默认 4194304）
    pub chunk_size_bytes: Option<u64>,
    /// 单文件 Range 并发拉取数（默认 4）
    pub concurrency: Option<usize>,
}

/// Configuration schema for Quark Netdisk (Cookie heartbeat + Proxy Stream).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct QuarkDriverConfig {
    /// 夸克网盘网页端完整 Cookie（建议托管至加密密钥库并用 secret://<key> 引用）
    #[schema(value_type = String)]
    pub cookie: SecretString,
    /// 根目录文件夹 fid（留空或填 0 表示网盘根目录）
    pub root_fid: Option<String>,
    /// 代理流 Referer 请求头（默认 https://pan.quark.cn/）
    pub referer: Option<String>,
    /// 代理流 User-Agent 请求头（默认桌面浏览器 UA）
    pub user_agent: Option<String>,
    /// Cookie 保活心跳间隔（秒，默认 1800；填 0 关闭后台心跳）
    pub heartbeat_interval_secs: Option<u64>,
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
    Baidu(BaiduDriverConfig),
    Quark(QuarkDriverConfig),
}

impl DriverConfig {
    /// Returns the `DriverKind` corresponding to this configuration variant.
    pub fn kind(&self) -> DriverKind {
        match self {
            Self::Memory(_) => DriverKind::Memory,
            Self::Local(_) => DriverKind::Local,
            Self::S3(_) => DriverKind::S3,
            Self::GDrive(_) => DriverKind::GDrive,
            Self::Baidu(_) => DriverKind::Baidu,
            Self::Quark(_) => DriverKind::Quark,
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
            Self::Baidu(cfg) => serde_json::json!({
                "kind": "baidu",
                "app_key": cfg.app_key,
                "secret_key": cfg.secret_key.expose_secret(),
                "refresh_token": cfg.refresh_token.expose_secret(),
                "root_path": cfg.root_path,
                "user_agent": cfg.user_agent,
                "chunk_size_bytes": cfg.chunk_size_bytes,
                "concurrency": cfg.concurrency,
            }),
            Self::Quark(cfg) => serde_json::json!({
                "kind": "quark",
                "cookie": cfg.cookie.expose_secret(),
                "root_fid": cfg.root_fid,
                "referer": cfg.referer,
                "user_agent": cfg.user_agent,
                "heartbeat_interval_secs": cfg.heartbeat_interval_secs,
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
            Self::Baidu(cfg) => {
                let mut cloned = cfg.clone();
                cloned.secret_key = resolve_secret_field(&cfg.secret_key, &resolver).await?;
                cloned.refresh_token = resolve_secret_field(&cfg.refresh_token, &resolver).await?;
                Ok(Self::Baidu(cloned))
            }
            Self::Quark(cfg) => {
                let mut cloned = cfg.clone();
                cloned.cookie = resolve_secret_field(&cfg.cookie, &resolver).await?;
                Ok(Self::Quark(cloned))
            }
        }
    }

    /// Whether one of the credential fields is the secret `key` stands for: the control plane
    /// builds the mount again when that secret is saved again.
    pub fn uses_secret(&self, key: &str) -> bool {
        let uses = |secret: &SecretString| is_secret_ref(secret, key);
        match self {
            Self::S3(cfg) => uses(&cfg.secret_access_key),
            Self::GDrive(cfg) => uses(&cfg.client_secret) || uses(&cfg.refresh_token),
            Self::Baidu(cfg) => uses(&cfg.secret_key) || uses(&cfg.refresh_token),
            Self::Quark(cfg) => uses(&cfg.cookie),
            Self::Memory(_) | Self::Local(_) => false,
        }
    }

    /// Exports a UI-safe configuration JSON for form pre-filling:
    /// non-secret fields and `secret://<key>` references are preserved verbatim,
    /// while raw inline secrets are blanked and listed in `redacted_secret_fields`.
    pub fn to_sanitized_json(&self) -> (serde_json::Value, Vec<String>) {
        let mut redacted = Vec::new();
        let value = match self {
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
                "secret_access_key": sanitize_secret_field(
                    &cfg.secret_access_key,
                    "secret_access_key",
                    &mut redacted,
                ),
                "prefix": cfg.prefix,
                "enable_direct_link": cfg.enable_direct_link,
            }),
            Self::GDrive(cfg) => serde_json::json!({
                "kind": "g_drive",
                "client_id": cfg.client_id,
                "client_secret": sanitize_secret_field(
                    &cfg.client_secret,
                    "client_secret",
                    &mut redacted,
                ),
                "refresh_token": sanitize_secret_field(
                    &cfg.refresh_token,
                    "refresh_token",
                    &mut redacted,
                ),
                "root_folder_id": cfg.root_folder_id,
            }),
            Self::Baidu(cfg) => serde_json::json!({
                "kind": "baidu",
                "app_key": cfg.app_key,
                "secret_key": sanitize_secret_field(&cfg.secret_key, "secret_key", &mut redacted),
                "refresh_token": sanitize_secret_field(
                    &cfg.refresh_token,
                    "refresh_token",
                    &mut redacted,
                ),
                "root_path": cfg.root_path,
                "user_agent": cfg.user_agent,
                "chunk_size_bytes": cfg.chunk_size_bytes,
                "concurrency": cfg.concurrency,
            }),
            Self::Quark(cfg) => serde_json::json!({
                "kind": "quark",
                "cookie": sanitize_secret_field(&cfg.cookie, "cookie", &mut redacted),
                "root_fid": cfg.root_fid,
                "referer": cfg.referer,
                "user_agent": cfg.user_agent,
                "heartbeat_interval_secs": cfg.heartbeat_interval_secs,
            }),
        };
        (value, redacted)
    }

    /// Merges empty/blank `SecretString` fields in `self` from `existing` when both share the same variant.
    pub fn merge_empty_secrets_from(&self, existing: &Self) -> Self {
        match (self, existing) {
            (Self::S3(new_cfg), Self::S3(old_cfg)) => {
                let mut merged = new_cfg.clone();
                merged.secret_access_key =
                    merge_secret(&new_cfg.secret_access_key, &old_cfg.secret_access_key);
                Self::S3(merged)
            }
            (Self::GDrive(new_cfg), Self::GDrive(old_cfg)) => {
                let mut merged = new_cfg.clone();
                merged.client_secret = merge_secret(&new_cfg.client_secret, &old_cfg.client_secret);
                merged.refresh_token = merge_secret(&new_cfg.refresh_token, &old_cfg.refresh_token);
                Self::GDrive(merged)
            }
            (Self::Baidu(new_cfg), Self::Baidu(old_cfg)) => {
                let mut merged = new_cfg.clone();
                merged.secret_key = merge_secret(&new_cfg.secret_key, &old_cfg.secret_key);
                merged.refresh_token = merge_secret(&new_cfg.refresh_token, &old_cfg.refresh_token);
                Self::Baidu(merged)
            }
            (Self::Quark(new_cfg), Self::Quark(old_cfg)) => {
                let mut merged = new_cfg.clone();
                merged.cookie = merge_secret(&new_cfg.cookie, &old_cfg.cookie);
                Self::Quark(merged)
            }
            _ => self.clone(),
        }
    }
}

fn sanitize_secret_field(
    secret: &SecretString,
    field_name: &str,
    redacted_fields: &mut Vec<String>,
) -> String {
    let raw = secret.expose_secret();
    let trimmed = raw.trim();
    if trimmed.starts_with(SECRET_REF_PREFIX) {
        return trimmed.to_string();
    }
    if !trimmed.is_empty() {
        redacted_fields.push(field_name.to_string());
    }
    String::new()
}

fn merge_secret(incoming: &SecretString, existing: &SecretString) -> SecretString {
    if incoming.expose_secret().trim().is_empty() {
        existing.clone()
    } else {
        incoming.clone()
    }
}

/// Whether `secret` is the reference to the secret `key` stands for.
pub(crate) fn is_secret_ref(secret: &SecretString, key: &str) -> bool {
    secret
        .expose_secret()
        .strip_prefix(SECRET_REF_PREFIX)
        .map(str::trim)
        == Some(key)
}

pub(crate) async fn resolve_secret_field<F, Fut>(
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

/// Step-by-step setup guidance surfaced dynamically in CLI (`x-disk driver guide`) and Web UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct DriverSetupGuide {
    pub summary: String,
    pub steps: Vec<String>,
    pub doc_url: Option<String>,
    pub warning: Option<String>,
}

/// Optional credential file import capability exposed by a driver schema descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct DriverCredentialImport {
    pub label: String,
    pub description: String,
    pub accept: String,
    pub parse_endpoint: String,
    pub exchange_endpoint: Option<String>,
    pub supports_auth_code_exchange: bool,
    #[serde(default)]
    pub auth_tips: Vec<String>,
}

/// Spec-driven OAuth 2.0 authorization & code-exchange descriptor rendered dynamically by Web UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, JsonSchema)]
pub struct DriverOAuthFlow {
    pub label: String,
    pub description: String,
    pub authorize_url_template: String,
    pub default_redirect_uri: String,
    pub client_id_field: String,
    pub client_secret_field: String,
    pub target_field: String,
    pub exchange_endpoint: String,
    pub authorize_button_label: String,
    pub code_placeholder: String,
    #[serde(default)]
    pub auth_tips: Vec<String>,
}

/// Dynamic driver descriptor consumed by the React + Ant Design form generator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct DriverSchemaDescriptor {
    pub kind: DriverKind,
    pub display_name: String,
    pub description: String,
    pub capabilities: DriverCapabilities,
    #[serde(default)]
    pub supports_proxy: bool,
    pub setup_guide: Option<DriverSetupGuide>,
    pub credential_import: Option<DriverCredentialImport>,
    #[serde(default)]
    pub oauth_flow: Option<DriverOAuthFlow>,
    #[schema(value_type = Object)]
    pub config_schema: serde_json::Value,
}

/// The platform the schema document under `specs/` is written for. The contract must read the
/// same wherever it is exported -- on the Linux of CI or on a developer's Mac -- so the one
/// capability that follows the host is fixed to this platform in the document.
const CONTRACT_PLATFORM: &str = "linux";

/// Whether a local directory ignores the case of file names on the platform x-disk runs on:
/// Windows and macOS do by default, Linux and the other Unix systems do not.
const LOCAL_DRIVE_IGNORES_CASE_HERE: bool =
    cfg!(target_os = "windows") || cfg!(target_os = "macos");

/// Whether a local directory ignores the case of file names on `platform`.
fn local_drive_ignores_case(platform: &str) -> bool {
    matches!(platform, "windows" | "macos")
}

/// Returns descriptors and JSON Schemas for all built-in driver configurations as this host
/// offers them.
pub fn builtin_driver_schema_descriptors() -> Vec<DriverSchemaDescriptor> {
    schema_descriptors(LOCAL_DRIVE_IGNORES_CASE_HERE)
}

/// The descriptors, with the one capability that follows the host given.
fn schema_descriptors(local_drive_ignores_case: bool) -> Vec<DriverSchemaDescriptor> {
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
        supports_set_mtime: false,
    },
            supports_proxy: false,
            setup_guide: Some(DriverSetupGuide {
                summary: "零配置内存临时存储源，适合功能演示、WebDAV 联调与自动化测试。".to_string(),
                steps: vec![
                    "设置虚拟挂载路径（例如 /demo），点击确认即可挂载。".to_string(),
                    "如需防止误改数据，可开启 readonly 只读开关。".to_string(),
                ],
                doc_url: None,
                warning: Some("服务重启后内存盘内的数据会清空，请勿存放重要文件。".to_string()),
            }),
            credential_import: None,
            oauth_flow: None,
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
                case_insensitive: local_drive_ignores_case,
                supports_set_mtime: true,
            },
            supports_proxy: false,
            setup_guide: Some(DriverSetupGuide {
                summary: "将宿主机本地目录映射进 x-disk 统一命名空间，支持 Range 随机读与目录锁边界防护。".to_string(),
                steps: vec![
                    "准备宿主机上已存在的目标目录路径（例如 /Users/demo/share）。".to_string(),
                    "填写 root_dir，测试阶段建议先开启 readonly 以避免误删宿主机文件。".to_string(),
                ],
                doc_url: None,
                warning: Some("禁止挂载包含敏感私钥或系统根目录的路径；x-disk 会在驱动边界拦截符号链接逃逸。".to_string()),
            }),
            credential_import: None,
            oauth_flow: None,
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
        supports_set_mtime: false,
    },
            supports_proxy: true,
            setup_guide: Some(DriverSetupGuide {
                summary: "通过 Apache OpenDAL S3 驱动接入 Cloudflare R2、AWS S3 或本地 MinIO，支持 302 预签名直链。".to_string(),
                steps: vec![
                    "在对象存储控制台创建专用测试 Bucket，并生成仅限该桶读写的 AccessKey / SecretKey。".to_string(),
                    "先在「加密密钥」页录入 SecretKey（如 r2-sk），此处 secret_access_key 填入 secret://r2-sk。".to_string(),
                    "Cloudflare R2 的 region 填 auto，endpoint 填 https://<ACCOUNT_ID>.r2.cloudflarestorage.com。".to_string(),
                    "建议设置 prefix（如 x-disk-test）隔离目录；如需 Infuse/WebDAV 直连下载，开启 enable_direct_link。".to_string(),
                ],
                doc_url: Some("https://developers.cloudflare.com/r2/api/s3/api/".to_string()),
                warning: Some("若用于生产桶，请务必配置 prefix 前缀隔离测试文件。".to_string()),
            }),
            credential_import: None,
            oauth_flow: None,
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
        supports_set_mtime: false,
    },
            supports_proxy: true,
            setup_guide: Some(DriverSetupGuide {
                summary: "使用 OAuth 2.0 Refresh Token 自动轮换凭据接入 Google Drive，配合 moka 缓存降低 API 配额消耗。".to_string(),
                steps: vec![
                    "在 Google Cloud Console 创建项目并启用 Google Drive API，创建「OAuth 客户端 ID」（推荐桌面应用类型 / installed）并下载 JSON 凭据文件。".to_string(),
                    "【关键】进入 Google Auth Platform → 目标对象 (Audience)（旧版菜单：API 和服务 → OAuth 同意屏幕）→ 测试用户 (Test users)，点击 + ADD USERS 将你当前登录的 Gmail 邮箱加入测试名单并保存（项目开发者本人也必须手动添加，否则授权会报 403: access_denied）。".to_string(),
                    "在下方点击上传或粘贴该 OAuth JSON 文件（或 gcloud ADC authorized_user JSON），系统将自动识别并回填字段；若不含 refresh_token，点击生成的授权链接后，遇到「Google 尚未验证此应用」可点左下角「高级 (Advanced)」→「转至应用（不安全）」继续授权，再粘贴 code 或回调 URL 一键换取 refresh_token。".to_string(),
                    "建议先在「加密密钥」页托管 client_secret 与 refresh_token（secret://<key>），并在 Google Drive 新建专用测试文件夹填入 root_folder_id。".to_string(),
                ],
                doc_url: Some("https://developers.google.com/drive/api/guides/about-sdk".to_string()),
                warning: Some("1) Testing（测试中）状态签发的 refresh_token 仅 7 天有效；长期个人自用可在「目标对象 (Audience)」点击「发布应用 (Publish app)」切为 In production（无需审核即可避免 7 天过期）。2) 请勿上传 Service Account JSON；未配置 root_folder_id 时勿运行大批量写入/删除测试。".to_string()),
            }),
            credential_import: Some(DriverCredentialImport {
                label: "导入 Google OAuth 凭据 JSON".to_string(),
                description: "支持 Google Cloud Console 下载的 installed / web 客户端凭据、authorized_user ADC 文件或扁平 OAuth JSON；缺少 refresh_token 时可生成授权链接并换取。"
                    .to_string(),
                accept: ".json,application/json".to_string(),
                parse_endpoint: "/api/v1/drivers/g_drive/parse-oauth-json".to_string(),
                exchange_endpoint: Some("/api/v1/drivers/g_drive/exchange-code".to_string()),
                supports_auth_code_exchange: true,
                auth_tips: vec![
                    "遇到 403: access_denied（尚未完成 Google 验证流程）：请到 Google Cloud Console → Google Auth Platform → 目标对象 (Audience)（旧版为 OAuth 同意屏幕）→ 测试用户 (Test users)，将当前登录的 Gmail 邮箱手动添加并保存（开发者本人账号也必须添加）。".to_string(),
                    "遇到「Google 尚未验证此应用」警告页：个人自用无需提交官方验证，点击左下角「高级 (Advanced)」→「转至应用（不安全）」继续授权即可。".to_string(),
                    "防止 refresh_token 7 天后过期：测试中 (Testing) 状态签发的 refresh_token 仅 7 天有效；长期自用可在「目标对象 (Audience)」点击「发布应用 (Publish app)」切为正式版 (In production)，无需审核。".to_string(),
                ],
            }),
            oauth_flow: None,
            config_schema: serde_json::to_value(schema_for!(GDriveDriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
        DriverSchemaDescriptor {
            kind: DriverKind::Baidu,
            display_name: "百度网盘 (Baidu Netdisk)".to_string(),
            description: "Native Rust xpan driver with fixed User-Agent and concurrent chunked Range proxy."
                .to_string(),
            capabilities: DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
        supports_set_mtime: false,
    },
            supports_proxy: true,
            setup_guide: Some(DriverSetupGuide {
                summary: "原生 Rust 百度网盘驱动：使用开放平台 OAuth2 Refresh Token，强制走 Proxy Stream 注入固定 User-Agent 并按 4–8 MB 并发 Range 分块拉取以缓解单连接限速。".to_string(),
                steps: vec![
                    "登录百度网盘开放平台控制台创建应用，取得 AppKey 与 SecretKey（控制台本身不直接展示 Refresh Token）。".to_string(),
                    "在下方表单填入 App Key 与 Secret Key（可先托管为 secret://baidu-sk），然后点击内置的「打开百度网盘授权页」扫码登录并复制授权码 code，一键换取并回填 Refresh Token。".to_string(),
                    "若使用 CLI，可执行 x-disk mounts add-baidu --app-key ... --secret-key ... --auth-code <CODE> 自动换取并挂载。".to_string(),
                    "建议设置 root_path 为应用沙盒目录（如 /apps/<你的应用名称>），chunk_size_bytes 默认 4194304 (4MB)、concurrency 默认 4。".to_string(),
                ],
                doc_url: Some("https://pan.baidu.com/union/doc/".to_string()),
                warning: Some("切勿使用高并发（建议 concurrency <= 6）或频繁全盘扫描，避免触发百度网盘风控或 429 限流。".to_string()),
            }),
            credential_import: None,
            oauth_flow: Some(DriverOAuthFlow {
                label: "百度网盘 OAuth 2.0 一键获取 Refresh Token".to_string(),
                description: "百度网盘开放平台控制台仅提供 AppKey 与 SecretKey（不含 Refresh Token）。先在上方填入 App Key 与 Secret Key，点击授权页扫码登录后粘贴页面显示的授权码 code，即可自动换取并回填 Refresh Token。".to_string(),
                authorize_url_template: "https://openapi.baidu.com/oauth/2.0/authorize?response_type=code&client_id={client_id}&redirect_uri={redirect_uri}&scope=basic,netdisk&display=popup&qrcode=1".to_string(),
                default_redirect_uri: "oob".to_string(),
                client_id_field: "app_key".to_string(),
                client_secret_field: "secret_key".to_string(),
                target_field: "refresh_token".to_string(),
                exchange_endpoint: "/api/v1/drivers/baidu/exchange-code".to_string(),
                authorize_button_label: "1. 打开百度网盘授权页（支持扫码）".to_string(),
                code_placeholder: "2. 粘贴百度页面显示的授权码 code（或完整回调 URL）".to_string(),
                auth_tips: vec![
                    "默认使用 redirect_uri=oob 带外授权，无需自备公网回调域名；若你在百度开放平台应用设置中固定了其他授权回调页，可在下方展开修改 redirect_uri 保持一致。".to_string(),
                    "授权码 code 单次有效且有效期较短（通常几分钟），获取后请尽快粘贴换取。".to_string(),
                    "Secret Key 支持直接输入或填 secret://<key>（后端会从加密密钥库自动解析后再向百度换取 Token）。".to_string(),
                    "注意：百度网盘个人开发者应用默认仅可访问 /apps/<应用名称> 沙盒目录，建议将该路径填入 Root Path。".to_string(),
                ],
            }),
            config_schema: serde_json::to_value(schema_for!(BaiduDriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
        DriverSchemaDescriptor {
            kind: DriverKind::Quark,
            display_name: "夸克网盘 (Quark Netdisk)".to_string(),
            description: "Native Rust driver with Cookie heartbeat alerts and Referer/Cookie Proxy Stream."
                .to_string(),
            capabilities: DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
        supports_set_mtime: false,
    },
            supports_proxy: true,
            setup_guide: Some(DriverSetupGuide {
                summary: "原生 Rust 夸克网盘驱动：支持定时 Cookie 心跳保活与失效告警，强制走 Proxy Stream 补齐 Referer / Cookie 头，适配视频拖动播放。".to_string(),
                steps: vec![
                    "浏览器登录夸克网盘网页版（https://pan.quark.cn/），打开开发者工具（F12 -> Network）。".to_string(),
                    "点击任意文件夹，在请求头中复制完整的 Cookie 字符串（需包含 __pus / __kp / __puus 等登录态字段）。".to_string(),
                    "先在「加密密钥」页保存为 quark-cookie（AEAD 加密存储），挂载表单中填入 secret://quark-cookie。".to_string(),
                    "建议在夸克网盘创建专用测试文件夹，从 URL 末段复制其 fid 填入 root_fid（留空或 0 为网盘根目录）。".to_string(),
                ],
                doc_url: Some("https://pan.quark.cn/".to_string()),
                warning: Some("Cookie 具备完整账号登录权限，严禁明文粘贴进脚本或提交 Git；若心跳检测失效（日志出现 quark_cookie_expired），请在「加密密钥」更新 quark-cookie 并重新挂载。".to_string()),
            }),
            credential_import: None,
            oauth_flow: None,
            config_schema: serde_json::to_value(schema_for!(QuarkDriverConfig))
                .unwrap_or_else(|_| serde_json::json!({})),
        },
    ]
}

/// Exports all driver JSON Schemas as a single SSOT JSON document (`specs/schemas/driver-config.json`),
/// written for [`CONTRACT_PLATFORM`] so that it does not depend on the machine exporting it.
pub fn export_driver_schemas_json() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft-07/schema#",
        "version": env!("CARGO_PKG_VERSION"),
        "platform": CONTRACT_PLATFORM,
        "drivers": schema_descriptors(local_drive_ignores_case(CONTRACT_PLATFORM)),
    })
}

const GOOGLE_DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive";
const DEFAULT_GOOGLE_AUTH_URI: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const DEFAULT_GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// Structured result of parsing a Google OAuth / ADC JSON credential file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGoogleOAuth {
    pub detected_format: String,
    pub client_id: String,
    pub client_secret: SecretString,
    pub refresh_token: Option<SecretString>,
    pub project_id: Option<String>,
    pub auth_uri: Option<String>,
    pub token_uri: Option<String>,
    pub redirect_uri: Option<String>,
    pub auth_url: Option<String>,
    pub missing_fields: Vec<String>,
    pub warnings: Vec<String>,
}

impl ParsedGoogleOAuth {
    /// Converts extracted fields into a map suitable for auto-filling schema-driven forms.
    pub fn form_fields(&self) -> BTreeMap<String, String> {
        let mut fields = BTreeMap::new();
        fields.insert("client_id".to_string(), self.client_id.clone());
        fields.insert(
            "client_secret".to_string(),
            self.client_secret.expose_secret().to_string(),
        );
        if let Some(rt) = &self.refresh_token {
            fields.insert("refresh_token".to_string(), rt.expose_secret().to_string());
        }
        fields
    }
}

/// Parses Google OAuth client JSON (`installed` / `web`), ADC `authorized_user` JSON,
/// or a flat `{ client_id, client_secret, refresh_token }` JSON payload.
pub fn parse_google_oauth_json(raw_json: &str) -> VfsResult<ParsedGoogleOAuth> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath(
            "Google OAuth JSON 内容为空".to_string(),
        ));
    }

    let root: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|err| VfsError::InvalidPath(format!("无效的 Google OAuth JSON: {err}")))?;
    let obj = root.as_object().ok_or_else(|| {
        VfsError::InvalidPath("Google OAuth JSON 顶层必须是 JSON 对象".to_string())
    })?;

    if non_empty_str(obj, "type").as_deref() == Some("service_account") {
        return Err(VfsError::InvalidPath(
            "检测到 Google Service Account 凭据 JSON；当前 Google Drive 驱动使用 OAuth 2.0 个人授权流程，请改用 OAuth 客户端凭据 JSON (installed / web) 或 authorized_user JSON。"
                .to_string(),
        ));
    }

    let (detected_format, source) = if non_empty_str(obj, "type").as_deref()
        == Some("authorized_user")
    {
        ("google_authorized_user".to_string(), obj)
    } else if let Some(installed) = obj.get("installed").and_then(|v| v.as_object()) {
        ("google_installed_client".to_string(), installed)
    } else if let Some(web) = obj.get("web").and_then(|v| v.as_object()) {
        ("google_web_client".to_string(), web)
    } else if obj.contains_key("client_id") {
        ("google_oauth_flat".to_string(), obj)
    } else {
        return Err(VfsError::InvalidPath(
            "未识别的 Google OAuth JSON 结构：请上传包含 installed、web、authorized_user 或 client_id/client_secret 的 JSON 文件。"
                .to_string(),
        ));
    };

    let client_id = non_empty_str(source, "client_id").ok_or_else(|| {
        VfsError::InvalidPath("Google OAuth JSON 缺少非空 client_id 字段".to_string())
    })?;
    let client_secret_raw = non_empty_str(source, "client_secret").ok_or_else(|| {
        VfsError::InvalidPath("Google OAuth JSON 缺少非空 client_secret 字段".to_string())
    })?;
    let refresh_token = non_empty_str(source, "refresh_token")
        .or_else(|| non_empty_str(obj, "refresh_token"))
        .map(SecretString::new);

    let project_id = non_empty_str(source, "project_id")
        .or_else(|| non_empty_str(source, "quota_project_id"))
        .or_else(|| non_empty_str(obj, "project_id"))
        .or_else(|| non_empty_str(obj, "quota_project_id"));
    let auth_uri = non_empty_str(source, "auth_uri").or_else(|| non_empty_str(obj, "auth_uri"));
    let token_uri = non_empty_str(source, "token_uri")
        .or_else(|| non_empty_str(obj, "token_uri"))
        .or_else(|| Some(DEFAULT_GOOGLE_TOKEN_URI.to_string()));

    let (redirect_uri, mut warnings) = pick_redirect_uri(source, &detected_format);
    let mut missing_fields = Vec::new();
    let auth_url = if refresh_token.is_none() {
        missing_fields.push("refresh_token".to_string());
        let redirect = redirect_uri.as_deref().unwrap_or("http://localhost");
        Some(build_google_oauth_authorize_url(
            auth_uri.as_deref(),
            &client_id,
            redirect,
        ))
    } else {
        None
    };

    if redirect_uri
        .as_deref()
        .is_some_and(|uri| uri.starts_with("urn:ietf:wg:oauth:2.0:oob"))
    {
        warnings.push(
            "JSON 中的 redirect_uri 使用了已弃用的 OOB 回调，建议在 Google Cloud Console 改用桌面应用客户端或配置 http://localhost 重定向 URI。"
                .to_string(),
        );
    }

    Ok(ParsedGoogleOAuth {
        detected_format,
        client_id,
        client_secret: SecretString::new(client_secret_raw),
        refresh_token,
        project_id,
        auth_uri,
        token_uri,
        redirect_uri,
        auth_url,
        missing_fields,
        warnings,
    })
}

fn non_empty_str(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    map.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn pick_redirect_uri(
    source: &serde_json::Map<String, serde_json::Value>,
    detected_format: &str,
) -> (Option<String>, Vec<String>) {
    let mut candidates = Vec::new();
    if let Some(single) = non_empty_str(source, "redirect_uri") {
        candidates.push(single);
    }
    if let Some(arr) = source.get("redirect_uris").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(uri) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                candidates.push(uri.to_string());
            }
        }
    }

    if let Some(loopback) = candidates
        .iter()
        .find(|u| u.starts_with("http://127.0.0.1") || u.starts_with("http://localhost"))
    {
        return (Some(loopback.clone()), Vec::new());
    }
    if let Some(first) = candidates.into_iter().next() {
        return (Some(first), Vec::new());
    }

    let mut warnings = Vec::new();
    if detected_format == "google_web_client" {
        warnings.push(
            "web 类型客户端 JSON 未包含 redirect_uris，已默认使用 http://localhost；请确认已在 Google Cloud Console 的「已获授权的重定向 URI」中配置一致地址。"
                .to_string(),
        );
    }
    (Some("http://localhost".to_string()), warnings)
}

fn build_google_oauth_authorize_url(
    auth_uri: Option<&str>,
    client_id: &str,
    redirect_uri: &str,
) -> String {
    let base = auth_uri
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GOOGLE_AUTH_URI);
    let sep = if base.contains('?') { '&' } else { '?' };
    let enc = |val: &str| utf8_percent_encode(val, NON_ALPHANUMERIC).to_string();
    format!(
        "{base}{sep}client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent",
        enc(client_id),
        enc(redirect_uri),
        enc(GOOGLE_DRIVE_SCOPE)
    )
}

/// Builds the Baidu Netdisk OAuth 2.0 authorization URL (`response_type=code`, `scope=basic,netdisk`).
pub fn build_baidu_oauth_authorize_url(app_key: &str, redirect_uri: &str) -> String {
    let enc = |val: &str| utf8_percent_encode(val, NON_ALPHANUMERIC).to_string();
    let trimmed_redirect = redirect_uri.trim();
    let redirect = if trimmed_redirect.is_empty() {
        "oob"
    } else {
        trimmed_redirect
    };
    format!(
        "https://openapi.baidu.com/oauth/2.0/authorize?response_type=code&client_id={}&redirect_uri={}&scope=basic,netdisk&display=popup&qrcode=1",
        enc(app_key.trim()),
        enc(redirect)
    )
}
