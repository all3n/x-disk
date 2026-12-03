//! Pure Rust asynchronous WebDAV gateway (`RFC 4918` subset) mounted onto Axum.
//! Strictly depends only on `x-disk-spec` and `x-disk-core`.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use bytes::Bytes;
use tracing::{debug, instrument};
use x_disk_core::{VfsPath, VfsService};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, ReadRoute, VfsError};

/// Configuration for the WebDAV protocol gateway.
#[derive(Debug, Clone)]
pub struct WebDavConfig {
    /// Prefix under which this router is mounted (e.g. `"/dav"` or `""`).
    pub mount_prefix: String,
    /// When `true`, `GET` / `HEAD` requests may return `302 Found` to driver pre-signed URLs.
    pub allow_direct_link: bool,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            mount_prefix: "/dav".to_string(),
            allow_direct_link: true,
        }
    }
}

#[derive(Clone)]
struct WebDavState {
    vfs: Arc<VfsService>,
    config: WebDavConfig,
}

/// Builds an Axum [`Router`] exposing WebDAV methods (`OPTIONS`, `PROPFIND`, `GET`, `HEAD`,
/// `PUT`, `MKCOL`, `DELETE`) backed by [`VfsService`].
pub fn webdav_router(vfs: Arc<VfsService>, config: WebDavConfig) -> Router {
    let state = WebDavState { vfs, config };
    Router::new()
        .route("/", any(handle_webdav))
        .route("/{*path}", any(handle_webdav))
        .with_state(state)
}

#[instrument(skip(state, req), fields(method = %req.method(), uri = %req.uri().path()))]
async fn handle_webdav(State(state): State<WebDavState>, req: Request<Body>) -> Response {
    let method = req.method().clone();
    let raw_path = req.uri().path().to_string();
    let vfs_path = match VfsPath::parse(&raw_path) {
        Ok(p) => p,
        Err(err) => return vfs_error_response(&err),
    };

    match method.as_str() {
        "OPTIONS" => Response::builder()
            .status(StatusCode::OK)
            .header("DAV", "1, 2")
            .header(
                header::ALLOW,
                "OPTIONS, GET, HEAD, PUT, DELETE, MKCOL, PROPFIND",
            )
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        "PROPFIND" => handle_propfind(&state, &vfs_path, req.headers()).await,
        "GET" => handle_get_or_head(&state, &vfs_path, req.headers(), false).await,
        "HEAD" => handle_get_or_head(&state, &vfs_path, req.headers(), true).await,
        "PUT" => {
            let body_bytes = match axum::body::to_bytes(req.into_body(), usize::MAX).await {
                Ok(b) => b,
                Err(_) => return StatusCode::BAD_REQUEST.into_response(),
            };
            match state.vfs.write(&vfs_path, body_bytes).await {
                Ok(_) => StatusCode::CREATED.into_response(),
                Err(err) => vfs_error_response(&err),
            }
        }
        "MKCOL" => match state.vfs.mkdir(&vfs_path).await {
            Ok(_) => StatusCode::CREATED.into_response(),
            Err(err) => vfs_error_response(&err),
        },
        "DELETE" => match state.vfs.delete(&vfs_path).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(err) => vfs_error_response(&err),
        },
        other if other == Method::POST.as_str() => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn handle_propfind(state: &WebDavState, vfs_path: &VfsPath, headers: &HeaderMap) -> Response {
    let depth = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1");

    let target = match state.vfs.stat(vfs_path).await {
        Ok(meta) => meta,
        Err(err) => return vfs_error_response(&err),
    };

    let mut items = vec![target.clone()];
    if depth != "0" && target.kind == EntryKind::Directory {
        match state.vfs.list(vfs_path).await {
            Ok(children) => items.extend(children),
            Err(err) => return vfs_error_response(&err),
        }
    }

    let xml = render_multistatus_xml(&state.config.mount_prefix, &items);
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(xml))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_get_or_head(
    state: &WebDavState,
    vfs_path: &VfsPath,
    headers: &HeaderMap,
    head_only: bool,
) -> Response {
    match state
        .vfs
        .resolve_read_route(vfs_path, state.config.allow_direct_link)
        .await
    {
        Ok(ReadRoute::DirectUrl { url, .. }) => {
            debug!(path = %vfs_path, "returning 302 direct link redirect");
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, url)
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        Ok(ReadRoute::ProxyStream) => {}
        Err(err) => return vfs_error_response(&err),
    }

    let meta = match state.vfs.stat(vfs_path).await {
        Ok(m) => m,
        Err(err) => return vfs_error_response(&err),
    };
    if meta.kind == EntryKind::Directory {
        return vfs_error_response(&VfsError::IsADirectory(vfs_path.to_string()));
    }

    let total = meta.size;
    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        let Some((start, end)) = parse_byte_range(range_hdr, total) else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        };
        let length = end - start + 1;
        let data = if head_only {
            Bytes::new()
        } else {
            match state
                .vfs
                .read_range(vfs_path, ReadRange::slice(start, length))
                .await
            {
                Ok(b) => b,
                Err(err) => return vfs_error_response(&err),
            }
        };

        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            )
            .header(header::CONTENT_LENGTH, length.to_string())
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let data = if head_only {
        Bytes::new()
    } else {
        match state.vfs.read_range(vfs_path, ReadRange::full()).await {
            Ok(b) => b,
            Err(err) => return vfs_error_response(&err),
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total.to_string())
        .body(Body::from(data))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_byte_range(header_val: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header_val.strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        return None;
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        let parsed: u64 = end_s.parse().ok()?;
        if parsed < start {
            return None;
        }
        parsed.min(total - 1)
    };
    Some((start, end))
}

fn render_multistatus_xml(mount_prefix: &str, entries: &[EntryMeta]) -> String {
    let prefix = mount_prefix.trim_end_matches('/');
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">\n",
    );
    for entry in entries {
        let href = format_href(prefix, entry);
        let display_name = escape_xml(&entry.name);
        out.push_str("  <D:response>\n");
        out.push_str(&format!("    <D:href>{}</D:href>\n", escape_xml(&href)));
        out.push_str("    <D:propstat>\n      <D:prop>\n");
        out.push_str(&format!(
            "        <D:displayname>{display_name}</D:displayname>\n"
        ));
        match entry.kind {
            EntryKind::Directory => {
                out.push_str("        <D:resourcetype><D:collection/></D:resourcetype>\n");
            }
            EntryKind::File => {
                out.push_str("        <D:resourcetype/>\n");
                out.push_str(&format!(
                    "        <D:getcontentlength>{}</D:getcontentlength>\n",
                    entry.size
                ));
            }
        }
        out.push_str(
            "      </D:prop>\n      <D:status>HTTP/1.1 200 OK</D:status>\n    </D:propstat>\n",
        );
        out.push_str("  </D:response>\n");
    }
    out.push_str("</D:multistatus>\n");
    out
}

fn format_href(prefix: &str, entry: &EntryMeta) -> String {
    let base = if entry.path == "/" {
        if prefix.is_empty() {
            "/".to_string()
        } else {
            format!("{prefix}/")
        }
    } else if prefix.is_empty() {
        entry.path.clone()
    } else {
        format!("{prefix}{}", entry.path)
    };

    if entry.kind == EntryKind::Directory && !base.ends_with('/') {
        format!("{base}/")
    } else {
        base
    }
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn vfs_error_response(err: &VfsError) -> Response {
    let status =
        StatusCode::from_u16(err.http_status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, err.to_string()).into_response()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use async_trait::async_trait;
    use http_body_util::BodyExt;
    use tokio::sync::RwLock;
    use tower::ServiceExt;
    use x_disk_core::StorageDriver;
    use x_disk_spec::{DriverCapabilities, DriverKind, VfsResult};

    use super::*;

    #[derive(Clone)]
    enum Node {
        Dir,
        File(Bytes),
    }

    struct MockDriver {
        nodes: RwLock<BTreeMap<String, Node>>,
    }

    impl MockDriver {
        fn new() -> Self {
            let mut nodes = BTreeMap::new();
            nodes.insert("/".to_string(), Node::Dir);
            Self {
                nodes: RwLock::new(nodes),
            }
        }
    }

    #[async_trait]
    impl StorageDriver for MockDriver {
        fn driver_id(&self) -> &str {
            "mock-webdav"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Memory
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
            let guard = self.nodes.read().await;
            let node = guard
                .get(path.as_str())
                .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
            Ok(match node {
                Node::Dir => EntryMeta {
                    path: path.as_str().to_string(),
                    name: path.file_name().unwrap_or("/").to_string(),
                    kind: EntryKind::Directory,
                    size: 0,
                    etag: None,
                    mime_type: None,
                    modified_at_ms: None,
                },
                Node::File(data) => EntryMeta {
                    path: path.as_str().to_string(),
                    name: path.file_name().unwrap_or("/").to_string(),
                    kind: EntryKind::File,
                    size: data.len() as u64,
                    etag: None,
                    mime_type: None,
                    modified_at_ms: None,
                },
            })
        }

        async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            let guard = self.nodes.read().await;
            let mut out = Vec::new();
            for (k, v) in guard.iter() {
                if k == path.as_str() {
                    continue;
                }
                let p = VfsPath::parse(k)?;
                if p.parent().as_ref() == Some(path) {
                    out.push(match v {
                        Node::Dir => EntryMeta {
                            path: k.clone(),
                            name: p.file_name().unwrap_or("/").to_string(),
                            kind: EntryKind::Directory,
                            size: 0,
                            etag: None,
                            mime_type: None,
                            modified_at_ms: None,
                        },
                        Node::File(data) => EntryMeta {
                            path: k.clone(),
                            name: p.file_name().unwrap_or("/").to_string(),
                            kind: EntryKind::File,
                            size: data.len() as u64,
                            etag: None,
                            mime_type: None,
                            modified_at_ms: None,
                        },
                    });
                }
            }
            Ok(out)
        }

        async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
            let guard = self.nodes.read().await;
            let Some(Node::File(data)) = guard.get(path.as_str()) else {
                return Err(VfsError::NotFound(path.to_string()));
            };
            let start = range.offset as usize;
            let end = match range.length {
                Some(l) => (start + l as usize).min(data.len()),
                None => data.len(),
            };
            Ok(data.slice(start..end))
        }

        async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
            let mut guard = self.nodes.write().await;
            guard.insert(path.as_str().to_string(), Node::File(data.clone()));
            Ok(EntryMeta {
                path: path.as_str().to_string(),
                name: path.file_name().unwrap_or("/").to_string(),
                kind: EntryKind::File,
                size: data.len() as u64,
                etag: None,
                mime_type: None,
                modified_at_ms: None,
            })
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            let mut guard = self.nodes.write().await;
            if guard.contains_key(path.as_str()) {
                return Err(VfsError::AlreadyExists(path.to_string()));
            }
            guard.insert(path.as_str().to_string(), Node::Dir);
            Ok(EntryMeta {
                path: path.as_str().to_string(),
                name: path.file_name().unwrap_or("/").to_string(),
                kind: EntryKind::Directory,
                size: 0,
                etag: None,
                mime_type: None,
                modified_at_ms: None,
            })
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            let mut guard = self.nodes.write().await;
            guard
                .remove(path.as_str())
                .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
            Ok(())
        }
    }

    #[tokio::test]
    async fn webdav_crud_range_and_os_noise_interception() {
        let vfs = Arc::new(VfsService::new());
        vfs.mount(
            VfsPath::parse("/demo").unwrap(),
            Arc::new(MockDriver::new()),
        )
        .unwrap();

        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                },
            ),
        );

        // OPTIONS
        let opt_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/dav/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(opt_res.status(), StatusCode::OK);
        assert_eq!(opt_res.headers().get("DAV").unwrap(), "1, 2");

        // MKCOL
        let mkcol_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("MKCOL")
                    .uri("/dav/demo/docs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mkcol_res.status(), StatusCode::CREATED);

        // PUT
        let put_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/dav/demo/docs/hello.txt")
                    .body(Body::from("0123456789"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put_res.status(), StatusCode::CREATED);

        // PROPFIND
        let propfind_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PROPFIND")
                    .uri("/dav/demo/docs")
                    .header("Depth", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(propfind_res.status(), StatusCode::MULTI_STATUS);
        let xml_bytes = propfind_res.into_body().collect().await.unwrap().to_bytes();
        let xml_text = String::from_utf8(xml_bytes.to_vec()).unwrap();
        assert!(xml_text.contains("/dav/demo/docs/hello.txt"));

        // GET full
        let get_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/demo/docs/hello.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        let full_bytes = get_res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(full_bytes.as_ref(), b"0123456789");

        // GET Range
        let range_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/demo/docs/hello.txt")
                    .header(header::RANGE, "bytes=2-5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(range_res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_res.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 2-5/10"
        );
        let slice_bytes = range_res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(slice_bytes.as_ref(), b"2345");

        // OS metadata noise returns 404
        let noise_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/demo/docs/._hello.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(noise_res.status(), StatusCode::NOT_FOUND);

        // DELETE
        let del_res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/dav/demo/docs/hello.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::NO_CONTENT);
    }
}
