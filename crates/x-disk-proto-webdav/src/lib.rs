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
use futures::{stream, StreamExt};

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tracing::{debug, instrument, warn};
use x_disk_core::auth::www_authenticate;
use x_disk_core::{ByteStream, GatewayAuth, VfsPath, VfsService, GATEWAY_CHUNK};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, ReadRoute, VfsError, VfsResult};

use crate::lock::{asked, asked_timeout, Asked, Lock, LockTable, Precondition, Reach};

mod lock;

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
    /// Rejects mutating methods (`PUT`, `MKCOL`, `DELETE`, `COPY`, `MOVE`, `PROPPATCH`, `LOCK`,
    /// `UNLOCK`) with `403 Forbidden`.
    pub read_only: bool,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            mount_prefix: "/dav".to_string(),
            allow_direct_link: true,
            auth: GatewayAuth::default(),
            read_only: false,
        }
    }
}

#[derive(Clone)]
struct WebDavState {
    vfs: Arc<VfsService>,
    config: WebDavConfig,
    /// The locks of the process, shared by every request to this router.
    locks: Arc<LockTable>,
}

/// Builds an Axum [`Router`] exposing WebDAV methods (`OPTIONS`, `PROPFIND`, `GET`, `HEAD`,
/// `PUT`, `MKCOL`, `DELETE`, `COPY`, `MOVE`, `LOCK`, `UNLOCK`) backed by [`VfsService`].
pub fn webdav_router(vfs: Arc<VfsService>, config: WebDavConfig) -> Router {
    let state = WebDavState {
        vfs,
        config,
        locks: Arc::default(),
    };
    Router::new()
        .route("/", any(handle_webdav))
        .route("/{*path}", any(handle_webdav))
        .with_state(state)
}

#[instrument(skip(state, req), fields(method = %req.method(), uri = %req.uri().path()))]
async fn handle_webdav(State(state): State<WebDavState>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let headers = &parts.headers;
    let query_str = parts.uri.query().unwrap_or("");
    let force_proxy = query_has_truthy_flag(query_str, "proxy");
    let force_download = query_has_truthy_flag(query_str, "download");
    // `OPTIONS` stays public so clients can probe the server before signing in. Handle it
    // before decoding the path or evaluating `If` headers to avoid unauthenticated oracles.
    if method == Method::OPTIONS {
        return Response::builder()
            .status(StatusCode::OK)
            .header("DAV", "1, 2")
            .header(
                header::ALLOW,
                "OPTIONS, GET, HEAD, PUT, DELETE, MKCOL, PROPFIND, PROPPATCH, COPY, MOVE, LOCK, UNLOCK",
            )
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    if state.config.auth.authorize(headers).is_err() {
        return unauthenticated();
    }
    if state.config.read_only
        && matches!(
            method.as_str(),
            "PUT" | "MKCOL" | "DELETE" | "COPY" | "MOVE" | "PROPPATCH" | "LOCK" | "UNLOCK"
        )
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let vfs_path = match decode_vfs_path(parts.uri.path()) {
        Ok(p) => p,
        Err(err) => return vfs_error_response(&err),
    };

    // An `If` header is a condition on the request, whatever the method (RFC 4918, section
    // 10.4): the request goes ahead only if one of its lists holds.
    let precondition = match headers.get("If").and_then(|v| v.to_str().ok()) {
        Some(raw) => match Precondition::read(raw, &vfs_path, &|tag| {
            parse_destination_header(tag, &state.config.mount_prefix).ok()
        }) {
            Some(precondition) if precondition.holds(&state.vfs, &state.locks).await => {
                Some(precondition)
            }
            Some(_) => return StatusCode::PRECONDITION_FAILED.into_response(),
            None => {
                return (StatusCode::BAD_REQUEST, "malformed If header").into_response();
            }
        },
        None => None,
    };

    // A change stands against every lock that covers what it changes, and against every lock
    // taken below what it takes away whole. Each has to have been shown in the `If` header.
    let stands_against = |paths: &[VfsPath]| {
        paths
            .iter()
            .flat_map(|path| state.locks.covering(path))
            .chain(paths.iter().flat_map(|path| state.locks.below(path)))
            .any(|held| !precondition.as_ref().is_some_and(|p| p.shows(&held)))
    };

    match method.as_str() {
        "PROPFIND" => handle_propfind(&state, &vfs_path, headers).await,
        "GET" => {
            handle_get_or_head(
                &state,
                &vfs_path,
                headers,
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
                headers,
                true,
                force_proxy,
                force_download,
            )
            .await
        }
        "PUT" => {
            if stands_against(std::slice::from_ref(&vfs_path)) {
                return StatusCode::LOCKED.into_response();
            }
            // `204 No Content` for an overwritten resource, `201 Created` for a new one.
            let existed = state.vfs.stat(&vfs_path).await.is_ok();
            let size_hint = content_length(headers);
            let outcome = state
                .vfs
                .write_stream(&vfs_path, into_byte_stream(body), size_hint)
                .await;
            match outcome {
                Ok(_) if existed => StatusCode::NO_CONTENT.into_response(),
                Ok(_) => StatusCode::CREATED.into_response(),
                Err(err) => vfs_error_response(&err),
            }
        }
        "MKCOL" => {
            if stands_against(std::slice::from_ref(&vfs_path)) {
                return StatusCode::LOCKED.into_response();
            }
            match state.vfs.mkdir(&vfs_path).await {
                Ok(_) => StatusCode::CREATED.into_response(),
                Err(err) => vfs_error_response(&err),
            }
        }
        "DELETE" => {
            if stands_against(std::slice::from_ref(&vfs_path)) {
                return StatusCode::LOCKED.into_response();
            }
            match state.vfs.delete(&vfs_path).await {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(err) => vfs_error_response(&err),
            }
        }
        "COPY" => {
            handle_copy_or_move(&state, &vfs_path, headers, precondition.as_ref(), false).await
        }
        "MOVE" => {
            handle_copy_or_move(&state, &vfs_path, headers, precondition.as_ref(), true).await
        }
        "PROPPATCH" => {
            if stands_against(std::slice::from_ref(&vfs_path)) {
                return StatusCode::LOCKED.into_response();
            }
            handle_proppatch(&state, &vfs_path, body).await
        }
        "LOCK" => handle_lock(&state, &vfs_path, headers, precondition.as_ref(), body).await,
        "UNLOCK" => handle_unlock(&state, &vfs_path, headers),
        other if other == Method::POST.as_str() => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// A client that carries a modified time with its content (`PROPPATCH`, `getlastmodified`):
/// the drive keeps it when it can (section 4), and is accepted and dropped when it cannot.
/// macOS's WebDAV client never sends this, so on that route the time is not kept (section 14).
async fn handle_proppatch(
    state: &WebDavState,
    vfs_path: &VfsPath,
    body: axum::body::Body,
) -> Response {
    // The property update is one small XML document; what is looked for is the one value.
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    let said = String::from_utf8_lossy(&bytes);
    let Some((open_at, tag_len)) = find_open_tag(&said, "getlastmodified") else {
        // A property other than the modified time carries nothing this gateway keeps.
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    let rest = &said[open_at + tag_len..];
    let Some(close) = rest.find('>') else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let value_end = rest[close + 1..]
        .find("</")
        .map(|at| close + 1 + at)
        .unwrap_or(rest.len());
    let Some(modified_at_ms) = modified_at_ms_of(rest[close + 1..value_end].trim()) else {
        return (StatusCode::BAD_REQUEST, "unreadable getlastmodified").into_response();
    };
    match state.vfs.set_mtime(vfs_path, modified_at_ms).await {
        Ok(()) => {
            let href = href_of(&state.config.mount_prefix, vfs_path.as_str(), false);
            (
                StatusCode::MULTI_STATUS,
                [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
                format!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">\n                     <D:response>\n<D:href>{}</D:href>\n<D:propstat>\n<D:prop>\n                     <D:getlastmodified/>\n</D:prop>\n<D:status>HTTP/1.1 200 OK</D:status>\n                     </D:propstat>\n</D:response>\n</D:multistatus>\n",
                    escape_xml(&href)
                ),
            )
                .into_response()
        }
        Err(err) => vfs_error_response(&err),
    }
}

/// Locates the last `<local>` or `<prefix:local>` opening tag in `xml`.
fn find_open_tag(xml: &str, local: &str) -> Option<(usize, usize)> {
    let mut found = None;
    for (at, _) in xml.match_indices('<') {
        let rest = &xml[at + 1..];
        let name: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
            .collect();
        let is_match = name == local
            || name
                .split_once(':')
                .is_some_and(|(p, l)| !p.is_empty() && l == local);
        if is_match && rest[name.len()..].starts_with([' ', '\t', '\r', '\n', '>']) {
            found = Some((at, 1 + name.len()));
        }
    }
    found
}

/// What `getlastmodified` says as Unix milliseconds: HTTP dates are RFC 1123, clients in the
/// wild also send RFC 3339.
fn modified_at_ms_of(text: &str) -> Option<i64> {
    const MONTHS: [(&str, u32); 12] = [
        ("Jan", 1),
        ("Feb", 2),
        ("Mar", 3),
        ("Apr", 4),
        ("May", 5),
        ("Jun", 6),
        ("Jul", 7),
        ("Aug", 8),
        ("Sep", 9),
        ("Oct", 10),
        ("Nov", 11),
        ("Dec", 12),
    ];
    let tokens: Vec<&str> = text
        .split([' ', ',', 'T'])
        .filter(|part| !part.is_empty())
        .collect();

    // RFC 1123: `Mon, 07 Dec 2026 12:00:00 GMT` - the weekday says nothing, and is not
    // always there, so the month names where the date starts.
    let month_at = tokens
        .iter()
        .position(|token| MONTHS.iter().any(|(name, _)| name == token));
    if let Some(month_at) = month_at {
        if month_at >= 1 && tokens.len() >= month_at + 3 {
            let day = tokens[month_at - 1].parse::<i64>().ok()?;
            let month = MONTHS.iter().find(|(name, _)| *name == tokens[month_at])?.1;
            let year = tokens[month_at + 1].parse::<i64>().ok()?;
            let clock: Vec<i64> = tokens[month_at + 2]
                .split(':')
                .filter_map(|part| part.parse().ok())
                .collect();
            if clock.len() != 3 {
                return None;
            }
            let mut ms = days_from_civil(year, month, day) * 86_400_000
                + clock[0] * 3_600_000
                + clock[1] * 60_000
                + clock[2] * 1000;
            // A zone that is not UTC comes off the wall clock.
            if let Some(zone) = tokens.get(month_at + 3) {
                if *zone != "GMT" && *zone != "UTC" {
                    let sign = if zone.starts_with('-') { -1 } else { 1 };
                    let digits: String = zone.chars().filter(|c| c.is_ascii_digit()).collect();
                    if let Ok(offset) = digits.parse::<i64>() {
                        ms -= sign * (offset / 100 * 3_600_000 + (offset % 100) * 60_000);
                    }
                }
            }
            return Some(ms);
        }
    }

    // RFC 3339: `2026-12-07T12:00:00Z` or with `+hh:mm`/`-hh:mm` and optional fractional secs.
    let (date_text, rest) = text.split_once(['T', ' '])?;
    let date: Vec<i64> = date_text
        .split('-')
        .filter_map(|part| part.parse().ok())
        .collect();
    if date.len() != 3 {
        return None;
    }
    let rest = rest.trim_end_matches(['Z', 'z']);
    let (clock_text, zone) = match rest.rsplit_once(['+', '-']) {
        Some((clock, zone)) => (clock, Some((rest.contains('+'), zone))),
        None => (rest, None),
    };
    let clock_whole = clock_text.split('.').next().unwrap_or(clock_text);
    let clock: Vec<i64> = clock_whole
        .split(':')
        .filter_map(|part| part.parse().ok())
        .collect();
    if clock.len() != 3 {
        return None;
    }
    let mut ms = days_from_civil(date[0], date[1] as u32, date[2]) * 86_400_000
        + clock[0] * 3_600_000
        + clock[1] * 60_000
        + clock[2] * 1000;
    if let Some((ahead, zone)) = zone {
        let digits: String = zone.chars().filter(|c| c.is_ascii_digit()).collect();
        if let Ok(offset) = digits.parse::<i64>() {
            let offset = offset / 100 * 3_600_000 + (offset % 100) * 60_000;
            ms += if ahead { -offset } else { offset };
        }
    }
    Some(ms)
}

/// Days from 1970-01-01 to a date in the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: u32, day: i64) -> i64 {
    let month = month as i64;
    let (year, month) = if month <= 2 {
        (year - 1, month + 12)
    } else {
        (year, month)
    };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month - 3) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `401` with the challenge that makes WebDAV clients ask for credentials.
fn unauthenticated() -> Response {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, www_authenticate())
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Takes or extends a lock (`vfs-semantics.md`, section 2).
async fn handle_lock(
    state: &WebDavState,
    vfs_path: &VfsPath,
    headers: &HeaderMap,
    precondition: Option<&Precondition>,
    body: Body,
) -> Response {
    let reach = Reach::of_depth(headers.get("Depth").and_then(|v| v.to_str().ok()));
    let seconds = asked_timeout(headers.get("Timeout").and_then(|v| v.to_str().ok())).as_secs();
    let body = match read_up_to(body, 64 * 1024).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let asked = match asked(&body) {
        Ok(asked) => asked,
        Err(()) => return (StatusCode::BAD_REQUEST, "malformed lockinfo").into_response(),
    };

    let found = match state.vfs.stat(vfs_path).await {
        Ok(meta) => Some(meta),
        Err(VfsError::NotFound(_)) => None,
        Err(err) => return vfs_error_response(&err),
    };
    let directory = found
        .as_ref()
        .is_some_and(|meta| meta.kind == EntryKind::Directory);
    match asked {
        // No body: the lock named in the `If` header, which has to be on this resource.
        Asked::Extend => {
            let extended = match state.locks.on(vfs_path) {
                Some(held) if precondition.is_some_and(|p| p.shows(&held)) => {
                    state.locks.extend(vfs_path, &held.token, seconds)
                }
                _ => None,
            };
            match extended {
                Some(held) => lock_answer(StatusCode::OK, &held, directory, state),
                None => StatusCode::PRECONDITION_FAILED.into_response(),
            }
        }
        Asked::Other => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "only exclusive write locks are given",
        )
            .into_response(),
        // Only a new lock has to be told how far it reaches.
        Asked::Take { owner } => match reach {
            None => (StatusCode::BAD_REQUEST, "Depth must be 0, 1 or infinity").into_response(),
            Some(reach) => {
                let taken = state.locks.take(vfs_path.clone(), reach, owner, seconds);
                match taken {
                    Ok(held) => {
                        // A lock may be taken on what is not there yet: it comes into being
                        // empty, and the lock goes again if that cannot be. Re-check existence
                        // first so a concurrently created file is not overwritten.
                        let mut created_empty = false;
                        if found.is_none() {
                            match state.vfs.stat(vfs_path).await {
                                Ok(_) => {}
                                Err(VfsError::NotFound(_)) => {
                                    if let Err(err) = state.vfs.write(vfs_path, Bytes::new()).await
                                    {
                                        state.locks.release(vfs_path, &held.token);
                                        return vfs_error_response(&err);
                                    }
                                    created_empty = true;
                                }
                                Err(err) => {
                                    state.locks.release(vfs_path, &held.token);
                                    return vfs_error_response(&err);
                                }
                            }
                        }
                        let status = if created_empty {
                            StatusCode::CREATED
                        } else {
                            StatusCode::OK
                        };
                        lock_answer(status, &held, directory, state)
                    }
                    Err(Some(_)) => StatusCode::LOCKED.into_response(),
                    Err(None) => StatusCode::INSUFFICIENT_STORAGE.into_response(),
                }
            }
        },
    }
}

/// The answer to a `LOCK` that worked: the lock in a header and in the body.
fn lock_answer(status: StatusCode, held: &Lock, directory: bool, state: &WebDavState) -> Response {
    let root_href = href_of(&state.config.mount_prefix, held.root.as_str(), directory);
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:prop xmlns:D=\"DAV:\">\
         <D:lockdiscovery>{}</D:lockdiscovery></D:prop>\n",
        held.activelock(&root_href)
    );
    Response::builder()
        .status(status)
        .header("Lock-Token", format!("<{}>", held.token))
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(xml))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Drops the lock named in the `Lock-Token` header.
fn handle_unlock(state: &WebDavState, vfs_path: &VfsPath, headers: &HeaderMap) -> Response {
    let token = headers
        .get("Lock-Token")
        .and_then(|v| v.to_str().ok())
        .map(|raw| raw.trim().trim_matches(['<', '>']));
    match token {
        Some(token) if state.locks.release(vfs_path, token) => {
            StatusCode::NO_CONTENT.into_response()
        }
        Some(_) => StatusCode::CONFLICT.into_response(),
        None => (StatusCode::BAD_REQUEST, "missing Lock-Token header").into_response(),
    }
}

/// The body of a request that carries something other than a file, or `413` once it is past
/// `limit`.
async fn read_up_to(body: Body, limit: usize) -> Result<Vec<u8>, Response> {
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                return Err(vfs_error_response(&VfsError::Backend(format!(
                    "request body failed: {err}"
                ))));
            }
        };
        if bytes.len() + chunk.len() > limit {
            return Err(StatusCode::PAYLOAD_TOO_LARGE.into_response());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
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

    let xml = render_multistatus_xml(&state.config.mount_prefix, &items, &state.locks);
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
    let builder = match meta.modified_at_ms.and_then(format_http_date) {
        Some(date) => builder.header(header::LAST_MODIFIED, date),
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
    matches!(
        essence.as_str(),
        "text/html" | "application/xhtml+xml" | "multipart/related" | "message/rfc822" | "text/xsl"
    ) || essence.ends_with("xml")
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
                    Ok(chunk) if chunk.is_empty() => None,
                    Ok(chunk) => {
                        let chunk = if (chunk.len() as u64) > left {
                            chunk.slice(..left as usize)
                        } else {
                            chunk
                        };
                        let read = chunk.len() as u64;
                        Some((
                            Ok::<_, std::io::Error>(chunk),
                            (path, offset + read, left.saturating_sub(read)),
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
    precondition: Option<&Precondition>,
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

    // What goes away whole is the source of a move and the destination it replaces.
    let mut changed = vec![dest_path.clone()];
    if is_move {
        changed.push(src_path.clone());
    }
    let stands_against = changed
        .iter()
        .flat_map(|path| state.locks.covering(path))
        .chain(changed.iter().flat_map(|path| state.locks.below(path)))
        .any(|held| !precondition.is_some_and(|p| p.shows(&held)));
    if stands_against {
        return StatusCode::LOCKED.into_response();
    }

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
    let path_part = if raw
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
    {
        let rest = &raw[7..];
        let idx = rest.find('/').unwrap_or(rest.len());
        &rest[idx..]
    } else if raw
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        let rest = &raw[8..];
        let idx = rest.find('/').unwrap_or(rest.len());
        &rest[idx..]
    } else {
        raw
    };
    let without_query = path_part.split(['?', '#']).next().unwrap_or(path_part);
    let prefix = mount_prefix.trim_end_matches('/');
    let stripped = if !prefix.is_empty() {
        let Some(rest) = without_query.strip_prefix(prefix) else {
            return Err(VfsError::InvalidPath(raw.to_string()));
        };
        if !rest.is_empty() && !rest.starts_with('/') {
            return Err(VfsError::InvalidPath(raw.to_string()));
        }
        rest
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

/// Formats Unix milliseconds as an RFC 1123 HTTP date (`Mon, 07 Dec 2026 12:00:00 GMT`).
fn format_http_date(ms: i64) -> Option<String> {
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    let weekday = WEEKDAYS[days.rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    let month_name = MONTHS[(month - 1) as usize];
    let hour = day_secs / 3600;
    let minute = (day_secs % 3600) / 60;
    let second = day_secs % 60;
    Some(format!(
        "{weekday}, {day:02} {month_name} {year:04} {hour:02}:{minute:02}:{second:02} GMT"
    ))
}

fn civil_from_days(days: i64) -> (i64, u32, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d)
}

fn render_multistatus_xml(mount_prefix: &str, entries: &[EntryMeta], locks: &LockTable) -> String {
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
        // What may be locked here, and what is (`vfs-semantics.md`, section 2).
        out.push_str(
            "        <D:supportedlock><D:lockentry><D:lockscope><D:exclusive/></D:lockscope>\
             <D:locktype><D:write/></D:locktype></D:lockentry></D:supportedlock>\n",
        );
        let told = VfsPath::parse(&entry.path)
            .ok()
            .map(|path| {
                locks
                    .covering(&path)
                    .into_iter()
                    .map(|held| {
                        let lock_href = if held.root == path {
                            href.clone()
                        } else {
                            href_of(prefix, held.root.as_str(), true)
                        };
                        held.activelock(&lock_href)
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "        <D:lockdiscovery>{told}</D:lockdiscovery>\n"
        ));
        if let Some(date) = entry.modified_at_ms.and_then(format_http_date) {
            out.push_str(&format!(
                "        <D:getlastmodified>{date}</D:getlastmodified>\n"
            ));
        }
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
    href_of(prefix, &entry.path, entry.kind == EntryKind::Directory)
}

/// Where the resource at `path` of the VFS lives under `mount_prefix`, its segments encoded.
fn href_of(prefix: &str, path: &str, directory: bool) -> String {
    let raw_full = if path == "/" {
        if prefix.is_empty() {
            "/".to_string()
        } else {
            format!("{prefix}/")
        }
    } else if prefix.is_empty() {
        path.to_string()
    } else {
        format!("{prefix}{path}")
    };

    let encoded_segments: Vec<String> = raw_full
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| utf8_percent_encode(seg, SEGMENT_ENCODE_SET).to_string())
        .collect();

    if encoded_segments.is_empty() {
        "/".to_string()
    } else if directory {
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
        /// Set when nothing may be stored.
        refuses_writes: StdMutex<bool>,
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
                refuses_writes: StdMutex::new(false),
            }
        }

        /// Makes every store fail, or succeed again.
        fn refuse_writes(&self, refuse: bool) {
            *self.refuses_writes.lock().unwrap() = refuse;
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
                supports_set_mtime: false,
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
            if *self.refuses_writes.lock().unwrap() {
                return Err(VfsError::PermissionDenied(
                    "nothing may be stored".to_string(),
                ));
            }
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
                    ..WebDavConfig::default()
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
                    ..WebDavConfig::default()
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
            ("LOCK", "/dav/demo/hello.txt"),
            ("UNLOCK", "/dav/demo/hello.txt"),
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
        let allowed = probe.headers()[header::ALLOW].to_str().unwrap();
        assert_eq!(
            allowed,
            "OPTIONS, GET, HEAD, PUT, DELETE, MKCOL, PROPFIND, PROPPATCH, COPY, MOVE, LOCK, UNLOCK"
        );
        assert_eq!(probe.headers()["DAV"], "1, 2");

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
        let token = "dav-token";
        let auth = GatewayAuth::new(Some(x_disk_spec::SecretString::new(token)));
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/drive").unwrap(), Arc::new(LockedOutDriver))
            .unwrap();
        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    auth,
                    ..WebDavConfig::default()
                },
            ),
        );

        // Without the gateway's token it is the caller's own `401`, challenge included.
        let anonymous = send(&app, "PROPFIND", "/dav/drive/", &[], Body::empty()).await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        assert!(anonymous.headers().get(header::WWW_AUTHENTICATE).is_some());

        // With it, the drive's refusal is `502` and brings no challenge: another password
        // would not help.
        let as_gateway = [("Authorization", format!("Bearer {token}"))];
        for (method, uri) in [("PROPFIND", "/dav/drive/"), ("GET", "/dav/drive/file.txt")] {
            let refused = send(&app, method, uri, &as_gateway, Body::empty()).await;
            assert_eq!(refused.status(), StatusCode::BAD_GATEWAY, "{method} {uri}");
            assert!(refused.headers().get(header::WWW_AUTHENTICATE).is_none());
            assert!(
                text(refused).await.contains("drive credentials expired"),
                "{method} {uri}"
            );
        }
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

    const LOCKINFO: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
        <D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/></D:lockscope>\
        <D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>";

    /// Takes an exclusive write lock on `uri` and returns what shows it.
    async fn take_lock(app: &Router, uri: &str, depth: &str, timeout: &str) -> String {
        let response = send(
            app,
            "LOCK",
            uri,
            &[
                ("Depth", depth.to_string()),
                ("Timeout", timeout.to_string()),
            ],
            Body::from(LOCKINFO),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        response.headers()["Lock-Token"]
            .to_str()
            .unwrap()
            .trim_matches(['<', '>'])
            .to_string()
    }

    async fn put(
        app: &Router,
        uri: &str,
        headers: &[(&str, String)],
        content: &'static str,
    ) -> StatusCode {
        send(app, "PUT", uri, headers, Body::from(content))
            .await
            .status()
    }

    #[tokio::test]
    async fn a_lock_lets_only_who_shows_its_token_write_until_it_is_dropped() {
        let app = dav_app(Arc::new(MockDriver::new(None)));
        let file = "/dav/demo/file.txt";
        assert_eq!(put(&app, file, &[], "one").await, StatusCode::CREATED);

        // What macOS asks for: the resource alone, for ten minutes.
        let response = send(
            &app,
            "LOCK",
            file,
            &[
                ("Depth", "0".to_string()),
                ("Timeout", "Second-600".to_string()),
            ],
            Body::from(LOCKINFO),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let token = response.headers()["Lock-Token"]
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            token.starts_with("<opaquelocktoken:") && token.ends_with('>'),
            "{token}"
        );
        let told = text(response).await;
        assert!(told.contains("<D:lockdiscovery><D:activelock>"), "{told}");
        assert!(
            told.contains("<D:lockscope><D:exclusive/></D:lockscope>"),
            "{told}"
        );
        assert!(
            told.contains("<D:locktype><D:write/></D:locktype>"),
            "{told}"
        );
        assert!(told.contains("<D:depth>0</D:depth>"), "{told}");
        assert!(told.contains("<D:owner>tester</D:owner>"), "{told}");
        assert!(told.contains("<D:timeout>Second-600</D:timeout>"), "{told}");
        assert!(
            told.contains(&format!(
                "<D:locktoken><D:href>{}</D:href></D:locktoken>",
                token.trim_matches(['<', '>'])
            )),
            "{told}"
        );
        assert!(
            told.contains("<D:lockroot><D:href>/dav/demo/file.txt</D:href></D:lockroot>"),
            "{told}"
        );
        let shown = format!("(<{}>)", token.trim_matches(['<', '>']));

        // The lock is found by whoever looks.
        let listing = send(
            &app,
            "PROPFIND",
            file,
            &[("Depth", "0".to_string())],
            Body::empty(),
        )
        .await;
        let listing = text(listing).await;
        assert!(listing.contains("<D:supportedlock><D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry></D:supportedlock>"), "{listing}");
        assert!(
            listing.contains("<D:lockdiscovery><D:activelock>"),
            "{listing}"
        );
        assert!(
            listing.contains(&format!(
                "<D:href>{}</D:href>",
                token.trim_matches(['<', '>'])
            )),
            "{listing}"
        );

        // A second locker is refused, and so are the kinds of lock not given.
        let response = send(
            &app,
            "LOCK",
            file,
            &[("Depth", "0".to_string())],
            Body::from(LOCKINFO),
        )
        .await;
        assert_eq!(response.status(), StatusCode::LOCKED);
        let shared = LOCKINFO.replace("<D:exclusive/>", "<D:shared/>");
        let response = send(
            &app,
            "LOCK",
            "/dav/demo/other.txt",
            &[("Depth", "0".to_string())],
            Body::from(shared),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let response = send(&app, "LOCK", file, &[], Body::from(LOCKINFO)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = send(
            &app,
            "LOCK",
            file,
            &[("Depth", "0".to_string())],
            Body::from("<lockinfo>"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Writing without the token, or with one that is not this lock's, changes nothing.
        assert_eq!(put(&app, file, &[], "two").await, StatusCode::LOCKED);
        let unknown = send(
            &app,
            "PUT",
            file,
            &[("If", "(<opaquelocktoken:nobody>)".to_string())],
            Body::from("two"),
        )
        .await;
        assert_eq!(unknown.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            send(&app, "DELETE", file, &[], Body::empty())
                .await
                .status(),
            StatusCode::LOCKED
        );
        assert_eq!(
            send(
                &app,
                "MOVE",
                "/dav/demo/file.txt",
                &[("Destination", "/dav/demo/moved.txt".to_string())],
                Body::empty()
            )
            .await
            .status(),
            StatusCode::LOCKED
        );
        assert_eq!(
            text(send(&app, "GET", file, &[], Body::empty()).await).await,
            "one"
        );

        // Showing the token lets the write through.
        assert_eq!(
            put(&app, file, &[("If", shown.clone())], "two").await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            text(send(&app, "GET", file, &[], Body::empty()).await).await,
            "two"
        );

        // A lock is extended by asking for it again with an empty body, and only then.
        let shorter = "Timeout";
        let response = send(
            &app,
            "LOCK",
            file,
            &[
                ("If", "(<opaquelocktoken:nobody>)".to_string()),
                (shorter, "Second-1200".to_string()),
            ],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        let response = send(
            &app,
            "LOCK",
            file,
            &[("If", shown.clone()), (shorter, "Second-1200".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(text(response)
            .await
            .contains("<D:timeout>Second-1200</D:timeout>"));

        // Dropping the lock takes its token.
        let wrong = [("Lock-Token", "<opaquelocktoken:nobody>".to_string())];
        assert_eq!(
            send(&app, "UNLOCK", file, &wrong, Body::empty())
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            send(&app, "UNLOCK", file, &[], Body::empty())
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let right = [("Lock-Token", token.to_string())];
        assert_eq!(
            send(&app, "UNLOCK", file, &right, Body::empty())
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            send(&app, "UNLOCK", file, &right, Body::empty())
                .await
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(put(&app, file, &[], "three").await, StatusCode::NO_CONTENT);
        let listing = text(
            send(
                &app,
                "PROPFIND",
                file,
                &[("Depth", "0".to_string())],
                Body::empty(),
            )
            .await,
        )
        .await;
        assert!(
            listing.contains("<D:lockdiscovery></D:lockdiscovery>"),
            "{listing}"
        );
    }

    #[tokio::test]
    async fn a_lock_on_a_collection_reaches_its_members_one_level_below() {
        let app = dav_app(Arc::new(MockDriver::new(None)));
        assert_eq!(
            send(&app, "MKCOL", "/dav/demo/dir", &[], Body::empty())
                .await
                .status(),
            StatusCode::CREATED
        );
        let token = take_lock(&app, "/dav/demo/dir", "1", "Second-36000").await;
        let shown = [("If", format!("(<{}>)", token.trim_matches(['<', '>'])))];

        // The collection, and what is one level below it.
        assert_eq!(
            put(&app, "/dav/demo/dir/x.txt", &[], "x").await,
            StatusCode::LOCKED
        );
        assert_eq!(
            put(&app, "/dav/demo/dir/x.txt", &shown, "x").await,
            StatusCode::CREATED
        );
        assert_eq!(
            put(&app, "/dav/demo/outside.txt", &[], "o").await,
            StatusCode::CREATED
        );
        let response = send(
            &app,
            "LOCK",
            "/dav/demo/dir/x.txt",
            &[("Depth", "0".to_string())],
            Body::from(LOCKINFO),
        )
        .await;
        assert_eq!(response.status(), StatusCode::LOCKED);

        // Two levels below is out of its reach, once the level between exists.
        assert_eq!(
            send(&app, "MKCOL", "/dav/demo/dir/sub", &shown, Body::empty())
                .await
                .status(),
            StatusCode::CREATED
        );
        assert_eq!(
            put(&app, "/dav/demo/dir/sub/y.txt", &[], "y").await,
            StatusCode::CREATED
        );

        // Taking all of it away takes a locked member with it.
        assert_eq!(
            send(&app, "DELETE", "/dav/demo/dir", &[], Body::empty())
                .await
                .status(),
            StatusCode::LOCKED
        );

        // The time asked for is capped at an hour.
        let response = send(
            &app,
            "LOCK",
            "/dav/demo/dir",
            &[
                ("If", shown[0].1.clone()),
                ("Timeout", "Infinite".to_string()),
            ],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            text(response)
                .await
                .contains("<D:timeout>Second-3600</D:timeout><D:locktoken>"),
            "{}",
            shown[0].1
        );
        let listing = text(
            send(
                &app,
                "PROPFIND",
                "/dav/demo/dir",
                &[("Depth", "0".to_string())],
                Body::empty(),
            )
            .await,
        )
        .await;
        assert!(listing.contains("<D:depth>1</D:depth>"), "{listing}");
        assert!(
            listing.contains("<D:lockroot><D:href>/dav/demo/dir/</D:href></D:lockroot>"),
            "{listing}"
        );

        let right = [("Lock-Token", token.to_string())];
        assert_eq!(
            send(&app, "UNLOCK", "/dav/demo/dir", &right, Body::empty())
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            put(&app, "/dav/demo/dir/z.txt", &[], "z").await,
            StatusCode::CREATED
        );
    }

    #[tokio::test]
    async fn a_move_needs_the_tokens_of_what_it_takes_away_and_what_it_replaces() {
        let app = dav_app(Arc::new(MockDriver::new(None)));
        for (name, content) in [("a.txt", "a"), ("b.txt", "b")] {
            let uri = format!("/dav/demo/{name}");
            assert_eq!(put(&app, &uri, &[], content).await, StatusCode::CREATED);
        }
        let held_b = take_lock(&app, "/dav/demo/b.txt", "0", "Second-600").await;
        let held_a = take_lock(&app, "/dav/demo/a.txt", "0", "Second-600").await;
        let bare = |held: &str| held.trim_matches(['<', '>']).to_string();
        let to_b = ("Destination", "/dav/demo/b.txt".to_string());
        let shown = |held: &str| ("If", format!("(<{}>)", bare(held)));

        // The destination's lock has to be shown too.
        let response = send(
            &app,
            "MOVE",
            "/dav/demo/a.txt",
            std::slice::from_ref(&to_b),
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::LOCKED);
        // A token named for a resource its lock is not on holds nothing.
        let response = send(
            &app,
            "MOVE",
            "/dav/demo/a.txt",
            &[to_b.clone(), shown(&held_b)],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
        let response = send(
            &app,
            "MOVE",
            "/dav/demo/a.txt",
            &[to_b.clone(), shown(&held_a)],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::LOCKED);
        // Each token named for the resource its lock is on.
        let both = (
            "If",
            format!(
                "(<{}>) </dav/demo/b.txt> (<{}>)",
                bare(&held_a),
                bare(&held_b)
            ),
        );
        let response = send(
            &app,
            "MOVE",
            "/dav/demo/a.txt",
            &[to_b.clone(), both],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            text(send(&app, "GET", "/dav/demo/b.txt", &[], Body::empty()).await).await,
            "a"
        );

        // A lock stays where it was taken: it does not follow the resource that moved away,
        // and what took that resource's place is covered by it.
        assert_eq!(
            put(&app, "/dav/demo/b.txt", &[], "x").await,
            StatusCode::LOCKED
        );
        let to_c = ("Destination", "/dav/demo/c.txt".to_string());
        let response = send(
            &app,
            "MOVE",
            "/dav/demo/b.txt",
            &[to_c, shown(&held_b)],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            put(&app, "/dav/demo/c.txt", &[], "c").await,
            StatusCode::NO_CONTENT
        );

        // A copy only reads its source, and writes its destination.
        let to_d = ("Destination", "/dav/demo/d.txt".to_string());
        let response = send(&app, "COPY", "/dav/demo/c.txt", &[to_d], Body::empty()).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            put(&app, "/dav/demo/d.txt", &[], "d").await,
            StatusCode::NO_CONTENT
        );
        let response = send(
            &app,
            "COPY",
            "/dav/demo/c.txt",
            std::slice::from_ref(&to_b),
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::LOCKED);
        let tagged = ("If", format!("</dav/demo/b.txt> (<{}>)", bare(&held_b)));
        let response = send(
            &app,
            "COPY",
            "/dav/demo/c.txt",
            &[to_b, tagged],
            Body::empty(),
        )
        .await;
        // The place was empty since the move took its resource away.
        assert_eq!(response.status(), StatusCode::CREATED);
        // What arrived there is covered by the lock that stayed on it.
        assert_eq!(
            put(&app, "/dav/demo/b.txt", &[], "x").await,
            StatusCode::LOCKED
        );
    }

    #[tokio::test]
    async fn a_lock_on_what_is_not_there_brings_it_into_being_empty() {
        let app = dav_app(Arc::new(MockDriver::new(None)));
        let response = send(
            &app,
            "LOCK",
            "/dav/demo/new.txt",
            &[("Depth", "0".to_string())],
            Body::from(LOCKINFO),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let empty = send(&app, "GET", "/dav/demo/new.txt", &[], Body::empty()).await;
        assert_eq!(empty.status(), StatusCode::OK);
        assert_eq!(empty.headers()[header::CONTENT_LENGTH], "0");
        assert_eq!(
            put(&app, "/dav/demo/new.txt", &[], "x").await,
            StatusCode::LOCKED
        );
    }

    #[tokio::test]
    async fn a_lock_goes_again_when_nothing_can_be_brought_into_being() {
        let driver = Arc::new(MockDriver::new(None));
        driver.refuse_writes(true);
        let app = dav_app(Arc::clone(&driver));
        let response = send(
            &app,
            "LOCK",
            "/dav/demo/new.txt",
            &[("Depth", "0".to_string())],
            Body::from(LOCKINFO),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Nothing is left behind: neither a resource nor the lock on it.
        driver.refuse_writes(false);
        assert_eq!(
            send(&app, "GET", "/dav/demo/new.txt", &[], Body::empty())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            put(&app, "/dav/demo/new.txt", &[], "x").await,
            StatusCode::CREATED
        );
        let listing = send(
            &app,
            "PROPFIND",
            "/dav/demo/new.txt",
            &[("Depth", "0".to_string())],
            Body::empty(),
        )
        .await;
        let listing = text(listing).await;
        assert!(
            listing.contains("<D:lockdiscovery></D:lockdiscovery>"),
            "{listing}"
        );
    }

    #[tokio::test]
    async fn an_if_header_is_a_condition_on_whatever_the_method() {
        let app = dav_app(Arc::new(MockDriver::new(None)));
        assert_eq!(
            put(&app, "/dav/demo/f.txt", &[], "0123456789").await,
            StatusCode::CREATED
        );

        // The entity tag of the resource decides.
        let holds = [("If", "([\"etag-10\"])".to_string())];
        assert_eq!(
            send(&app, "GET", "/dav/demo/f.txt", &holds, Body::empty())
                .await
                .status(),
            StatusCode::OK
        );
        let stale = [("If", "([\"etag-1\"])".to_string())];
        assert_eq!(
            send(&app, "GET", "/dav/demo/f.txt", &stale, Body::empty())
                .await
                .status(),
            StatusCode::PRECONDITION_FAILED
        );
        let either = [("If", "([\"etag-1\"]) ([\"etag-10\"])".to_string())];
        assert_eq!(
            send(&app, "GET", "/dav/demo/f.txt", &either, Body::empty())
                .await
                .status(),
            StatusCode::OK
        );
        let negated = [("If", "(Not [\"etag-1\"])".to_string())];
        assert_eq!(
            send(&app, "GET", "/dav/demo/f.txt", &negated, Body::empty())
                .await
                .status(),
            StatusCode::OK
        );

        // A token nobody holds does not hold, and a header not written as the standard has it
        // is refused outright.
        let nobody = [("If", "(<opaquelocktoken:nobody>)".to_string())];
        assert_eq!(
            send(&app, "GET", "/dav/demo/f.txt", &nobody, Body::empty())
                .await
                .status(),
            StatusCode::PRECONDITION_FAILED
        );
        let broken = [("If", "(<opaquelocktoken:nobody>".to_string())];
        assert_eq!(
            send(&app, "GET", "/dav/demo/f.txt", &broken, Body::empty())
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn unauthenticated_options_ignores_if_header_and_read_only_blocks_writes() {
        let auth = GatewayAuth::new(Some(x_disk_spec::SecretString::new("dav-token")));
        let vfs = Arc::new(VfsService::new());
        let driver = Arc::new(MockDriver::new(None));
        driver
            .write(
                &VfsPath::parse("/secret.txt").unwrap(),
                Bytes::from_static(b"hi"),
            )
            .await
            .unwrap();
        vfs.mount(VfsPath::parse("/demo").unwrap(), driver).unwrap();

        let app = Router::new().nest_service(
            "/dav",
            webdav_router(
                Arc::clone(&vfs),
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    auth,
                    read_only: false,
                },
            ),
        );
        // Unauthenticated OPTIONS with an If header must return 200 (not 412/400 oracle).
        let opts = send(
            &app,
            "OPTIONS",
            "/dav/demo/secret.txt",
            &[("If", "([\"etag-2\"])".to_string())],
            Body::empty(),
        )
        .await;
        assert_eq!(opts.status(), StatusCode::OK);

        // read_only WebDAV rejects mutations with 403 Forbidden.
        let ro_app = Router::new().nest_service(
            "/dav",
            webdav_router(
                vfs,
                WebDavConfig {
                    mount_prefix: "/dav".to_string(),
                    allow_direct_link: false,
                    auth: GatewayAuth::default(),
                    read_only: true,
                },
            ),
        );
        for (method, uri) in [
            ("PUT", "/dav/demo/new.txt"),
            ("MKCOL", "/dav/demo/dir"),
            ("DELETE", "/dav/demo/secret.txt"),
            ("PROPPATCH", "/dav/demo/secret.txt"),
        ] {
            let res = send(&ro_app, method, uri, &[], Body::from("x")).await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{method} {uri}");
        }
        assert_eq!(
            send(&ro_app, "GET", "/dav/demo/secret.txt", &[], Body::empty())
                .await
                .status(),
            StatusCode::OK
        );
    }

    #[test]
    fn modified_at_ms_of_parses_utc_rfc3339_and_negative_rfc1123_offsets() {
        let z = modified_at_ms_of("2026-12-07T12:00:00Z").unwrap();
        let z_frac = modified_at_ms_of("2026-12-07T12:00:00.123Z").unwrap();
        assert_eq!(z, z_frac);
        let plus = modified_at_ms_of("2026-12-07T14:00:00+02:00").unwrap();
        assert_eq!(z, plus);
        let neg_rfc1123 = modified_at_ms_of("Mon, 07 Dec 2026 07:00:00 -0500").unwrap();
        assert_eq!(z, neg_rfc1123);
        let formatted = format_http_date(z).unwrap();
        assert_eq!(formatted, "Mon, 07 Dec 2026 12:00:00 GMT");
    }

    #[test]
    fn parse_destination_header_rejects_paths_outside_mount_prefix() {
        assert!(parse_destination_header("HTTPS://example.com/dav/demo/a.txt", "/dav").is_ok());
        assert!(parse_destination_header("http://example.com/other/a.txt", "/dav").is_err());
        assert!(parse_destination_header("/dav2/demo/a.txt", "/dav").is_err());
    }
}
