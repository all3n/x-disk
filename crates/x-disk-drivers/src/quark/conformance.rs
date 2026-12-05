//! Conformance of the Quark Netdisk driver, run against a stateful mock of the web API:
//! paginated listings, download links, the pre / PUT / finish upload sequence, folder creation
//! and deletion by `fid`, and the server-side copy, move and rename requests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::{stream, StreamExt};
use tokio::sync::{Mutex, Notify};
use x_disk_core::conformance::{
    run_conformance_suite, run_copy_move_conformance, run_streaming_conformance,
};
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{QuarkDriverConfig, ReadRange, SecretString, VfsError, VfsResult};

use crate::quark::QuarkDriver;
use crate::spool::test_support::{assert_staging_removed, staging_files};

/// `fid` of the root folder, as the driver's `root_fid` default says.
const ROOT_FID: &str = "0";
const MIB: usize = 1024 * 1024;

/// A file or folder of the mock account.
#[derive(Clone, Debug)]
struct QuarkFile {
    name: String,
    /// `fid` of the containing folder; `None` for the root.
    parent: Option<String>,
    is_dir: bool,
    content: Vec<u8>,
}

/// An upload announced but not finished yet.
#[derive(Clone, Debug)]
struct QuarkUpload {
    /// `fid` of the folder it lands in.
    parent: String,
    name: String,
    /// The length `upload/pre` announced.
    size: usize,
    /// The bytes PUT so far.
    content: Vec<u8>,
}

/// A server-side copy or move, carried out once the API has "worked on it" for as many answers
/// as [`MockQuark::task_polls`] asks.
#[derive(Clone, Debug)]
struct MockTask {
    action: TaskAction,
    polls_left: usize,
    finished: bool,
}

#[derive(Clone, Debug)]
enum TaskAction {
    Copy {
        fid: String,
        to_pdir: String,
        name: String,
    },
    Move {
        fid: String,
        to_pdir: String,
    },
}

impl TaskAction {
    fn fid(&self) -> &str {
        match self {
            Self::Copy { fid, .. } | Self::Move { fid, .. } => fid,
        }
    }
}

/// What one upload PUT looked like to the server.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PutRecord {
    /// The `Content-Length` the request carried, when it carried one.
    content_length: Option<u64>,
    /// The bytes that arrived.
    received: usize,
}

/// The mock Quark account and what its API was asked for.
#[derive(Clone, Default)]
struct MockQuark {
    files: Arc<Mutex<HashMap<String, QuarkFile>>>,
    /// `fid` announced by `upload/pre` -> the upload.
    pending: Arc<Mutex<HashMap<String, QuarkUpload>>>,
    /// Copies and moves by task id.
    tasks: Arc<Mutex<HashMap<String, MockTask>>>,
    /// Origin the download and upload links point back at.
    origin: Arc<Mutex<String>>,
    next_id: Arc<AtomicU64>,
    /// API calls that carried neither the Cookie nor the Referer the proxy stream must send.
    unauthenticated: Arc<AtomicUsize>,
    /// API calls received, successful or not.
    calls: Arc<AtomicUsize>,
    /// Content of download links served: what a copy or move must never need.
    downloads: Arc<AtomicUsize>,
    /// Every upload PUT, in arrival order.
    puts: Arc<Mutex<Vec<PutRecord>>>,
    /// Bytes received by upload PUTs so far.
    put_received: Arc<AtomicUsize>,
    /// Raised whenever an upload PUT receives more bytes.
    put_arrived: Arc<Notify>,
    /// Answers a task waits before it is carried out.
    task_polls: Arc<AtomicUsize>,
    /// Answers to `/1/clouddrive/task`, successful or not.
    polls: Arc<AtomicUsize>,
    /// Rename requests received: the `fid` and the name asked for.
    renames: Arc<Mutex<Vec<(String, String)>>>,
    /// Makes the next task fail when it is carried out.
    fail_next_task: Arc<AtomicBool>,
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
            .route("/1/clouddrive/file/rename", post(Self::rename))
            .route("/1/clouddrive/file/{op}", post(Self::transfer))
            .route("/1/clouddrive/task", get(Self::task))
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

    /// `fid` and everything below it, parents before their children.
    fn subtree(files: &HashMap<String, QuarkFile>, fid: &str) -> Vec<String> {
        let mut tree = vec![fid.to_string()];
        let mut index = 0;
        while index < tree.len() {
            let parent = tree[index].clone();
            index += 1;
            let mut children: Vec<String> = files
                .iter()
                .filter(|(_, file)| file.parent.as_deref() == Some(parent.as_str()))
                .map(|(fid, _)| fid.clone())
                .collect();
            children.sort();
            tree.extend(children);
        }
        tree
    }

    /// Carries a task out and returns the `fid`s it produced or moved.
    fn carry_out(
        action: &TaskAction,
        files: &mut HashMap<String, QuarkFile>,
        next_id: &AtomicU64,
    ) -> Vec<String> {
        match action {
            TaskAction::Copy { fid, to_pdir, name } => {
                let mut fresh_ids = HashMap::new();
                let mut touched = Vec::new();
                for old in Self::subtree(files, fid) {
                    let source = files[&old].clone();
                    let parent = source
                        .parent
                        .as_deref()
                        .and_then(|parent| fresh_ids.get(parent))
                        .cloned()
                        .unwrap_or_else(|| to_pdir.clone());
                    let new = format!("fid-{}", next_id.fetch_add(1, Ordering::SeqCst) + 1);
                    files.insert(
                        new.clone(),
                        QuarkFile {
                            name: if old == *fid {
                                name.clone()
                            } else {
                                source.name.clone()
                            },
                            parent: Some(parent),
                            is_dir: source.is_dir,
                            content: source.content.clone(),
                        },
                    );
                    fresh_ids.insert(old, new.clone());
                    touched.push(new);
                }
                touched
            }
            TaskAction::Move { fid, to_pdir } => {
                if let Some(file) = files.get_mut(fid) {
                    file.parent = Some(to_pdir.clone());
                }
                vec![fid.clone()]
            }
        }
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
        quark.downloads.fetch_add(1, Ordering::SeqCst);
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
        let (Some(parent), Some(name), Some(size)) = (
            body["pdir_fid"].as_str(),
            body["file_name"].as_str(),
            body["size"].as_u64(),
        ) else {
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
            QuarkUpload {
                parent: parent.to_string(),
                name: name.to_string(),
                size: size as usize,
                content: Vec::new(),
            },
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

    /// `PUT <upload_url>`: the bytes of an announced upload, taken as they arrive. An upload
    /// that does not add up to its announced length is refused.
    async fn upload_put(
        State(quark): State<MockQuark>,
        Path(fid): Path<String>,
        headers: HeaderMap,
        body: Body,
    ) -> Response {
        let announced = quark
            .pending
            .lock()
            .await
            .get(&fid)
            .map(|upload| upload.size);
        let Some(announced) = announced else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut content = Vec::new();
        let mut frames = body.into_data_stream();
        while let Some(frame) = frames.next().await {
            let Ok(frame) = frame else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            content.extend_from_slice(&frame);
            quark.put_received.fetch_add(frame.len(), Ordering::SeqCst);
            quark.put_arrived.notify_one();
        }
        let record = PutRecord {
            content_length: headers
                .get(header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok()),
            received: content.len(),
        };
        quark.puts.lock().await.push(record);
        if content.len() != announced {
            quark.pending.lock().await.remove(&fid);
            return Json(serde_json::json!({
                "status": 400,
                "code": 23001,
                "message": "upload is not the announced length",
            }))
            .into_response();
        }
        if let Some(upload) = quark.pending.lock().await.get_mut(&fid) {
            upload.content = content;
        }
        Json(serde_json::json!({ "status": 200, "code": 0 })).into_response()
    }

    /// `POST /1/clouddrive/file/upload/finish`: files the bytes of an upload under its folder.
    async fn upload_finish(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let fid = body["obj_key"].as_str().unwrap_or_default().to_string();
        let upload = quark.pending.lock().await.remove(&fid);
        let Some(upload) = upload else {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        };
        let mut files = quark.files.lock().await;
        // Overwriting replaces the earlier file, whichever `fid` it had.
        files.retain(|_, file| {
            !(file.parent.as_deref() == Some(&upload.parent) && file.name == upload.name)
        });
        files.insert(
            fid.clone(),
            QuarkFile {
                name: upload.name,
                parent: Some(upload.parent),
                is_dir: false,
                content: upload.content,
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

    /// `POST /1/clouddrive/file/rename`: a new name for one file or folder, in place.
    async fn rename(
        State(quark): State<MockQuark>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let (Some(fid), Some(name)) = (body["fid"].as_str(), body["file_name"].as_str()) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        quark
            .renames
            .lock()
            .await
            .push((fid.to_string(), name.to_string()));
        let mut files = quark.files.lock().await;
        let Some(file) = files.get(fid).cloned() else {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        };
        let Some(parent) = file.parent.clone() else {
            return Json(serde_json::json!({ "status": 400, "code": 23001 })).into_response();
        };
        // A folder holds one entry per name.
        if Self::children(&files, &parent)
            .iter()
            .any(|(other, entry)| other != fid && entry.name == name)
        {
            return Json(serde_json::json!({ "status": 409, "code": 23003 })).into_response();
        }
        files.get_mut(fid).unwrap().name = name.to_string();
        Json(serde_json::json!({ "status": 200, "code": 0 })).into_response()
    }

    /// `POST /1/clouddrive/file/copy` and `/file/move`: files or folders to another folder,
    /// as a task the API reports on through `/1/clouddrive/task`.
    async fn transfer(
        State(quark): State<MockQuark>,
        Path(op): Path<String>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let Some(fid) = body["filelist"]
            .as_array()
            .and_then(|fids| fids.first())
            .and_then(|fid| fid.as_str())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(dest) = body["to_pdir_fid"].as_str() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let action = match op.as_str() {
            "copy" => {
                let name = body["newname"].as_str().unwrap_or_default();
                TaskAction::Copy {
                    fid: fid.to_string(),
                    to_pdir: dest.to_string(),
                    name: name.to_string(),
                }
            }
            "move" => TaskAction::Move {
                fid: fid.to_string(),
                to_pdir: dest.to_string(),
            },
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        let files = quark.files.lock().await;
        let Some(source) = files.get(fid) else {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        };
        if !files.get(dest).is_some_and(|file| file.is_dir) {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        }
        // The account keeps one entry per name in a folder. What a move does about a name that
        // is taken is left to the API.
        let taken = match &action {
            TaskAction::Copy { name, .. } if name.is_empty() => Some(source.name.clone()),
            TaskAction::Copy { name, .. } => Some(name.clone()),
            TaskAction::Move { .. } => None,
        };
        if taken.is_some_and(|name| {
            Self::children(&files, dest)
                .iter()
                .any(|(other, file)| other != fid && file.name == name)
        }) {
            return Json(serde_json::json!({ "status": 409, "code": 23003 })).into_response();
        }
        drop(files);
        let task_id = format!("fid-{}", quark.next_id.fetch_add(1, Ordering::SeqCst) + 1);
        quark.tasks.lock().await.insert(
            task_id.clone(),
            MockTask {
                action,
                polls_left: quark.task_polls.load(Ordering::SeqCst),
                finished: false,
            },
        );
        Json(serde_json::json!({ "status": 200, "code": 0, "data": { "task_id": task_id } }))
            .into_response()
    }

    /// `GET /1/clouddrive/task`: how far a copy or move got.
    async fn task(
        State(quark): State<MockQuark>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        let Some(task_id) = q.get("task_id") else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        quark.polls.fetch_add(1, Ordering::SeqCst);
        let mut tasks = quark.tasks.lock().await;
        let Some(task) = tasks.get_mut(task_id) else {
            return Json(serde_json::json!({ "status": 404, "code": 23008 })).into_response();
        };
        let mut outcome = serde_json::json!({ "status": 200, "fid": task.action.fid() });
        if !task.finished {
            if task.polls_left > 0 {
                task.polls_left -= 1;
            } else {
                if quark.fail_next_task.swap(false, Ordering::SeqCst) {
                    outcome = serde_json::json!({
                        "status": 500,
                        "fid": task.action.fid(),
                        "message": "mock failure",
                    });
                } else {
                    Self::carry_out(&task.action, &mut *quark.files.lock().await, &quark.next_id);
                }
                task.finished = true;
            }
        }
        Json(serde_json::json!({
            "status": 200,
            "code": 0,
            "data": {
                "task_id": task_id,
                "finish": task.finished,
                "task_resp": { "list": [outcome] },
            },
        }))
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

fn at(path: &str) -> VfsPath {
    VfsPath::parse(path).unwrap()
}

/// `len` bytes starting at `from`: byte `i` is `i % 251`.
fn pattern(len: usize, from: usize) -> Bytes {
    Bytes::from(
        (from..from + len)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<u8>>(),
    )
}

/// `payload` in `piece`-sized chunks, as an upload body.
fn pieces(payload: &[u8], piece: usize) -> Vec<VfsResult<Bytes>> {
    payload
        .chunks(piece)
        .map(|piece| Ok(Bytes::copy_from_slice(piece)))
        .collect()
}

/// A body made of `head` at once and of `tail` once `counter` has reached `threshold`: still
/// unfinished while its first bytes are under way. `arrived` is raised whenever it moves.
fn gated(
    head: Bytes,
    tail: Bytes,
    counter: Arc<AtomicUsize>,
    threshold: usize,
    arrived: Arc<Notify>,
) -> x_disk_core::ByteStream {
    let rest = async move {
        // `notify_one` keeps a permit for a waiter that is not registered yet.
        while counter.load(Ordering::SeqCst) < threshold {
            arrived.notified().await;
        }
        Ok(tail)
    };
    stream::iter(vec![Ok::<_, VfsError>(head)])
        .chain(stream::once(rest))
        .boxed()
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
    // Every upload PUT came with the length its `upload/pre` had announced. (An empty body
    // may travel without the header at all.)
    let puts = quark.puts.lock().await;
    assert!(!puts.is_empty());
    for put in puts.iter() {
        assert_eq!(put.content_length.unwrap_or(0), put.received as u64);
    }

    // A removal made outside this driver surfaces once the caches are dropped.
    let external = at("/external.txt");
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

#[tokio::test]
async fn quark_driver_streams_uploads_with_and_without_a_length() {
    let quark = MockQuark::seeded();
    let driver = quark_driver_against(quark.clone()).await;
    let staged = staging_files();
    run_streaming_conformance(&driver).await;
    // The suite abandons one upload half way; the API is left to forget about it.
    let abandoned = quark.pending.lock().await.len();

    // With the length announced, the chunks travel on as they arrive: the mock holds the first
    // megabyte while the rest of the body is still waiting for that to happen.
    let size = 3 * MIB + 7;
    let payload = pattern(size, 0);
    let head_at = quark.put_received.load(Ordering::SeqCst) + MIB;
    let body = gated(
        payload.slice(..MIB),
        payload.slice(MIB..),
        Arc::clone(&quark.put_received),
        head_at,
        Arc::clone(&quark.put_arrived),
    );
    let file = at("/gated.bin");
    let stored = tokio::time::timeout(
        Duration::from_secs(10),
        driver.write_stream(&file, body, Some(size as u64)),
    )
    .await
    .expect("the first chunk must travel before the body ends")
    .unwrap();
    assert_eq!(stored.size, size as u64);
    assert_eq!(
        quark.puts.lock().await.last(),
        Some(&PutRecord {
            content_length: Some(size as u64),
            received: size,
        })
    );
    assert_eq!(
        driver.read_range(&file, ReadRange::full()).await.unwrap(),
        payload
    );

    // Without a length the body is parked on disk first and then sent with the length counted.
    let smaller = pattern(MIB + 1, 7);
    driver
        .write_stream(
            &file,
            stream::iter(pieces(&smaller, 64 * 1024)).boxed(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        quark.puts.lock().await.last(),
        Some(&PutRecord {
            content_length: Some((MIB + 1) as u64),
            received: MIB + 1,
        })
    );
    assert_eq!(
        driver.read_range(&file, ReadRange::full()).await.unwrap(),
        smaller
    );

    assert_eq!(
        quark.pending.lock().await.len(),
        abandoned,
        "every upload of this test finished"
    );

    // A body that fails before its announced length is not filed.
    let announced = 2 * MIB as u64;
    let short = stream::iter(pieces(&smaller, 64 * 1024))
        .chain(stream::once(async {
            Err(VfsError::Backend("cut short".to_string()))
        }))
        .boxed();
    assert!(driver
        .write_stream(&file, short, Some(announced))
        .await
        .is_err());
    assert_eq!(
        driver.read_range(&file, ReadRange::full()).await.unwrap(),
        smaller,
        "the earlier content stays"
    );
    assert_staging_removed(staged).await;
}

#[tokio::test]
async fn quark_driver_copies_and_moves_inside_the_account() {
    let quark = MockQuark::seeded();
    let driver = quark_driver_against(quark.clone()).await;
    run_copy_move_conformance(&driver).await;

    // Copies and moves are server-side tasks: not one download link is needed to serve them.
    let payload = pattern(5 * MIB, 0);
    driver
        .write(&at("/media.bin"), payload.clone())
        .await
        .unwrap();
    let media_fid = quark
        .files
        .lock()
        .await
        .iter()
        .find(|(_, file)| file.name == "media.bin")
        .map(|(fid, _)| fid.clone())
        .unwrap();
    let downloads = quark.downloads.load(Ordering::SeqCst);

    // A rename inside one folder is a single request, not a task.
    let tasks = quark.tasks.lock().await.len();
    driver
        .rename(&at("/media.bin"), &at("/renamed.bin"))
        .await
        .unwrap();
    assert_eq!(quark.tasks.lock().await.len(), tasks);
    assert_eq!(
        quark.renames.lock().await.last(),
        Some(&(media_fid.clone(), "renamed.bin".to_string()))
    );

    // Moving to another folder under a new name is a task, then a rename.
    driver.mkdir(&at("/target")).await.unwrap();
    let renames = quark.renames.lock().await.len();
    driver
        .rename(&at("/renamed.bin"), &at("/target/final.bin"))
        .await
        .unwrap();
    assert_eq!(quark.tasks.lock().await.len(), tasks + 1);
    assert_eq!(quark.renames.lock().await.len(), renames + 1);
    assert!(matches!(
        driver.stat(&at("/renamed.bin")).await,
        Err(VfsError::NotFound(_))
    ));

    // The driver keeps asking until a task that takes its time reports back.
    quark.task_polls.store(3, Ordering::SeqCst);
    let polls = quark.polls.load(Ordering::SeqCst);
    let copied = driver
        .copy(&at("/target/final.bin"), &at("/target/copy.bin"))
        .await
        .unwrap();
    assert_eq!(copied.size, payload.len() as u64);
    assert!(quark.polls.load(Ordering::SeqCst) >= polls + 4);
    quark.task_polls.store(0, Ordering::SeqCst);
    assert_eq!(
        quark.downloads.load(Ordering::SeqCst),
        downloads,
        "copying and moving must not read the bytes"
    );
    assert_eq!(
        driver
            .read_range(&at("/target/copy.bin"), ReadRange::slice(MIB as u64, 4096))
            .await
            .unwrap(),
        pattern(4096, MIB)
    );
    let downloads = quark.downloads.load(Ordering::SeqCst);

    // A task that fails leaves the source where it is and says so.
    quark.fail_next_task.store(true, Ordering::SeqCst);
    assert!(matches!(
        driver
            .copy(&at("/target/copy.bin"), &at("/target/late.bin"))
            .await,
        Err(VfsError::Backend(_))
    ));
    assert!(driver.stat(&at("/target/copy.bin")).await.is_ok());
    assert!(matches!(
        driver.stat(&at("/target/late.bin")).await,
        Err(VfsError::NotFound(_))
    ));

    assert_eq!(
        quark.downloads.load(Ordering::SeqCst),
        downloads,
        "copying and moving must not read the bytes"
    );
    assert!(
        quark.tasks.lock().await.values().all(|task| task.finished),
        "every task was seen through"
    );
    assert!(driver.is_cookie_alive());
}
