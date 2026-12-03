//! Control-plane REST & SSE API built with Axum and Utoipa compile-time OpenAPI 3.1 derivation.
//! Strictly depends only on `x-disk-spec` and `x-disk-core`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use futures::stream::{self, Stream};
use futures::StreamExt;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use x_disk_core::{DriverFactory, SecretStore, VfsPath, VfsService};
use x_disk_spec::{
    ApiError, CreateMountRequest, DatabaseKind, DriverCapabilities, DriverConfig, DriverKind,
    DriverSchemaDescriptor, DriverSchemasResponse, EntryKind, EntryMeta, GDriveDriverConfig,
    HealthResponse, ListEntriesQuery, ListEntriesResponse, LocalDriverConfig, MemoryDriverConfig,
    MetricsSnapshot, MountInfo, PutSecretRequest, S3DriverConfig, SecretListResponse, SecretString,
    SecretSummary, UnmountQuery, VfsError, VfsResult,
};

/// Shared runtime state injected into control-plane handlers.
#[derive(Clone)]
pub struct ApiState {
    pub vfs: Arc<VfsService>,
    pub driver_schemas: Vec<DriverSchemaDescriptor>,
    pub driver_factory: Option<Arc<dyn DriverFactory>>,
    pub secret_store: Option<Arc<dyn SecretStore>>,
    pub api_token: Option<SecretString>,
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
        get_driver_schemas,
        get_mounts,
        create_mount,
        delete_mount,
        list_secrets,
        put_secret,
        delete_secret,
        list_fs_entries,
        stat_fs_entry,
        get_openapi_json,
        stream_metrics
    ),
    components(schemas(
        HealthResponse,
        DatabaseKind,
        DriverSchemasResponse,
        DriverSchemaDescriptor,
        DriverKind,
        DriverCapabilities,
        DriverConfig,
        MemoryDriverConfig,
        LocalDriverConfig,
        S3DriverConfig,
        GDriveDriverConfig,
        CreateMountRequest,
        MountInfo,
        SecretSummary,
        PutSecretRequest,
        SecretListResponse,
        ListEntriesResponse,
        EntryMeta,
        EntryKind,
        ApiError,
        MetricsSnapshot
    ))
)]
pub struct ApiDoc;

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
        .route("/api/v1/drivers/schemas", get(get_driver_schemas))
        .route(
            "/api/v1/mounts",
            get(get_mounts).post(create_mount).delete(delete_mount),
        )
        .route("/api/v1/secrets", get(list_secrets))
        .route(
            "/api/v1/secrets/{key}",
            put(put_secret).delete(delete_secret),
        )
        .route("/api/v1/fs/list", get(list_fs_entries))
        .route("/api/v1/fs/stat", get(stat_fs_entry))
        .route("/api/v1/openapi.json", get(get_openapi_json))
        .route("/api/v1/metrics/stream", get(stream_metrics))
        .layer(trace_layer)
        .with_state(state)
}

#[utoipa::path(
    get,
    path = "/api/v1/health",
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
    path = "/api/v1/drivers/schemas",
    responses(
        (status = 200, description = "Dynamic JSON Schema catalog for all supported storage drivers", body = DriverSchemasResponse)
    )
)]
async fn get_driver_schemas(State(state): State<ApiState>) -> Json<DriverSchemasResponse> {
    Json(DriverSchemasResponse {
        drivers: state.driver_schemas,
    })
}

#[utoipa::path(
    get,
    path = "/api/v1/mounts",
    responses(
        (status = 200, description = "Active VFS mount points", body = Vec<MountInfo>)
    )
)]
async fn get_mounts(State(state): State<ApiState>) -> Json<Vec<MountInfo>> {
    Json(state.vfs.mounts())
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

    let resolved_config =
        match resolve_config_secrets(&req.config, state.secret_store.as_deref()).await {
            Ok(cfg) => cfg,
            Err(err) => return api_error_response(&err),
        };

    let driver_id = req.driver_id.unwrap_or_else(|| {
        let suffix = mount_path
            .as_str()
            .trim_start_matches('/')
            .replace('/', "-");
        if suffix.is_empty() {
            format!("{:?}-root", req.config.kind()).to_lowercase()
        } else {
            format!("{:?}-{suffix}", req.config.kind()).to_lowercase()
        }
    });

    let driver = match factory.build(&driver_id, &resolved_config) {
        Ok(d) => d,
        Err(err) => return api_error_response(&err),
    };

    let info = MountInfo {
        mount_path: mount_path.as_str().to_string(),
        driver_kind: driver.driver_kind(),
        driver_id: driver.driver_id().to_string(),
        capabilities: driver.capabilities(),
    };

    if let Err(err) = state.vfs.mount(mount_path.clone(), driver) {
        return api_error_response(&err);
    }

    if let Some(store) = &state.secret_store {
        let raw_json = match serde_json::to_vec(&req.config.to_unredacted_json()) {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = state.vfs.unmount(&mount_path);
                return api_error_response(&VfsError::Internal(format!(
                    "failed to encode mount config: {err}"
                )));
            }
        };
        if let Err(err) = store
            .save_mount(
                mount_path.as_str(),
                &info.driver_id,
                info.driver_kind,
                &raw_json,
            )
            .await
        {
            let _ = state.vfs.unmount(&mount_path);
            return api_error_response(&err);
        }
    }

    (StatusCode::CREATED, Json(info)).into_response()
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
        (status = 200, description = "Secret encrypted and saved", body = SecretSummary),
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

    match store
        .put_secret(
            key.trim(),
            req.value.expose_secret().as_bytes(),
            req.description.as_deref(),
        )
        .await
    {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => api_error_response(&err),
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
    path = "/api/v1/fs/list",
    params(ListEntriesQuery),
    responses(
        (status = 200, description = "Directory listing at virtual path", body = ListEntriesResponse),
        (status = 400, description = "Invalid virtual path", body = ApiError),
        (status = 404, description = "Path not found", body = ApiError)
    )
)]
async fn list_fs_entries(
    State(state): State<ApiState>,
    Query(query): Query<ListEntriesQuery>,
) -> Response {
    let raw_path = query.path.unwrap_or_else(|| "/".to_string());
    let vfs_path = match VfsPath::parse(&raw_path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };

    match state.vfs.list(&vfs_path).await {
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
        (status = 200, description = "Metadata for virtual path", body = EntryMeta),
        (status = 400, description = "Invalid virtual path", body = ApiError),
        (status = 404, description = "Path not found", body = ApiError)
    )
)]
async fn stat_fs_entry(
    State(state): State<ApiState>,
    Query(query): Query<ListEntriesQuery>,
) -> Response {
    let raw_path = query.path.unwrap_or_else(|| "/".to_string());
    let vfs_path = match VfsPath::parse(&raw_path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };

    match state.vfs.stat(&vfs_path).await {
        Ok(meta) => Json(meta).into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/openapi.json",
    responses(
        (status = 200, description = "OpenAPI 3.1 JSON contract")
    )
)]
async fn get_openapi_json() -> Json<utoipa::openapi::OpenApi> {
    Json(ApiDoc::openapi())
}

#[utoipa::path(
    get,
    path = "/api/v1/metrics/stream",
    responses(
        (status = 200, description = "Server-Sent Events stream of MetricsSnapshot JSON events", content_type = "text/event-stream", body = MetricsSnapshot)
    )
)]
async fn stream_metrics(
    State(state): State<ApiState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let initial = snapshot_for(&state.vfs);
    let interval_stream = stream::unfold(state.vfs, |vfs| async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let snap = snapshot_for(&vfs);
        Some((snap, vfs))
    });

    let full_stream = stream::once(async move { initial }).chain(interval_stream);
    let event_stream = full_stream.map(|snap| {
        let payload = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
        Ok(Event::default().event("metrics").data(payload))
    });

    Sse::new(event_stream).keep_alive(KeepAlive::default())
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

struct RequireAuth;

impl FromRequestParts<ApiState> for RequireAuth {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ApiState,
    ) -> Result<Self, Self::Rejection> {
        authorize(state, &parts.headers)?;
        Ok(Self)
    }
}

fn authorize(state: &ApiState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = &state.api_token else {
        return Ok(());
    };
    let supplied = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));

    if supplied == Some(expected.expose_secret()) {
        Ok(())
    } else {
        Err(api_error_response(&VfsError::AuthExpired(
            "missing or invalid bearer token".to_string(),
        )))
    }
}

fn validate_secret_key(key: &str) -> VfsResult<()> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(VfsError::InvalidPath(format!("invalid secret key: {key}")));
    }
    Ok(())
}

fn snapshot_for(vfs: &VfsService) -> MetricsSnapshot {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    MetricsSnapshot {
        timestamp_ms,
        active_mounts: vfs.mounts().len(),
        cache_entry_count: vfs.cache_entry_count(),
    }
}

fn api_error_response(err: &VfsError) -> Response {
    let status =
        StatusCode::from_u16(err.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(err.to_api_error(None))).into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use x_disk_core::{derive_master_key, SqlSecretStore, StorageDriver};
    use x_disk_spec::{builtin_driver_schema_descriptors, ReadRange};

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
    }

    impl CapturingStubFactory {
        fn new() -> Self {
            Self {
                seen_s3_secrets: Mutex::new(Vec::new()),
            }
        }
    }

    impl DriverFactory for CapturingStubFactory {
        fn build(
            &self,
            driver_id: &str,
            config: &DriverConfig,
        ) -> VfsResult<Arc<dyn StorageDriver>> {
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
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::clone(&factory) as Arc<dyn DriverFactory>),
            secret_store: Some(Arc::clone(&store) as Arc<dyn SecretStore>),
            api_token: Some(SecretString::new("test-token")),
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

        // OpenAPI JSON + YAML export
        let openapi_res = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(openapi_res.status(), StatusCode::OK);

        let yaml = export_openapi_yaml().expect("openapi yaml export");
        assert!(yaml.contains("/api/v1/secrets"));
        assert!(yaml.contains("/api/v1/mounts"));
    }
}
