//! Conformance of the Baidu Netdisk driver, run against a stateful mock of the `xpan` API:
//! listing, file metadata with download links, the precreate / superfile2 / create upload
//! sequence, directory creation and `filemanager` deletion.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Form, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use md5::{Digest, Md5};
use tokio::sync::Mutex;
use x_disk_core::conformance::run_conformance_suite;
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{BaiduDriverConfig, SecretString, VfsError};

use crate::baidu::BaiduDriver;

/// The directory the driver under test is mounted at.
const ROOT: &str = "/apps/xdisk";

/// A file or directory of the mock account, keyed by its server path.
#[derive(Clone, Debug)]
struct XpanFile {
    fs_id: u64,
    is_dir: bool,
    content: Vec<u8>,
    mtime: i64,
}

/// An upload the API announced but the driver did not commit yet: its server path and the
/// bytes received so far.
type XpanUpload = (String, Vec<u8>);

/// The mock Baidu account: its file tree, the access token it last issued and the uploads in
/// progress.
#[derive(Clone, Default)]
struct MockXpan {
    files: Arc<Mutex<BTreeMap<String, XpanFile>>>,
    /// Upload id -> (server path, bytes uploaded so far).
    uploads: Arc<Mutex<HashMap<String, XpanUpload>>>,
    next_id: Arc<AtomicU64>,
    /// Generation of the last access token issued: `at-<generation>`.
    tokens: Arc<AtomicU64>,
    /// Origin the download links point back at.
    origin: Arc<Mutex<String>>,
}

impl MockXpan {
    /// An account holding only the mount root, below `/apps`.
    fn seeded() -> Self {
        let files = BTreeMap::from([
            (
                "/".to_string(),
                XpanFile {
                    fs_id: 1,
                    is_dir: true,
                    content: Vec::new(),
                    mtime: 1,
                },
            ),
            (
                "/apps".to_string(),
                XpanFile {
                    fs_id: 2,
                    is_dir: true,
                    content: Vec::new(),
                    mtime: 1,
                },
            ),
            (
                ROOT.to_string(),
                XpanFile {
                    fs_id: 3,
                    is_dir: true,
                    content: Vec::new(),
                    mtime: 1,
                },
            ),
        ]);
        Self {
            files: Arc::new(Mutex::new(files)),
            ..Self::default()
        }
    }

    fn router(self) -> Router {
        Router::new()
            .route("/oauth/2.0/token", get(Self::token))
            .route(
                "/rest/2.0/xpan/file",
                get(Self::get_file_api).post(Self::post_file_api),
            )
            .route("/rest/2.0/xpan/multimedia", get(Self::file_metas))
            .route("/rest/2.0/pcs/superfile2", post(Self::superfile))
            .route("/dlink/{fs_id}", get(Self::download))
            .with_state(self)
    }

    /// The next id of the account: file ids, upload ids and folders all draw from it.
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst) + 100
    }

    /// Rejects a request that does not carry the current access token, as the API answers an
    /// expired token with `HTTP 401`.
    fn authorized(&self, token: Option<&str>) -> Result<(), Response> {
        let current = format!("at-{}", self.tokens.load(Ordering::SeqCst));
        match token {
            Some(token) if token == current => Ok(()),
            _ => Err((
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "errno": -6, "errmsg": "access token invalid" })),
            )
                .into_response()),
        }
    }

    /// `GET /oauth/2.0/token`: exchanges the refresh token for a fresh access token.
    async fn token(State(xpan): State<MockXpan>) -> Response {
        let generation = xpan.tokens.fetch_add(1, Ordering::SeqCst) + 1;
        Json(serde_json::json!({
            "access_token": format!("at-{generation}"),
            "expires_in": 2_592_000,
            "refresh_token": format!("rt-{generation}"),
        }))
        .into_response()
    }

    /// `GET /rest/2.0/xpan/file?method=list`: one page of a directory.
    async fn get_file_api(
        State(xpan): State<MockXpan>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        if let Err(response) = xpan.authorized(q.get("access_token").map(String::as_str)) {
            return response;
        }
        if q.get("method").map(String::as_str) != Some("list") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let dir = q.get("dir").cloned().unwrap_or_default();
        let start = q.get("start").and_then(|v| v.parse::<usize>().ok());
        let limit = q
            .get("limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1000);

        let files = xpan.files.lock().await;
        // The API answers a path that is not a directory with `errno -9`.
        if !files.get(&dir).is_some_and(|file| file.is_dir) {
            return errno(-9);
        }
        let children: Vec<(String, XpanFile)> = files
            .iter()
            .filter(|(path, _)| parent_of(path) == dir)
            .map(|(path, file)| (path.clone(), file.clone()))
            .collect();
        let start = start.unwrap_or(0).min(children.len());
        let page = &children[start..start.saturating_add(limit).min(children.len())];
        let list: Vec<serde_json::Value> = page
            .iter()
            .map(|(path, file)| {
                serde_json::json!({
                    "fs_id": file.fs_id,
                    "server_filename": name_of(path),
                    "size": if file.is_dir { 0 } else { file.content.len() },
                    "isdir": u8::from(file.is_dir),
                    "server_mtime": file.mtime,
                    "md5": if file.is_dir { None } else { Some(md5_hex(&file.content)) },
                })
            })
            .collect();
        Json(serde_json::json!({ "errno": 0, "list": list })).into_response()
    }

    /// `GET /rest/2.0/xpan/multimedia?method=filemetas&dlink=1`: download links by file id.
    async fn file_metas(
        State(xpan): State<MockXpan>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        if let Err(response) = xpan.authorized(q.get("access_token").map(String::as_str)) {
            return response;
        }
        let origin = xpan.origin.lock().await.clone();
        let fs_ids: Vec<u64> = q
            .get("fsids")
            .and_then(|fsids| serde_json::from_str::<Vec<u64>>(fsids).ok())
            .unwrap_or_default();
        let files = xpan.files.lock().await;
        let list: Vec<serde_json::Value> = files
            .iter()
            .filter(|(_, file)| fs_ids.contains(&file.fs_id))
            .map(|(path, file)| {
                serde_json::json!({
                    "fs_id": file.fs_id,
                    "filename": name_of(path),
                    "size": file.content.len(),
                    "dlink": format!("{origin}/dlink/{}", file.fs_id),
                })
            })
            .collect();
        if list.is_empty() {
            return errno(-9);
        }
        Json(serde_json::json!({ "errno": 0, "list": list })).into_response()
    }

    /// The download link of a file: the whole content, or the requested byte range.
    async fn download(
        State(xpan): State<MockXpan>,
        Path(fs_id): Path<u64>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        if let Err(response) = xpan.authorized(q.get("access_token").map(String::as_str)) {
            return response;
        }
        let Some(file) = xpan
            .files
            .lock()
            .await
            .values()
            .find(|file| file.fs_id == fs_id)
            .cloned()
        else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let content = &file.content;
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
        let total = content.len();
        let mut response = (
            StatusCode::PARTIAL_CONTENT,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            Bytes::copy_from_slice(&content[start..end]),
        )
            .into_response();
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{total}", end - 1)
                .parse()
                .expect("valid content range"),
        );
        response
    }

    /// `POST /rest/2.0/xpan/file`: `precreate`, `create` (file or folder) and `filemanager`.
    async fn post_file_api(
        State(xpan): State<MockXpan>,
        Query(q): Query<HashMap<String, String>>,
        Form(form): Form<HashMap<String, String>>,
    ) -> Response {
        if let Err(response) = xpan.authorized(q.get("access_token").map(String::as_str)) {
            return response;
        }
        let path = form.get("path").cloned().unwrap_or_default();
        match (
            q.get("method").map(String::as_str),
            q.get("opera").map(String::as_str),
        ) {
            (Some("precreate"), _) => {
                let files = xpan.files.lock().await;
                let parent = parent_of(&path);
                match files.get(&parent) {
                    // `-9` for a missing parent, `-8` when the name is taken by a folder.
                    None => errno(-9),
                    Some(parent_file) if !parent_file.is_dir => errno(-9),
                    Some(_) if files.get(&path).is_some_and(|file| file.is_dir) => errno(-8),
                    Some(_) => {
                        drop(files);
                        let uploadid = format!("upload-{}", xpan.next_id());
                        xpan.uploads
                            .lock()
                            .await
                            .insert(uploadid.clone(), (path.clone(), Vec::new()));
                        Json(serde_json::json!({
                            "errno": 0,
                            "uploadid": uploadid,
                            "return_type": 1,
                            "block_list": [form.get("block_list").cloned().unwrap_or_default()],
                        }))
                        .into_response()
                    }
                }
            }
            (Some("create"), _) => {
                let mut files = xpan.files.lock().await;
                let folder = form.get("isdir").map(String::as_str) == Some("1");
                // `rtype` decides what an existing name means: `0` conflicts, `3` is replaced.
                let overwrite = form.get("rtype").map(String::as_str) == Some("3");
                match files.get(&parent_of(&path)) {
                    None => return errno(-9),
                    Some(parent) if !parent.is_dir => return errno(-9),
                    _ => {}
                }
                if files.contains_key(&path) && !overwrite {
                    return errno(-8);
                }
                // Whether it replaces a file or not, the outcome is one fresh entry.
                files.remove(&path);
                if folder {
                    let fs_id = xpan.next_id();
                    files.insert(
                        path.clone(),
                        XpanFile {
                            fs_id,
                            is_dir: true,
                            content: Vec::new(),
                            mtime: 1_700_000_000,
                        },
                    );
                    return Json(
                        serde_json::json!({ "errno": 0, "fs_id": fs_id, "mtime": 1_700_000_000 }),
                    )
                    .into_response();
                }
                let uploadid = form.get("uploadid").cloned().unwrap_or_default();
                let Some((upload_path, content)) = xpan.uploads.lock().await.remove(&uploadid)
                else {
                    return errno(1);
                };
                if upload_path != path {
                    return errno(1);
                }
                let fs_id = xpan.next_id();
                let md5 = md5_hex(&content);
                files.insert(
                    path.clone(),
                    XpanFile {
                        fs_id,
                        is_dir: false,
                        content: content.clone(),
                        mtime: 1_700_000_000,
                    },
                );
                Json(serde_json::json!({
                    "errno": 0,
                    "fs_id": fs_id,
                    "size": content.len(),
                    "mtime": 1_700_000_000,
                    "md5": md5,
                }))
                .into_response()
            }
            (Some("filemanager"), Some("delete")) => {
                let paths: Vec<String> = form
                    .get("filelist")
                    .and_then(|list| serde_json::from_str::<Vec<String>>(list).ok())
                    .unwrap_or_default();
                let mut files = xpan.files.lock().await;
                let mut info = Vec::new();
                for target in paths {
                    if files.contains_key(&target) {
                        let doomed: Vec<String> = files
                            .keys()
                            .filter(|path| {
                                *path == &target || path.starts_with(&format!("{target}/"))
                            })
                            .cloned()
                            .collect();
                        for path in doomed {
                            files.remove(&path);
                        }
                        info.push(serde_json::json!({ "path": target, "errno": 0 }));
                    } else {
                        info.push(serde_json::json!({ "path": target, "errno": -9 }));
                    }
                }
                Json(serde_json::json!({ "errno": 0, "info": info })).into_response()
            }
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    /// `POST /rest/2.0/pcs/superfile2`: the one data part of an upload.
    async fn superfile(
        State(xpan): State<MockXpan>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        if let Err(response) = xpan.authorized(q.get("access_token").map(String::as_str)) {
            return response;
        }
        let boundary = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split("boundary=").nth(1))
            .map(str::to_string);
        let Some(data) = boundary.as_deref().and_then(|b| file_field(&body, b)) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let uploadid = q.get("uploadid").cloned().unwrap_or_default();
        let mut uploads = xpan.uploads.lock().await;
        let Some(upload) = uploads.get_mut(&uploadid) else {
            return errno(1);
        };
        upload.1.extend_from_slice(data);
        Json(serde_json::json!({ "errno": 0, "md5": md5_hex(data) })).into_response()
    }
}

/// An `xpan` error envelope.
fn errno(code: i64) -> Response {
    Json(serde_json::json!({ "errno": code })).into_response()
}

fn parent_of(path: &str) -> String {
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

fn name_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn md5_hex(data: &[u8]) -> String {
    format!("{:x}", Md5::digest(data))
}

/// `Range: bytes=start-end`.
fn parse_range(value: &str) -> Option<(usize, Option<usize>)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()))
}

/// The file part of the `multipart/form-data` body the driver assembles by hand.
fn file_field<'a>(body: &'a [u8], boundary: &str) -> Option<&'a [u8]> {
    let delimiter = format!("--{boundary}");
    let rest = body
        .strip_prefix(delimiter.as_bytes())?
        .strip_prefix(b"\r\n")?;
    let split = find(rest, b"\r\n\r\n")?;
    let data = &rest[split + 4..];
    let end = find(data, format!("\r\n{delimiter}--").as_bytes())?;
    Some(&data[..end])
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn baidu_driver_against(xpan: MockXpan) -> BaiduDriver {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock xpan");
    let addr = listener.local_addr().unwrap();
    *xpan.origin.lock().await = format!("http://{addr}");
    let app = xpan.router();
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            eprintln!("mock xpan stopped: {err}");
        }
    });

    let origin = format!("http://{addr}");
    let cfg = BaiduDriverConfig {
        app_key: "ak".to_string(),
        secret_key: SecretString::new("sk"),
        refresh_token: SecretString::new("rt"),
        root_path: Some(ROOT.to_string()),
        user_agent: None,
        chunk_size_bytes: Some(32 * 1024),
        concurrency: Some(4),
    };
    BaiduDriver::with_endpoints(
        "baidu-conformance",
        &cfg,
        format!("{origin}/oauth/2.0/token"),
        origin.clone(),
        origin,
    )
    .expect("valid baidu config")
}

#[tokio::test]
async fn baidu_driver_passes_vfs_conformance() {
    let xpan = MockXpan::seeded();
    let driver = baidu_driver_against(xpan.clone()).await;
    run_conformance_suite(&driver).await;

    // A removal made outside this driver surfaces once the caches are dropped.
    let external = VfsPath::parse("/external.txt").unwrap();
    xpan.files.lock().await.insert(
        format!("{ROOT}/external.txt"),
        XpanFile {
            fs_id: 900,
            is_dir: false,
            content: b"outside".to_vec(),
            mtime: 1,
        },
    );
    assert_eq!(driver.stat(&external).await.unwrap().size, 7);
    xpan.files
        .lock()
        .await
        .remove(&format!("{ROOT}/external.txt"));
    driver.invalidate_cache().await;
    assert!(matches!(
        driver.stat(&external).await,
        Err(VfsError::NotFound(_))
    ));
    // The upload sequence, including every chunk read, went through the mock.
    assert!(xpan.uploads.lock().await.is_empty());
}
