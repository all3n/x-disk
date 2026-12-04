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
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tracing::{debug, instrument};
use x_disk_core::auth::www_authenticate;
use x_disk_core::{GatewayAuth, VfsPath, VfsService};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, ReadRoute, VfsError, VfsResult};

const SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Configuration for the WebDAV protocol gateway.
#[derive(Debug, Clone)]
pub struct WebDavConfig {
    /// Prefix under which this router is mounted (e.g. `"/dav"` or `""`).
    pub mount_prefix: String,
    /// When `true`, `GET` / `HEAD` requests may return `302 Found` to driver pre-signed URLs.
    pub allow_direct_link: bool,
    /// Credentials callers must present for everything but `OPTIONS`. The default value is the
    /// open gateway, which answers everyone (`vfs-semantics.md`, section 9).
    pub auth: GatewayAuth,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            mount_prefix: "/dav".to_string(),
            allow_direct_link: true,
            auth: GatewayAuth::default(),
        }
    }
}

#[derive(Clone)]
struct WebDavState {
    vfs: Arc<VfsService>,
    config: WebDavConfig,
}

/// Builds an Axum [`Router`] exposing WebDAV methods (`OPTIONS`, `PROPFIND`, `GET`, `HEAD`,
/// `PUT`, `MKCOL`, `DELETE`, `COPY`, `MOVE`) backed by [`VfsService`].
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
    let query_str = req.uri().query().unwrap_or("");
    let force_proxy = query_has_truthy_flag(query_str, "proxy");
    let force_download = query_has_truthy_flag(query_str, "download");
    // `OPTIONS` stays public so clients can probe the server before signing in.
    if method != Method::OPTIONS && state.config.auth.authorize(req.headers()).is_err() {
        return unauthenticated();
    }
    let vfs_path = match decode_vfs_path(req.uri().path()) {
        Ok(p) => p,
        Err(err) => return vfs_error_response(&err),
    };

    match method.as_str() {
        "OPTIONS" => Response::builder()
            .status(StatusCode::OK)
            .header("DAV", "1, 2")
            .header(
                header::ALLOW,
                "OPTIONS, GET, HEAD, PUT, DELETE, MKCOL, PROPFIND, COPY, MOVE",
            )
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        "PROPFIND" => handle_propfind(&state, &vfs_path, req.headers()).await,
        "GET" => {
            handle_get_or_head(
                &state,
                &vfs_path,
                req.headers(),
                false,
                force_proxy,
                force_download,
            )
            .await
        }
        "HEAD" => {
            handle_get_or_head(
                &state,
                &vfs_path,
                req.headers(),
                true,
                force_proxy,
                force_download,
            )
            .await
        }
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
        "COPY" => handle_copy_or_move(&state, &vfs_path, req.headers(), false).await,
        "MOVE" => handle_copy_or_move(&state, &vfs_path, req.headers(), true).await,
        other if other == Method::POST.as_str() => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// `401` with the challenge that makes WebDAV clients ask for credentials.
fn unauthenticated() -> Response {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, www_authenticate())
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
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
    force_proxy: bool,
    force_download: bool,
) -> Response {
    let allow_direct = state.config.allow_direct_link && !force_proxy;
    match state.vfs.resolve_read_route(vfs_path, allow_direct).await {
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
    let content_type = detect_content_type(&meta);
    let etag_header = meta.etag.as_ref().map(|e| format!("\"{e}\""));
    let content_disposition = force_download.then(|| build_attachment_disposition(&meta.name));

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

        let mut builder = Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_TYPE, &content_type)
            .header(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{total}"),
            )
            .header(header::CONTENT_LENGTH, length.to_string());
        if let Some(etag) = &etag_header {
            builder = builder.header(header::ETAG, etag);
        }
        if let Some(disp) = &content_disposition {
            builder = builder.header(header::CONTENT_DISPOSITION, disp);
        }
        return builder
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

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, &content_type)
        .header(header::CONTENT_LENGTH, total.to_string());
    if let Some(etag) = &etag_header {
        builder = builder.header(header::ETAG, etag);
    }
    if let Some(disp) = &content_disposition {
        builder = builder.header(header::CONTENT_DISPOSITION, disp);
    }
    builder
        .body(Body::from(data))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn handle_copy_or_move(
    state: &WebDavState,
    src_path: &VfsPath,
    headers: &HeaderMap,
    is_move: bool,
) -> Response {
    let Some(dest_raw) = headers.get("Destination").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "missing Destination header").into_response();
    };
    let dest_path = match parse_destination_header(dest_raw, &state.config.mount_prefix) {
        Ok(p) => p,
        Err(err) => return vfs_error_response(&err),
    };

    let overwrite = headers
        .get("Overwrite")
        .and_then(|v| v.to_str().ok())
        .map(|v| !v.eq_ignore_ascii_case("F"))
        .unwrap_or(true);

    let src_meta = match state.vfs.stat(src_path).await {
        Ok(m) => m,
        Err(err) => return vfs_error_response(&err),
    };
    if src_meta.kind == EntryKind::Directory {
        return vfs_error_response(&VfsError::Unsupported(
            "recursive directory COPY/MOVE is not supported yet".to_string(),
        ));
    }

    let dest_existed = state.vfs.stat(&dest_path).await.is_ok();
    if dest_existed && !overwrite {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }

    let data = match state.vfs.read_range(src_path, ReadRange::full()).await {
        Ok(b) => b,
        Err(err) => return vfs_error_response(&err),
    };
    if let Err(err) = state.vfs.write(&dest_path, data).await {
        return vfs_error_response(&err);
    }

    if is_move && src_path != &dest_path {
        if let Err(err) = state.vfs.delete(src_path).await {
            return vfs_error_response(&err);
        }
    }

    if dest_existed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CREATED.into_response()
    }
}

fn decode_vfs_path(raw: &str) -> VfsResult<VfsPath> {
    let decoded = percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| VfsError::InvalidPath(raw.to_string()))?;
    VfsPath::parse(&decoded)
}

fn parse_destination_header(raw: &str, mount_prefix: &str) -> VfsResult<VfsPath> {
    let path_part = if let Some(rest) = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"))
    {
        let idx = rest.find('/').unwrap_or(rest.len());
        &rest[idx..]
    } else {
        raw
    };
    let without_query = path_part.split(['?', '#']).next().unwrap_or(path_part);
    let prefix = mount_prefix.trim_end_matches('/');
    let stripped = if !prefix.is_empty() {
        without_query.strip_prefix(prefix).unwrap_or(without_query)
    } else {
        without_query
    };
    let normalized_raw = if stripped.is_empty() { "/" } else { stripped };
    decode_vfs_path(normalized_raw)
}

fn query_has_truthy_flag(query: &str, key: &str) -> bool {
    query.split('&').any(|pair| {
        let Some((k, v)) = pair.split_once('=') else {
            return false;
        };
        k == key && (v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

fn build_attachment_disposition(file_name: &str) -> String {
    let ascii_fallback: String = file_name
        .chars()
        .map(|ch| {
            if ch.is_ascii() && !ch.is_ascii_control() && ch != '"' && ch != '\\' && ch != '/' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let fallback = if ascii_fallback.trim().is_empty() {
        "download".to_string()
    } else {
        ascii_fallback
    };
    let encoded = utf8_percent_encode(file_name, SEGMENT_ENCODE_SET).to_string();
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

fn detect_content_type(meta: &EntryMeta) -> String {
    if let Some(mime) = &meta.mime_type {
        return mime.clone();
    }
    if let Some((_, ext)) = meta.name.rsplit_once('.') {
        let lower = ext.to_ascii_lowercase();
        let explicit = match lower.as_str() {
            "webp" => Some("image/webp"),
            "avif" => Some("image/avif"),
            "svg" => Some("image/svg+xml"),
            "mp4" | "m4v" => Some("video/mp4"),
            "webm" => Some("video/webm"),
            "mov" => Some("video/quicktime"),
            "mkv" => Some("video/x-matroska"),
            "mp3" => Some("audio/mpeg"),
            "m4a" => Some("audio/mp4"),
            "flac" => Some("audio/flac"),
            "ogg" | "oga" => Some("audio/ogg"),
            "wav" => Some("audio/wav"),
            "opus" => Some("audio/opus"),
            "pdf" => Some("application/pdf"),
            "md" | "markdown" => Some("text/markdown"),
            "docx" => {
                Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document")
            }
            "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
            "pptx" => {
                Some("application/vnd.openxmlformats-officedocument.presentationml.presentation")
            }
            "doc" => Some("application/msword"),
            "xls" => Some("application/vnd.ms-excel"),
            "ppt" => Some("application/vnd.ms-powerpoint"),
            "ts" | "tsx" | "rs" | "toml" | "yaml" | "yml" | "log" => Some("text/plain"),
            _ => None,
        };
        if let Some(mime) = explicit {
            return mime.to_string();
        }
    }
    mime_guess::from_path(&meta.name)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

fn parse_byte_range(header_val: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header_val.strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    if start_s.is_empty() {
        let suffix_len: u64 = end_s.parse().ok()?;
        if suffix_len == 0 {
            return None;
        }
        return Some((total.saturating_sub(suffix_len), total - 1));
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
                let ctype = detect_content_type(entry);
                out.push_str("        <D:resourcetype/>\n");
                out.push_str(&format!(
                    "        <D:getcontentlength>{}</D:getcontentlength>\n",
                    entry.size
                ));
                out.push_str(&format!(
                    "        <D:getcontenttype>{}</D:getcontenttype>\n",
                    escape_xml(&ctype)
                ));
                if let Some(etag) = &entry.etag {
                    out.push_str(&format!(
                        "        <D:getetag>\"{}\"</D:getetag>\n",
                        escape_xml(etag)
                    ));
                }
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
    let raw_full = if entry.path == "/" {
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

    let encoded_segments: Vec<String> = raw_full
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| utf8_percent_encode(seg, SEGMENT_ENCODE_SET).to_string())
        .collect();

    if encoded_segments.is_empty() {
        "/".to_string()
    } else if entry.kind == EntryKind::Directory {
        format!("/{}/", encoded_segments.join("/"))
    } else {
        format!("/{}", encoded_segments.join("/"))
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
        direct_url: Option<String>,
    }

    impl MockDriver {
        fn new(direct_url: Option<String>) -> Self {
            let mut nodes = BTreeMap::new();
            nodes.insert("/".to_string(), Node::Dir);
            Self {
                nodes: RwLock::new(nodes),
                direct_url,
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
                supports_direct_link: self.direct_url.is_some(),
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
                    etag: Some(format!("etag-{}", data.len())),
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
                            etag: Some(format!("etag-{}", data.len())),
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

        async fn direct_link(&self, _path: &VfsPath) -> VfsResult<Option<String>> {
            Ok(self.direct_url.clone())
        }

        async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
            let mut guard = self.nodes.write().await;
            guard.insert(path.as_str().to_string(), Node::File(data.clone()));
            Ok(EntryMeta {
                path: path.as_str().to_string(),
                name: path.file_name().unwrap_or("/").to_string(),
                kind: EntryKind::File,
                size: data.len() as u64,
                etag: Some(format!("etag-{}", data.len())),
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
            Arc::new(MockDriver::new(None)),
        )
        .unwrap();

        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    ..WebDavConfig::default()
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
        assert!(opt_res
            .headers()
            .get(header::ALLOW)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("COPY"));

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
        assert!(xml_text.contains("text/plain"));

        // GET full + Content-Type + ETag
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
        assert_eq!(
            get_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        assert_eq!(get_res.headers().get(header::ETAG).unwrap(), "\"etag-10\"");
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

        // UTF-8 + spaces percent encoding/decoding + COPY + MOVE
        let encoded_dir = "/dav/demo/%E4%B8%AD%E6%96%87%20%E7%9B%AE%E5%BD%95";
        let mk_utf8 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("MKCOL")
                    .uri(encoded_dir)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mk_utf8.status(), StatusCode::CREATED);

        let copy_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("COPY")
                    .uri("/dav/demo/docs/hello.txt")
                    .header(
                        "Destination",
                        format!("http://localhost{encoded_dir}/hello%20world.txt"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(copy_res.status(), StatusCode::CREATED);

        let pf_utf8 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PROPFIND")
                    .uri(encoded_dir)
                    .header("Depth", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let pf_utf8_xml = String::from_utf8(
            pf_utf8
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(pf_utf8_xml
            .contains("/dav/demo/%E4%B8%AD%E6%96%87%20%E7%9B%AE%E5%BD%95/hello%20world.txt"));

        let move_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("MOVE")
                    .uri(format!("{encoded_dir}/hello%20world.txt"))
                    .header("Destination", "/dav/demo/docs/moved.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(move_res.status(), StatusCode::CREATED);

        let moved_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/demo/docs/moved.txt")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(moved_get.status(), StatusCode::OK);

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

    #[tokio::test]
    async fn webdav_302_direct_link_when_enabled() {
        let vfs = Arc::new(VfsService::new());
        let driver = Arc::new(MockDriver::new(Some(
            "https://cdn.example.com/presigned/video.mp4".to_string(),
        )));
        driver
            .write(
                &VfsPath::parse("/video.mp4").unwrap(),
                Bytes::from_static(b"mp4"),
            )
            .await
            .unwrap();
        vfs.mount(VfsPath::parse("/r2").unwrap(), driver).unwrap();

        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: true,
                    ..WebDavConfig::default()
                },
            ),
        );

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/r2/video.mp4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers().get(header::LOCATION).unwrap(),
            "https://cdn.example.com/presigned/video.mp4"
        );

        // ?proxy=1 bypasses 302 direct link so browser JS fetch works same-origin
        let proxy_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/r2/video.mp4?proxy=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(proxy_res.status(), StatusCode::OK);
        assert_eq!(
            proxy_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "video/mp4"
        );
        let body = proxy_res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), b"mp4");
    }

    #[tokio::test]
    async fn webdav_suffix_range_and_download_disposition() {
        let vfs = Arc::new(VfsService::new());
        let driver = Arc::new(MockDriver::new(None));
        driver
            .write(
                &VfsPath::parse("/测试文档.pdf").unwrap(),
                Bytes::from_static(b"0123456789"),
            )
            .await
            .unwrap();
        vfs.mount(VfsPath::parse("/docs").unwrap(), driver).unwrap();

        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    ..WebDavConfig::default()
                },
            ),
        );

        // Suffix byte range (bytes=-4 on 10 bytes -> bytes 6-9/10)
        let suffix_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/docs/%E6%B5%8B%E8%AF%95%E6%96%87%E6%A1%A3.pdf")
                    .header(header::RANGE, "bytes=-4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(suffix_res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            suffix_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/pdf"
        );
        assert_eq!(
            suffix_res.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 6-9/10"
        );
        let suffix_bytes = suffix_res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(suffix_bytes.as_ref(), b"6789");

        // ?download=1 attaches Content-Disposition: attachment
        let dl_res = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/dav/docs/%E6%B5%8B%E8%AF%95%E6%96%87%E6%A1%A3.pdf?download=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dl_res.status(), StatusCode::OK);
        let disp = dl_res
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(disp.starts_with("attachment;"));
        assert!(disp.contains("filename*=UTF-8''%E6%B5%8B%E8%AF%95%E6%96%87%E6%A1%A3.pdf"));
    }

    #[tokio::test]
    async fn webdav_guards_every_method_but_options_once_a_token_is_configured() {
        use base64::Engine as _;

        let token = "dav-token";
        let auth = GatewayAuth::new(Some(x_disk_spec::SecretString::new(token)));
        let vfs = Arc::new(VfsService::new());
        vfs.mount(
            VfsPath::parse("/demo").unwrap(),
            Arc::new(MockDriver::new(None)),
        )
        .unwrap();
        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    auth: auth.clone(),
                },
            ),
        );

        async fn send(
            app: &Router,
            method: &str,
            uri: &str,
            headers: &[(&str, String)],
        ) -> Response {
            let mut request = Request::builder().method(method).uri(uri);
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            app.clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap()
        }

        // Anonymous callers get a challenge for everything but the capability probe.
        for (method, uri) in [
            ("PROPFIND", "/dav/demo/"),
            ("GET", "/dav/demo/hello.txt"),
            ("HEAD", "/dav/demo/"),
            ("PUT", "/dav/demo/hello.txt"),
            ("MKCOL", "/dav/demo/folder"),
            ("DELETE", "/dav/demo/hello.txt"),
            ("COPY", "/dav/demo/hello.txt"),
            ("MOVE", "/dav/demo/hello.txt"),
        ] {
            let response = send(&app, method, uri, &[]).await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
            let challenge = response
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            assert!(
                challenge.starts_with("Basic realm=\"x-disk\""),
                "{method} {uri}"
            );
        }
        let probe = send(&app, "OPTIONS", "/dav/demo/", &[]).await;
        assert_eq!(probe.status(), StatusCode::OK);

        // WebDAV clients sign in with the token as the Basic password; the user name is free.
        let basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("finder:{token}"))
        );
        let as_finder = [("authorization", basic.clone())];
        let listing = send(&app, "PROPFIND", "/dav/demo/", &as_finder).await;
        assert_eq!(listing.status(), StatusCode::MULTI_STATUS);
        let created = send(&app, "PUT", "/dav/demo/hello.txt", &as_finder).await;
        assert_eq!(created.status(), StatusCode::CREATED);

        // Bearer and the console session cookie open the same door.
        let read = send(
            &app,
            "GET",
            "/dav/demo/hello.txt",
            &[("authorization", format!("Bearer {token}"))],
        )
        .await;
        assert_eq!(read.status(), StatusCode::OK);
        let cookie = format!(
            "{}={}",
            x_disk_core::SESSION_COOKIE_NAME,
            auth.session_cookie_value().unwrap()
        );
        let read = send(&app, "GET", "/dav/demo/hello.txt", &[("cookie", cookie)]).await;
        assert_eq!(read.status(), StatusCode::OK);

        // A wrong password is refused before anything is executed.
        let wrong = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("finder:wrong")
        );
        let refused = send(
            &app,
            "DELETE",
            "/dav/demo/hello.txt",
            &[("authorization", wrong)],
        )
        .await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        let removed = send(&app, "DELETE", "/dav/demo/hello.txt", &as_finder).await;
        assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    }
}
