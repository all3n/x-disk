use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use moka::future::Cache;
use opendal::raw::HttpClient;
use opendal::services::Gdrive;
use opendal::Operator;
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::RwLock;
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryMeta, GDriveDriverConfig, ProxyProfile, ReadRange,
    SecretString, VfsError, VfsResult,
};

use crate::opendal_adapter::{map_opendal_err, OpenDalDriver};
use crate::proxy::build_http_client;

const DEFAULT_GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

fn default_expires_in() -> u64 {
    3600
}

/// Manages Google OAuth 2.0 access token caching and automatic refresh-token rotation.
pub struct OAuthTokenManager {
    client_id: String,
    client_secret: SecretString,
    refresh_token: SecretString,
    token_endpoint: String,
    http: Client,
    cached: RwLock<Option<CachedToken>>,
}

impl OAuthTokenManager {
    /// Creates a token manager targeting the standard Google OAuth 2.0 token endpoint.
    pub fn from_config(cfg: &GDriveDriverConfig) -> Self {
        Self::with_endpoint(cfg, DEFAULT_GOOGLE_TOKEN_ENDPOINT)
    }

    /// Creates a token manager targeting a custom OAuth 2.0 token endpoint (useful for tests).
    pub fn with_endpoint(cfg: &GDriveDriverConfig, token_endpoint: impl Into<String>) -> Self {
        Self::with_endpoint_and_client(cfg, token_endpoint, Client::new())
    }

    /// Creates a token manager targeting `token_endpoint` using an explicit `reqwest::Client`.
    pub fn with_endpoint_and_client(
        cfg: &GDriveDriverConfig,
        token_endpoint: impl Into<String>,
        http: Client,
    ) -> Self {
        Self {
            client_id: cfg.client_id.clone(),
            client_secret: cfg.client_secret.clone(),
            refresh_token: cfg.refresh_token.clone(),
            token_endpoint: token_endpoint.into(),
            http,
            cached: RwLock::new(None),
        }
    }

    /// Returns a valid OAuth 2.0 access token, refreshing it automatically when expired or absent.
    pub async fn access_token(&self) -> VfsResult<String> {
        {
            let guard = self.cached.read().await;
            if let Some(tok) = &*guard {
                if Instant::now() + TOKEN_REFRESH_MARGIN < tok.expires_at {
                    return Ok(tok.access_token.clone());
                }
            }
        }
        self.force_refresh().await
    }

    /// Invalidates any cached access token and exchanges the refresh token for a fresh one.
    pub async fn force_refresh(&self) -> VfsResult<String> {
        let mut guard = self.cached.write().await;
        if let Some(tok) = &*guard {
            if Instant::now() + TOKEN_REFRESH_MARGIN < tok.expires_at {
                return Ok(tok.access_token.clone());
            }
        }

        let resp = self
            .http
            .post(&self.token_endpoint)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.expose_secret()),
                ("refresh_token", self.refresh_token.expose_secret()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("oauth token request failed: {e}")))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| VfsError::Backend(format!("oauth token body read failed: {e}")))?;

        if !status.is_success() {
            let parsed = serde_json::from_str::<OAuthErrorResponse>(&body).ok();
            let err_code = parsed.as_ref().and_then(|e| e.error.as_deref());
            if status.as_u16() == 401 || err_code == Some("invalid_grant") {
                return Err(VfsError::AuthExpired(
                    parsed
                        .and_then(|e| e.error_description)
                        .unwrap_or_else(|| "Google OAuth refresh token expired".to_string()),
                ));
            }
            return Err(VfsError::Backend(format!(
                "oauth token endpoint returned HTTP {status}"
            )));
        }

        let parsed: OAuthTokenResponse = serde_json::from_str(&body)
            .map_err(|e| VfsError::Backend(format!("invalid oauth token JSON: {e}")))?;
        let ttl = Duration::from_secs(parsed.expires_in);
        let entry = CachedToken {
            access_token: parsed.access_token.clone(),
            expires_at: Instant::now() + ttl,
        };
        *guard = Some(entry);
        Ok(parsed.access_token)
    }

    /// Clears the in-memory cached token so the next request triggers a fresh exchange.
    pub async fn invalidate(&self) {
        let mut guard = self.cached.write().await;
        *guard = None;
    }
}

/// Google Drive storage driver combining [`OAuthTokenManager`], `moka` `Path <-> FileID` cache,
/// and Apache OpenDAL `services-gdrive`.
pub struct GDriveDriver {
    id: String,
    root_folder_id: Option<String>,
    http: Client,
    token_manager: OAuthTokenManager,
    #[allow(dead_code)]
    path_id_cache: Cache<String, String>,
}

impl GDriveDriver {
    /// Creates a new `GDriveDriver` from validated configuration.
    pub fn new(id: impl Into<String>, cfg: &GDriveDriverConfig) -> VfsResult<Self> {
        Self::new_with_proxy(id, cfg, None)
    }

    /// Creates a Google Drive driver with an optional HTTP/SOCKS5 outbound proxy.
    pub fn new_with_proxy(
        id: impl Into<String>,
        cfg: &GDriveDriverConfig,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Self> {
        if cfg.client_id.trim().is_empty()
            || cfg.client_secret.expose_secret().trim().is_empty()
            || cfg.refresh_token.expose_secret().trim().is_empty()
        {
            return Err(VfsError::InvalidPath(
                "Google Drive client_id, client_secret, and refresh_token must not be empty"
                    .to_string(),
            ));
        }

        let http = build_http_client(proxy)?;
        let token_manager = OAuthTokenManager::with_endpoint_and_client(
            cfg,
            DEFAULT_GOOGLE_TOKEN_ENDPOINT,
            http.clone(),
        );

        Ok(Self {
            id: id.into(),
            root_folder_id: cfg.root_folder_id.clone(),
            http,
            token_manager,
            path_id_cache: Cache::builder()
                .max_capacity(20_000)
                .time_to_live(Duration::from_secs(120))
                .build(),
        })
    }

    async fn build_operator(&self) -> VfsResult<OpenDalDriver> {
        let token = self.token_manager.access_token().await?;
        self.build_operator_with_token(&token)
    }

    fn build_operator_with_token(&self, access_token: &str) -> VfsResult<OpenDalDriver> {
        let mut builder = Gdrive::default().access_token(access_token);
        if let Some(root_id) = &self.root_folder_id {
            let trimmed = root_id.trim();
            if !trimmed.is_empty() {
                builder = builder.root(trimmed);
            }
        }
        let op = Operator::new(builder).map_err(map_opendal_err)?.finish();
        op.update_http_client(|_| HttpClient::with(self.http.clone()));
        Ok(OpenDalDriver::new(
            self.id.clone(),
            DriverKind::GDrive,
            op,
            self.capabilities(),
        ))
    }

    async fn with_refresh<T, F, Fut>(&self, op: F) -> VfsResult<T>
    where
        F: Fn(OpenDalDriver) -> Fut,
        Fut: std::future::Future<Output = VfsResult<T>>,
    {
        let driver = self.build_operator().await?;
        match op(driver).await {
            Err(VfsError::AuthExpired(_)) | Err(VfsError::PermissionDenied(_)) => {
                self.token_manager.invalidate().await;
                let fresh_token = self.token_manager.force_refresh().await?;
                let retry_driver = self.build_operator_with_token(&fresh_token)?;
                op(retry_driver).await
            }
            other => other,
        }
    }
}

/// Instantiates a [`GDriveDriver`] wrapped in `Arc<dyn StorageDriver>`.
pub fn build_gdrive_driver(
    id: impl Into<String>,
    cfg: &GDriveDriverConfig,
) -> VfsResult<Arc<dyn StorageDriver>> {
    build_gdrive_driver_with_proxy(id, cfg, None)
}

/// Instantiates a [`GDriveDriver`] configured with an optional outbound proxy.
pub fn build_gdrive_driver_with_proxy(
    id: impl Into<String>,
    cfg: &GDriveDriverConfig,
    proxy: Option<&ProxyProfile>,
) -> VfsResult<Arc<dyn StorageDriver>> {
    Ok(Arc::new(GDriveDriver::new_with_proxy(id, cfg, proxy)?))
}

#[async_trait]
impl StorageDriver for GDriveDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::GDrive
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_direct_link: false,
            supports_write: true,
            supports_range_read: true,
            case_insensitive: false,
        }
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let path = path.clone();
        self.with_refresh(|d| {
            let p = path.clone();
            async move { d.stat(&p).await }
        })
        .await
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let path = path.clone();
        self.with_refresh(|d| {
            let p = path.clone();
            async move { d.list(&p).await }
        })
        .await
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let path = path.clone();
        self.with_refresh(|d| {
            let p = path.clone();
            async move { d.read_range(&p, range).await }
        })
        .await
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        let path = path.clone();
        self.with_refresh(|d| {
            let p = path.clone();
            let bytes = data.clone();
            async move { d.write(&p, bytes).await }
        })
        .await
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let path = path.clone();
        self.with_refresh(|d| {
            let p = path.clone();
            async move { d.mkdir(&p).await }
        })
        .await
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        let path = path.clone();
        self.with_refresh(|d| {
            let p = path.clone();
            async move { d.delete(&p).await }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};

    use super::*;

    #[tokio::test]
    async fn oauth_token_manager_fetches_caches_and_rotates_via_local_mock() {
        let counter = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/token",
                post(|State(cnt): State<Arc<AtomicUsize>>| async move {
                    let n = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": format!("access-tok-{n}"),
                            "expires_in": 3600
                        })),
                    )
                }),
            )
            .with_state(Arc::clone(&counter));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock oauth");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = GDriveDriverConfig {
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csecret"),
            refresh_token: SecretString::new("rtoken"),
            root_folder_id: None,
        };
        let mgr = OAuthTokenManager::with_endpoint(&cfg, format!("http://{addr}/token"));

        assert_eq!(mgr.access_token().await.unwrap(), "access-tok-1");
        assert_eq!(mgr.access_token().await.unwrap(), "access-tok-1");
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        mgr.invalidate().await;
        assert_eq!(mgr.access_token().await.unwrap(), "access-tok-2");
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        server.abort();
    }
}
