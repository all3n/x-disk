//! Conformance of the Quark Netdisk driver, run against a stateful mock of the web API:
//! paginated listings, download links, the pre / PUT / finish upload sequence, folder
//! creation and deletion by `fid`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::sync::Mutex;
use x_disk_core::conformance::run_conformance_suite;
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{QuarkDriverConfig, SecretString, VfsError};

use crate::quark::QuarkDriver;

/// `fid` of the root folder, as the driver's `root_fid` default says.
const ROOT_FID: &str = "0";

/// A file or folder of the mock account.
#[derive(Clone, Debug)]
struct QuarkFile {
    name: String,
    /// `fid` of the containing folder; `None` for the root.
    parent: Option<String>,
    is_dir: bool,
    content: Vec<u8>,
}

/// An upload announced but not finished yet: its parent `fid`, its name and the bytes PUT so
/// far.
type QuarkUpload = (String, String, Vec<u8>);

/// The mock Quark account: its file tree and the uploads announced but not finished.
#[derive(Clone, Default)]
struct MockQuark {
    files: Arc<Mutex<HashMap<String, QuarkFile>>>,
    /// `fid` announced by `upload/pre` -> (parent `fid`, name, bytes PUT so far).
    pending: Arc<Mutex<HashMap<String, QuarkUpload>>>,
    /// Origin the download and upload links point back at.
    origin: Arc<Mutex<String>>,
    next_id: Arc<AtomicU64>,
    /// API calls that carried neither the Cookie nor the Referer the proxy stream must send.
    unauthenticated: Arc<AtomicUsize>,
    /// API calls received, successful or not.
    calls: Arc<AtomicUsize>,
}

impl MockQuark {
    /// An account holding only its root folder.
    fn seeded() -> Self {
        Self {
            files: Arc::new(Mutex::new(HashMap::from([(
                ROOT_FID.to_string(),
                QuarkFile {
                    name: String::new(),
                    parent: None,
                    is_dir: true,
                    content: Vec::new(),
                },
            )]))),
            ..Self::default()
        }
    }

    fn router(self) -> Router {
        Router::new()
            .route("/1/clouddrive/file/sort", get(Self::sort))
            .route("/1/clouddrive/file/download", post(Self::download_link))
            .route("/1/clouddrive/file/upload/pre", post(Self::upload_pre))
            .route(
                "/1/clouddrive/file/upload/finish",
                post(Self::upload_finish),
            )
            .route("/1/clouddrive/file", post(Self::mkdir))
            .route("/1/clouddrive/file/delete", post(Self::delete))
            .route("/download/{fid}", get(Self::download))
            .route("/upload/{fid}", axum::routing::put(Self::upload_put))
            .layer(middleware::from_fn_with_state(
                self.clone(),
                Self::authenticate,
            ))
            .with_state(self)
    }

    /// Counts the call and rejects it unless it carries the Cookie and the Referer. Upload URLs
    /// are pre-signed object-store links and take the bare bytes instead.
    async fn authenticate(State(quark): State<MockQuark>, req: Request, next: Next) -> Response {
        if req.uri().path().starts_with("/upload/") {
            return next.run(req).await;
        }
        quark.calls.fetch_add(1, Ordering::SeqCst);
        let headers = req.headers();
        let cookie = headers
            .get(header::COOKIE)
            .is_some_and(|value| value.to_str().is_ok_and(|cookie| cookie.contains("__pus=")));
        let referer = headers
            .get(header::REFERER)
            .is_some_and(|value| value.to_str().is_ok_and(|r| r.contains("quark.cn")));
        if !(cookie && referer) {
            quark.unauthenticated.fetch_add(1, Ordering::SeqCst);
            return (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "status": 401, "code": 41001 })),
            )
                .into_response();
        }
        next.run(req).await
    }

    /// Live children of the folder `fid`, folders first and in name order like the sort the
    /// driver asks for.
    fn children(files: &HashMap<String, QuarkFile>, fid: &str) -> Vec<(String, QuarkFile)> {
        let mut children: Vec<(String, QuarkFile)> = files
            .iter()
            .filter(|(_, file)| file.parent.as_deref() == Some(fid))
            .map(|(fid, file)| (fid.clone(), file.clone()))
            .collect();
        children.sort_by(|a, b| {
            (!a.1.is_dir)
                .cmp(&!b.1.is_dir)
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        children
    }

    fn file_json(fid: &str, file: &QuarkFile) -> serde_json::Value {
        serde_json::json!({
            "fid": fid,
            "file_name": file.name,
            "size": if file.is_dir { 0 } else { file.content.len() },
            "dir": file.is_dir,
            "updated_at": 1_700_000_000_000_i64,
        })
    }

    /// `GET /1/clouddrive/file/sort`: one page of a folder's children.
    async fn sort(
        State(quark): State<MockQuark>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        let files = quark.files.lock().await;
        let Some(fid) = q.get("pdir_fid") else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if !files.get(fid).is_some_and(|file| file.is_dir) {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        }
        let children = Self::children(&files, fid);
        let page = q
            .get("_page")
            .and_then(|page| page.parse::<usize>().ok())
            .unwrap_or(1)
            .max(1);
        let size = q
            .get("_size")
            .and_then(|size| size.parse::<usize>().ok())
            .unwrap_or(200);
        let start = (page - 1) * size;
        let list: Vec<serde_json::Value> = children
            [start..start.saturating_add(size).min(children.len())]
            .iter()
            .map(|(fid, file)| Self::file_json(fid, file))
            .collect();
        Json(serde_json::json!({
            "status": 200,
            "code": 0,
            "data": { "_total": children.len(), "list": list },
        }))
        .into_response()
    }

    /// `POST /1/clouddrive/file/download`: the download link of a file.
    async fn download_link(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let origin = quark.origin.lock().await.clone();
        let files = quark.files.lock().await;
        let data: Vec<serde_json::Value> = body["fids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|fid| fid.as_str())
            .filter_map(|fid| {
                files.get(fid).filter(|file| !file.is_dir).map(|file| {
                    serde_json::json!({
                        "file_name": file.name,
                        "download_url": format!("{origin}/download/{fid}"),
                    })
                })
            })
            .collect();
        Json(serde_json::json!({ "status": 200, "code": 0, "data": data })).into_response()
    }

    /// The content of a download link: the whole file, or the requested byte range.
    async fn download(
        State(quark): State<MockQuark>,
        Path(fid): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        let Some(file) = quark.files.lock().await.get(&fid).cloned() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        ranged(&file.content, &headers)
    }

    /// `POST /1/clouddrive/file/upload/pre`: announces an upload and allocates its `fid`.
    async fn upload_pre(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let (Some(parent), Some(name)) = (body["pdir_fid"].as_str(), body["file_name"].as_str())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let files = quark.files.lock().await;
        if !files.get(parent).is_some_and(|file| file.is_dir) {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        }
        // A folder keeps its name; the API does not turn it into a file.
        if Self::children(&files, parent)
            .iter()
            .any(|(_, file)| file.name == name && file.is_dir)
        {
            return Json(serde_json::json!({ "status": 409, "code": 23003 })).into_response();
        }
        let fid = format!("fid-{}", quark.next_id.fetch_add(1, Ordering::SeqCst) + 1);
        let origin = quark.origin.lock().await.clone();
        quark.pending.lock().await.insert(
            fid.clone(),
            (parent.to_string(), name.to_string(), Vec::new()),
        );
        Json(serde_json::json!({
            "status": 200,
            "code": 0,
            "data": {
                "fid": fid,
                "upload_url": format!("{origin}/upload/{fid}"),
                "task_id": format!("task-{fid}"),
            },
        }))
        .into_response()
    }

    /// `PUT <upload_url>`: the bytes of an announced upload.
    async fn upload_put(
        State(quark): State<MockQuark>,
        Path(fid): Path<String>,
        body: Body,
    ) -> Response {
        let Ok(data) = to_bytes(body, usize::MAX).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut pending = quark.pending.lock().await;
        if let Some(upload) = pending.get_mut(&fid) {
            upload.2.extend_from_slice(&data);
        }
        Json(serde_json::json!({ "status": 200, "code": 0 })).into_response()
    }

    /// `POST /1/clouddrive/file/upload/finish`: files the bytes of an upload under its folder.
    async fn upload_finish(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let fid = body["obj_key"].as_str().unwrap_or_default().to_string();
        let Some((parent, name, content)) = quark.pending.lock().await.remove(&fid) else {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        };
        let mut files = quark.files.lock().await;
        // Overwriting replaces the earlier file, whichever `fid` it had.
        files.retain(|_, file| !(file.parent.as_deref() == Some(&parent) && file.name == name));
        files.insert(
            fid.clone(),
            QuarkFile {
                name,
                parent: Some(parent),
                is_dir: false,
                content,
            },
        );
        Json(serde_json::json!({ "status": 200, "code": 0, "data": { "fid": fid } }))
            .into_response()
    }

    /// `POST /1/clouddrive/file`: creates a folder.
    async fn mkdir(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let (Some(parent), Some(name)) = (body["pdir_fid"].as_str(), body["file_name"].as_str())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut files = quark.files.lock().await;
        if !files.get(parent).is_some_and(|file| file.is_dir) {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        }
        if Self::children(&files, parent)
            .iter()
            .any(|(_, file)| file.name == name)
        {
            return Json(serde_json::json!({ "status": 409, "code": 23003 })).into_response();
        }
        let fid = format!("fid-{}", quark.next_id.fetch_add(1, Ordering::SeqCst) + 1);
        files.insert(
            fid.clone(),
            QuarkFile {
                name: name.to_string(),
                parent: Some(parent.to_string()),
                is_dir: true,
                content: Vec::new(),
            },
        );
        Json(serde_json::json!({ "status": 200, "code": 0, "data": { "fid": fid } }))
            .into_response()
    }

    /// `POST /1/clouddrive/file/delete`: removes files or folders, with everything below them.
    async fn delete(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let targets: Vec<String> = body["filelist"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|fid| fid.as_str().map(str::to_string))
            .collect();
        let mut files = quark.files.lock().await;
        for target in &targets {
            if !files.contains_key(target) {
                return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
            }
        }
        let mut doomed = targets;
        loop {
            let before = doomed.len();
            let parents = doomed.clone();
            for (fid, file) in files.iter() {
                if parents.contains(&file.parent.clone().unwrap_or_default())
                    && !doomed.contains(fid)
                {
                    doomed.push(fid.clone());
                }
            }
            if doomed.len() == before {
                break;
            }
        }
        for fid in doomed {
            files.remove(&fid);
        }
        Json(serde_json::json!({ "status": 200, "code": 0, "data": { "task_resp": {} } }))
            .into_response()
    }
}

/// `content` as a whole, or as the single byte range the request asks for.
fn ranged(content: &[u8], headers: &HeaderMap) -> Response {
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_range);
    let (start, end) = match range {
        None => (0, content.len()),
        Some((start, _)) if start >= content.len() => {
            return (
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{}", content.len()))],
            )
                .into_response();
        }
        Some((start, end)) => (
            start,
            end.map_or(content.len(), |end| {
                end.saturating_add(1).min(content.len())
            }),
        ),
    };
    let status = if range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut response = (
        status,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        Bytes::copy_from_slice(&content[start..end]),
    )
        .into_response();
    if range.is_some() {
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{}", end - 1, content.len())
                .parse()
                .expect("valid content range"),
        );
    }
    response
}

/// `Range: bytes=start-end`.
fn parse_range(value: &str) -> Option<(usize, Option<usize>)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()))
}

async fn quark_driver_against(quark: MockQuark) -> QuarkDriver {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock quark");
    let addr = listener.local_addr().unwrap();
    *quark.origin.lock().await = format!("http://{addr}");
    let app = quark.router();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = QuarkDriverConfig {
        cookie: SecretString::new("__pus=conformance"),
        root_fid: Some(ROOT_FID.to_string()),
        referer: None,
        user_agent: None,
        heartbeat_interval_secs: Some(0),
    };
    QuarkDriver::with_api_base("quark-conformance", &cfg, format!("http://{addr}"))
        .expect("valid quark config")
}

#[tokio::test]
async fn quark_driver_passes_vfs_conformance() {
    let quark = MockQuark::seeded();
    let driver = quark_driver_against(quark.clone()).await;
    run_conformance_suite(&driver).await;

    // Every API call and every stream request carried the Cookie and the Referer.
    assert!(quark.calls.load(Ordering::SeqCst) > 20);
    assert_eq!(quark.unauthenticated.load(Ordering::SeqCst), 0);
    assert!(
        quark.pending.lock().await.is_empty(),
        "every upload finished"
    );

    // A removal made outside this driver surfaces once the caches are dropped.
    let external = VfsPath::parse("/external.txt").unwrap();
    let fid = "fid-external";
    quark.files.lock().await.insert(
        fid.to_string(),
        QuarkFile {
            name: "external.txt".to_string(),
            parent: Some(ROOT_FID.to_string()),
            is_dir: false,
            content: b"outside".to_vec(),
        },
    );
    assert_eq!(driver.stat(&external).await.unwrap().size, 7);
    quark.files.lock().await.remove(fid);
    driver.invalidate_cache().await;
    assert!(matches!(
        driver.stat(&external).await,
        Err(VfsError::NotFound(_))
    ));
    // Only the root folder is left.
    assert_eq!(quark.files.lock().await.len(), 1);
}
