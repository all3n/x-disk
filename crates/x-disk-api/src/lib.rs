//! Control-plane REST & SSE API built with Axum and Utoipa compile-time OpenAPI 3.1 derivation.
//! Strictly depends only on `x-disk-spec` and `x-disk-core`.

mod system;

pub use system::SystemMonitor;

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures::StreamExt;
use futures::{
    future,
    stream::{self, Stream},
};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, Http, HttpAuthScheme, SecurityScheme};
use utoipa::OpenApi;
use x_disk_core::auth::{www_authenticate, Unauthenticated};
use x_disk_core::{
    AuthStatus, CacheMode, DriverFactory, GatewayAuth, LocalMountController, PersistedMount,
    SecretStore, StoredCredentials, VfsPath, VfsService, SESSION_COOKIE_NAME,
};
use x_disk_spec::{
    parse_google_oauth_json, ApiError, AuthLoginRequest, AuthStatusResponse, BaiduDriverConfig,
    BlockCacheStats, BuildInfo, CreateMountRequest, CredentialEvent, CredentialStatus,
    DatabaseKind, DriverCapabilities, DriverConfig, DriverCredentialImport, DriverKind,
    DriverOAuthFlow, DriverSchemaDescriptor, DriverSchemasResponse, DriverSetupGuide, EntryKind,
    EntryMeta, ExchangeBaiduOAuthCodeRequest, ExchangeBaiduOAuthCodeResponse,
    ExchangeGoogleOAuthCodeRequest, ExchangeGoogleOAuthCodeResponse, GDriveDriverConfig,
    HealthResponse, HostInfo, ListEntriesQuery, ListEntriesResponse, LocalDriverConfig,
    LocalMountState, LocalMountStatus, LocalMountVia, MemoryDriverConfig, MetricsSnapshot,
    MountConfigSnapshot, MountInfo, ParseCredentialFileRequest, ParseCredentialFileResponse,
    ProcessInfo, ProxyListResponse, ProxyProfile, ProxyProtocol, ProxySummary, PutProxyRequest,
    PutSecretRequest, PutSecretResponse, QuarkDriverConfig, ResourceUsage, S3DriverConfig,
    SecretListResponse, SecretMountUpdate, SecretString, SecretSummary, ServerStatus,
    StartLocalMountRequest, UnmountQuery, VfsError, VfsResult,
};

/// Shared runtime state injected into control-plane handlers.
#[derive(Clone)]
pub struct ApiState {
    pub vfs: Arc<VfsService>,
    pub driver_schemas: Vec<DriverSchemaDescriptor>,
    pub driver_factory: Option<Arc<dyn DriverFactory>>,
    pub secret_store: Option<Arc<dyn SecretStore>>,
    pub api_token: Option<SecretString>,
    /// Optional host local directory mount controller (`x-disk serve` wires this).
    pub local_mount: Option<Arc<dyn LocalMountController>>,
    /// The gateway process and its host, for the system status and the metrics stream.
    pub system: Arc<SystemMonitor>,
}

impl ApiState {
    /// The access-control view of this server: open, or guarding every protected route.
    pub fn auth(&self) -> GatewayAuth {
        GatewayAuth::new(self.api_token.clone())
    }
}

/// Compile-time derived OpenAPI 3.1 specification for the `x-disk` control plane.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "x-disk Control Plane API",
        version = "0.1.0",
        description = "Spec-Driven control plane for managing mounts, server-encrypted secrets, schemas, filesystem listings, and metrics."
    ),
    paths(
        get_health,
        get_auth_status,
        login_auth,
        logout_auth,
        get_driver_schemas,
        parse_google_oauth_json_handler,
        exchange_google_oauth_code,
        exchange_baidu_oauth_code,
        get_mounts,
        get_mount_config,
        create_mount,
        update_mount,
        delete_mount,
        get_local_mount,
        start_local_mount,
        stop_local_mount,
        list_secrets,
        put_secret,
        delete_secret,
        list_proxies,
        put_proxy,
        delete_proxy,
        list_fs_entries,
        stat_fs_entry,
        get_openapi_json,
        stream_metrics,
        get_system_status
    ),
    components(schemas(
        HealthResponse,
        AuthLoginRequest,
        AuthStatusResponse,
        DatabaseKind,
        DriverSchemasResponse,
        DriverSchemaDescriptor,
        DriverCredentialImport,
        DriverOAuthFlow,
        DriverSetupGuide,
        DriverKind,
        DriverCapabilities,
        DriverConfig,
        MemoryDriverConfig,
        LocalDriverConfig,
        S3DriverConfig,
        GDriveDriverConfig,
        BaiduDriverConfig,
        QuarkDriverConfig,
        ParseCredentialFileRequest,
        ParseCredentialFileResponse,
        ExchangeGoogleOAuthCodeRequest,
        ExchangeGoogleOAuthCodeResponse,
        ExchangeBaiduOAuthCodeRequest,
        ExchangeBaiduOAuthCodeResponse,
        CreateMountRequest,
        MountConfigSnapshot,
        MountInfo,
        LocalMountVia,
        LocalMountState,
        StartLocalMountRequest,
        LocalMountStatus,
        CredentialEvent,
        SecretSummary,
        PutSecretRequest,
        PutSecretResponse,
        SecretMountUpdate,
        SecretListResponse,
        ProxyProtocol,
        ProxySummary,
        PutProxyRequest,
        ProxyListResponse,
        ListEntriesResponse,
        EntryMeta,
        EntryKind,
        ApiError,
        MetricsSnapshot,
        BlockCacheStats,
        ServerStatus,
        BuildInfo,
        HostInfo,
        ProcessInfo,
        ResourceUsage
    )
    ),
    modifiers(&SecuritySchemes),
    // Every operation is protected unless it opts out with `security(())`.
    security(("bearer_auth" = []), ("basic_auth" = []), ("cookie_auth" = []))
)]
pub struct ApiDoc;

/// Registers the three credential forms of `vfs-semantics.md` section 9 in the contract.
struct SecuritySchemes;

impl utoipa::Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer_auth",
            SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
        );
        components.add_security_scheme(
            "basic_auth",
            SecurityScheme::Http(Http::new(HttpAuthScheme::Basic)),
        );
        components.add_security_scheme(
            "cookie_auth",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(SESSION_COOKIE_NAME))),
        );
    }
}

/// Exports the OpenAPI 3.1 contract as a YAML string (`specs/openapi/control-plane.yaml`).
pub fn export_openapi_yaml() -> Result<String, String> {
    ApiDoc::openapi()
        .to_yaml()
        .map_err(|err| format!("failed to serialize OpenAPI YAML: {err}"))
}

/// Builds the Axum control-plane router with header-redacting request tracing.
pub fn api_router(state: ApiState) -> Router {
    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(|request: &axum::http::Request<_>| {
            tracing::info_span!(
                "control_plane_request",
                method = %request.method(),
                path = %request.uri().path(),
            )
        })
        .on_request(|_request: &axum::http::Request<_>, _span: &tracing::Span| {
            tracing::debug!("request received");
        })
        .on_response(
            |response: &axum::http::Response<_>, latency: Duration, _span: &tracing::Span| {
                tracing::info!(
                    status = %response.status().as_u16(),
                    latency_ms = latency.as_millis() as u64,
                    "request completed"
                );
            },
        );

    Router::new()
        .route("/api/v1/health", get(get_health))
        .route("/api/v1/auth/status", get(get_auth_status))
        .route("/api/v1/auth/login", post(login_auth))
        .route("/api/v1/auth/logout", post(logout_auth))
        .route("/api/v1/drivers/schemas", get(get_driver_schemas))
        .route(
            "/api/v1/drivers/g_drive/parse-oauth-json",
            post(parse_google_oauth_json_handler),
        )
        .route(
            "/api/v1/drivers/g_drive/exchange-code",
            post(exchange_google_oauth_code),
        )
        .route(
            "/api/v1/drivers/baidu/exchange-code",
            post(exchange_baidu_oauth_code),
        )
        .route(
            "/api/v1/mounts",
            get(get_mounts)
                .post(create_mount)
                .put(update_mount)
                .delete(delete_mount),
        )
        .route("/api/v1/mounts/config", get(get_mount_config))
        .route(
            "/api/v1/local-mount",
            get(get_local_mount)
                .post(start_local_mount)
                .delete(stop_local_mount),
        )
        .route("/api/v1/secrets", get(list_secrets))
        .route(
            "/api/v1/secrets/{key}",
            put(put_secret).delete(delete_secret),
        )
        .route("/api/v1/proxies", get(list_proxies))
        .route("/api/v1/proxies/{id}", put(put_proxy).delete(delete_proxy))
        .route("/api/v1/fs/list", get(list_fs_entries))
        .route("/api/v1/fs/stat", get(stat_fs_entry))
        .route("/api/v1/openapi.json", get(get_openapi_json))
        .route("/api/v1/metrics/stream", get(stream_metrics))
        .route("/api/v1/system/status", get(get_system_status))
        .layer(CorsLayer::permissive())
        .layer(trace_layer)
        .with_state(state)
}

#[utoipa::path(
    get,
    path = "/api/v1/health",
    security(()),
    responses(
        (status = 200, description = "Service health status", body = HealthResponse)
    )
)]
async fn get_health(State(state): State<ApiState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        mount_count: state.vfs.mounts().len(),
        database_kind: state.secret_store.as_ref().map(|s| s.database_kind()),
    })
}

#[utoipa::path(
    get,
    path = "/api/v1/system/status",
    responses(
        (status = 200, description = "The gateway process, the machine it runs on and the build it is", body = ServerStatus),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
    )
)]
async fn get_system_status(
    _auth: RequireAuth,
    State(state): State<ApiState>,
) -> Json<ServerStatus> {
    Json(state.system.status())
}

#[utoipa::path(
    get,
    path = "/api/v1/auth/status",
    security(()),
    responses(
        (status = 200, description = "Current authentication status via Bearer header, Basic password or HttpOnly session cookie", body = AuthStatusResponse)
    )
)]
async fn get_auth_status(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Json<AuthStatusResponse> {
    Json(auth_status_response(state.auth().inspect(&headers)))
}

/// Shapes the gateway's view of one request for `GET /api/v1/auth/status`.
fn auth_status_response(status: AuthStatus) -> AuthStatusResponse {
    let auth_method = match (status.required, status.method) {
        (true, Some(method)) => Some(method.as_str().to_string()),
        (true, None) => None,
        (false, _) => Some("none".to_string()),
    };
    AuthStatusResponse {
        auth_required: status.required,
        authenticated: status.authenticated,
        auth_method,
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/login",
    request_body = AuthLoginRequest,
    security(()),
    responses(
        (status = 200, description = "Authenticated; issues 30-day HttpOnly SameSite=Lax session cookie", body = AuthStatusResponse),
        (status = 401, description = "Invalid API token", body = ApiError)
    )
)]
async fn login_auth(State(state): State<ApiState>, Json(req): Json<AuthLoginRequest>) -> Response {
    let auth = state.auth();
    if !auth.is_required() {
        return Json(AuthStatusResponse {
            auth_required: false,
            authenticated: true,
            auth_method: Some("none".to_string()),
        })
        .into_response();
    }

    if !auth.verifies(req.token.expose_secret().trim()) {
        return api_error_response(&VfsError::AuthExpired("invalid API token".to_string()));
    }
    let Some(set_cookie) = auth.session_cookie() else {
        return api_error_response(&VfsError::Internal(
            "session cookie could not be issued".to_string(),
        ));
    };
    (
        [(header::SET_COOKIE, set_cookie)],
        Json(AuthStatusResponse {
            auth_required: true,
            authenticated: true,
            auth_method: Some("cookie".to_string()),
        }),
    )
        .into_response()
}

#[utoipa::path(
    post,
    path = "/api/v1/auth/logout",
    security(()),
    responses(
        (status = 200, description = "Clears HttpOnly browser session cookie", body = AuthStatusResponse)
    )
)]
async fn logout_auth(State(state): State<ApiState>) -> Response {
    let clear_cookie = format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    let auth_required = state.api_token.is_some();
    (
        [(header::SET_COOKIE, clear_cookie)],
        Json(AuthStatusResponse {
            auth_required,
            authenticated: !auth_required,
            auth_method: if auth_required {
                None
            } else {
                Some("none".to_string())
            },
        }),
    )
        .into_response()
}

#[utoipa::path(
    get,
    path = "/api/v1/drivers/schemas",
    responses(
        (status = 200, description = "Dynamic JSON Schema catalog for all supported storage drivers", body = DriverSchemasResponse),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
    )
)]
async fn get_driver_schemas(
    _auth: RequireAuth,
    State(state): State<ApiState>,
) -> Json<DriverSchemasResponse> {
    Json(DriverSchemasResponse {
        drivers: state.driver_schemas,
    })
}

#[utoipa::path(
    post,
    path = "/api/v1/drivers/g_drive/parse-oauth-json",
    request_body = ParseCredentialFileRequest,
    responses(
        (status = 200, description = "Recognized Google OAuth / ADC JSON fields and optional consent URL", body = ParseCredentialFileResponse),
        (status = 400, description = "Invalid or unsupported JSON credential file", body = ApiError),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
    )
)]
async fn parse_google_oauth_json_handler(
    _auth: RequireAuth,
    Json(req): Json<ParseCredentialFileRequest>,
) -> Response {
    match parse_google_oauth_json(req.raw_json.expose_secret()) {
        Ok(parsed) => (
            StatusCode::OK,
            Json(ParseCredentialFileResponse::from(parsed)),
        )
            .into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/drivers/g_drive/exchange-code",
    request_body = ExchangeGoogleOAuthCodeRequest,
    responses(
        (status = 200, description = "Exchanged authorization code for Google Drive refresh_token", body = ExchangeGoogleOAuthCodeResponse),
        (status = 400, description = "Invalid parameters, disallowed token_uri, or missing refresh_token", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 502, description = "Google OAuth token endpoint rejected the exchange request", body = ApiError)
    )
)]
async fn exchange_google_oauth_code(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Json(req): Json<ExchangeGoogleOAuthCodeRequest>,
) -> Response {
    let client_id = req.client_id.trim();
    if client_id.is_empty() {
        return api_error_response(&VfsError::InvalidPath("client_id 不能为空".to_string()));
    }
    let code = req.code.expose_secret().trim();
    if code.is_empty() {
        return api_error_response(&VfsError::InvalidPath("授权码 code 不能为空".to_string()));
    }

    let client_secret =
        match resolve_secret_or_literal(&req.client_secret, state.secret_store.as_deref()).await {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_) => {
                return api_error_response(&VfsError::InvalidPath(
                    "client_secret 不能为空".to_string(),
                ))
            }
            Err(err) => return api_error_response(&err),
        };

    let token_uri = match validate_google_token_uri(req.token_uri.as_deref()) {
        Ok(uri) => uri,
        Err(err) => return api_error_response(&err),
    };
    let redirect_uri = req
        .redirect_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http://localhost");

    let resolved_proxy =
        match resolve_proxy_profile(req.proxy_id.as_deref(), state.secret_store.as_deref()).await {
            Ok(p) => p,
            Err(err) => return api_error_response(&err),
        };

    let http = match build_api_http_client(resolved_proxy.as_ref(), Duration::from_secs(15)) {
        Ok(c) => c,
        Err(err) => return api_error_response(&err),
    };

    let resp = match http
        .post(&token_uri)
        .form(&[
            ("client_id", client_id),
            ("client_secret", client_secret.trim()),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return api_error_response(&request_failed("请求 Google OAuth Token 接口失败", err))
        }
    };

    let status = resp.status();
    let payload: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(err) => {
            return api_error_response(&request_failed(
                format!(
                    "解析 Google OAuth Token 响应失败 (HTTP {})",
                    status.as_u16()
                ),
                err,
            ))
        }
    };

    if !status.is_success() {
        let err_code = payload
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("oauth_error");
        let err_desc = payload
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return api_error_response(&VfsError::Backend(format!(
            "Google OAuth 换取失败 ({} {err_code}): {err_desc}",
            status.as_u16()
        )));
    }

    let Some(refresh_token) = payload
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return api_error_response(&VfsError::InvalidPath(
            "Google 未返回 refresh_token；请确认授权链接包含 access_type=offline&prompt=consent，并在 Google 账号权限页移除旧授权后重新授权。".to_string(),
        ));
    };

    let mut fields = BTreeMap::new();
    fields.insert("refresh_token".to_string(), refresh_token.clone());

    (
        StatusCode::OK,
        Json(ExchangeGoogleOAuthCodeResponse {
            refresh_token,
            fields,
            token_type: payload
                .get("token_type")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            scope: payload
                .get("scope")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            expires_in: payload.get("expires_in").and_then(|v| v.as_u64()),
        }),
    )
        .into_response()
}

#[utoipa::path(
    post,
    path = "/api/v1/drivers/baidu/exchange-code",
    request_body = ExchangeBaiduOAuthCodeRequest,
    responses(
        (status = 200, description = "Exchanged Baidu Netdisk authorization code for refresh_token", body = ExchangeBaiduOAuthCodeResponse),
        (status = 400, description = "Invalid parameters, disallowed token_uri, or missing refresh_token", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token / session cookie", body = ApiError),
        (status = 502, description = "Baidu OAuth token endpoint rejected the exchange request", body = ApiError)
    )
)]
async fn exchange_baidu_oauth_code(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Json(req): Json<ExchangeBaiduOAuthCodeRequest>,
) -> Response {
    let client_id = req.client_id.trim();
    if client_id.is_empty() {
        return api_error_response(&VfsError::InvalidPath("app_key 不能为空".to_string()));
    }
    let code = req.code.expose_secret().trim();
    if code.is_empty() {
        return api_error_response(&VfsError::InvalidPath("授权码 code 不能为空".to_string()));
    }

    let client_secret =
        match resolve_secret_or_literal(&req.client_secret, state.secret_store.as_deref()).await {
            Ok(s) if !s.trim().is_empty() => s,
            Ok(_) => {
                return api_error_response(&VfsError::InvalidPath(
                    "secret_key 不能为空".to_string(),
                ))
            }
            Err(err) => return api_error_response(&err),
        };

    let token_uri = match validate_baidu_token_uri(req.token_uri.as_deref()) {
        Ok(uri) => uri,
        Err(err) => return api_error_response(&err),
    };
    let redirect_uri = req
        .redirect_uri
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("oob");

    let resolved_proxy =
        match resolve_proxy_profile(req.proxy_id.as_deref(), state.secret_store.as_deref()).await {
            Ok(p) => p,
            Err(err) => return api_error_response(&err),
        };

    let http = match build_api_http_client(resolved_proxy.as_ref(), Duration::from_secs(15)) {
        Ok(c) => c,
        Err(err) => return api_error_response(&err),
    };

    let resp = match http
        .get(&token_uri)
        .query(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", client_id),
            ("client_secret", client_secret.trim()),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            return api_error_response(&request_failed("请求百度 OAuth Token 接口失败", err))
        }
    };

    let status = resp.status();
    let payload: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(err) => {
            return api_error_response(&request_failed(
                format!("解析百度 OAuth Token 响应失败 (HTTP {})", status.as_u16()),
                err,
            ))
        }
    };

    let err_code = payload
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if !status.is_success() || err_code.is_some() {
        let code_str = err_code.unwrap_or("oauth_error");
        let err_desc = payload
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let hint = if code_str == "redirect_uri_mismatch" {
            "（请确认 redirect_uri 与百度开放平台应用设置及授权链接一致，默认 oob）"
        } else if code_str == "invalid_grant" {
            "（授权码可能已过期或已被使用，请重新打开百度授权页获取新 code）"
        } else {
            ""
        };
        return api_error_response(&VfsError::Backend(format!(
            "百度 OAuth 换取失败 ({} {code_str}): {err_desc}{hint}",
            status.as_u16()
        )));
    }

    let Some(refresh_token) = payload
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return api_error_response(&VfsError::InvalidPath(
            "百度 OAuth 响应未包含 refresh_token，请确认已授权 basic,netdisk 权限后重试。"
                .to_string(),
        ));
    };

    let mut fields = BTreeMap::new();
    fields.insert("refresh_token".to_string(), refresh_token.clone());

    (
        StatusCode::OK,
        Json(ExchangeBaiduOAuthCodeResponse {
            refresh_token,
            fields,
            token_type: payload
                .get("token_type")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            scope: payload
                .get("scope")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            expires_in: payload.get("expires_in").and_then(|v| v.as_u64()),
        }),
    )
        .into_response()
}

#[utoipa::path(
    get,
    path = "/api/v1/mounts",
    responses(
        (status = 200, description = "Active VFS mount points", body = Vec<MountInfo>),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
    )
)]
async fn get_mounts(_auth: RequireAuth, State(state): State<ApiState>) -> Json<Vec<MountInfo>> {
    Json(state.vfs.mounts())
}

#[utoipa::path(
    get,
    path = "/api/v1/mounts/config",
    params(UnmountQuery),
    responses(
        (status = 200, description = "Sanitized persisted mount configuration for form pre-filling (raw secrets redacted)", body = MountConfigSnapshot),
        (status = 400, description = "Invalid mount path", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token / session cookie", body = ApiError),
        (status = 404, description = "Persisted mount configuration not found", body = ApiError),
        (status = 501, description = "Server secret store is not configured", body = ApiError)
    )
)]
async fn get_mount_config(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Query(query): Query<UnmountQuery>,
) -> Response {
    let mount_path = match VfsPath::parse(&query.path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret store is not enabled on this server".to_string(),
        ));
    };

    let mounts = match store.list_mounts().await {
        Ok(list) => list,
        Err(err) => return api_error_response(&err),
    };
    let Some(pm) = mounts
        .into_iter()
        .find(|m| m.mount_path == mount_path.as_str())
    else {
        return api_error_response(&VfsError::NotFound(format!(
            "persisted mount config not found: {mount_path}"
        )));
    };

    let cfg: DriverConfig = match serde_json::from_slice(&pm.config_json) {
        Ok(c) => c,
        Err(err) => {
            return api_error_response(&VfsError::Internal(format!(
                "failed to decode persisted mount config: {err}"
            )))
        }
    };
    let (config, redacted_secret_fields) = cfg.to_sanitized_json();

    Json(MountConfigSnapshot {
        mount_path: pm.mount_path,
        driver_id: pm.driver_id,
        driver_kind: pm.driver_kind,
        proxy_id: pm.proxy_id,
        config,
        redacted_secret_fields,
    })
    .into_response()
}

fn derive_default_driver_id(mount_path: &VfsPath, kind: DriverKind) -> String {
    let suffix = mount_path
        .as_str()
        .trim_start_matches('/')
        .replace('/', "-");
    if suffix.is_empty() {
        format!("{kind:?}-root").to_lowercase()
    } else {
        format!("{kind:?}-{suffix}").to_lowercase()
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/mounts",
    request_body = CreateMountRequest,
    responses(
        (status = 201, description = "Mount point created and persisted if secret_store is enabled", body = MountInfo),
        (status = 400, description = "Invalid mount path or driver config", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 404, description = "Referenced secret key not found", body = ApiError),
        (status = 409, description = "Mount path already exists", body = ApiError),
        (status = 501, description = "Driver factory or secret store unavailable", body = ApiError)
    )
)]
async fn create_mount(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Json(req): Json<CreateMountRequest>,
) -> Response {
    let mount_path = match VfsPath::parse(&req.mount_path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };

    let Some(factory) = &state.driver_factory else {
        return api_error_response(&VfsError::Unsupported(
            "dynamic driver mounting is not enabled".to_string(),
        ));
    };

    let proxy_id = req
        .proxy_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let resolved_proxy =
        match resolve_proxy_profile(proxy_id.as_deref(), state.secret_store.as_deref()).await {
            Ok(p) => p,
            Err(err) => return api_error_response(&err),
        };

    let resolved_config =
        match resolve_config_secrets(&req.config, state.secret_store.as_deref()).await {
            Ok(cfg) => cfg,
            Err(err) => return api_error_response(&err),
        };

    let driver_id = req
        .driver_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| derive_default_driver_id(&mount_path, req.config.kind()));

    if state.vfs.mount_generation(&mount_path).is_some() {
        return api_error_response(&VfsError::AlreadyExists(mount_path.to_string()));
    }

    let driver =
        match factory.build_with_proxy(&driver_id, &resolved_config, resolved_proxy.as_ref()) {
            Ok(d) => d,
            Err(err) => return api_error_response(&err),
        };

    let driver_id = driver.driver_id().to_string();
    let driver_kind = driver.driver_kind();
    if let Some(store) = &state.secret_store {
        let raw_json = match serde_json::to_vec(&req.config.to_unredacted_json()) {
            Ok(bytes) => bytes,
            Err(err) => {
                return api_error_response(&VfsError::Internal(format!(
                    "failed to encode mount config: {err}"
                )));
            }
        };
        if let Err(err) = store
            .save_mount(
                mount_path.as_str(),
                &driver_id,
                driver_kind,
                &raw_json,
                proxy_id.as_deref(),
            )
            .await
        {
            return api_error_response(&err);
        }
    }

    StoredCredentials::attach(
        driver.as_ref(),
        mount_path.as_str(),
        state.secret_store.as_ref(),
    );

    if let Err(err) = state
        .vfs
        .mount_with_proxy(mount_path.clone(), driver, proxy_id.clone())
    {
        if let Some(store) = &state.secret_store {
            let _ = store.delete_mount(mount_path.as_str()).await;
        }
        return api_error_response(&err);
    }

    let Some(info) = mounted(&state.vfs, &mount_path) else {
        return api_error_response(&VfsError::NotFound(mount_path.to_string()));
    };
    (StatusCode::CREATED, Json(info)).into_response()
}

#[utoipa::path(
    put,
    path = "/api/v1/mounts",
    request_body = CreateMountRequest,
    responses(
        (status = 200, description = "Mount point updated and hot-reloaded in-place (empty secret fields preserve existing encrypted secrets)", body = MountInfo),
        (status = 400, description = "Invalid mount path or driver config", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token / session cookie", body = ApiError),
        (status = 404, description = "Referenced secret key or proxy not found", body = ApiError),
        (status = 501, description = "Driver factory unavailable", body = ApiError)
    )
)]
async fn update_mount(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Json(req): Json<CreateMountRequest>,
) -> Response {
    let mount_path = match VfsPath::parse(&req.mount_path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };

    let Some(factory) = &state.driver_factory else {
        return api_error_response(&VfsError::Unsupported(
            "dynamic driver mounting is not enabled".to_string(),
        ));
    };

    let existing_pm = if let Some(store) = &state.secret_store {
        match store.list_mounts().await {
            Ok(list) => list
                .into_iter()
                .find(|m| m.mount_path == mount_path.as_str()),
            Err(err) => return api_error_response(&err),
        }
    } else {
        None
    };

    let merged_config = if let Some(pm) = &existing_pm {
        let old_cfg: DriverConfig = match serde_json::from_slice(&pm.config_json) {
            Ok(c) => c,
            Err(err) => {
                return api_error_response(&VfsError::Internal(format!(
                    "failed to decode existing mount config: {err}"
                )))
            }
        };
        req.config.merge_empty_secrets_from(&old_cfg)
    } else {
        req.config.clone()
    };

    let proxy_id = req
        .proxy_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let resolved_proxy =
        match resolve_proxy_profile(proxy_id.as_deref(), state.secret_store.as_deref()).await {
            Ok(p) => p,
            Err(err) => return api_error_response(&err),
        };

    let resolved_config =
        match resolve_config_secrets(&merged_config, state.secret_store.as_deref()).await {
            Ok(cfg) => cfg,
            Err(err) => return api_error_response(&err),
        };

    let driver_id = req
        .driver_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| existing_pm.as_ref().map(|pm| pm.driver_id.clone()))
        .unwrap_or_else(|| derive_default_driver_id(&mount_path, merged_config.kind()));

    let driver =
        match factory.build_with_proxy(&driver_id, &resolved_config, resolved_proxy.as_ref()) {
            Ok(d) => d,
            Err(err) => return api_error_response(&err),
        };

    StoredCredentials::attach(
        driver.as_ref(),
        mount_path.as_str(),
        state.secret_store.as_ref(),
    );

    let driver_id = driver.driver_id().to_string();
    let driver_kind = driver.driver_kind();
    if let Some(store) = &state.secret_store {
        let raw_json = match serde_json::to_vec(&merged_config.to_unredacted_json()) {
            Ok(bytes) => bytes,
            Err(err) => {
                return api_error_response(&VfsError::Internal(format!(
                    "failed to encode mount config: {err}"
                )))
            }
        };
        if let Err(err) = store
            .save_mount(
                mount_path.as_str(),
                &driver_id,
                driver_kind,
                &raw_json,
                proxy_id.as_deref(),
            )
            .await
        {
            return api_error_response(&err);
        }
    }

    if let Err(err) = state
        .vfs
        .remount_with_proxy(mount_path.clone(), driver, proxy_id)
    {
        return api_error_response(&err);
    }

    let Some(info) = mounted(&state.vfs, &mount_path) else {
        return api_error_response(&VfsError::NotFound(mount_path.to_string()));
    };
    (StatusCode::OK, Json(info)).into_response()
}

/// What the VFS holds of the mount at `mount_path`.
fn mounted(vfs: &VfsService, mount_path: &VfsPath) -> Option<MountInfo> {
    vfs.mounts()
        .into_iter()
        .find(|info| info.mount_path == mount_path.as_str())
}

#[utoipa::path(
    delete,
    path = "/api/v1/mounts",
    params(UnmountQuery),
    responses(
        (status = 204, description = "Mount point removed"),
        (status = 400, description = "Invalid mount path", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 404, description = "Mount point not found", body = ApiError)
    )
)]
async fn delete_mount(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Query(query): Query<UnmountQuery>,
) -> Response {
    let mount_path = match VfsPath::parse(&query.path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };
    if let Err(err) = state.vfs.unmount(&mount_path) {
        return api_error_response(&err);
    }
    if let Some(store) = &state.secret_store {
        if let Err(err) = store.delete_mount(mount_path.as_str()).await {
            return api_error_response(&err);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[utoipa::path(
    get,
    path = "/api/v1/local-mount",
    responses(
        (status = 200, description = "Current host local directory mount status and capabilities", body = LocalMountStatus),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError)
    )
)]
async fn get_local_mount(_auth: RequireAuth, State(state): State<ApiState>) -> Response {
    let Some(controller) = &state.local_mount else {
        return Json(LocalMountStatus {
            supported: false,
            state: LocalMountState::Unmounted,
            default_target: String::new(),
            target: None,
            configured_via: None,
            effective_via: None,
            read_only: false,
            allow_other: false,
            supported_vias: Vec::new(),
            fuse_ready: false,
            fuse_summary: None,
            fuse_hint: Some("当前服务端实例未启用宿主机本地目录挂载控制器".to_string()),
            mounted_at_ms: None,
            last_error: None,
        })
        .into_response();
    };
    match controller.status().await {
        Ok(status) => Json(status).into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/local-mount",
    request_body = StartLocalMountRequest,
    responses(
        (status = 200, description = "Host local directory mount started", body = LocalMountStatus),
        (status = 400, description = "Invalid local mount target or options", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 409, description = "Host local directory is already mounted or mounting", body = ApiError),
        (status = 501, description = "Host local mount controller is not enabled on this server", body = ApiError),
        (status = 502, description = "Failed to initialize host local mount", body = ApiError)
    )
)]
async fn start_local_mount(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Json(req): Json<StartLocalMountRequest>,
) -> Response {
    let Some(controller) = &state.local_mount else {
        return api_error_response(&VfsError::Unsupported(
            "host local mount controller is not enabled on this server".to_string(),
        ));
    };
    match controller.mount(req).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/local-mount",
    responses(
        (status = 200, description = "Host local directory unmounted (idempotent)", body = LocalMountStatus),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 501, description = "Host local mount controller is not enabled on this server", body = ApiError)
    )
)]
async fn stop_local_mount(_auth: RequireAuth, State(state): State<ApiState>) -> Response {
    let Some(controller) = &state.local_mount else {
        return api_error_response(&VfsError::Unsupported(
            "host local mount controller is not enabled on this server".to_string(),
        ));
    };
    match controller.unmount().await {
        Ok(status) => Json(status).into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/secrets",
    responses(
        (status = 200, description = "List stored secret key summaries (values never returned)", body = SecretListResponse),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 501, description = "Server secret store is not configured", body = ApiError)
    )
)]
async fn list_secrets(_auth: RequireAuth, State(state): State<ApiState>) -> Response {
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret store is not enabled on this server".to_string(),
        ));
    };
    match store.list_secrets().await {
        Ok(secrets) => Json(SecretListResponse {
            database_kind: store.database_kind(),
            secrets,
        })
        .into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/secrets/{key}",
    params(
        ("key" = String, Path, description = "Secret key identifier")
    ),
    request_body = PutSecretRequest,
    responses(
        (status = 200, description = "Secret encrypted and saved. Every mount that takes a credential from it is built again on the new value, unless its drive refused it; `mounts` says what became of each (`vfs-semantics.md`, section 15)", body = PutSecretResponse),
        (status = 400, description = "Invalid secret key", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 501, description = "Server secret store is not configured", body = ApiError)
    )
)]
async fn put_secret(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Path(key): Path<String>,
    Json(req): Json<PutSecretRequest>,
) -> Response {
    if let Err(err) = validate_secret_key(&key) {
        return api_error_response(&err);
    }
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret store is not enabled on this server".to_string(),
        ));
    };

    let key = key.trim();
    let saved = store
        .put_secret(
            key,
            req.value.expose_secret().as_bytes(),
            req.description.as_deref(),
        )
        .await;
    let summary = match saved {
        Ok(summary) => summary,
        Err(err) => return api_error_response(&err),
    };
    // Every mount that takes a credential from this secret runs on the new value from now on.
    let mounts = rebuilt_on(&state, key).await;
    Json(PutSecretResponse {
        secret: summary,
        mounts,
    })
    .into_response()
}

/// How long a drive is given to say whether it takes a mount's new credentials.
const ASKED_FOR: Duration = Duration::from_secs(15);

type SecretRebuildLocks = StdMutex<HashMap<(usize, String), Weak<tokio::sync::Mutex<()>>>>;

static SECRET_REBUILD_LOCKS: LazyLock<SecretRebuildLocks> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

async fn acquire_secret_rebuild_lock(
    vfs: &Arc<VfsService>,
    key: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut guard = SECRET_REBUILD_LOCKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let map_key = (Arc::as_ptr(vfs) as usize, key.to_owned());
        if let Some(existing) = guard.get(&map_key).and_then(Weak::upgrade) {
            existing
        } else {
            guard.retain(|_, weak| weak.strong_count() > 0);
            let created = Arc::new(tokio::sync::Mutex::new(()));
            guard.insert(map_key, Arc::downgrade(&created));
            created
        }
    };
    lock.lock_owned().await
}

/// What became of each mount that takes a credential from the secret `key` stands for, built
/// again on its new value (`vfs-semantics.md`, section 15). A mount whose drive refused the
/// new credentials runs on as it was; all the others run on the new driver, a drive that could
/// not be asked included.
async fn rebuilt_on(state: &ApiState, key: &str) -> Vec<SecretMountUpdate> {
    let (Some(store), Some(factory)) = (&state.secret_store, &state.driver_factory) else {
        return Vec::new();
    };
    let _rebuild_guard = acquire_secret_rebuild_lock(&state.vfs, key).await;
    let mounts = match store.list_mounts().await {
        Ok(mounts) => mounts,
        Err(err) => {
            tracing::error!(
                secret = key,
                error = %err,
                "the mounts that take a credential from a saved secret could not be looked for; they run on as they were"
            );
            return Vec::new();
        }
    };
    // Asked all at once: a drive may take its time, and none of them waits for another.
    let again = mounts
        .into_iter()
        .map(|mount| built_again(store, factory.as_ref(), &state.vfs, mount, key));
    future::join_all(again)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// What the drive said of the credentials of a freshly built driver, when it was asked.
enum Answer {
    /// It takes them.
    Takes,
    /// It would not: the mount is left as it was.
    Refused(String),
    /// It could not be asked in time, or not at all. That says nothing of the credentials:
    /// the driver is put in place all the same, and the control plane is told of the outcome
    /// as the drive comes to say it.
    Unchecked(String),
}

/// What the drive's answer, or its silence, says of the credentials.
fn the_answer(answer: Result<VfsResult<()>, tokio::time::error::Elapsed>) -> Answer {
    match answer {
        Ok(Ok(())) => Answer::Takes,
        Ok(Err(VfsError::CredentialExpired(said))) => Answer::Refused(said),
        Ok(Err(err)) => Answer::Unchecked(format!("the drive could not be asked: {err}")),
        Err(_) => Answer::Unchecked("the drive did not answer in time".to_string()),
    }
}

/// Builds the mount again on the new value of the secret `key` stands for and says what became
/// of it, when the mount takes a credential from it: from its saved configuration, or from the
/// password of the proxy it uses. `None` for a mount that takes none from it.
async fn built_again(
    store: &Arc<dyn SecretStore>,
    factory: &dyn DriverFactory,
    vfs: &VfsService,
    mount: PersistedMount,
    key: &str,
) -> Option<SecretMountUpdate> {
    let config: DriverConfig = serde_json::from_slice(&mount.config_json).ok()?;
    let proxy = match mount.proxy_id.as_deref() {
        Some(id) => store.get_proxy(id).await.ok().flatten(),
        None => None,
    };
    if !(config.uses_secret(key) || proxy.is_some_and(|proxy| proxy.uses_secret(key))) {
        return None;
    }
    Some(build_again(store, factory, vfs, &mount, config, key).await)
}

async fn build_again(
    store: &Arc<dyn SecretStore>,
    factory: &dyn DriverFactory,
    vfs: &VfsService,
    mount: &PersistedMount,
    config: DriverConfig,
    key: &str,
) -> SecretMountUpdate {
    let mount_path = match VfsPath::parse(&mount.mount_path) {
        Ok(path) => path,
        Err(err) => return left_as_it_was(mount, key, err.to_string()),
    };
    let Some(expected_generation) = vfs.mount_generation(&mount_path) else {
        return left_as_it_was(mount, key, "mount is no longer active".to_string());
    };

    let tried = async {
        let proxy = resolve_proxy_profile(mount.proxy_id.as_deref(), Some(store.as_ref()))
            .await
            .map_err(|err| err.to_string())?;
        let config = resolve_config_secrets(&config, Some(store.as_ref()))
            .await
            .map_err(|err| err.to_string())?;
        let driver = factory
            .build_with_proxy(&mount.driver_id, &config, proxy.as_ref())
            .map_err(|err| err.to_string())?;

        // The drive is asked whether it takes the new credentials before the driver is put in
        // place of the one that runs.
        let answer = the_answer(tokio::time::timeout(ASKED_FOR, driver.check_credentials()).await);
        Ok::<_, String>((driver, answer))
    }
    .await;
    let (driver, answer) = match tried {
        Ok(built) => built,
        Err(reason) => return left_as_it_was(mount, key, reason),
    };

    let unchecked = match answer {
        Answer::Takes => None,
        Answer::Unchecked(said) => Some(said),
        Answer::Refused(said) => return left_as_it_was(mount, key, said),
    };
    // What the drive rotates from here on is kept where the old credential came from.
    StoredCredentials::attach(driver.as_ref(), mount_path.as_str(), Some(store));
    match vfs.remount_if_generation(
        mount_path,
        expected_generation,
        driver,
        mount.proxy_id.clone(),
    ) {
        Ok(true) => {
            tracing::info!(
                mount = %mount.mount_path,
                secret = key,
                unchecked = unchecked.as_deref().unwrap_or_default(),
                "the mount was built again on the new value of a secret"
            );
            SecretMountUpdate {
                mount_path: mount.mount_path.clone(),
                rebuilt: true,
                reason: unchecked,
            }
        }
        Ok(false) => left_as_it_was(mount, key, "mount changed while rebuilding".to_string()),
        Err(err) => left_as_it_was(mount, key, err.to_string()),
    }
}

/// Says the mount was left as it was, in the log and to the caller.
fn left_as_it_was(mount: &PersistedMount, key: &str, reason: String) -> SecretMountUpdate {
    tracing::warn!(
        mount = %mount.mount_path,
        secret = key,
        reason = %reason,
        "a mount that takes a credential from a saved secret runs on as it was"
    );
    SecretMountUpdate {
        mount_path: mount.mount_path.clone(),
        rebuilt: false,
        reason: Some(reason),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/secrets/{key}",
    params(
        ("key" = String, Path, description = "Secret key identifier")
    ),
    responses(
        (status = 204, description = "Secret deleted"),
        (status = 400, description = "Invalid secret key", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 404, description = "Secret not found", body = ApiError),
        (status = 501, description = "Server secret store is not configured", body = ApiError)
    )
)]
async fn delete_secret(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Path(key): Path<String>,
) -> Response {
    if let Err(err) = validate_secret_key(&key) {
        return api_error_response(&err);
    }
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret store is not enabled on this server".to_string(),
        ));
    };

    match store.delete_secret(key.trim()).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error_response(&VfsError::NotFound(format!("secret not found: {key}"))),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/proxies",
    responses(
        (status = 200, description = "List global proxy profiles (passwords redacted)", body = ProxyListResponse),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 501, description = "Server secret/proxy store is not configured", body = ApiError)
    )
)]
async fn list_proxies(_auth: RequireAuth, State(state): State<ApiState>) -> Response {
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret/proxy store is not enabled on this server".to_string(),
        ));
    };
    match store.list_proxies().await {
        Ok(proxies) => Json(ProxyListResponse {
            database_kind: store.database_kind(),
            proxies,
        })
        .into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/proxies/{id}",
    params(
        ("id" = String, Path, description = "Global proxy profile identifier")
    ),
    request_body = PutProxyRequest,
    responses(
        (status = 200, description = "Proxy profile encrypted and saved", body = ProxySummary),
        (status = 400, description = "Invalid proxy id, host, or port", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 501, description = "Server secret/proxy store is not configured", body = ApiError)
    )
)]
async fn put_proxy(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Json(req): Json<PutProxyRequest>,
) -> Response {
    if let Err(err) = validate_secret_key(&id) {
        return api_error_response(&err);
    }
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret/proxy store is not enabled on this server".to_string(),
        ));
    };

    let trimmed_id = id.trim().to_string();
    let supplied_password = req
        .password
        .filter(|p| !p.expose_secret().trim().is_empty());
    let password = match (supplied_password, req.keep_existing_password) {
        (Some(p), _) => Some(p),
        (None, true) => match store.get_proxy(&trimmed_id).await {
            Ok(existing) => existing.and_then(|e| e.password),
            Err(err) => return api_error_response(&err),
        },
        (None, false) => None,
    };

    let profile = ProxyProfile {
        id: trimmed_id,
        name: req.name,
        protocol: req.protocol,
        host: req.host,
        port: req.port,
        username: req
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        password,
        no_proxy: req
            .no_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        description: req
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        updated_at_ms: 0,
    };

    match store.put_proxy(&profile).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/proxies/{id}",
    params(
        ("id" = String, Path, description = "Global proxy profile identifier")
    ),
    responses(
        (status = 204, description = "Proxy profile deleted"),
        (status = 400, description = "Invalid proxy identifier", body = ApiError),
        (status = 401, description = "Missing or invalid Bearer token", body = ApiError),
        (status = 404, description = "Proxy profile not found", body = ApiError),
        (status = 409, description = "Proxy profile is currently in use by an active mount", body = ApiError),
        (status = 501, description = "Server secret/proxy store is not configured", body = ApiError)
    )
)]
async fn delete_proxy(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Response {
    if let Err(err) = validate_secret_key(&id) {
        return api_error_response(&err);
    }
    let Some(store) = &state.secret_store else {
        return api_error_response(&VfsError::Unsupported(
            "secret/proxy store is not enabled on this server".to_string(),
        ));
    };

    let trimmed_id = id.trim();
    if let Some(mount) = state
        .vfs
        .mounts()
        .into_iter()
        .find(|m| m.proxy_id.as_deref() == Some(trimmed_id))
    {
        return api_error_response(&VfsError::AlreadyExists(format!(
            "proxy '{trimmed_id}' is currently in use by mount '{}'",
            mount.mount_path
        )));
    }

    match store.delete_proxy(trimmed_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => api_error_response(&VfsError::NotFound(format!("proxy not found: {id}"))),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/fs/list",
    params(ListEntriesQuery),
    responses(
        (status = 200, description = "Directory listing at virtual path (served from the VFS metadata cache unless `refresh=true`)", body = ListEntriesResponse),
        (status = 400, description = "Invalid virtual path", body = ApiError),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
        (status = 404, description = "Path not found", body = ApiError)
    )
)]
async fn list_fs_entries(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Query(query): Query<ListEntriesQuery>,
) -> Response {
    let raw_path = query.path.unwrap_or_else(|| "/".to_string());
    let vfs_path = match VfsPath::parse(&raw_path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };

    match state
        .vfs
        .list_with(&vfs_path, cache_mode(query.refresh))
        .await
    {
        Ok(entries) => Json(ListEntriesResponse {
            path: vfs_path.as_str().to_string(),
            entries,
        })
        .into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/fs/stat",
    params(ListEntriesQuery),
    responses(
        (status = 200, description = "Metadata for virtual path (served from the VFS metadata cache unless `refresh=true`)", body = EntryMeta),
        (status = 400, description = "Invalid virtual path", body = ApiError),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
        (status = 404, description = "Path not found", body = ApiError)
    )
)]
async fn stat_fs_entry(
    _auth: RequireAuth,
    State(state): State<ApiState>,
    Query(query): Query<ListEntriesQuery>,
) -> Response {
    let raw_path = query.path.unwrap_or_else(|| "/".to_string());
    let vfs_path = match VfsPath::parse(&raw_path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };

    match state
        .vfs
        .stat_with(&vfs_path, cache_mode(query.refresh))
        .await
    {
        Ok(meta) => Json(meta).into_response(),
        Err(err) => api_error_response(&err),
    }
}

/// Maps the `refresh` query flag onto the VFS cache mode.
fn cache_mode(refresh: Option<bool>) -> CacheMode {
    if refresh.unwrap_or(false) {
        CacheMode::Bypass
    } else {
        CacheMode::Use
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/openapi.json",
    responses(
        (status = 200, description = "OpenAPI 3.1 JSON contract"),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
    )
)]
async fn get_openapi_json(
    _auth: RequireAuth,
    State(_state): State<ApiState>,
) -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

#[utoipa::path(
    get,
    path = "/api/v1/metrics/stream",
    responses(
        (status = 200, description = "Server-Sent Events stream. A `metrics` event carries a MetricsSnapshot every five seconds. A `credential` event's data is a CredentialEvent, for a mount whose credentials changed state: every mount is told once when the stream opens, then whenever it changes, and with no credentials when it is gone (`vfs-semantics.md`, section 15).", content_type = "text/event-stream", body = MetricsSnapshot),
        (status = 401, description = "Missing or invalid credentials", body = ApiError),
    )
)]
async fn stream_metrics(
    _auth: RequireAuth,
    State(state): State<ApiState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // Every mount's credentials are told at once, then whenever they change, each time before
    // the snapshot that saw them.
    let told = credentials_of(&state.vfs);
    let opening_events: Vec<Event> = told
        .iter()
        .filter_map(|(path, _, credential)| credential_event((path.clone(), credential.clone())))
        .chain(std::iter::once(metrics_event(&state)))
        .collect();
    let ongoing = stream::unfold((state, told), |(state, mut told)| async move {
        tokio::time::sleep(METRICS_EVERY).await;
        let now = credentials_of(&state.vfs);
        let mut events: Vec<Event> = until_told(&told, &now)
            .into_iter()
            .filter_map(credential_event)
            .collect();
        told = now;
        events.push(metrics_event(&state));
        Some((events, (state, told)))
    })
    .flat_map(stream::iter);

    Sse::new(stream::iter(opening_events).chain(ongoing).map(Ok)).keep_alive(KeepAlive::default())
}

/// How often the metrics stream takes a snapshot, and looks at the credentials.
const METRICS_EVERY: Duration = Duration::from_secs(5);

/// What a mount's drive said of its credentials paired with the mount generation (`None` status
/// when the mount's drive is given no credentials).
type Credentials = Vec<(String, u64, Option<CredentialStatus>)>;

/// What each mount's drive said of its credentials, in mount order.
fn credentials_of(vfs: &VfsService) -> Credentials {
    vfs.mount_snapshots()
        .into_iter()
        .map(|(info, generation)| (info.mount_path, generation, info.credential))
        .collect()
}

/// What has to be told for `told` to be true of `now`: every mount whose credentials or mount
/// generation changed, new ones included, and every mount that is gone, told without any.
fn until_told(told: &Credentials, now: &Credentials) -> Vec<(String, Option<CredentialStatus>)> {
    let mut to_tell = Vec::new();
    for (path, generation, credential) in now {
        if told.iter().any(|(told_path, told_gen, told_cred)| {
            told_path == path && told_gen == generation && told_cred == credential
        }) {
            continue;
        }
        to_tell.push((path.clone(), credential.clone()));
    }
    for (path, _, _) in told {
        if !now.iter().any(|(now_path, _, _)| now_path == path) {
            to_tell.push((path.clone(), None));
        }
    }
    to_tell
}

fn credential_event((mount_path, credential): (String, Option<CredentialStatus>)) -> Option<Event> {
    let payload = serde_json::to_string(&CredentialEvent {
        mount_path,
        credential,
    })
    .ok()?;
    Some(Event::default().event("credential").data(payload))
}

fn metrics_event(state: &ApiState) -> Event {
    let payload = serde_json::to_string(&snapshot_for(&state.vfs, &state.system))
        .unwrap_or_else(|_| "{}".to_string());
    Event::default().event("metrics").data(payload)
}

/// Resolves any `secret://<key>` references inside `config` via `store`.
pub async fn resolve_config_secrets(
    config: &DriverConfig,
    store: Option<&dyn SecretStore>,
) -> VfsResult<DriverConfig> {
    config
        .resolve_secrets_with(|key| async move {
            let Some(store) = store else {
                return Err(VfsError::Unsupported(format!(
                    "cannot resolve 'secret://{key}' without a server secret store"
                )));
            };
            let bytes = store
                .get_secret(&key)
                .await?
                .ok_or_else(|| VfsError::NotFound(format!("secret not found: {key}")))?;
            String::from_utf8(bytes)
                .map_err(|_| VfsError::Internal(format!("secret '{key}' is not valid UTF-8")))
        })
        .await
}

/// Extractor rejecting requests that did not authenticate (`vfs-semantics.md`, section 9).
struct RequireAuth;

impl FromRequestParts<ApiState> for RequireAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        state
            .auth()
            .authorize(&parts.headers)
            .map_err(|_| unauthenticated())?;
        Ok(Self)
    }
}

/// `401` carrying the challenge API clients expect next to the JSON error body.
fn unauthenticated() -> Response {
    let mut response = api_error_response(&VfsError::AuthExpired(Unauthenticated.to_string()));
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, www_authenticate());
    response
}

async fn resolve_secret_key(
    trimmed_key: &str,
    store: Option<&dyn SecretStore>,
) -> VfsResult<String> {
    let Some(store) = store else {
        return Err(VfsError::Unsupported(format!(
            "cannot resolve 'secret://{trimmed_key}' without a server secret store"
        )));
    };
    let bytes = store
        .get_secret(trimmed_key)
        .await?
        .ok_or_else(|| VfsError::NotFound(format!("secret not found: {trimmed_key}")))?;
    String::from_utf8(bytes)
        .map_err(|_| VfsError::Internal(format!("secret '{trimmed_key}' is not valid UTF-8")))
}

/// Resolves an optional `proxy_id` from `store` and expands any `secret://<key>` password reference.
pub async fn resolve_proxy_profile(
    proxy_id: Option<&str>,
    store: Option<&dyn SecretStore>,
) -> VfsResult<Option<ProxyProfile>> {
    let Some(raw_id) = proxy_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(store) = store else {
        return Err(VfsError::Unsupported(
            "proxy store is not enabled on this server (cannot bind proxy_id with --no-db)"
                .to_string(),
        ));
    };
    let profile = store
        .get_proxy(raw_id)
        .await?
        .ok_or_else(|| VfsError::NotFound(format!("proxy not found: {raw_id}")))?;
    profile
        .resolve_secrets_with(|key| async move { resolve_secret_key(&key, Some(store)).await })
        .await
        .map(Some)
}

/// Says a request failed without saying where it was sent: the request library's own text
/// names the address, and a Baidu token exchange puts the credential in it.
fn request_failed(what: impl fmt::Display, err: reqwest::Error) -> VfsError {
    VfsError::Backend(format!("{what}: {}", request_failure(err)))
}

/// The request library's account of a failed request and of each error behind it, without the
/// address of the request.
fn request_failure(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut text = String::new();
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(current) = cause {
        if !text.is_empty() {
            text.push_str(": ");
        }
        text.push_str(&current.to_string());
        cause = current.source();
    }
    text
}

fn build_api_http_client(
    proxy: Option<&ProxyProfile>,
    timeout: Duration,
) -> VfsResult<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(profile) = proxy {
        profile.validate()?;
        let mut req_proxy = reqwest::Proxy::all(profile.endpoint()).map_err(|err| {
            VfsError::InvalidPath(format!("invalid proxy '{}': {err}", profile.id))
        })?;
        if let Some(username) = profile
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let password = profile
                .password
                .as_ref()
                .map(|p| p.expose_secret())
                .unwrap_or("");
            req_proxy = req_proxy.basic_auth(username, password);
        }
        if let Some(no_proxy) = profile
            .no_proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req_proxy = req_proxy.no_proxy(reqwest::NoProxy::from_string(no_proxy));
        }
        builder = builder.proxy(req_proxy);
    }
    builder
        .build()
        .map_err(|err| VfsError::Internal(format!("failed to build HTTP client: {err}")))
}

async fn resolve_secret_or_literal(
    secret: &SecretString,
    store: Option<&dyn SecretStore>,
) -> VfsResult<String> {
    let raw = secret.expose_secret();
    let Some(key) = raw.strip_prefix("secret://") else {
        return Ok(raw.to_string());
    };
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(VfsError::InvalidPath(
            "empty secret reference 'secret://'".to_string(),
        ));
    }
    resolve_secret_key(trimmed, store).await
}

fn validate_google_token_uri(raw: Option<&str>) -> VfsResult<String> {
    validate_oauth_token_uri(
        raw,
        "https://oauth2.googleapis.com/token",
        "不允许的 Google token_uri 地址",
    )
}

fn validate_baidu_token_uri(raw: Option<&str>) -> VfsResult<String> {
    validate_oauth_token_uri(
        raw,
        "https://openapi.baidu.com/oauth/2.0/token",
        "不允许的百度 token_uri 地址",
    )
}

fn validate_oauth_token_uri(
    raw: Option<&str>,
    default_uri: &str,
    err_prefix: &str,
) -> VfsResult<String> {
    let uri = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_uri);
    if uri == default_uri {
        return Ok(uri.to_string());
    }
    #[cfg(test)]
    if let Some(rest) = uri.strip_prefix("http://127.0.0.1:") {
        let (port, _) = rest.split_once('/').unwrap_or((rest, ""));
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            return Ok(uri.to_string());
        }
    }
    Err(VfsError::InvalidPath(format!("{err_prefix}: {uri}")))
}

fn validate_secret_key(key: &str) -> VfsResult<()> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(VfsError::InvalidPath(format!("invalid secret key: {key}")));
    }
    Ok(())
}

fn snapshot_for(vfs: &VfsService, system: &SystemMonitor) -> MetricsSnapshot {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    MetricsSnapshot {
        timestamp_ms,
        active_mounts: vfs.mounts().len(),
        cache_entry_count: vfs.cache_entry_count(),
        block_cache: vfs.block_cache_stats(),
        resources: system.usage(),
    }
}

fn api_error_response(err: &VfsError) -> Response {
    let status =
        StatusCode::from_u16(err.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(err.to_api_error(None))).into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::{LazyLock, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use x_disk_core::{derive_master_key, SqlSecretStore, StorageDriver};
    use x_disk_spec::{builtin_driver_schema_descriptors, CredentialState, ReadRange};

    use super::*;

    struct StubEmptyDriver(String);

    #[async_trait]
    impl StorageDriver for StubEmptyDriver {
        fn driver_id(&self) -> &str {
            &self.0
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Memory
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            if path.is_root() {
                return Ok(EntryMeta {
                    path: "/".to_string(),
                    name: "/".to_string(),
                    kind: EntryKind::Directory,
                    size: 0,
                    etag: None,
                    mime_type: None,
                    modified_at_ms: None,
                });
            }
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            Ok(vec![])
        }

        async fn read_range(&self, path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn write(&self, path: &VfsPath, _data: Bytes) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }
    }

    struct CapturingStubFactory {
        seen_s3_secrets: Mutex<Vec<String>>,
        seen_proxies: Mutex<Vec<Option<String>>>,
    }

    impl CapturingStubFactory {
        fn new() -> Self {
            Self {
                seen_s3_secrets: Mutex::new(Vec::new()),
                seen_proxies: Mutex::new(Vec::new()),
            }
        }
    }

    impl DriverFactory for CapturingStubFactory {
        fn build(
            &self,
            driver_id: &str,
            config: &DriverConfig,
        ) -> VfsResult<Arc<dyn StorageDriver>> {
            self.build_with_proxy(driver_id, config, None)
        }

        fn build_with_proxy(
            &self,
            driver_id: &str,
            config: &DriverConfig,
            proxy: Option<&ProxyProfile>,
        ) -> VfsResult<Arc<dyn StorageDriver>> {
            self.seen_proxies
                .lock()
                .unwrap()
                .push(proxy.map(|p| p.id.clone()));
            if let DriverConfig::S3(s3) = config {
                self.seen_s3_secrets
                    .lock()
                    .unwrap()
                    .push(s3.secret_access_key.expose_secret().to_string());
            }
            Ok(Arc::new(StubEmptyDriver(driver_id.to_string())))
        }
    }

    #[tokio::test]
    async fn control_plane_secrets_auth_dynamic_mounts_and_openapi_export() {
        let store = Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("api-test-master-key"))
                .await
                .expect("connect sqlite memory"),
        );
        let factory = Arc::new(CapturingStubFactory::new());
        let state = ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::clone(&factory) as Arc<dyn DriverFactory>),
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new("test-token")),
            local_mount: None,
        };
        let app = api_router(state);

        // Health is public and reports database_kind
        let health_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health_res.status(), StatusCode::OK);
        let health_body = health_res.into_body().collect().await.unwrap().to_bytes();
        let health: HealthResponse = serde_json::from_slice(&health_body).unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.database_kind, Some(DatabaseKind::Sqlite));

        // Protected endpoints reject missing or wrong Bearer token with 401
        let unauth_secrets = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/secrets")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_secrets.status(), StatusCode::UNAUTHORIZED);

        let wrong_auth_mount = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/mounts")
                    .header(header::AUTHORIZATION, "Bearer wrong-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_auth_mount.status(), StatusCode::UNAUTHORIZED);

        // PUT /api/v1/secrets/r2-secret
        let put_secret_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/secrets/r2-secret")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "value": "actual-r2-secret-key",
                            "description": "R2 secret"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_secret_res.status(), StatusCode::OK);

        // GET /api/v1/secrets never returns raw secret value
        let list_secrets_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/secrets")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_secrets_res.status(), StatusCode::OK);
        let list_secrets_body = list_secrets_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let list_secrets_text = String::from_utf8(list_secrets_body.to_vec()).unwrap();
        assert!(list_secrets_text.contains("r2-secret"));
        assert!(!list_secrets_text.contains("actual-r2-secret-key"));

        // POST /api/v1/mounts referencing secret://r2-secret resolves secret before factory.build
        let mount_body = serde_json::json!({
            "mount_path": "/r2",
            "driver_id": "r2-1",
            "config": {
                "kind": "s3",
                "endpoint": "https://r2.example.com",
                "bucket": "test",
                "region": "auto",
                "access_key_id": "ak-test",
                "secret_access_key": "secret://r2-secret",
                "enable_direct_link": false
            }
        });
        let post_mount_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/mounts")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(mount_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_mount_res.status(), StatusCode::CREATED);
        assert_eq!(
            factory.seen_s3_secrets.lock().unwrap().as_slice(),
            &["actual-r2-secret-key".to_string()]
        );
        assert_eq!(store.list_mounts().await.unwrap().len(), 1);

        // GET /api/v1/fs/stat on /r2
        let stat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/fs/stat?path=/r2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stat_res.status(), StatusCode::OK);

        // DELETE /api/v1/mounts removes from both VFS and persisted DB
        let del_mount_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/mounts?path=/r2")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_mount_res.status(), StatusCode::NO_CONTENT);
        assert!(store.list_mounts().await.unwrap().is_empty());

        // DELETE /api/v1/secrets/r2-secret
        let del_secret_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/secrets/r2-secret")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_secret_res.status(), StatusCode::NO_CONTENT);

        // OpenAPI JSON + YAML export + Driver schemas endpoint
        let schemas_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/drivers/schemas")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(schemas_res.status(), StatusCode::OK);
        let schemas_body = schemas_res.into_body().collect().await.unwrap().to_bytes();
        let schemas_val: serde_json::Value = serde_json::from_slice(&schemas_body).unwrap();
        let drivers = schemas_val["drivers"].as_array().unwrap();
        assert_eq!(drivers.len(), 6);
        assert!(drivers.iter().any(|d| d["kind"] == "baidu"
            && d["setup_guide"].is_object()
            && d["oauth_flow"].is_object()));
        assert!(drivers
            .iter()
            .any(|d| d["kind"] == "quark" && d["setup_guide"].is_object()));

        let openapi_res = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/openapi.json")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(openapi_res.status(), StatusCode::OK);

        let yaml = export_openapi_yaml().expect("openapi yaml export");
        assert!(yaml.contains("/api/v1/secrets"));
        assert!(yaml.contains("/api/v1/mounts"));
        assert!(yaml.contains("/api/v1/drivers/g_drive/parse-oauth-json"));
        assert!(yaml.contains("/api/v1/drivers/g_drive/exchange-code"));
        assert!(yaml.contains("/api/v1/drivers/baidu/exchange-code"));
    }

    #[tokio::test]
    async fn gdrive_oauth_parse_and_exchange_code_endpoints() {
        use axum::routing::post as axum_post;
        use tokio::net::TcpListener;

        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: Some(SecretString::new("test-token")),
            local_mount: None,
        });

        // 1. Parse installed client JSON -> returns fields + auth_url
        let installed = serde_json::json!({
            "installed": {
                "client_id": "client-123.apps.googleusercontent.com",
                "client_secret": "GOCSPX-secret",
                "redirect_uris": ["http://localhost"]
            }
        });
        let parse_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/g_drive/parse-oauth-json")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "raw_json": installed.to_string() }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(parse_res.status(), StatusCode::OK);
        let parse_body = parse_res.into_body().collect().await.unwrap().to_bytes();
        let parsed: ParseCredentialFileResponse = serde_json::from_slice(&parse_body).unwrap();
        assert_eq!(parsed.detected_format, "google_installed_client");
        assert_eq!(
            parsed.fields.get("client_id").map(String::as_str),
            Some("client-123.apps.googleusercontent.com")
        );
        assert!(parsed.auth_url.is_some());

        // 2. Service account JSON rejected with 400
        let sa_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/g_drive/parse-oauth-json")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "raw_json": r#"{"type":"service_account","project_id":"p1"}"#
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sa_res.status(), StatusCode::BAD_REQUEST);

        // 3. exchange-code requires auth
        let unauth_ex = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/g_drive/exchange-code")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "client_id": "cid",
                            "client_secret": "csec",
                            "code": "auth-code"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_ex.status(), StatusCode::UNAUTHORIZED);

        // 4. SSRF check rejects non-Google external token_uri
        let bad_uri_ex = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/g_drive/exchange-code")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "client_id": "cid",
                            "client_secret": "csec",
                            "code": "auth-code",
                            "token_uri": "https://evil.example.com/token"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_uri_ex.status(), StatusCode::BAD_REQUEST);

        // 5. Mock loopback Google OAuth token endpoint exchange
        let mock_router = Router::new().route(
            "/token",
            axum_post(|| async {
                Json(serde_json::json!({
                    "access_token": "ya29.mock",
                    "refresh_token": "1//exchanged-refresh-token",
                    "expires_in": 3600,
                    "scope": "https://www.googleapis.com/auth/drive",
                    "token_type": "Bearer"
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        let ok_ex = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/g_drive/exchange-code")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "client_id": "cid",
                            "client_secret": "csec",
                            "code": "auth-code",
                            "redirect_uri": "http://localhost",
                            "token_uri": format!("http://{addr}/token")
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_ex.status(), StatusCode::OK);
        let ok_body = ok_ex.into_body().collect().await.unwrap().to_bytes();
        let exchanged: ExchangeGoogleOAuthCodeResponse = serde_json::from_slice(&ok_body).unwrap();
        assert_eq!(exchanged.refresh_token, "1//exchanged-refresh-token");
        assert_eq!(
            exchanged.fields.get("refresh_token").map(String::as_str),
            Some("1//exchanged-refresh-token")
        );
    }

    #[tokio::test]
    async fn baidu_oauth_exchange_code_endpoint() {
        use axum::routing::get as axum_get;
        use tokio::net::TcpListener;

        let store = Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("baidu-oauth-test-key"))
                .await
                .unwrap(),
        );
        store
            .put_secret("baidu-sk", b"resolved-baidu-secret", None)
            .await
            .unwrap();

        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new("test-token")),
            local_mount: None,
        });

        // 1. Requires auth
        let unauth_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/baidu/exchange-code")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "app_key": "baidu-ak",
                            "secret_key": "secret://baidu-sk",
                            "code": "auth-code"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED);

        // 2. SSRF rejection for disallowed token_uri
        let bad_uri_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/baidu/exchange-code")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "app_key": "baidu-ak",
                            "secret_key": "secret://baidu-sk",
                            "code": "auth-code",
                            "token_uri": "https://evil.example.com/oauth/token"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_uri_res.status(), StatusCode::BAD_REQUEST);

        // 3. Mock loopback Baidu OAuth endpoint (success + OAuth error)
        let mock_router = Router::new().route(
            "/oauth/2.0/token",
            axum_get(
                |Query(params): Query<std::collections::HashMap<String, String>>| async move {
                    if params.get("code").map(String::as_str) == Some("bad-code") {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({
                                "error": "invalid_grant",
                                "error_description": "invalid authorization code"
                            })),
                        );
                    }
                    assert_eq!(
                        params.get("grant_type").map(String::as_str),
                        Some("authorization_code")
                    );
                    assert_eq!(
                        params.get("client_id").map(String::as_str),
                        Some("baidu-ak")
                    );
                    assert_eq!(
                        params.get("client_secret").map(String::as_str),
                        Some("resolved-baidu-secret")
                    );
                    assert_eq!(params.get("redirect_uri").map(String::as_str), Some("oob"));
                    assert_eq!(params.get("code").map(String::as_str), Some("good-code"));
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": "baidu.mock.access",
                            "refresh_token": "baidu.mock.refresh",
                            "expires_in": 2592000,
                            "scope": "basic netdisk"
                        })),
                    )
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        let ok_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/baidu/exchange-code")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "app_key": "baidu-ak",
                            "secret_key": "secret://baidu-sk",
                            "code": "good-code",
                            "token_uri": format!("http://{addr}/oauth/2.0/token")
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_res.status(), StatusCode::OK);
        let ok_body = ok_res.into_body().collect().await.unwrap().to_bytes();
        let exchanged: ExchangeBaiduOAuthCodeResponse = serde_json::from_slice(&ok_body).unwrap();
        assert_eq!(exchanged.refresh_token, "baidu.mock.refresh");
        assert_eq!(
            exchanged.fields.get("refresh_token").map(String::as_str),
            Some("baidu.mock.refresh")
        );
        assert_eq!(exchanged.expires_in, Some(2_592_000));

        // 4. Upstream OAuth error propagates as 502 with helpful message
        let err_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/drivers/baidu/exchange-code")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "app_key": "baidu-ak",
                            "secret_key": "secret://baidu-sk",
                            "code": "bad-code",
                            "token_uri": format!("http://{addr}/oauth/2.0/token")
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_res.status(), StatusCode::BAD_GATEWAY);
    }

    /// The log of this test binary, from the moment a test starts listening to it. A listener
    /// for one thread alone loses what it is told while other threads log without one.
    static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    /// Feeds the log of this test binary.
    struct Log;

    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            LOG.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
        type Writer = Log;

        fn make_writer(&'a self) -> Self::Writer {
            Log
        }
    }

    #[tokio::test]
    async fn requests_are_logged_without_their_credentials() {
        use base64::Engine as _;

        const SECRET: &str = "SENTINEL-7f3a";
        // The log listens for the rest of this test binary, spans included.
        let _ = tracing_subscriber::fmt()
            .with_writer(Log)
            .with_max_level(tracing::Level::DEBUG)
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
            .with_ansi(false)
            .try_init();
        let heard_from = LOG.lock().unwrap().len();

        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: Some(SecretString::new(format!("{SECRET}-TOKEN"))),
            local_mount: None,
        });

        // Every way there is to present the credential, and a wrong one.
        let bearer = format!("Bearer {SECRET}-TOKEN");
        let basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("user:{SECRET}-TOKEN"))
        );
        let cookie = format!("x_disk_session={SECRET}-COOKIE");
        let wrong = format!("Bearer {SECRET}-WRONG");
        let requests = [
            ("GET", "/api/v1/health", bearer.as_str(), None),
            ("GET", "/api/v1/fs/list?path=/", basic.as_str(), None),
            (
                "GET",
                "/api/v1/mounts",
                cookie.as_str(),
                Some(cookie.clone()),
            ),
            ("GET", "/api/v1/mounts", wrong.as_str(), None),
        ];
        for (method, uri, authorization, cookie_header) in requests {
            let mut request = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, authorization);
            if let Some(cookie) = cookie_header {
                request = request.header(header::COOKIE, cookie);
            }
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            eprintln!("{method} {uri} -> {}", response.status());
        }
        // The credential in a body, which the log never sees either.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "token": format!("{SECRET}-WRONG") }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let text = String::from_utf8_lossy(&LOG.lock().unwrap()[heard_from..]).into_owned();
        assert!(
            text.contains("/api/v1/health") && text.contains("control_plane_request"),
            "nothing was captured: {text}"
        );
        assert!(!text.contains(SECRET), "{text}");
    }

    #[tokio::test]
    async fn token_exchange_failures_do_not_carry_credentials() {
        const SECRET: &str = "SENTINEL-7f3a";

        // A port nothing listens on: the exchange fails on the way out.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: Some(SecretString::new("test-token")),
            local_mount: None,
        });

        // Baidu takes the credential in the address, Google in the body.
        let exchanges = [
            (
                "/api/v1/drivers/baidu/exchange-code",
                serde_json::json!({
                    "app_key": format!("{SECRET}-APP"),
                    "secret_key": format!("{SECRET}-SECRET"),
                    "code": format!("{SECRET}-CODE"),
                    "token_uri": format!("http://{addr}/oauth/2.0/token")
                }),
            ),
            (
                "/api/v1/drivers/g_drive/exchange-code",
                serde_json::json!({
                    "client_id": format!("{SECRET}-CLIENT"),
                    "client_secret": format!("{SECRET}-SECRET"),
                    "code": format!("{SECRET}-CODE"),
                    "token_uri": format!("http://{addr}/token")
                }),
            ),
        ];
        for (path, body) in exchanges {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header(header::AUTHORIZATION, "Bearer test-token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let error: ApiError = serde_json::from_slice(&bytes).unwrap();
            eprintln!("{path}: {}", error.message);
            assert_eq!(error.code, "VFS_BACKEND_ERROR");
            assert!(!error.message.contains(SECRET), "{path}: {}", error.message);
            assert!(
                !error.message.contains(&addr.to_string()),
                "{path}: {}",
                error.message
            );
        }
    }

    #[tokio::test]
    async fn proxy_profiles_crud_mount_binding_and_in_use_conflict() {
        let store = Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("proxy-api-test-key"))
                .await
                .unwrap(),
        );
        let factory = Arc::new(CapturingStubFactory::new());
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::clone(&factory) as Arc<dyn DriverFactory>),
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new("test-token")),
            local_mount: None,
        });

        // 1. PUT /api/v1/proxies/hk-socks
        let put_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/proxies/hk-socks")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": "HK SOCKS5h",
                            "protocol": "socks5h",
                            "host": "127.0.0.1",
                            "port": 1080,
                            "username": "alice",
                            "password": "proxy-secret-value",
                            "no_proxy": "localhost"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_res.status(), StatusCode::OK);
        let put_body = put_res.into_body().collect().await.unwrap().to_bytes();
        let put_text = String::from_utf8_lossy(&put_body);
        assert!(!put_text.contains("proxy-secret-value"));
        let summary: ProxySummary = serde_json::from_slice(&put_body).unwrap();
        assert!(summary.has_password);
        assert_eq!(summary.endpoint, "socks5h://127.0.0.1:1080");

        // 2. PUT with keep_existing_password=true and no password keeps stored password
        let update_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/proxies/hk-socks")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": "HK SOCKS5h Updated",
                            "protocol": "socks5h",
                            "host": "127.0.0.1",
                            "port": 1080,
                            "username": "alice",
                            "keep_existing_password": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(update_res.status(), StatusCode::OK);
        let updated_summary: ProxySummary =
            serde_json::from_slice(&update_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert!(updated_summary.has_password);
        assert_eq!(updated_summary.name, "HK SOCKS5h Updated");

        // 3. Create mount referencing proxy_id="hk-socks"
        let mount_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/mounts")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "mount_path": "/gd",
                            "proxy_id": "hk-socks",
                            "config": {
                                "kind": "g_drive",
                                "client_id": "cid",
                                "client_secret": "csec",
                                "refresh_token": "rt"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mount_res.status(), StatusCode::CREATED);
        let mount_info: MountInfo =
            serde_json::from_slice(&mount_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(mount_info.proxy_id.as_deref(), Some("hk-socks"));
        assert_eq!(
            factory.seen_proxies.lock().unwrap().as_slice(),
            &[Some("hk-socks".to_string())]
        );

        // 4. DELETE /api/v1/proxies/hk-socks returns 409 Conflict while mount is active
        let conflict_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/proxies/hk-socks")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict_del.status(), StatusCode::CONFLICT);

        // 5. Unmount /gd then DELETE proxy succeeds with 204
        let del_mount = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/mounts?path=/gd")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_mount.status(), StatusCode::NO_CONTENT);

        let ok_del = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/proxies/hk-socks")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_del.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn cookie_session_login_authenticates_protected_routes_and_logout_clears_cookie() {
        let store = Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("cookie-auth-test-key"))
                .await
                .unwrap(),
        );
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new("secret-api-token-value")),
            local_mount: None,
        });

        // 1. Initial auth status is unauthenticated
        let st_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(st_res.status(), StatusCode::OK);
        let st: AuthStatusResponse =
            serde_json::from_slice(&st_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert!(st.auth_required);
        assert!(!st.authenticated);
        assert_eq!(st.auth_method, None);

        // 2. Wrong token rejected with 401
        let bad_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"wrong-token"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_login.status(), StatusCode::UNAUTHORIZED);

        // 3. Valid token sets HttpOnly SameSite=Lax cookie without leaking raw API token
        let ok_login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"secret-api-token-value"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_login.status(), StatusCode::OK);
        let set_cookie = ok_login
            .headers()
            .get(header::SET_COOKIE)
            .expect("Set-Cookie header")
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.contains("x_disk_session="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Lax"));
        assert!(!set_cookie.contains("secret-api-token-value"));

        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        // 4. Protected endpoints accept the session cookie without Bearer Authorization
        let secrets_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/secrets")
                    .header(header::COOKIE, &cookie_pair)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(secrets_res.status(), StatusCode::OK);

        let proxies_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/proxies")
                    .header(header::COOKIE, &cookie_pair)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(proxies_res.status(), StatusCode::OK);

        let st_cookie_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/status")
                    .header(header::COOKIE, &cookie_pair)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let st_cookie: AuthStatusResponse = serde_json::from_slice(
            &st_cookie_res
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert!(st_cookie.authenticated);
        assert_eq!(st_cookie.auth_method.as_deref(), Some("cookie"));

        // 5. Logout clears session cookie
        let logout_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/logout")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout_res.status(), StatusCode::OK);
        let cleared_cookie = logout_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cleared_cookie.contains("Max-Age=0"));
    }

    #[tokio::test]
    async fn mount_config_snapshot_and_in_place_update_preserves_secrets_and_binds_proxy() {
        let store = Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("remount-test-key"))
                .await
                .unwrap(),
        );
        let factory = Arc::new(CapturingStubFactory::new());
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::clone(&factory) as Arc<dyn DriverFactory>),
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new("test-token")),
            local_mount: None,
        });

        // 1. Create initial Google Drive mount without proxy
        let post_mount = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/mounts")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "mount_path": "/gd",
                            "driver_id": "gd-main",
                            "config": {
                                "kind": "g_drive",
                                "client_id": "cid-123",
                                "client_secret": "raw-client-secret",
                                "refresh_token": "raw-refresh-token",
                                "root_folder_id": "folder-a"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_mount.status(), StatusCode::CREATED);

        // 2. Fetch sanitized config snapshot for pre-filling
        let snap_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mounts/config?path=/gd")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(snap_res.status(), StatusCode::OK);
        let snap_bytes = snap_res.into_body().collect().await.unwrap().to_bytes();
        let snap_text = String::from_utf8_lossy(&snap_bytes);
        assert!(!snap_text.contains("raw-client-secret"));
        assert!(!snap_text.contains("raw-refresh-token"));
        let snap: MountConfigSnapshot = serde_json::from_slice(&snap_bytes).unwrap();
        assert_eq!(snap.mount_path, "/gd");
        assert_eq!(snap.driver_id, "gd-main");
        assert_eq!(snap.config["client_id"], "cid-123");
        assert_eq!(snap.config["root_folder_id"], "folder-a");
        assert_eq!(snap.config["client_secret"], "");
        assert_eq!(snap.config["refresh_token"], "");
        assert_eq!(
            snap.redacted_secret_fields,
            vec!["client_secret".to_string(), "refresh_token".to_string()]
        );

        // 3. Create proxy and PUT /api/v1/mounts leaving secrets empty to preserve them
        let put_proxy = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/proxies/hk-socks")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "name": "HK Proxy",
                            "protocol": "socks5h",
                            "host": "127.0.0.1",
                            "port": 7890
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_proxy.status(), StatusCode::OK);

        let put_mount = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/v1/mounts")
                    .header(header::AUTHORIZATION, "Bearer test-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "mount_path": "/gd",
                            "proxy_id": "hk-socks",
                            "config": {
                                "kind": "g_drive",
                                "client_id": "cid-123",
                                "client_secret": "",
                                "refresh_token": "",
                                "root_folder_id": "folder-b"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_mount.status(), StatusCode::OK);
        let updated: MountInfo =
            serde_json::from_slice(&put_mount.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(updated.proxy_id.as_deref(), Some("hk-socks"));
        assert_eq!(updated.driver_id, "gd-main");
        assert_eq!(
            factory.seen_proxies.lock().unwrap().as_slice(),
            &[None, Some("hk-socks".to_string())]
        );

        // Verify persisted DB stored the preserved secrets + updated root_folder_id & proxy_id
        let persisted = store.list_mounts().await.unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].proxy_id.as_deref(), Some("hk-socks"));
        let persisted_cfg: DriverConfig =
            serde_json::from_slice(&persisted[0].config_json).unwrap();
        match persisted_cfg {
            DriverConfig::GDrive(gd) => {
                assert_eq!(gd.client_secret.expose_secret(), "raw-client-secret");
                assert_eq!(gd.refresh_token.expose_secret(), "raw-refresh-token");
                assert_eq!(gd.root_folder_id.as_deref(), Some("folder-b"));
            }
            _ => panic!("expected g_drive"),
        }
    }

    /// The gateway process these tests run in.
    static SYSTEM: LazyLock<Arc<SystemMonitor>> =
        LazyLock::new(|| SystemMonitor::start(BuildInfo::default()));

    fn guarded_app(token: Option<&str>) -> Router {
        api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: token.map(SecretString::new),
            local_mount: None,
        })
    }

    async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
        let request = headers.iter().fold(
            Request::builder().method(method).uri(uri),
            |request, (name, value)| request.header(*name, *value),
        );
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    fn basic_authorization(user: &str, password: &str) -> String {
        format!(
            "Basic {}",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                format!("{user}:{password}")
            )
        )
    }

    /// Endpoints that used to answer anyone who could reach the port.
    const READ_ONLY_ROUTES: [(&str, &str); 6] = [
        ("GET", "/api/v1/fs/list?path=/"),
        ("GET", "/api/v1/fs/stat?path=/"),
        ("GET", "/api/v1/mounts"),
        ("GET", "/api/v1/drivers/schemas"),
        ("GET", "/api/v1/openapi.json"),
        ("GET", "/api/v1/system/status"),
    ];

    /// A drive that would not take its credentials any more: nothing can be asked of it.
    struct LockedOutDriver;

    fn locked_out<T>() -> VfsResult<T> {
        Err(VfsError::CredentialExpired(
            "baidu errno 110 on list".to_string(),
        ))
    }

    #[async_trait]
    impl StorageDriver for LockedOutDriver {
        fn driver_id(&self) -> &str {
            "locked-out"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Baidu
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn stat(&self, _path: &VfsPath) -> VfsResult<EntryMeta> {
            locked_out()
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            locked_out()
        }

        async fn read_range(&self, _path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            locked_out()
        }

        async fn write(&self, _path: &VfsPath, _data: Bytes) -> VfsResult<EntryMeta> {
            locked_out()
        }

        async fn mkdir(&self, _path: &VfsPath) -> VfsResult<EntryMeta> {
            locked_out()
        }

        async fn delete(&self, _path: &VfsPath) -> VfsResult<()> {
            locked_out()
        }
    }

    #[tokio::test]
    async fn a_drive_that_refused_its_credentials_is_not_the_caller_s_401() {
        let token = "api-token";
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/drive").unwrap(), Arc::new(LockedOutDriver))
            .unwrap();
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs,
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: Some(SecretString::new(token)),
            local_mount: None,
        });
        let uri = "/api/v1/fs/list?path=/drive";
        let shown = format!("Bearer {token}");

        // Without the gateway's token it is the caller's own `401`.
        assert_eq!(send(&app, "GET", uri, &[]).await, StatusCode::UNAUTHORIZED);

        // With it, the drive's refusal has a code of its own, under `502`: a WebDAV client
        // would take a `401` for a login problem, and the console shows it on the mount.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("Authorization", shown)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let error: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(error.code, "VFS_CREDENTIAL_EXPIRED");
        assert_eq!(
            error.message,
            "drive credentials expired: baidu errno 110 on list"
        );
    }

    /// A drive whose word about its credentials can be changed while it is mounted.
    struct Saying(Mutex<Option<CredentialStatus>>);

    #[async_trait]
    impl StorageDriver for Saying {
        fn driver_id(&self) -> &str {
            "saying"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Baidu
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            Ok(vec![])
        }

        async fn read_range(&self, path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn write(&self, path: &VfsPath, _data: Bytes) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        fn credentials(&self) -> Option<CredentialStatus> {
            self.0.lock().unwrap().clone()
        }
    }

    /// The event stream's events as `(event, data)`, with what is not an event left out.
    fn events(body: Body) -> std::pin::Pin<Box<dyn Stream<Item = (String, String)> + Send>> {
        fn told(frame: &str) -> Option<(String, String)> {
            let event = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?
                .to_owned();
            let data = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .collect::<Vec<_>>()
                .join("\n");
            Some((event, data))
        }
        let (held, ready) = (String::new(), std::collections::VecDeque::new());
        Box::pin(stream::unfold(
            (body.into_data_stream(), held, ready),
            |(mut body, mut held, mut ready)| async move {
                loop {
                    // What is held is read to its end before more is asked for: reading ahead
                    // would take the next snapshot before the test has changed anything.
                    while let Some(at) = held.find("\n\n") {
                        let frame = held[..at].to_owned();
                        held = held[at + 2..].to_owned();
                        ready.extend(told(&frame));
                    }
                    if let Some(next) = ready.pop_front() {
                        return Some((next, (body, held, ready)));
                    }
                    match body.next().await {
                        Some(Ok(chunk)) => held.push_str(&String::from_utf8_lossy(&chunk)),
                        _ => return None,
                    }
                }
            },
        ))
    }

    /// A server with a mount whose drive said its credentials were refused, and one that is
    /// given none.
    async fn server_with_a_refused_drive(token: &str) -> (Router, Arc<VfsService>, Arc<Saying>) {
        let vfs = Arc::new(VfsService::new());
        let drive = Arc::new(Saying(Mutex::new(Some(CredentialStatus {
            state: CredentialState::Expired,
            reason: Some("refresh token has been used".to_string()),
            expires_at_ms: None,
        }))));
        vfs.mount(
            VfsPath::parse("/baidu").unwrap(),
            Arc::clone(&drive) as Arc<dyn StorageDriver>,
        )
        .unwrap();
        vfs.mount(
            VfsPath::parse("/local").unwrap(),
            Arc::new(StubEmptyDriver("local".to_string())),
        )
        .unwrap();
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::clone(&vfs),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: Some(SecretString::new(token)),
            local_mount: None,
        });
        (app, vfs, drive)
    }

    #[tokio::test]
    async fn the_mount_listing_tells_what_each_drive_said_of_its_credentials() {
        let token = "api-token";
        let (app, _, _) = server_with_a_refused_drive(token).await;

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mounts")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let shown: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            shown[0]["credential"],
            serde_json::json!({
                "state": "expired",
                "reason": "refresh token has been used"
            })
        );
        // A drive that is given no credentials has nothing to say.
        assert!(shown[1].get("credential").is_none());
        assert_eq!(shown[1]["mount_path"], "/local");
    }

    #[tokio::test(start_paused = true)]
    async fn the_stream_tells_of_each_mount_s_credentials_as_they_come_and_change() {
        let token = "api-token";
        let (app, vfs, drive) = server_with_a_refused_drive(token).await;
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/metrics/stream")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut events = events(response.into_body());

        // Opening: every mount is told once, a drive given no credentials included, then the
        // metrics.
        assert_eq!(
            events.next().await,
            Some((
                "credential".to_owned(),
                r#"{"mount_path":"/baidu","credential":{"state":"expired","reason":"refresh token has been used"}}"#
                    .to_owned()
            ))
        );
        assert_eq!(
            events.next().await,
            Some((
                "credential".to_owned(),
                r#"{"mount_path":"/local"}"#.to_owned()
            ))
        );
        let (event, _) = events.next().await.unwrap();
        assert_eq!(event, "metrics");

        // Nothing changed: only the metrics.
        let (event, _) = events.next().await.unwrap();
        assert_eq!(event, "metrics");

        // The drive's word changed: it is told before the snapshot that saw it.
        *drive.0.lock().unwrap() = Some(CredentialStatus {
            state: CredentialState::Valid,
            reason: None,
            expires_at_ms: Some(1_800_000_000_000),
        });
        assert_eq!(
            events.next().await,
            Some((
                "credential".to_owned(),
                r#"{"mount_path":"/baidu","credential":{"state":"valid","expires_at_ms":1800000000000}}"#
                    .to_owned()
            ))
        );
        let (event, _) = events.next().await.unwrap();
        assert_eq!(event, "metrics");

        // A mount that is gone is told without any credentials.
        vfs.unmount(&VfsPath::parse("/baidu").unwrap()).unwrap();
        assert_eq!(
            events.next().await,
            Some((
                "credential".to_owned(),
                r#"{"mount_path":"/baidu"}"#.to_owned()
            ))
        );
        let (event, _) = events.next().await.unwrap();
        assert_eq!(event, "metrics");
    }

    /// A drive for the tests of what becomes of a mount when a secret is saved. Every driver
    /// is built on the resolved configuration, and says of a credential that starts with
    /// `refused:` that the drive would not take it, and of one that starts with `not asked:`
    /// that the drive could not be asked.
    #[derive(Default)]
    struct Drive {
        /// Each build: the driver asked for, the credential it was built with, and its proxy.
        built: Mutex<Vec<(String, String, Option<String>)>>,
    }

    impl DriverFactory for Drive {
        fn build(
            &self,
            driver_id: &str,
            config: &DriverConfig,
        ) -> VfsResult<Arc<dyn StorageDriver>> {
            self.build_with_proxy(driver_id, config, None)
        }

        fn build_with_proxy(
            &self,
            driver_id: &str,
            config: &DriverConfig,
            proxy: Option<&ProxyProfile>,
        ) -> VfsResult<Arc<dyn StorageDriver>> {
            let DriverConfig::S3(s3) = config else {
                return Err(VfsError::Unsupported(
                    "these tests mount S3 drives only".to_string(),
                ));
            };
            let credential = s3.secret_access_key.expose_secret().to_owned();
            let mut built = self.built.lock().unwrap();
            built.push((
                driver_id.to_owned(),
                credential.clone(),
                proxy.map(|proxy| proxy.id.clone()),
            ));
            // Each build has a name of its own: what the VFS holds says which build it is.
            Ok(Arc::new(Said(
                format!("{driver_id}-{}", built.len()),
                credential,
            )))
        }
    }

    struct Said(String, String);

    #[async_trait]
    impl StorageDriver for Said {
        fn driver_id(&self) -> &str {
            &self.0
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::S3
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            Ok(vec![])
        }

        async fn read_range(&self, path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            Err(VfsError::NotFound(path.to_string()))
        }

        async fn write(&self, path: &VfsPath, _data: Bytes) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn check_credentials(&self) -> VfsResult<()> {
            if let Some(said) = self.1.strip_prefix("refused:") {
                return Err(VfsError::CredentialExpired(said.to_owned()));
            }
            if let Some(said) = self.1.strip_prefix("not asked:") {
                return Err(VfsError::Backend(said.to_owned()));
            }
            Ok(())
        }
    }

    /// A server with a store and the [`Drive`] factory, under `token`.
    async fn server_with_a_drive(token: &str) -> (Router, Arc<VfsService>, Arc<Drive>) {
        let store = Arc::new(
            SqlSecretStore::connect("sqlite::memory:", derive_master_key("api-test-master-key"))
                .await
                .expect("connect sqlite memory"),
        );
        let drive = Arc::new(Drive::default());
        let vfs = Arc::new(VfsService::new());
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::clone(&vfs),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::clone(&drive) as Arc<dyn DriverFactory>),
            secret_store: Some(store),
            api_token: Some(SecretString::new(token)),
            local_mount: None,
        });
        (app, vfs, drive)
    }

    /// What the server answered to a request with a JSON body, as JSON.
    async fn answered(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let shown = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, shown)
    }

    fn s3_config(secret_access_key: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": "s3",
            "endpoint": "https://drive.invalid",
            "bucket": "b",
            "region": "auto",
            "access_key_id": "id",
            "secret_access_key": secret_access_key,
            "prefix": null,
        })
    }

    /// What the drive was asked to build since it had built `seen` drivers.
    fn builds_since(drive: &Drive, seen: usize) -> Vec<(String, String, Option<String>)> {
        drive.built.lock().unwrap()[seen..].to_vec()
    }

    #[tokio::test]
    async fn a_saved_secret_builds_again_the_mounts_that_take_a_credential_from_it() {
        let token = "api-token";
        let (app, vfs, drive) = server_with_a_drive(token).await;
        let saved = |value: &str| serde_json::json!({ "value": value });

        // A secret no mount takes a credential from changes none.
        let (status, shown) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/drive-key",
            token,
            saved("first"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (shown["key"].clone(), shown["mounts"].clone()),
            (serde_json::json!("drive-key"), serde_json::json!([]))
        );

        for (path, credential) in [("/drive", "secret://drive-key"), ("/other", "typed-in")] {
            let (status, _) = answered(
                &app,
                "POST",
                "/api/v1/mounts",
                token,
                serde_json::json!({ "mount_path": path, "config": s3_config(credential) }),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let running: Vec<String> = vfs
            .mounts()
            .iter()
            .map(|mount| mount.driver_id.clone())
            .collect();
        let seen = drive.built.lock().unwrap().len();

        // Saved again: the mount that takes its credential from the secret runs on the new
        // value, and no other mount is touched.
        let (status, shown) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/drive-key",
            token,
            saved("second"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            shown["mounts"],
            serde_json::json!([{ "mount_path": "/drive", "rebuilt": true }])
        );
        assert_eq!(
            builds_since(&drive, seen),
            [("s3-drive-1".to_owned(), "second".to_owned(), None)]
        );
        let mounts: Vec<(String, String)> = vfs
            .mounts()
            .iter()
            .map(|mount| (mount.mount_path.clone(), mount.driver_id.clone()))
            .collect();
        assert_eq!(
            mounts,
            [
                ("/drive".to_owned(), "s3-drive-1-3".to_owned()),
                ("/other".to_owned(), running[1].clone())
            ]
        );
    }

    #[tokio::test]
    async fn a_mount_runs_on_as_it_was_when_its_drive_refuses_the_new_value_of_its_secret() {
        let token = "api-token";
        let (app, vfs, drive) = server_with_a_drive(token).await;
        let (status, _) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/drive-key",
            token,
            serde_json::json!({ "value": "first" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = answered(
            &app,
            "POST",
            "/api/v1/mounts",
            token,
            serde_json::json!({ "mount_path": "/drive", "config": s3_config("secret://drive-key") }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let running = vfs.mounts()[0].driver_id.clone();
        let seen = drive.built.lock().unwrap().len();

        // Refused: the mount keeps the driver it runs on, and the caller is told what the
        // drive said.
        let (_, shown) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/drive-key",
            token,
            serde_json::json!({ "value": "refused:the drive would not take it" }),
        )
        .await;
        assert_eq!(
            shown["mounts"],
            serde_json::json!([{
                "mount_path": "/drive",
                "rebuilt": false,
                "reason": "the drive would not take it",
            }])
        );
        assert_eq!(vfs.mounts()[0].driver_id, running);
        assert_eq!(builds_since(&drive, seen).len(), 1);

        // Not asked: that says nothing of the credentials. The new value is used all the
        // same, and the caller is told that it was not checked.
        let (_, shown) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/drive-key",
            token,
            serde_json::json!({ "value": "not asked:the network is down" }),
        )
        .await;
        assert_eq!(
            shown["mounts"],
            serde_json::json!([{
                "mount_path": "/drive",
                "rebuilt": true,
                "reason": "the drive could not be asked: storage backend error: the network is down",
            }])
        );
        assert_eq!(vfs.mounts()[0].driver_id, "s3-drive-1-3");
    }

    #[tokio::test]
    async fn a_mount_is_built_again_when_the_secret_behind_its_proxy_s_password_is_saved() {
        let token = "api-token";
        let (app, vfs, drive) = server_with_a_drive(token).await;
        let (status, _) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/egress-pw",
            token,
            serde_json::json!({ "value": "first" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = answered(
            &app,
            "PUT",
            "/api/v1/proxies/egress",
            token,
            serde_json::json!({
                "name": "Egress",
                "protocol": "http",
                "host": "127.0.0.1",
                "port": 1080,
                "password": "secret://egress-pw",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = answered(
            &app,
            "POST",
            "/api/v1/mounts",
            token,
            serde_json::json!({
                "mount_path": "/drive",
                "proxy_id": "egress",
                "config": s3_config("typed-in"),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let seen = drive.built.lock().unwrap().len();

        let (status, shown) = answered(
            &app,
            "PUT",
            "/api/v1/secrets/egress-pw",
            token,
            serde_json::json!({ "value": "rotated" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            shown["mounts"],
            serde_json::json!([{ "mount_path": "/drive", "rebuilt": true }])
        );
        assert_eq!(
            builds_since(&drive, seen),
            [(
                "s3-drive-1".to_owned(),
                "typed-in".to_owned(),
                Some("egress".to_owned())
            )]
        );
        assert_eq!(vfs.mounts()[0].proxy_id.as_deref(), Some("egress"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_drive_that_does_not_answer_in_time_does_not_hold_the_new_value_back() {
        let silent = tokio::time::timeout(ASKED_FOR, std::future::pending::<VfsResult<()>>()).await;
        assert!(matches!(
            the_answer(silent),
            Answer::Unchecked(ref said) if said == "the drive did not answer in time"
        ));
    }

    #[tokio::test]
    async fn the_system_status_names_the_build_the_host_and_the_process() {
        let app = guarded_app(None);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/system/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let status: ServerStatus = serde_json::from_slice(&body).unwrap();

        assert_eq!(status.process.pid, std::process::id());
        assert!(status.process.resources.memory_rss_bytes > 0);
        assert!(status.host.cpu_cores > 0 && status.host.memory_total_bytes > 0);
        // The contract is what the OpenAPI document says it is.
        let openapi = ApiDoc::openapi();
        let schemas = openapi.components.unwrap().schemas;
        for named in [
            "ServerStatus",
            "BuildInfo",
            "HostInfo",
            "ProcessInfo",
            "ResourceUsage",
        ] {
            assert!(
                schemas.contains_key(named),
                "{named} is not in the contract"
            );
        }
    }

    #[tokio::test]
    async fn read_only_routes_require_credentials_in_any_supported_form() {
        let app = guarded_app(Some("read-token"));
        let basic = basic_authorization("finder", "read-token");

        for (method, uri) in READ_ONLY_ROUTES {
            let anonymous = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert!(
                anonymous.headers().contains_key(header::WWW_AUTHENTICATE),
                "{uri} must carry a challenge"
            );

            assert_eq!(
                send(&app, method, uri, &[("authorization", "Bearer read-token")]).await,
                StatusCode::OK,
                "bearer: {uri}"
            );
            assert_eq!(
                send(&app, method, uri, &[("authorization", basic.as_str())]).await,
                StatusCode::OK,
                "basic: {uri}"
            );
        }

        // The session cookie the console obtains at login works for the very same routes.
        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"token":"read-token"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let set_cookie = login
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .expect("session cookie")
            .to_string();
        for (method, uri) in READ_ONLY_ROUTES {
            assert_eq!(
                send(&app, method, uri, &[("cookie", set_cookie.as_str())]).await,
                StatusCode::OK,
                "cookie: {uri}"
            );
        }

        // Health, auth status and CORS preflights stay reachable without credentials.
        assert_eq!(
            send(&app, "GET", "/api/v1/health", &[]).await,
            StatusCode::OK
        );
        assert_eq!(
            send(&app, "GET", "/api/v1/auth/status", &[]).await,
            StatusCode::OK
        );
        let preflight = send(
            &app,
            "OPTIONS",
            "/api/v1/fs/list?path=/",
            &[
                ("origin", "https://console.example.org"),
                ("access-control-request-method", "GET"),
            ],
        )
        .await;
        assert_ne!(preflight, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn open_gateway_keeps_read_only_routes_public() {
        let app = guarded_app(None);
        for (method, uri) in READ_ONLY_ROUTES {
            assert_eq!(send(&app, method, uri, &[]).await, StatusCode::OK, "{uri}");
        }
        let status = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/auth/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status: AuthStatusResponse =
            serde_json::from_slice(&status.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            (
                status.auth_required,
                status.authenticated,
                status.auth_method.as_deref()
            ),
            (false, true, Some("none"))
        );
    }

    #[tokio::test]
    async fn auth_status_reports_the_credential_form_used() {
        let app = guarded_app(Some("read-token"));
        let status_of = |headers: &[(&str, &str)]| {
            let app = app.clone();
            let headers: Vec<(String, String)> = headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            async move {
                let request = headers.iter().fold(
                    Request::builder().uri("/api/v1/auth/status"),
                    |request, (name, value)| request.header(name.as_str(), value.as_str()),
                );
                let response = app
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                serde_json::from_slice::<AuthStatusResponse>(
                    &response.into_body().collect().await.unwrap().to_bytes(),
                )
                .unwrap()
                .auth_method
            }
        };

        let basic = basic_authorization("finder", "read-token");
        assert_eq!(status_of(&[]).await, None);
        assert_eq!(
            status_of(&[("authorization", "Bearer read-token")]).await,
            Some("bearer".to_string())
        );
        assert_eq!(
            status_of(&[("authorization", basic.as_str())]).await,
            Some("basic".to_string())
        );
    }

    #[tokio::test]
    async fn every_non_public_operation_in_the_contract_rejects_unauthenticated_requests() {
        /// The only operations `vfs-semantics.md` section 9 allows without credentials.
        const PUBLIC: [(&str, &str); 4] = [
            ("GET", "/api/v1/health"),
            ("GET", "/api/v1/auth/status"),
            ("POST", "/api/v1/auth/login"),
            ("POST", "/api/v1/auth/logout"),
        ];

        let contract = ApiDoc::openapi();
        let schemes: Vec<&String> = contract
            .components
            .as_ref()
            .map(|components| components.security_schemes.keys().collect())
            .expect("the contract declares its security schemes");
        assert_eq!(
            schemes,
            vec!["basic_auth", "bearer_auth", "cookie_auth"],
            "every credential form of vfs-semantics.md section 9 is documented"
        );
        assert_eq!(
            contract.security.as_ref().map(Vec::len),
            Some(3),
            "the contract requires credentials by default"
        );

        let app = guarded_app(Some("contract-token"));
        let mut checked = 0usize;
        for (path, item) in &ApiDoc::openapi().paths.paths {
            for (method, operation) in [
                ("GET", &item.get),
                ("POST", &item.post),
                ("PUT", &item.put),
                ("DELETE", &item.delete),
                ("PATCH", &item.patch),
            ] {
                let Some(operation) = operation else {
                    continue;
                };
                // Protected operations inherit the document-level requirement; `security(())`
                // opts out and is emitted as a single empty requirement (`{}`).
                let public =
                    serde_json::to_value(&operation.security).ok() == Some(serde_json::json!([{}]));
                assert_eq!(
                    public,
                    PUBLIC.contains(&(method, path.as_str())),
                    "{method} {path}: security annotation does not match the allowlist"
                );
                let target = path.replace("{key}", "probe").replace("{id}", "probe");
                let status = send(&app, method, &target, &[]).await;
                if public {
                    assert_ne!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
                } else {
                    assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
                    checked += 1;
                }
            }
        }
        assert!(
            checked >= READ_ONLY_ROUTES.len() + 10,
            "the contract walk must actually cover the protected surface ({checked})"
        );
    }

    struct StubLocalMountController {
        status: Mutex<LocalMountStatus>,
    }

    impl StubLocalMountController {
        fn new() -> Self {
            Self {
                status: Mutex::new(LocalMountStatus {
                    supported: true,
                    state: LocalMountState::Unmounted,
                    default_target: "/home/alice/x-disk".to_string(),
                    target: None,
                    configured_via: None,
                    effective_via: None,
                    read_only: false,
                    allow_other: false,
                    supported_vias: vec![LocalMountVia::Auto, LocalMountVia::Fuse],
                    fuse_ready: true,
                    fuse_summary: Some("fuse ready".to_string()),
                    fuse_hint: None,
                    mounted_at_ms: None,
                    last_error: None,
                }),
            }
        }
    }

    #[async_trait]
    impl LocalMountController for StubLocalMountController {
        async fn status(&self) -> VfsResult<LocalMountStatus> {
            Ok(self.status.lock().unwrap().clone())
        }

        async fn mount(&self, request: StartLocalMountRequest) -> VfsResult<LocalMountStatus> {
            let mut guard = self.status.lock().unwrap();
            if matches!(
                guard.state,
                LocalMountState::Mounting | LocalMountState::Mounted
            ) {
                return Err(VfsError::AlreadyExists("already mounted".to_string()));
            }
            guard.state = LocalMountState::Mounted;
            guard.target = Some(
                request
                    .target
                    .unwrap_or_else(|| guard.default_target.clone()),
            );
            guard.configured_via = Some(request.via.unwrap_or(LocalMountVia::Auto));
            guard.effective_via = Some(LocalMountVia::Fuse);
            guard.read_only = request.read_only;
            guard.allow_other = request.allow_other;
            guard.mounted_at_ms = Some(1_700_000_000_000);
            guard.last_error = None;
            Ok(guard.clone())
        }

        async fn unmount(&self) -> VfsResult<LocalMountStatus> {
            let mut guard = self.status.lock().unwrap();
            guard.state = LocalMountState::Unmounted;
            guard.target = None;
            guard.configured_via = None;
            guard.effective_via = None;
            guard.mounted_at_ms = None;
            Ok(guard.clone())
        }
    }

    #[tokio::test]
    async fn local_mount_endpoints_enforce_auth_and_delegate_to_controller() {
        // Without a controller, GET reports supported=false and POST/DELETE return 501.
        let unconfigured_app = guarded_app(Some("lm-token"));
        let res = unconfigured_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/local-mount")
                    .header(header::AUTHORIZATION, "Bearer lm-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let status: LocalMountStatus =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert!(!status.supported);

        let post_res = unconfigured_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/local-mount")
                    .header(header::AUTHORIZATION, "Bearer lm-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_res.status(), StatusCode::NOT_IMPLEMENTED);

        // With a controller wired, mount -> duplicate conflict -> unmount works cleanly.
        let controller = Arc::new(StubLocalMountController::new());
        let app = api_router(ApiState {
            system: Arc::clone(&SYSTEM),
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: None,
            secret_store: None,
            api_token: Some(SecretString::new("lm-token")),
            local_mount: Some(controller),
        });

        let unauth_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/local-mount")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED);

        let mount_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/local-mount")
                    .header(header::AUTHORIZATION, "Bearer lm-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"target":"~/custom-mount","via":"fuse","read_only":true}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mount_res.status(), StatusCode::OK);
        let mounted: LocalMountStatus =
            serde_json::from_slice(&mount_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert!(mounted.supported);
        assert_eq!(mounted.state, LocalMountState::Mounted);
        assert_eq!(mounted.target.as_deref(), Some("~/custom-mount"));
        assert_eq!(mounted.effective_via, Some(LocalMountVia::Fuse));
        assert!(mounted.read_only);

        let conflict_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/local-mount")
                    .header(header::AUTHORIZATION, "Bearer lm-token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(conflict_res.status(), StatusCode::CONFLICT);

        let unmount_res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/local-mount")
                    .header(header::AUTHORIZATION, "Bearer lm-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unmount_res.status(), StatusCode::OK);
        let unmounted: LocalMountStatus =
            serde_json::from_slice(&unmount_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(unmounted.state, LocalMountState::Unmounted);
        assert!(unmounted.target.is_none());
    }
}
