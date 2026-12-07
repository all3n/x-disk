//! Pure Rust asynchronous WebDAV gateway (`RFC 4918` subset) mounted onto Axum.
//! Strictly depends only on `x-disk-spec` and `x-disk-core`.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use futures::{stream, StreamExt};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tracing::{debug, instrument, warn};
use x_disk_core::auth::www_authenticate;
use x_disk_core::{ByteStream, GatewayAuth, VfsPath, VfsService, GATEWAY_CHUNK};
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
            // `204 No Content` for an overwritten resource, `201 Created` for a new one.
            let existed = state.vfs.stat(&vfs_path).await.is_ok();
            let size_hint = content_length(req.headers());
            let outcome = state
                .vfs
                .write_stream(&vfs_path, into_byte_stream(req.into_body()), size_hint)
                .await;
            match outcome {
                Ok(_) if existed => StatusCode::NO_CONTENT.into_response(),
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

    if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        let Some((start, end)) = parse_byte_range(range_hdr, total) else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
        };
        let length = end - start + 1;
        let body = response_body(state, vfs_path, head_only, start, length);

        return describe_file(
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                )
                .header(header::CONTENT_LENGTH, length.to_string()),
            &meta,
            &content_type,
            force_download,
        )
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let body = response_body(state, vfs_path, head_only, 0, total);

    describe_file(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, total.to_string()),
        &meta,
        &content_type,
        force_download,
    )
    .body(body)
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Names the file in the answer and says how a browser may take it. `/dav` sits in the
/// console's own origin with the console's token at hand, so a file that would open as a page,
/// and so run whatever is in it, is handed over as a download instead.
fn describe_file(
    builder: http::response::Builder,
    meta: &EntryMeta,
    content_type: &str,
    force_download: bool,
) -> http::response::Builder {
    let builder = builder
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, content_type)
        // The browser goes by the type named here and does not guess another one.
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    let builder = match &meta.etag {
        Some(etag) => builder.header(header::ETAG, format!("\"{etag}\"")),
        None => builder,
    };
    if force_download || opens_as_a_page(content_type) {
        builder
            .header(
                header::CONTENT_DISPOSITION,
                build_attachment_disposition(&meta.name),
            )
            // For whatever still opens one of these, a page without origin, scripts or forms.
            .header(header::CONTENT_SECURITY_POLICY, "sandbox")
    } else {
        builder
    }
}

/// Whether a browser runs what is in a file when it opens the file as a page: pages, and
/// every kind of XML, which can carry a page or turn into one.
fn opens_as_a_page(content_type: &str) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(essence.as_str(), "text/html" | "application/xhtml+xml") || essence.ends_with("xml")
}

/// The bytes `[offset, offset + length)` of `path` as a response body, or none for `HEAD`.
/// The bytes are read one gateway chunk at a time, so a download never holds more than that
/// chunk however large the file is.
fn response_body(
    state: &WebDavState,
    path: &VfsPath,
    head_only: bool,
    offset: u64,
    length: u64,
) -> Body {
    if head_only || length == 0 {
        return Body::empty();
    }
    let vfs = Arc::clone(&state.vfs);
    let chunks = stream::unfold(
        (path.clone(), offset, length),
        move |(path, offset, left)| {
            let vfs = Arc::clone(&vfs);
            async move {
                if left == 0 {
                    return None;
                }
                let range = ReadRange::slice(offset, GATEWAY_CHUNK.min(left));
                match vfs.read_range(&path, range).await {
                    Ok(chunk) => {
                        let read = chunk.len() as u64;
                        Some((
                            Ok::<_, std::io::Error>(chunk),
                            (path, offset + read, left - read),
                        ))
                    }
                    // The status line and `Content-Length` are already sent: a failed read can
                    // only end the body short, which every client reports as a truncated download.
                    Err(err) => {
                        warn!(path = %path, offset, error = %err, "download stream ended early");
                        None
                    }
                }
            }
        },
    );
    Body::from_stream(chunks)
}

/// `Content-Length` when the client declared it.
fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The request body as an ordered chunk stream; a transport failure aborts the upload.
fn into_byte_stream(body: Body) -> ByteStream {
    body.into_data_stream()
        .map(|chunk| chunk.map_err(|err| VfsError::Backend(format!("request body failed: {err}"))))
        .boxed()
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

    let dest_existed = match state.vfs.stat(&dest_path).await {
        Ok(_) => true,
        Err(VfsError::NotFound(_)) => false,
        Err(err) => return vfs_error_response(&err),
    };
    if dest_existed && !overwrite {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let status = |dest_existed: bool| {
        if dest_existed {
            StatusCode::NO_CONTENT
        } else {
            StatusCode::CREATED
        }
    };

    // `Depth: 0` on a COPY recreates the collection alone, without its members.
    if !is_move && headers.get("Depth").and_then(|v| v.to_str().ok()) == Some("0") {
        let is_collection = state
            .vfs
            .stat(src_path)
            .await
            .is_ok_and(|meta| meta.kind == EntryKind::Directory);
        if is_collection {
            return match state.vfs.mkdir(&dest_path).await {
                Ok(_) | Err(VfsError::AlreadyExists(_)) => status(dest_existed).into_response(),
                Err(err) => vfs_error_response(&err),
            };
        }
    }

    // The VFS copies or moves inside the backend when it can and otherwise streams the
    // bytes in bounded chunks, directories included.
    let outcome = if is_move {
        state.vfs.rename(src_path, &dest_path).await
    } else {
        state.vfs.copy(src_path, &dest_path).await
    };
    match outcome {
        Ok(_) => status(dest_existed).into_response(),
        Err(err) => vfs_error_response(&err),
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

    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;
    use bytes::{Bytes, BytesMut};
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
        /// `(offset, length)` of every ranged read, in order.
        reads: StdMutex<Vec<(u64, Option<u64>)>>,
        /// The chunk sizes of every streamed upload, in order, with the size hint it carried.
        uploads: StdMutex<(Vec<usize>, Vec<Option<u64>>)>,
        /// The types the driver states for a file, whatever its name says.
        mimes: RwLock<BTreeMap<String, String>>,
    }

    impl MockDriver {
        fn new(direct_url: Option<String>) -> Self {
            let mut nodes = BTreeMap::new();
            nodes.insert("/".to_string(), Node::Dir);
            Self {
                nodes: RwLock::new(nodes),
                direct_url,
                reads: StdMutex::new(Vec::new()),
                uploads: StdMutex::new((Vec::new(), Vec::new())),
                mimes: RwLock::new(BTreeMap::new()),
            }
        }

        /// Lets the driver state the type of a file, whatever its name says.
        async fn state_mime(&self, path: &str, mime: &str) {
            self.mimes
                .write()
                .await
                .insert(path.to_string(), mime.to_string());
        }

        /// `(offset, length)` of every ranged read so far.
        fn reads(&self) -> Vec<(u64, Option<u64>)> {
            self.reads.lock().unwrap().clone()
        }

        /// `(chunk sizes, size hints)` of every streamed upload so far.
        fn uploads(&self) -> (Vec<usize>, Vec<Option<u64>>) {
            self.uploads.lock().unwrap().clone()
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
                    mime_type: self.mimes.read().await.get(path.as_str()).cloned(),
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
                            mime_type: self.mimes.read().await.get(k).cloned(),
                            modified_at_ms: None,
                        },
                    });
                }
            }
            Ok(out)
        }

        async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
            self.reads
                .lock()
                .unwrap()
                .push((range.offset, range.length));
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

        /// Records what arrived, then stores it like the buffering default would.
        async fn write_stream(
            &self,
            path: &VfsPath,
            mut body: ByteStream,
            size_hint: Option<u64>,
        ) -> VfsResult<EntryMeta> {
            let mut data = BytesMut::new();
            let mut sizes = Vec::new();
            while let Some(chunk) = body.next().await {
                let chunk = chunk?;
                sizes.push(chunk.len());
                data.extend_from_slice(&chunk);
            }
            {
                let (ref mut recorded, ref mut hints) = *self.uploads.lock().unwrap();
                recorded.extend(sizes);
                hints.push(size_hint);
            }
            self.write(path, data.freeze()).await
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

    /// The log of this test binary, from the moment a test starts listening to it. A listener
    /// for one thread alone loses what it is told while other threads log without one.
    static LOG: StdMutex<Vec<u8>> = StdMutex::new(Vec::new());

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

        let driver = Arc::new(MockDriver::new(Some(
            "https://storage.invalid/hello.html".to_string(),
        )));
        driver
            .write(
                &VfsPath::parse("/hello.html").unwrap(),
                Bytes::from_static(b"<p>hello</p>"),
            )
            .await
            .unwrap();
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/demo").unwrap(), driver).unwrap();
        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: true,
                    auth: GatewayAuth::new(Some(x_disk_spec::SecretString::new(format!(
                        "{SECRET}-TOKEN"
                    )))),
                },
            ),
        );

        // Every way there is to present the credential, and a wrong one.
        let bearer = format!("Bearer {SECRET}-TOKEN");
        let basic = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("user:{SECRET}-TOKEN"))
        );
        let cookie = format!("x_disk_session={SECRET}-COOKIE");
        let wrong = format!("Bearer {SECRET}-WRONG");
        for (method, uri, authorization) in [
            ("GET", "/dav/demo/hello.html", bearer.as_str()),
            ("GET", "/dav/demo/hello.html?download=1", basic.as_str()),
            ("PROPFIND", "/dav/demo/", cookie.as_str()),
            ("PUT", "/dav/demo/hello.html", wrong.as_str()),
        ] {
            let response = send(
                &app,
                method,
                uri,
                &[
                    ("authorization", authorization.to_string()),
                    ("cookie", cookie.clone()),
                ],
                Body::empty(),
            )
            .await;
            eprintln!("{method} {uri} -> {}", response.status());
        }

        let text = String::from_utf8_lossy(&LOG.lock().unwrap()[heard_from..]).into_owned();
        assert!(
            text.contains("returning 302 direct link redirect"),
            "nothing was captured: {text}"
        );
        assert!(text.contains("handle_webdav"), "{text}");
        assert!(!text.contains(SECRET), "{text}");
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
    async fn what_opens_as_a_page_is_handed_over_as_a_download() {
        // `(name, the type the driver states, whether a browser opens it as a page)`
        let files = [
            ("page.html", None, true),
            ("page.htm", None, true),
            ("vector.svg", None, true),
            ("feed.xml", None, true),
            ("page.xhtml", None, true),
            ("doc.pdf", None, false),
            ("photo.png", None, false),
            ("clip.mp4", None, false),
            ("note.txt", None, false),
            ("data.json", None, false),
            // The type stated wins, whichever way it cuts.
            ("report.pdf", Some("text/html"), true),
            ("trap.html", Some("image/png"), false),
            ("trap.svg", Some("image/png"), false),
        ];
        let driver = Arc::new(MockDriver::new(None));
        for (name, stated, _) in files {
            let path = format!("/site/{name}");
            driver
                .write(
                    &VfsPath::parse(&path).unwrap(),
                    Bytes::from_static(b"<script>take the token</script>"),
                )
                .await
                .unwrap();
            if let Some(stated) = stated {
                driver.state_mime(&path, stated).await;
            }
        }
        let app = dav_app(Arc::clone(&driver));

        for (name, stated, opens_as_a_page) in files {
            let expected_type = stated.unwrap_or_else(|| {
                mime_guess::from_path(name)
                    .first_raw()
                    .unwrap_or("text/html")
            });
            for (method, range) in [("HEAD", None), ("GET", None), ("GET", Some("bytes=0-5"))] {
                let mut request = Request::builder()
                    .method(method)
                    .uri(format!("/dav/demo/site/{name}"));
                if let Some(range) = range {
                    request = request.header(header::RANGE, range);
                }
                let response = app
                    .clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let headers = response.headers().clone();
                let expected = if range.is_some() {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                };
                assert_eq!(response.status(), expected, "{name} {range:?}");
                assert_eq!(headers[header::CONTENT_TYPE], expected_type, "{name}");
                assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{name}");
                assert_eq!(headers[header::ACCEPT_RANGES], "bytes", "{name} {range:?}");
                if opens_as_a_page {
                    let disposition = headers[header::CONTENT_DISPOSITION]
                        .to_str()
                        .unwrap()
                        .to_string();
                    assert!(
                        disposition.starts_with("attachment;"),
                        "{name}: {disposition}"
                    );
                    assert!(
                        disposition.contains(&format!("filename=\"{name}\"")),
                        "{disposition}"
                    );
                    assert_eq!(
                        headers[header::CONTENT_SECURITY_POLICY],
                        "sandbox",
                        "{name}"
                    );
                } else {
                    assert!(!headers.contains_key(header::CONTENT_DISPOSITION), "{name}");
                    assert!(
                        !headers.contains_key(header::CONTENT_SECURITY_POLICY),
                        "{name}"
                    );
                }
            }
        }

        // Asking for a download still gives one, whatever the type.
        for name in ["doc.pdf", "page.html"] {
            let response = send(
                &app,
                "GET",
                &format!("/dav/demo/site/{name}?download=1"),
                &[],
                Body::empty(),
            )
            .await;
            let disposition = response.headers()[header::CONTENT_DISPOSITION]
                .to_str()
                .unwrap()
                .to_string();
            assert!(
                disposition.starts_with("attachment;"),
                "{name}: {disposition}"
            );
        }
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

    fn dav_app(driver: Arc<MockDriver>) -> Router {
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/demo").unwrap(), driver).unwrap();
        Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    ..WebDavConfig::default()
                },
            ),
        )
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, String)],
        body: Body,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        app.clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn text(response: Response) -> String {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn stream_of(chunks: Vec<Vec<u8>>) -> Body {
        Body::from_stream(
            stream::iter(chunks).map(|chunk| Ok::<_, std::io::Error>(Bytes::from(chunk))),
        )
    }

    #[tokio::test]
    async fn webdav_put_streams_the_body_instead_of_buffering_it() {
        let driver = Arc::new(MockDriver::new(None));
        let app = dav_app(Arc::clone(&driver));

        // The chunks reach the driver as they arrive, with the announced length.
        let body = vec![vec![0; 5], vec![1; 7], vec![2; 3]];
        let put = send(
            &app,
            "PUT",
            "/dav/demo/streamed.bin",
            &[("content-length", "15".to_string())],
            stream_of(body),
        )
        .await;
        assert_eq!(put.status(), StatusCode::CREATED);
        assert_eq!(driver.uploads(), (vec![5, 7, 3], vec![Some(15)]));

        // Overwriting an existing resource answers `204`, creating one `201`.
        let again = send(
            &app,
            "PUT",
            "/dav/demo/streamed.bin",
            &[("content-length", "2".to_string())],
            stream_of(vec![vec![9; 2]]),
        )
        .await;
        assert_eq!(again.status(), StatusCode::NO_CONTENT);
        let stored = driver
            .read_range(&VfsPath::parse("/streamed.bin").unwrap(), ReadRange::full())
            .await
            .unwrap();
        assert_eq!(stored.as_ref(), &[9, 9]);

        // A collection cannot become a file: refused before any byte is read.
        send(&app, "MKCOL", "/dav/demo/docs", &[], Body::empty()).await;
        let onto_dir = send(
            &app,
            "PUT",
            "/dav/demo/docs",
            &[],
            stream_of(vec![vec![0; 64]]),
        )
        .await;
        assert_eq!(onto_dir.status(), StatusCode::CONFLICT);
        let (sizes, _) = driver.uploads();
        assert_eq!(
            sizes,
            vec![5, 7, 3, 2],
            "nothing must be read for a refused upload"
        );
    }

    #[tokio::test]
    async fn webdav_get_streams_large_files_in_bounded_chunks() {
        const SIZE: usize = 20 * 1024 * 1024;
        let content: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
        let driver = Arc::new(MockDriver::new(None));
        driver
            .write(
                &VfsPath::parse("/big.bin").unwrap(),
                Bytes::from(content.clone()),
            )
            .await
            .unwrap();
        let app = dav_app(Arc::clone(&driver));

        let get = send(&app, "GET", "/dav/demo/big.bin", &[], Body::empty()).await;
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(
            get.headers().get(header::CONTENT_LENGTH).unwrap(),
            SIZE.to_string().as_str()
        );
        let received = get.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(received.as_ref(), content.as_slice());

        // Three gateway chunks of at most 8 MiB, never the whole object.
        let chunk = GATEWAY_CHUNK;
        assert_eq!(
            driver.reads(),
            vec![
                (0, Some(chunk)),
                (chunk, Some(chunk)),
                (2 * chunk, Some(SIZE as u64 - 2 * chunk))
            ]
        );

        // A large range is streamed the same way.
        driver.reads.lock().unwrap().clear();
        let range = send(
            &app,
            "GET",
            "/dav/demo/big.bin",
            &[(header::RANGE.as_str(), format!("bytes=0-{}", 2 * chunk - 1))],
            Body::empty(),
        )
        .await;
        assert_eq!(range.status(), StatusCode::PARTIAL_CONTENT);
        let received = range.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(received.as_ref(), &content[..(2 * chunk) as usize]);
        assert_eq!(driver.reads(), vec![(0, Some(chunk)), (chunk, Some(chunk))]);

        // `HEAD` announces the length without reading.
        driver.reads.lock().unwrap().clear();
        let head = send(&app, "HEAD", "/dav/demo/big.bin", &[], Body::empty()).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert!(driver.reads().is_empty());
    }

    #[tokio::test]
    async fn webdav_copy_and_move_collections_recursively() {
        let driver = Arc::new(MockDriver::new(None));
        let app = dav_app(Arc::clone(&driver));

        for (method, uri, body) in [
            ("PUT", "/dav/demo/a.txt", "alpha".to_string()),
            ("MKCOL", "/dav/demo/dir", String::new()),
            ("PUT", "/dav/demo/dir/inner.txt", "inner".to_string()),
            ("MKCOL", "/dav/demo/dir/empty", String::new()),
        ] {
            let response = send(&app, method, uri, &[], Body::from(body)).await;
            assert_eq!(response.status(), StatusCode::CREATED, "{method} {uri}");
        }

        // COPY follows the whole tree, empty collections included, and leaves the source.
        let copy = send(
            &app,
            "COPY",
            "/dav/demo/dir",
            &[("Destination", "/dav/demo/copy".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(copy.status(), StatusCode::CREATED);
        let inner = send(&app, "GET", "/dav/demo/copy/inner.txt", &[], Body::empty()).await;
        assert_eq!(text(inner).await, "inner");
        let empty = send(
            &app,
            "PROPFIND",
            "/dav/demo/copy/empty",
            &[("Depth", "0".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(empty.status(), StatusCode::MULTI_STATUS);
        assert!(
            text(send(&app, "GET", "/dav/demo/dir/inner.txt", &[], Body::empty()).await).await
                == "inner"
        );

        // `Depth: 0` copies the collection alone.
        let shallow = send(
            &app,
            "COPY",
            "/dav/demo/dir",
            &[
                ("Destination", "/dav/demo/shallow".to_string()),
                ("Depth", "0".to_string()),
            ],
            Body::empty(),
        )
        .await;
        assert_eq!(shallow.status(), StatusCode::CREATED);
        let listing = text(
            send(
                &app,
                "PROPFIND",
                "/dav/demo/shallow",
                &[("Depth", "1".to_string())],
                Body::empty(),
            )
            .await,
        )
        .await;
        assert!(listing.contains("/dav/demo/shallow/") && !listing.contains("inner.txt"));

        // A file cannot replace a collection, and `Overwrite: F` is honoured.
        let onto_dir = send(
            &app,
            "COPY",
            "/dav/demo/a.txt",
            &[("Destination", "/dav/demo/copy".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(onto_dir.status(), StatusCode::CONFLICT);
        let kept = send(
            &app,
            "COPY",
            "/dav/demo/a.txt",
            &[
                ("Destination", "/dav/demo/copy/inner.txt".to_string()),
                ("Overwrite", "F".to_string()),
            ],
            Body::empty(),
        )
        .await;
        assert_eq!(kept.status(), StatusCode::PRECONDITION_FAILED);

        // MOVE relocates the tree and removes the source; an overwritten file answers `204`.
        let moved = send(
            &app,
            "MOVE",
            "/dav/demo/dir",
            &[("Destination", "/dav/demo/moved".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(moved.status(), StatusCode::CREATED);
        assert_eq!(
            send(&app, "PROPFIND", "/dav/demo/dir", &[], Body::empty())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            text(send(&app, "GET", "/dav/demo/moved/inner.txt", &[], Body::empty()).await).await,
            "inner"
        );
        let replaced = send(
            &app,
            "MOVE",
            "/dav/demo/a.txt",
            &[("Destination", "/dav/demo/moved/inner.txt".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(replaced.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            text(send(&app, "GET", "/dav/demo/moved/inner.txt", &[], Body::empty()).await).await,
            "alpha"
        );
        // A moved file leaves its old name: a move is not a copy.
        assert_eq!(
            send(&app, "GET", "/dav/demo/a.txt", &[], Body::empty())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );

        // Nothing can move into its own subtree.
        let into_itself = send(
            &app,
            "MOVE",
            "/dav/demo/moved",
            &[("Destination", "/dav/demo/moved/inside".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(into_itself.status(), StatusCode::BAD_REQUEST);
    }
}
