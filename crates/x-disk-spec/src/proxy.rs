use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::driver::{is_secret_ref, resolve_secret_field, DatabaseKind, SecretString};
use crate::error::{VfsError, VfsResult};

/// Supported outbound proxy transport protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProxyProtocol {
    Http,
    Https,
    Socks5,
    Socks5h,
}

impl ProxyProtocol {
    /// Returns the URL scheme string recognized by `reqwest::Proxy`.
    pub fn scheme(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }
}

/// Full server-side proxy configuration persisted with AEAD encryption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProxyProfile {
    pub id: String,
    pub name: String,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    #[schema(value_type = Option<String>)]
    pub password: Option<SecretString>,
    pub no_proxy: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl ProxyProfile {
    /// Validates identifier, host, and port constraints before persisting or connecting.
    pub fn validate(&self) -> VfsResult<()> {
        let id = self.id.trim();
        if id.is_empty()
            || id.contains('/')
            || id.contains('\\')
            || id.chars().any(char::is_whitespace)
        {
            return Err(VfsError::InvalidPath(format!(
                "invalid proxy id: {}",
                self.id
            )));
        }
        if self.name.trim().is_empty() {
            return Err(VfsError::InvalidPath(
                "proxy name must not be empty".to_string(),
            ));
        }
        let host = self.host.trim();
        if host.is_empty()
            || host.contains("://")
            || host.chars().any(char::is_whitespace)
            || host.contains(['@', '/', '\\', '?', '#'])
        {
            return Err(VfsError::InvalidPath(format!(
                "invalid proxy host (must be hostname or IP without scheme): {}",
                self.host
            )));
        }
        if self.port == 0 {
            return Err(VfsError::InvalidPath(
                "proxy port must be greater than 0".to_string(),
            ));
        }
        Ok(())
    }

    /// Returns the credential-free proxy URL endpoint (`scheme://host:port`).
    pub fn endpoint(&self) -> String {
        let host = self.host.trim();
        let formatted_host = if host.contains(':') && !host.starts_with('[') && !host.ends_with(']')
        {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        format!(
            "{}://{formatted_host}:{}",
            self.protocol.scheme(),
            self.port
        )
    }

    /// Converts to a safe API/UI summary without exposing raw password bytes.
    pub fn to_summary(&self) -> ProxySummary {
        ProxySummary {
            id: self.id.clone(),
            name: self.name.clone(),
            protocol: self.protocol,
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            has_password: self
                .password
                .as_ref()
                .is_some_and(|p| !p.expose_secret().is_empty()),
            no_proxy: self.no_proxy.clone(),
            description: self.description.clone(),
            endpoint: self.endpoint(),
            updated_at_ms: self.updated_at_ms,
        }
    }

    /// Whether the password is the secret `key` stands for: the control plane builds the
    /// mounts that use the proxy again when that secret is saved again.
    pub fn uses_secret(&self, key: &str) -> bool {
        self.password
            .as_ref()
            .is_some_and(|password| is_secret_ref(password, key))
    }

    /// Serializes this profile with raw `password` exposed for AEAD storage encryption.
    pub fn to_unredacted_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "protocol": self.protocol,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "password": self.password.as_ref().map(|p| p.expose_secret()),
            "no_proxy": self.no_proxy,
            "description": self.description,
            "updated_at_ms": self.updated_at_ms,
        })
    }

    /// Resolves any `secret://<key>` placeholder in `password` using `resolver`.
    pub async fn resolve_secrets_with<F, Fut>(&self, resolver: F) -> VfsResult<Self>
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = VfsResult<String>>,
    {
        let mut cloned = self.clone();
        if let Some(pwd) = &self.password {
            cloned.password = Some(resolve_secret_field(pwd, &resolver).await?);
        }
        Ok(cloned)
    }
}

/// Safe metadata summary of a global proxy profile returned over HTTP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProxySummary {
    pub id: String,
    pub name: String,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub has_password: bool,
    pub no_proxy: Option<String>,
    pub description: Option<String>,
    pub endpoint: String,
    pub updated_at_ms: i64,
}

/// Request payload for `PUT /api/v1/proxies/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PutProxyRequest {
    pub name: String,
    pub protocol: ProxyProtocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    #[schema(value_type = Option<String>)]
    pub password: Option<SecretString>,
    #[serde(default)]
    pub keep_existing_password: bool,
    pub no_proxy: Option<String>,
    pub description: Option<String>,
}

/// Response payload for `GET /api/v1/proxies`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProxyListResponse {
    pub database_kind: DatabaseKind,
    pub proxies: Vec<ProxySummary>,
}
