//! Control-plane REST & SSE API built with Axum and Utoipa compile-time OpenAPI 3.1 derivation.
//! Strictly depends only on `x-disk-spec` and `x-disk-core`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::stream::{self, Stream};
use futures::StreamExt;
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use x_disk_core::{DriverFactory, VfsPath, VfsService};
use x_disk_spec::{
    ApiError, CreateMountRequest, DriverCapabilities, DriverConfig, DriverKind,
    DriverSchemaDescriptor, DriverSchemasResponse, EntryKind, EntryMeta, GDriveDriverConfig,
    HealthResponse, ListEntriesQuery, ListEntriesResponse, LocalDriverConfig, MemoryDriverConfig,
    MetricsSnapshot, MountInfo, S3DriverConfig, UnmountQuery, VfsError,
};

/// Shared runtime state injected into control-plane handlers.
#[derive(Clone)]
pub struct ApiState {
    pub vfs: Arc<VfsService>,
    pub driver_schemas: Vec<DriverSchemaDescriptor>,
    pub driver_factory: Option<Arc<dyn DriverFactory>>,
}

/// Compile-time derived OpenAPI 3.1 specification for the `x-disk` control plane.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "x-disk Control Plane API",
        version = "0.1.0",
        description = "Spec-Driven control plane for managing mounts, schemas, filesystem listings, and metrics."
    ),
    paths(
        get_health,
        get_driver_schemas,
        get_mounts,
        create_mount,
        delete_mount,
        list_fs_entries,
        stat_fs_entry,
        get_openapi_json,
        stream_metrics
    ),
    components(schemas(
        HealthResponse,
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
        (status = 201, description = "Mount point created", body = MountInfo),
        (status = 400, description = "Invalid mount path or driver config", body = ApiError),
        (status = 409, description = "Mount path already exists", body = ApiError),
        (status = 501, description = "Driver factory unavailable", body = ApiError)
    )
)]
async fn create_mount(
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

    let driver = match factory.build(&driver_id, &req.config) {
        Ok(d) => d,
        Err(err) => return api_error_response(&err),
    };

    let info = MountInfo {
        mount_path: mount_path.as_str().to_string(),
        driver_kind: driver.driver_kind(),
        driver_id: driver.driver_id().to_string(),
        capabilities: driver.capabilities(),
    };

    match state.vfs.mount(mount_path, driver) {
        Ok(()) => (StatusCode::CREATED, Json(info)).into_response(),
        Err(err) => api_error_response(&err),
    }
}

#[utoipa::path(
    delete,
    path = "/api/v1/mounts",
    params(UnmountQuery),
    responses(
        (status = 204, description = "Mount point removed"),
        (status = 400, description = "Invalid mount path", body = ApiError),
        (status = 404, description = "Mount point not found", body = ApiError)
    )
)]
async fn delete_mount(
    State(state): State<ApiState>,
    Query(query): Query<UnmountQuery>,
) -> Response {
    let mount_path = match VfsPath::parse(&query.path) {
        Ok(p) => p,
        Err(err) => return api_error_response(&err),
    };
    match state.vfs.unmount(&mount_path) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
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
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{header, Request};
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use x_disk_core::StorageDriver;
    use x_disk_spec::{builtin_driver_schema_descriptors, ReadRange, VfsResult};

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

    struct StubFactory;

    impl DriverFactory for StubFactory {
        fn build(
            &self,
            driver_id: &str,
            _config: &DriverConfig,
        ) -> VfsResult<Arc<dyn StorageDriver>> {
            Ok(Arc::new(StubEmptyDriver(driver_id.to_string())))
        }
    }

    #[tokio::test]
    async fn control_plane_endpoints_dynamic_mounts_and_openapi_export() {
        let state = ApiState {
            vfs: Arc::new(VfsService::new()),
            driver_schemas: builtin_driver_schema_descriptors(),
            driver_factory: Some(Arc::new(StubFactory)),
        };
        let app = api_router(state);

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

        let schemas_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/drivers/schemas")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(schemas_res.status(), StatusCode::OK);
        let schemas_body = schemas_res.into_body().collect().await.unwrap().to_bytes();
        let schemas_val: serde_json::Value = serde_json::from_slice(&schemas_body).unwrap();
        assert_eq!(schemas_val["drivers"].as_array().unwrap().len(), 4);

        // Dynamic mount POST -> GET /mounts -> GET /fs/stat -> DELETE /mounts -> 404
        let create_body = serde_json::json!({
            "mount_path": "/dynamic",
            "driver_id": "stub-1",
            "config": { "kind": "memory", "readonly": true }
        });
        let post_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/mounts")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(create_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_res.status(), StatusCode::CREATED);

        let mounts_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/mounts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mounts_res.status(), StatusCode::OK);
        let mounts_body = mounts_res.into_body().collect().await.unwrap().to_bytes();
        let mounts: Vec<MountInfo> = serde_json::from_slice(&mounts_body).unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_path, "/dynamic");

        let stat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/fs/stat?path=/dynamic")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stat_res.status(), StatusCode::OK);

        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/mounts?path=/dynamic")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::NO_CONTENT);

        let del_again = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/v1/mounts?path=/dynamic")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_again.status(), StatusCode::NOT_FOUND);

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
        assert!(yaml.contains("/api/v1/health"));
        assert!(yaml.contains("/api/v1/mounts"));
        assert!(yaml.contains("/api/v1/fs/stat"));
    }
}
