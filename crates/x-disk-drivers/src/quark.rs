use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock as StdRwLock};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use moka::future::Cache;
use reqwest::header::{
    HeaderMap, ACCEPT, CONTENT_LENGTH, COOKIE, RANGE, REFERER, SET_COOKIE, USER_AGENT,
};
use reqwest::{Body, Client};
use serde::Deserialize;
use tokio::io::AsyncSeekExt;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use x_disk_core::{ByteStream, CredentialSink, StorageDriver, VfsPath};
use x_disk_spec::{
    CredentialState, CredentialStatus, DriverCapabilities, DriverKind, EntryKind, EntryMeta,
    ProxyProfile, QuarkDriverConfig, ReadRange, SecretString, VfsError, VfsResult,
};

#[cfg(test)]
mod conformance;

use crate::proxy::{build_http_client, request_failed};
use crate::spool::{spool_body, StagingFile};
use crate::token::send_again;

const DEFAULT_QUARK_API_BASE: &str = "https://drive.quark.cn";
const DEFAULT_QUARK_REFERER: &str = "https://pan.quark.cn/";
const DEFAULT_QUARK_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/2.5.20 Chrome/100.0.4896.160 Electron/18.3.5.4-b478491100 Safari/537.36 Channel/pckk_other_ch";
const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 1800;
/// Page size for Quark's `file/sort` endpoint.
const QUARK_PAGE_SIZE: usize = 200;
/// Safety cap in case a misbehaving upstream keeps returning full pages.
const MAX_LIST_PAGES: usize = 500;
/// Freshness window for path -> `fid` / metadata entries, matching the VFS metadata TTL.
const ENTRY_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const DOWNLOAD_URL_TTL: Duration = Duration::from_secs(5 * 60);
const DOWNLOAD_URL_CAPACITY: u64 = 4_096;
/// How often a copy or move task is asked for its result, and how long that may go on.
const TASK_POLL_INTERVAL: Duration = Duration::from_millis(500);
const TASK_POLL_LIMIT: usize = 1200;

#[derive(Debug, Clone)]
struct QuarkEntry {
    fid: String,
    size: u64,
    is_dir: bool,
    updated_at_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct QuarkSortResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    message: Option<String>,
    data: Option<QuarkSortData>,
}

#[derive(Debug, Deserialize)]
struct QuarkSortData {
    #[serde(default)]
    list: Vec<QuarkRawFile>,
}

#[derive(Debug, Deserialize)]
struct QuarkRawFile {
    fid: String,
    file_name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    dir: bool,
    updated_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct QuarkDownloadResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    data: Vec<QuarkDownloadItem>,
}

#[derive(Debug, Deserialize)]
struct QuarkDownloadItem {
    download_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QuarkGenericResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    message: Option<String>,
    data: Option<QuarkCreateData>,
}

#[derive(Debug, Deserialize)]
struct QuarkErrorResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QuarkCreateData {
    fid: Option<String>,
    upload_url: Option<String>,
    task_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QuarkTaskResp {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    message: Option<String>,
    data: Option<QuarkTaskData>,
}

#[derive(Debug, Deserialize)]
struct QuarkTaskData {
    #[serde(default)]
    finish: bool,
    #[serde(default)]
    task_resp: QuarkTaskResult,
}

#[derive(Debug, Default, Deserialize)]
struct QuarkTaskResult {
    #[serde(default)]
    list: Vec<QuarkTaskItem>,
}

#[derive(Debug, Deserialize)]
struct QuarkTaskItem {
    status: i64,
    #[serde(default)]
    message: Option<String>,
}

/// A child of a folder as a listing just reported it.
#[derive(Clone, Debug)]
struct ListedChild {
    path: VfsPath,
    entry: QuarkEntry,
}

/// What an upload sends to its upload URL.
enum UploadBody {
    Memory(Bytes),
    Stream(ByteStream),
    File(tokio::fs::File),
}

/// Native Rust Quark Netdisk storage driver with Cookie keepalive heartbeat alerts
/// and forced `Referer` + `Cookie` Proxy Stream downloads.
pub struct QuarkDriver {
    id: String,
    api_base: String,
    cookie: Arc<StdRwLock<SecretString>>,
    root_fid: String,
    referer: String,
    user_agent: String,
    http: Client,
    entry_cache: Cache<String, QuarkEntry>,
    /// Folders whose children were listed lately, so a name missing from `entry_cache` below
    /// them is known to be absent.
    listed_dirs: Cache<String, ()>,
    /// Short-lived signed CDN download URLs keyed by `fid`, avoiding repeated `/file/download`
    /// lookups during sequential reads or video seeking.
    download_urls: Cache<String, String>,
    /// What the drive said of the Cookie when it could tell, and whether it ever could.
    cookie_state: Arc<Cookie>,
    sink: Arc<StdRwLock<Option<Arc<dyn CredentialSink>>>>,
    /// How often the Cookie is probed once the driver is started.
    heartbeat_every: Duration,
    /// The task probing the Cookie, from the moment the driver is started.
    heartbeat: StdMutex<Option<JoinHandle<()>>>,
}

impl Drop for QuarkDriver {
    fn drop(&mut self) {
        // The probe holds what it needs of its own, so it is stopped here or it would outlive
        // the mount.
        if let Some(task) = self
            .heartbeat
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

/// What the driver knows of its Cookie, shared with the task that probes it.
struct Cookie {
    /// Set once the drive was asked and answered in a way that tells.
    checked: AtomicBool,
    /// Whether the drive took the Cookie the last time it could tell.
    alive: AtomicBool,
}

impl Cookie {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn took(&self) {
        self.alive.store(true, Ordering::SeqCst);
        self.checked.store(true, Ordering::SeqCst);
    }

    fn refused(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.checked.store(true, Ordering::SeqCst);
    }
}

/// What one probe of the Cookie needs, so that the task of a started driver can carry it.
struct Probe {
    driver_id: String,
    api_base: String,
    cookie: Arc<StdRwLock<SecretString>>,
    referer: String,
    user_agent: String,
    http: Client,
    cookie_state: Arc<Cookie>,
    sink: Arc<StdRwLock<Option<Arc<dyn CredentialSink>>>>,
}

impl QuarkDriver {
    /// Creates a new [`QuarkDriver`] targeting the official Quark Drive PC API.
    pub fn new(id: impl Into<String>, cfg: &QuarkDriverConfig) -> VfsResult<Self> {
        Self::new_with_proxy(id, cfg, None)
    }

    /// Creates a new [`QuarkDriver`] with an optional HTTP/SOCKS5 outbound proxy.
    pub fn new_with_proxy(
        id: impl Into<String>,
        cfg: &QuarkDriverConfig,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Self> {
        Self::with_api_base_and_proxy(id, cfg, DEFAULT_QUARK_API_BASE, proxy)
    }

    /// Creates a [`QuarkDriver`] with a custom `api_base` (primarily for local integration tests).
    pub fn with_api_base(
        id: impl Into<String>,
        cfg: &QuarkDriverConfig,
        api_base: impl Into<String>,
    ) -> VfsResult<Self> {
        Self::with_api_base_and_proxy(id, cfg, api_base, None)
    }

    /// Creates a [`QuarkDriver`] with a custom `api_base` and optional outbound proxy.
    pub fn with_api_base_and_proxy(
        id: impl Into<String>,
        cfg: &QuarkDriverConfig,
        api_base: impl Into<String>,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Self> {
        let cookie_trimmed = cfg.cookie.expose_secret().trim();
        if cookie_trimmed.is_empty() {
            return Err(VfsError::InvalidPath(
                "Quark cookie must not be empty".to_string(),
            ));
        }
        let cookie = SecretString::from(cookie_trimmed.to_string());

        let driver_id = id.into();
        let api_base = api_base.into().trim_end_matches('/').to_string();
        let root_fid = cfg
            .root_fid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("0")
            .to_string();
        let referer = cfg
            .referer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_QUARK_REFERER)
            .to_string();
        let user_agent = cfg
            .user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_QUARK_USER_AGENT)
            .to_string();

        let http = build_http_client(proxy)?;
        let heartbeat_every = Duration::from_secs(
            cfg.heartbeat_interval_secs
                .unwrap_or(DEFAULT_HEARTBEAT_INTERVAL_SECS),
        );

        Ok(Self {
            id: driver_id,
            api_base,
            cookie: Arc::new(StdRwLock::new(cookie)),
            root_fid,
            referer,
            user_agent,
            http,
            entry_cache: Cache::builder()
                .max_capacity(20_000)
                .time_to_live(ENTRY_CACHE_TTL)
                .build(),
            listed_dirs: Cache::builder()
                .max_capacity(20_000)
                .time_to_live(ENTRY_CACHE_TTL)
                .build(),
            download_urls: Cache::builder()
                .max_capacity(DOWNLOAD_URL_CAPACITY)
                .time_to_live(DOWNLOAD_URL_TTL)
                .build(),
            cookie_state: Arc::new(Cookie {
                checked: AtomicBool::new(false),
                alive: AtomicBool::new(true),
            }),
            sink: Arc::new(StdRwLock::new(None)),
            heartbeat_every,
            heartbeat: StdMutex::new(None),
        })
    }

    /// Returns `true` if the most recent API/heartbeat check confirmed the Cookie is still valid.
    pub fn is_cookie_alive(&self) -> bool {
        self.cookie_state.alive()
    }

    /// Runs an immediate Cookie keepalive probe against Quark Drive, emitting a warning log
    /// and returning [`VfsError::CredentialExpired`] if the Cookie has expired.
    pub async fn check_heartbeat(&self) -> VfsResult<()> {
        self.probe().run().await
    }

    /// What one probe of the Cookie needs here.
    fn probe(&self) -> Probe {
        Probe {
            driver_id: self.id.clone(),
            api_base: self.api_base.clone(),
            cookie: Arc::clone(&self.cookie),
            referer: self.referer.clone(),
            user_agent: self.user_agent.clone(),
            http: self.http.clone(),
            cookie_state: Arc::clone(&self.cookie_state),
            sink: Arc::clone(&self.sink),
        }
    }

    fn current_cookie(&self) -> SecretString {
        self.cookie
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn apply_quark_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let cookie = self.current_cookie();
        req.header(COOKIE, cookie.expose_secret())
            .header(REFERER, &self.referer)
            .header(ACCEPT, "application/json, text/plain, */*")
            .header(USER_AGENT, &self.user_agent)
    }

    fn apply_download_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let cookie = self.current_cookie();
        req.header(COOKIE, cookie.expose_secret())
            .header(REFERER, &self.referer)
            .header(USER_AGENT, &self.user_agent)
    }

    /// Lists `dir_fid` page by page; a page shorter than the requested size ends the listing.
    async fn list_by_fid(&self, dir_path: &VfsPath, dir_fid: &str) -> VfsResult<Vec<EntryMeta>> {
        let url = format!("{}/1/clouddrive/file/sort", self.api_base);
        let mut out = Vec::new();
        for page in 1..=MAX_LIST_PAGES {
            let page_str = page.to_string();
            let req = self.apply_quark_headers(self.http.get(&url)).query(&[
                ("pr", "ucpro"),
                ("fr", "pc"),
                ("pdir_fid", dir_fid),
                ("_page", page_str.as_str()),
                ("_size", QUARK_PAGE_SIZE.to_string().as_str()),
                ("_sort", "file_type:asc,file_name:asc"),
            ]);
            let resp = send_again(req, "quark list").await?;
            let resp = self.check_api_response(resp, "list").await?;

            let parsed: QuarkSortResp = resp
                .json()
                .await
                .map_err(|e| request_failed("quark list JSON invalid", e))?;
            self.note_expiry(check_quark_status(
                parsed.code,
                parsed.status,
                parsed.message.as_deref(),
            ))?;

            let items = parsed.data.map(|d| d.list).unwrap_or_default();
            let page_len = items.len();
            for raw in items {
                let child_path = dir_path.join(&raw.file_name)?;
                let entry = QuarkEntry {
                    fid: raw.fid,
                    size: if raw.dir { 0 } else { raw.size },
                    is_dir: raw.dir,
                    updated_at_ms: raw.updated_at,
                };
                self.entry_cache
                    .insert(child_path.as_str().to_string(), entry.clone())
                    .await;
                out.push(entry_to_meta(&child_path, &entry));
            }
            if page_len < QUARK_PAGE_SIZE {
                break;
            }
        }
        // Only a complete listing makes the folder's cached children authoritative.
        self.listed_dirs
            .insert(dir_path.as_str().to_string(), ())
            .await;
        Ok(out)
    }

    async fn resolve_entry(&self, path: &VfsPath) -> VfsResult<QuarkEntry> {
        if path.is_root() {
            return Ok(QuarkEntry {
                fid: self.root_fid.clone(),
                size: 0,
                is_dir: true,
                updated_at_ms: None,
            });
        }
        if let Some(cached) = self.entry_cache.get(path.as_str()).await {
            return Ok(cached);
        }

        let mut curr_path = VfsPath::root();
        let mut curr_fid = self.root_fid.clone();
        for seg in path.segments() {
            let next_path = curr_path.join(seg)?;
            let entry = if let Some(cached) = self.entry_cache.get(next_path.as_str()).await {
                cached
            } else {
                let _ = self.list_by_fid(&curr_path, &curr_fid).await?;
                self.entry_cache
                    .get(next_path.as_str())
                    .await
                    .ok_or_else(|| VfsError::NotFound(next_path.to_string()))?
            };
            curr_fid = entry.fid.clone();
            curr_path = next_path;
        }

        self.entry_cache
            .get(path.as_str())
            .await
            .ok_or_else(|| VfsError::NotFound(path.to_string()))
    }

    /// Makes sure a file may be stored at `path`: not the root, a directory as the parent and
    /// no directory in the way. Returns the parent's `fid` and the file name.
    async fn ensure_writable(&self, path: &VfsPath) -> VfsResult<(String, String)> {
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        let parent_entry = self.resolve_entry(&parent).await?;
        if !parent_entry.is_dir {
            return Err(VfsError::NotADirectory(parent.to_string()));
        }
        // A folder cannot be replaced by a file. Listing the folder once makes its children
        // authoritative in `entry_cache`, which this driver keeps current with its own changes.
        if !self.listed_dirs.contains_key(parent.as_str()) {
            self.list_by_fid(&parent, &parent_entry.fid).await?;
        }
        if self
            .entry_cache
            .get(path.as_str())
            .await
            .is_some_and(|entry| entry.is_dir)
        {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let file_name = path
            .file_name()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        Ok((parent_entry.fid, file_name.to_string()))
    }

    /// Announces an upload of `size` bytes to `path`, sends `body` to the upload URL and files
    /// the result under its folder.
    async fn store(&self, path: &VfsPath, size: u64, body: UploadBody) -> VfsResult<EntryMeta> {
        let (parent_fid, file_name) = self.ensure_writable(path).await?;

        let pre_url = format!("{}/1/clouddrive/file/upload/pre", self.api_base);
        let pre_req = self
            .apply_quark_headers(self.http.post(&pre_url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "pdir_fid": parent_fid,
                "file_name": file_name,
                "size": size,
                "format_type": "application/octet-stream"
            }));
        let pre_resp = self.send_checked(pre_req, "upload pre").await?;
        let pre_parsed: QuarkGenericResp = pre_resp
            .json()
            .await
            .map_err(|e| request_failed("quark upload pre JSON invalid", e))?;
        self.note_expiry(check_quark_status(
            pre_parsed.code,
            pre_parsed.status,
            pre_parsed.message.as_deref(),
        ))?;

        let data_obj = pre_parsed.data.ok_or_else(|| {
            VfsError::Unsupported("quark upload pre returned no data".to_string())
        })?;
        let upload_url = data_obj.upload_url.ok_or_else(|| {
            VfsError::Unsupported("quark upload requires signed upload_url".to_string())
        })?;
        let fid = data_obj.fid.unwrap_or_default();

        // A stream is only as long as the caller said: count what leaves, the length was announced.
        let sent = Arc::new(AtomicU64::new(0));
        let streamed = matches!(body, UploadBody::Stream(_));
        let request = match body {
            UploadBody::Memory(data) => self.http.put(&upload_url).body(data),
            UploadBody::Stream(body) => {
                let sent = Arc::clone(&sent);
                let counted = body.inspect(move |chunk| {
                    if let Ok(chunk) = chunk {
                        sent.fetch_add(chunk.len() as u64, Ordering::SeqCst);
                    }
                });
                self.http
                    .put(&upload_url)
                    .header(CONTENT_LENGTH, size)
                    .body(Body::wrap_stream(counted))
            }
            UploadBody::File(file) => self
                .http
                .put(&upload_url)
                .header(CONTENT_LENGTH, size)
                .body(Body::from(file)),
        };
        let put_resp = request
            .send()
            .await
            .map_err(|e| request_failed("quark upload PUT failed", e))?;
        if !put_resp.status().is_success() {
            return Err(VfsError::Backend(format!(
                "quark upload PUT returned HTTP {}",
                put_resp.status()
            )));
        }
        if streamed && sent.load(Ordering::SeqCst) != size {
            // Nothing is filed, so the announced upload is simply left behind.
            return Err(VfsError::Backend(format!(
                "upload body held {} bytes, {size} were announced",
                sent.load(Ordering::SeqCst)
            )));
        }

        let finish_url = format!("{}/1/clouddrive/file/upload/finish", self.api_base);
        let fin_req = self
            .apply_quark_headers(self.http.post(&finish_url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "obj_key": fid,
                "task_id": data_obj.task_id,
            }));
        let fin_resp = self.send_checked(fin_req, "upload finish").await?;
        let fin_parsed: QuarkGenericResp = fin_resp
            .json()
            .await
            .map_err(|e| request_failed("quark upload finish JSON invalid", e))?;
        self.note_expiry(check_quark_status(
            fin_parsed.code,
            fin_parsed.status,
            fin_parsed.message.as_deref(),
        ))?;

        if let Some(prev) = self.entry_cache.get(path.as_str()).await {
            self.download_urls.invalidate(&prev.fid).await;
        }
        self.download_urls.invalidate(&fid).await;
        let entry = QuarkEntry {
            fid,
            size,
            is_dir: false,
            updated_at_ms: None,
        };
        self.entry_cache
            .insert(path.as_str().to_string(), entry.clone())
            .await;
        Ok(entry_to_meta(path, &entry))
    }

    /// The folder `to` lands in and its path: the parent must be a directory and `to` must
    /// not be one.
    async fn transfer_target(&self, to: &VfsPath) -> VfsResult<(String, VfsPath)> {
        let parent = to
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(to.to_string()))?;
        let parent_entry = self.resolve_entry(&parent).await?;
        if !parent_entry.is_dir {
            return Err(VfsError::NotADirectory(parent.to_string()));
        }
        if self.resolve_entry(to).await.is_ok_and(|entry| entry.is_dir) {
            return Err(VfsError::IsADirectory(to.to_string()));
        }
        Ok((parent_entry.fid, parent))
    }

    /// Removes whatever file sits at `to`, because a copy or a move never replaces one. A
    /// directory in the way was refused before, and `to` being the source itself is left alone.
    async fn clear_the_way(&self, to: &VfsPath, source_fid: &str) -> VfsResult<()> {
        match self.resolve_entry(to).await {
            Ok(existing) if existing.fid != source_fid => self.delete(to).await,
            _ => Ok(()),
        }
    }

    /// Lists `dir` once more and returns its children as they are now.
    async fn children_of(&self, dir: &VfsPath, dir_fid: &str) -> VfsResult<Vec<ListedChild>> {
        let listed = self.list_by_fid(dir, dir_fid).await?;
        let mut children = Vec::with_capacity(listed.len());
        for meta in listed {
            // The listing has just cached every child under its path.
            let entry = self
                .entry_cache
                .get(meta.path.as_str())
                .await
                .ok_or_else(|| {
                    VfsError::Internal(format!("{} is missing from the entry cache", meta.path))
                })?;
            children.push(ListedChild {
                path: VfsPath::parse(&meta.path)?,
                entry,
            });
        }
        Ok(children)
    }

    /// Renames one file or folder in place (`file/rename`).
    async fn rename_entry(&self, fid: &str, new_name: &str) -> VfsResult<()> {
        let url = format!("{}/1/clouddrive/file/rename", self.api_base);
        let resp = self
            .send_checked(
                self.apply_quark_headers(self.http.post(&url))
                    .query(&[("pr", "ucpro"), ("fr", "pc")])
                    .json(&serde_json::json!({ "fid": fid, "file_name": new_name })),
                "rename",
            )
            .await?;
        let parsed: QuarkGenericResp = resp
            .json()
            .await
            .map_err(|e| request_failed("quark rename JSON invalid", e))?;
        self.note_expiry(check_quark_status(
            parsed.code,
            parsed.status,
            parsed.message.as_deref(),
        ))
    }

    /// Starts a server-side copy or move and returns the task the API works on it in, when it
    /// does not finish the request at once.
    async fn start_task(&self, kind: &str, body: serde_json::Value) -> VfsResult<Option<String>> {
        let url = format!("{}/1/clouddrive/file/{kind}", self.api_base);
        let resp = self
            .send_checked(
                self.apply_quark_headers(self.http.post(&url))
                    .query(&[("pr", "ucpro"), ("fr", "pc")])
                    .json(&body),
                kind,
            )
            .await?;
        let parsed: QuarkGenericResp = resp
            .json()
            .await
            .map_err(|e| request_failed(format!("quark {kind} JSON invalid"), e))?;
        self.note_expiry(check_quark_status(
            parsed.code,
            parsed.status,
            parsed.message.as_deref(),
        ))?;
        Ok(parsed.data.and_then(|data| data.task_id))
    }

    /// Asks for the outcome of the `kind` task `task_id` until the API reports it finished, and
    /// fails when any entry of the task did.
    async fn wait_task(&self, task_id: Option<&str>, kind: &str) -> VfsResult<()> {
        let Some(task_id) = task_id else {
            return Ok(());
        };
        let url = format!("{}/1/clouddrive/task", self.api_base);
        for _ in 0..TASK_POLL_LIMIT {
            let resp = self
                .send_checked(
                    self.apply_quark_headers(self.http.get(&url)).query(&[
                        ("pr", "ucpro"),
                        ("fr", "pc"),
                        ("task_id", task_id),
                        ("retry_index", "0"),
                    ]),
                    "task",
                )
                .await?;
            let parsed: QuarkTaskResp = resp
                .json()
                .await
                .map_err(|e| request_failed("quark task JSON invalid", e))?;
            self.note_expiry(check_quark_status(
                parsed.code,
                parsed.status,
                parsed.message.as_deref(),
            ))?;
            let Some(data) = parsed.data else {
                tokio::time::sleep(TASK_POLL_INTERVAL).await;
                continue;
            };
            if !data.finish {
                tokio::time::sleep(TASK_POLL_INTERVAL).await;
                continue;
            }
            for item in data.task_resp.list {
                if item.status != 200 {
                    return Err(VfsError::Backend(format!(
                        "quark {kind} task failed with status {}: {}",
                        item.status,
                        item.message.as_deref().unwrap_or("no detail")
                    )));
                }
            }
            return Ok(());
        }
        Err(VfsError::Backend(format!(
            "quark {kind} task {task_id} did not finish in time"
        )))
    }

    /// Checks an HTTP response status for Quark expiry, rate limiting, and backend failures.
    fn check_http_status(&self, status: reqwest::StatusCode, what: &str) -> VfsResult<()> {
        if status.as_u16() == 401 || status.as_u16() == 403 {
            self.mark_expired();
            return Err(VfsError::CredentialExpired(format!(
                "quark {what} HTTP {status}"
            )));
        }
        if status.as_u16() == 429 {
            return Err(VfsError::RateLimited {
                retry_after_secs: Some(5),
            });
        }
        if !status.is_success() {
            return Err(VfsError::Backend(format!(
                "quark {what} returned HTTP {status}"
            )));
        }
        Ok(())
    }

    /// Checks a Quark JSON API response: absorbs rotated `Set-Cookie` updates, and decodes
    /// Quark JSON error payloads on non-2xx statuses so callers see real codes and messages.
    async fn check_api_response(
        &self,
        resp: reqwest::Response,
        what: &str,
    ) -> VfsResult<reqwest::Response> {
        absorb_set_cookies(resp.headers(), &self.cookie, &self.sink);
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        let err = decode_error_response(status, &body, what);
        self.note_expiry(Err(err))?;
        unreachable!("note_expiry returns Err when given Err")
    }

    /// Sends `request` and refuses an expired Cookie or a failed status alike.
    async fn send_checked(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> VfsResult<reqwest::Response> {
        let resp = request
            .send()
            .await
            .map_err(|e| request_failed(format!("quark {what} failed"), e))?;
        self.check_api_response(resp, what).await
    }

    /// Flags the Cookie as expired when `result` says the API rejected it.
    fn note_expiry(&self, result: VfsResult<()>) -> VfsResult<()> {
        if matches!(result, Err(VfsError::CredentialExpired(_))) {
            self.mark_expired();
        }
        result
    }

    /// Drops the cached entry of `path` and, because removing a directory removes its children
    /// as well, every cached descendant.
    async fn invalidate_entry_tree(&self, path: &VfsPath) {
        if path.is_root() {
            self.entry_cache.invalidate_all();
            self.listed_dirs.invalidate_all();
            self.download_urls.invalidate_all();
            return;
        }
        if let Some(entry) = self.entry_cache.get(path.as_str()).await {
            self.download_urls.invalidate(&entry.fid).await;
        }
        self.entry_cache.invalidate(path.as_str()).await;
        self.listed_dirs.invalidate(path.as_str()).await;
        let prefix = format!("{}/", path.as_str());
        let entry_descendants: Vec<(String, String)> = self
            .entry_cache
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, entry)| (key.to_string(), entry.fid.clone()))
            .collect();
        for (key, fid) in entry_descendants {
            self.download_urls.invalidate(&fid).await;
            self.entry_cache.invalidate(&key).await;
        }
        let dir_descendants: Vec<String> = self
            .listed_dirs
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, _)| key.to_string())
            .collect();
        for key in dir_descendants {
            self.listed_dirs.invalidate(&key).await;
        }
    }

    fn mark_expired(&self) {
        self.cookie_state.refused();
        warn!(
            driver_id = %self.id,
            event = "quark_cookie_expired",
            "the drive would not take the Cookie; the mount has to be authorized again"
        );
    }
}

/// Instantiates a [`QuarkDriver`] wrapped in `Arc<dyn StorageDriver>`.
pub fn build_quark_driver(
    id: impl Into<String>,
    cfg: &QuarkDriverConfig,
) -> VfsResult<Arc<dyn StorageDriver>> {
    build_quark_driver_with_proxy(id, cfg, None)
}

/// Instantiates a [`QuarkDriver`] configured with an optional outbound proxy.
pub fn build_quark_driver_with_proxy(
    id: impl Into<String>,
    cfg: &QuarkDriverConfig,
    proxy: Option<&ProxyProfile>,
) -> VfsResult<Arc<dyn StorageDriver>> {
    Ok(Arc::new(QuarkDriver::new_with_proxy(id, cfg, proxy)?))
}

#[async_trait]
impl StorageDriver for QuarkDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::Quark
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_direct_link: false,
            supports_write: true,
            supports_range_read: true,
            case_insensitive: false,
            supports_set_mtime: false,
        }
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let entry = self.resolve_entry(path).await?;
        Ok(entry_to_meta(path, &entry))
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let entry = self.resolve_entry(path).await?;
        if !entry.is_dir {
            return Err(VfsError::NotADirectory(path.to_string()));
        }
        self.list_by_fid(path, &entry.fid).await
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let entry = self.resolve_entry(path).await?;
        if entry.is_dir {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        let total = entry.size;
        if range.offset > total || (total > 0 && range.offset == total && range.length.is_some()) {
            return Err(VfsError::InvalidRange {
                offset: range.offset,
                size: total,
            });
        }
        if total == 0 {
            return Ok(Bytes::new());
        }

        let end = match range.length {
            Some(len) => range.offset.saturating_add(len).min(total),
            None => total,
        };
        if end <= range.offset {
            return Ok(Bytes::new());
        }

        let (from_cache, download_url) = match self.download_urls.get(&entry.fid).await {
            Some(url) => (true, url),
            None => (false, self.fetch_download_url(&entry.fid).await?),
        };

        let end_inclusive = end - 1;
        let range_hdr = format!("bytes={}-{end_inclusive}", range.offset);
        let mut stream_resp = self.fetch_stream(&download_url, &range_hdr).await?;
        if from_cache && matches!(stream_resp.status().as_u16(), 401 | 403 | 410) {
            self.download_urls.invalidate(&entry.fid).await;
            let fresh_url = self.fetch_download_url(&entry.fid).await?;
            stream_resp = self.fetch_stream(&fresh_url, &range_hdr).await?;
        }
        let stream_status = stream_resp.status();
        self.check_http_status(stream_status, "download stream")?;

        let bytes = stream_resp
            .bytes()
            .await
            .map_err(|e| request_failed("quark stream body failed", e))?;
        let expected_len = (end - range.offset) as usize;
        if stream_status == reqwest::StatusCode::OK && bytes.len() > expected_len {
            let s = range.offset as usize;
            let e = (s + expected_len).min(bytes.len());
            return Ok(bytes.slice(s..e));
        }
        Ok(bytes)
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        let size = data.len() as u64;
        self.store(path, size, UploadBody::Memory(data)).await
    }

    /// Streams `body` into `path`. `upload/pre` has to announce the length up front: a body that
    /// arrives without one is parked on disk first, while a sized body travels straight on to
    /// the upload URL, chunk by chunk.
    async fn write_stream(
        &self,
        path: &VfsPath,
        mut body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        match size_hint {
            Some(size) => self.store(path, size, UploadBody::Stream(body)).await,
            None => {
                self.ensure_writable(path).await?;
                let staging = StagingFile::in_temp_dir().await?;
                let mut file = staging.open().await?;
                let size = spool_body(&mut file, &mut body).await?;
                file.rewind().await.map_err(spool_err)?;
                self.store(path, size, UploadBody::File(file)).await
            }
        }
    }

    /// Copies the file `from` to `to` inside the account: a `file/copy` task the API works on
    /// by itself, so no byte is downloaded to serve the copy.
    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let entry = self.resolve_entry(from).await?;
        if entry.is_dir {
            // Directories are walked and copied file by file by the VFS.
            return Err(VfsError::Unsupported("copying a directory".to_string()));
        }
        let (dest_fid, dest_dir) = self.transfer_target(to).await?;
        // Quark keeps one entry per name, and so does this driver's cache: the copy is the
        // entry that appears under the folder during the task.
        let before = self.children_of(&dest_dir, &dest_fid).await?;
        self.clear_the_way(to, &entry.fid).await?;

        let source_dir = from
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(from.to_string()))?;
        let task = self
            .start_task(
                "copy",
                serde_json::json!({
                    "action_type": 1,
                    "filelist": [entry.fid],
                    "to_pdir_fid": dest_fid,
                    "pdir_fid": self.resolve_entry(&source_dir).await?.fid,
                    "exclude_fids": [],
                    "newname": to.file_name().unwrap_or_default(),
                }),
            )
            .await?;
        self.wait_task(task.as_deref(), "copy").await?;

        let after = self.children_of(&dest_dir, &dest_fid).await?;
        let copied = after
            .iter()
            .filter(|child| {
                !before
                    .iter()
                    .any(|known| known.entry.fid == child.entry.fid)
            })
            .cloned()
            .collect::<Vec<_>>();
        let [copied] = copied.as_slice() else {
            return Err(VfsError::Backend(format!(
                "quark copy left {} new entries in {dest_dir}",
                copied.len()
            )));
        };
        let mut copied = copied.clone();
        // A server that ignored the requested name kept the source's.
        if copied.entry.fid != entry.fid && copied.path != *to {
            self.rename_entry(&copied.entry.fid, to.file_name().unwrap_or_default())
                .await?;
            copied = self
                .children_of(&dest_dir, &dest_fid)
                .await?
                .into_iter()
                .find(|child| child.entry.fid == copied.entry.fid)
                .ok_or_else(|| VfsError::NotFound(to.to_string()))?;
        }
        self.entry_cache
            .insert(to.as_str().to_string(), copied.entry.clone())
            .await;
        Ok(entry_to_meta(to, &copied.entry))
    }

    /// Moves or renames `from` to `to` inside the account: a `file/rename` request when only
    /// the name changes, otherwise a `file/move` task followed by the rename.
    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if from.is_root() {
            return Err(VfsError::PermissionDenied(from.to_string()));
        }
        if from == to {
            return self.stat(from).await;
        }
        let entry = self.resolve_entry(from).await?;
        if entry.is_dir && to.strip_prefix(from).is_some() {
            return Err(VfsError::InvalidPath(format!("{to} is inside {from}")));
        }
        let (dest_fid, dest_dir) = self.transfer_target(to).await?;
        self.clear_the_way(to, &entry.fid).await?;

        let source_dir = from
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(from.to_string()))?;
        let new_name = to.file_name().unwrap_or_default().to_string();
        if source_dir == dest_dir {
            self.rename_entry(&entry.fid, &new_name).await?;
        } else {
            let task = self
                .start_task(
                    "move",
                    serde_json::json!({
                        "action_type": 1,
                        "filelist": [entry.fid],
                        "to_pdir_fid": dest_fid,
                        "pdir_fid": self.resolve_entry(&source_dir).await?.fid,
                        "exclude_fids": [],
                    }),
                )
                .await?;
            self.wait_task(task.as_deref(), "move").await?;
            if from.file_name() != to.file_name() {
                self.rename_entry(&entry.fid, &new_name).await?;
            }
        }
        self.invalidate_entry_tree(from).await;
        // Everything that changed now sits under the destination folder: list it once.
        self.children_of(&dest_dir, &dest_fid).await?;
        self.entry_cache
            .get(to.as_str())
            .await
            .map(|entry| entry_to_meta(to, &entry))
            .ok_or_else(|| VfsError::NotFound(to.to_string()))
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if path.is_root() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        if self.resolve_entry(path).await.is_ok() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        let parent_entry = self.resolve_entry(&parent).await?;
        if !parent_entry.is_dir {
            return Err(VfsError::NotADirectory(parent.to_string()));
        }
        let file_name = path
            .file_name()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;

        let url = format!("{}/1/clouddrive/file", self.api_base);
        let req = self
            .apply_quark_headers(self.http.post(&url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "pdir_fid": parent_entry.fid,
                "file_name": file_name,
                "dir_path": "",
                "dir_init_lock": false
            }));
        let resp = self.send_checked(req, "mkdir").await?;

        let parsed: QuarkGenericResp = resp
            .json()
            .await
            .map_err(|e| request_failed("quark mkdir JSON invalid", e))?;
        self.note_expiry(check_quark_status(
            parsed.code,
            parsed.status,
            parsed.message.as_deref(),
        ))?;

        let fid = parsed
            .data
            .and_then(|d| d.fid)
            .unwrap_or_else(|| file_name.to_string());
        let entry = QuarkEntry {
            fid,
            size: 0,
            is_dir: true,
            updated_at_ms: None,
        };
        self.entry_cache
            .insert(path.as_str().to_string(), entry.clone())
            .await;
        Ok(entry_to_meta(path, &entry))
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        if path.is_root() {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        let entry = self.resolve_entry(path).await?;

        let url = format!("{}/1/clouddrive/file/delete", self.api_base);
        // Quark answers 200 and puts its refusal in the body, so the body has to be read.
        let resp = self
            .send_checked(
                self.apply_quark_headers(self.http.post(&url))
                    .query(&[("pr", "ucpro"), ("fr", "pc")])
                    .json(&serde_json::json!({
                        "action_type": 2,
                        "filelist": [entry.fid],
                        "exclude_fids": []
                    })),
                "delete",
            )
            .await?;
        let parsed: QuarkGenericResp = resp
            .json()
            .await
            .map_err(|e| request_failed("quark delete JSON invalid", e))?;
        self.note_expiry(check_quark_status(
            parsed.code,
            parsed.status,
            parsed.message.as_deref(),
        ))?;

        if entry.is_dir {
            self.invalidate_entry_tree(path).await;
        } else {
            self.entry_cache.invalidate(path.as_str()).await;
        }
        Ok(())
    }

    fn credentials(&self) -> Option<CredentialStatus> {
        let cookie = &self.cookie_state;
        if !cookie.checked.load(Ordering::SeqCst) {
            return Some(CredentialStatus::UNKNOWN);
        }
        // A Cookie has no time it runs out at: it is taken until the drive says otherwise.
        Some(match cookie.alive() {
            true => CredentialStatus {
                state: CredentialState::Valid,
                reason: None,
                expires_at_ms: None,
            },
            false => CredentialStatus {
                state: CredentialState::Expired,
                reason: Some("the drive refused the Cookie".to_string()),
                expires_at_ms: None,
            },
        })
    }

    async fn check_credentials(&self) -> VfsResult<()> {
        self.check_heartbeat().await
    }

    fn set_credential_sink(&self, sink: Arc<dyn CredentialSink>) {
        *self.sink.write().unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    fn start(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut heartbeat = self
            .heartbeat
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if heartbeat.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let probe = self.probe();
        let every = self.heartbeat_every;
        *heartbeat = Some(runtime.spawn(async move {
            // Asked at once, so that a Cookie that died while nothing ran is known of from the
            // start rather than one interval later.
            let _ = probe.run().await;
            if every.is_zero() {
                return;
            }
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            loop {
                ticker.tick().await;
                let _ = probe.run().await;
            }
        }));
    }

    async fn invalidate_cache(&self) {
        self.entry_cache.invalidate_all();
        self.listed_dirs.invalidate_all();
        self.download_urls.invalidate_all();
    }
}

impl QuarkDriver {
    async fn fetch_download_url(&self, fid: &str) -> VfsResult<String> {
        let dl_api = format!("{}/1/clouddrive/file/download", self.api_base);
        let dl_req = self
            .apply_quark_headers(self.http.post(&dl_api))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({ "fids": [fid] }));
        let dl_resp = self.send_checked(dl_req, "download URL request").await?;

        let parsed: QuarkDownloadResp = dl_resp
            .json()
            .await
            .map_err(|e| request_failed("quark download JSON invalid", e))?;
        self.note_expiry(check_quark_status(
            parsed.code,
            parsed.status,
            parsed.message.as_deref(),
        ))?;

        let download_url = parsed
            .data
            .into_iter()
            .next()
            .and_then(|d| d.download_url)
            .ok_or_else(|| VfsError::NotFound("missing quark download_url".to_string()))?;
        self.download_urls
            .insert(fid.to_string(), download_url.clone())
            .await;
        Ok(download_url)
    }

    async fn fetch_stream(
        &self,
        download_url: &str,
        range_hdr: &str,
    ) -> VfsResult<reqwest::Response> {
        let stream_req = self
            .apply_download_headers(self.http.get(download_url))
            .header(RANGE, range_hdr);
        send_again(stream_req, "quark stream download").await
    }
}

impl Probe {
    /// Asks the drive who is talking to it: the one call that says whether the Cookie is
    /// still taken.
    async fn run(&self) -> VfsResult<()> {
        let url = format!("{}/1/clouddrive/member", self.api_base);
        let cookie = self
            .cookie
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let resp = self
            .http
            .get(&url)
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .header(COOKIE, cookie.expose_secret())
            .header(REFERER, &self.referer)
            .header(ACCEPT, "application/json, text/plain, */*")
            .header(USER_AGENT, &self.user_agent)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| request_failed("quark heartbeat failed", e))?;

        absorb_set_cookies(resp.headers(), &self.cookie, &self.sink);
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let err = decode_error_response(status, &body, "heartbeat");
            if matches!(err, VfsError::CredentialExpired(_)) {
                self.cookie_state.refused();
                warn!(
                    driver_id = %self.driver_id,
                    event = "quark_cookie_expired",
                    "the drive would not take the Cookie; the mount has to be authorized again"
                );
            }
            return Err(err);
        }

        let parsed: QuarkGenericResp = resp
            .json()
            .await
            .map_err(|e| request_failed("quark heartbeat JSON invalid", e))?;
        if let Err(err) = check_quark_status(parsed.code, parsed.status, parsed.message.as_deref())
        {
            if matches!(err, VfsError::CredentialExpired(_)) {
                self.cookie_state.refused();
                warn!(
                    driver_id = %self.driver_id,
                    event = "quark_cookie_expired",
                    "the drive would not take the Cookie; the mount has to be authorized again"
                );
            }
            return Err(err);
        }

        self.cookie_state.took();
        debug!(driver_id = %self.driver_id, "quark cookie heartbeat ok");
        Ok(())
    }
}

fn absorb_set_cookies(
    headers: &HeaderMap,
    cookie_lock: &StdRwLock<SecretString>,
    sink_lock: &StdRwLock<Option<Arc<dyn CredentialSink>>>,
) {
    let mut rotated: Option<SecretString> = None;
    for header in headers.get_all(SET_COOKIE) {
        let Ok(raw) = header.to_str() else {
            continue;
        };
        let Some(new_puus) = extract_cookie_pair(raw, "__puus") else {
            continue;
        };
        let mut guard = cookie_lock.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(updated) = merge_cookie_pair(guard.expose_secret(), "__puus", new_puus) {
            let secret = SecretString::from(updated);
            *guard = secret.clone();
            rotated = Some(secret);
        }
    }
    if let Some(secret) = rotated {
        let sink = sink_lock
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(sink) = sink {
            sink.rotated("cookie", secret);
        }
    }
}

fn extract_cookie_pair<'a>(set_cookie: &'a str, target_name: &str) -> Option<&'a str> {
    let pair = set_cookie.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    if !name.trim().eq_ignore_ascii_case(target_name) {
        return None;
    }
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn merge_cookie_pair(cookie: &str, name: &str, value: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut found = false;
    let mut changed = false;

    for segment in cookie.split(';') {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        if let Some((existing_name, existing_value)) = seg.split_once('=') {
            if existing_name.trim().eq_ignore_ascii_case(name) {
                if found {
                    changed = true;
                    continue;
                }
                found = true;
                if existing_value.trim() != value {
                    changed = true;
                }
                parts.push(format!("{name}={value}"));
                continue;
            }
        }
        parts.push(seg.to_string());
    }

    if !found {
        changed = true;
        parts.push(format!("{name}={value}"));
    }

    changed.then(|| parts.join("; "))
}

fn decode_error_response(status: reqwest::StatusCode, body: &str, what: &str) -> VfsError {
    if status.as_u16() == 429 {
        return VfsError::RateLimited {
            retry_after_secs: Some(5),
        };
    }

    let parsed = serde_json::from_str::<QuarkErrorResp>(body).ok();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        let detail = parsed
            .as_ref()
            .and_then(|err| err.message.as_deref())
            .map(str::trim)
            .filter(|msg| !msg.is_empty());
        let code = parsed.as_ref().map(|err| err.code).filter(|&c| c != 0);
        let reason = match (code, detail) {
            (Some(c), Some(msg)) => format!("quark {what} HTTP {status} (code={c}): {msg}"),
            (Some(c), None) => format!("quark {what} HTTP {status} (code={c})"),
            (None, Some(msg)) => format!("quark {what} HTTP {status}: {msg}"),
            (None, None) => format!("quark {what} HTTP {status}"),
        };
        return VfsError::CredentialExpired(reason);
    }

    if let Some(err) = parsed {
        if err.code != 0 || err.message.is_some() {
            let api_status = if err.status != 0 {
                err.status
            } else {
                i64::from(status.as_u16())
            };
            if let Err(mapped) = check_quark_status(err.code, api_status, err.message.as_deref()) {
                return mapped;
            }
        }
    }

    VfsError::Backend(format!("quark {what} returned HTTP {status}"))
}

fn check_quark_status(code: i64, status: i64, msg: Option<&str>) -> VfsResult<()> {
    if (code == 0 || code == 200) && (status == 0 || status == 200) {
        return Ok(());
    }
    if status == 401 || status == 403 || code == 41001 || code == 10001 || code == 31001 {
        return Err(VfsError::CredentialExpired(
            msg.unwrap_or("quark authentication expired").to_string(),
        ));
    }
    if status == 404 || code == 23008 {
        return Err(VfsError::NotFound(
            msg.unwrap_or("quark entry not found").to_string(),
        ));
    }
    if status == 409 || code == 23003 {
        return Err(VfsError::AlreadyExists(
            msg.unwrap_or("quark entry already exists").to_string(),
        ));
    }
    if status == 429 {
        return Err(VfsError::RateLimited {
            retry_after_secs: Some(5),
        });
    }
    Err(VfsError::Backend(format!(
        "quark API error code={code} status={status}: {}",
        msg.unwrap_or("unknown")
    )))
}

fn spool_err(err: std::io::Error) -> VfsError {
    VfsError::Backend(format!("upload staging file failed: {err}"))
}

fn entry_to_meta(path: &VfsPath, entry: &QuarkEntry) -> EntryMeta {
    EntryMeta {
        path: path.as_str().to_string(),
        name: path.file_name().unwrap_or("/").to_string(),
        kind: if entry.is_dir {
            EntryKind::Directory
        } else {
            EntryKind::File
        },
        size: entry.size,
        etag: Some(entry.fid.clone()),
        mime_type: None,
        modified_at_ms: entry.updated_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::sync::Mutex;

    use super::*;

    /// A Quark that counts how often it is asked about the Cookie, and answers as `dead` says.
    async fn quark(dead: Arc<AtomicBool>) -> (String, Arc<AtomicUsize>) {
        let probes = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/1/clouddrive/member",
                get(
                    |State((probes, dead)): State<(Arc<AtomicUsize>, Arc<AtomicBool>)>| async move {
                        probes.fetch_add(1, Ordering::SeqCst);
                        if dead.load(Ordering::SeqCst) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                Json(serde_json::json!({ "status": 401 })),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({ "status": 200, "code": 0 })),
                        )
                    },
                ),
            )
            .with_state((Arc::clone(&probes), dead));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock quark");
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, probes)
    }

    fn cookie_config(heartbeat_interval_secs: Option<u64>) -> QuarkDriverConfig {
        QuarkDriverConfig {
            cookie: SecretString::new("__puus=kept-out-of-the-log"),
            root_fid: None,
            referer: None,
            user_agent: None,
            heartbeat_interval_secs,
        }
    }

    async fn probes_reach(probes: &AtomicUsize, n: usize) -> bool {
        for _ in 0..160 {
            if probes.load(Ordering::SeqCst) >= n {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_started_driver_asks_about_its_cookie_at_once_and_then_every_interval() {
        let (base, probes) = quark(Arc::new(AtomicBool::new(false))).await;
        let driver =
            QuarkDriver::with_api_base("quark-started", &cookie_config(Some(1)), base).unwrap();

        // Built is not started: nothing is asked.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        assert_eq!(driver.credentials(), Some(CredentialStatus::UNKNOWN));

        // Started: at once, so that a Cookie that died meanwhile is known of, then every
        // interval.
        driver.start();
        assert!(
            probes_reach(&probes, 3).await,
            "asked at once and every interval"
        );
        assert!(driver.is_cookie_alive());
        assert_eq!(
            driver.credentials(),
            Some(CredentialStatus {
                state: CredentialState::Valid,
                reason: None,
                expires_at_ms: None,
            })
        );

        // Started again: one task still, not two.
        driver.start();
        let before = probes.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let again = probes.load(Ordering::SeqCst) - before;
        assert!(again <= 2, "{again} probes in one interval: started twice");

        // An interval of zero turns the periodic probe off; the one at the start is all.
        let (base, probes) = quark(Arc::new(AtomicBool::new(false))).await;
        let driver =
            QuarkDriver::with_api_base("quark-once", &cookie_config(Some(0)), base).unwrap();
        driver.start();
        assert!(probes_reach(&probes, 1).await);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(probes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cookie_that_died_while_nothing_ran_is_known_of_as_soon_as_the_driver_starts() {
        let (base, probes) = quark(Arc::new(AtomicBool::new(true))).await;
        let driver =
            QuarkDriver::with_api_base("quark-dead", &cookie_config(Some(60)), base).unwrap();

        driver.start();
        assert!(probes_reach(&probes, 1).await);
        assert!(!driver.is_cookie_alive());
        assert_eq!(
            driver.credentials(),
            Some(CredentialStatus {
                state: CredentialState::Expired,
                reason: Some("the drive refused the Cookie".to_string()),
                expires_at_ms: None,
            })
        );
    }

    #[derive(Clone)]
    struct MockQuarkState {
        seen_cookies: Arc<Mutex<Vec<String>>>,
        seen_referers: Arc<Mutex<Vec<String>>>,
        expire_cookie: Arc<AtomicBool>,
        deleted: Arc<AtomicBool>,
    }

    #[tokio::test]
    async fn quark_driver_cookie_referer_proxy_heartbeat_and_crud() {
        let state = MockQuarkState {
            seen_cookies: Arc::new(Mutex::new(Vec::new())),
            seen_referers: Arc::new(Mutex::new(Vec::new())),
            expire_cookie: Arc::new(AtomicBool::new(false)),
            deleted: Arc::new(AtomicBool::new(false)),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = Router::new()
            .route(
                "/1/clouddrive/member",
                get(|State(st): State<MockQuarkState>| async move {
                    if st.expire_cookie.load(Ordering::SeqCst) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(serde_json::json!({ "status": 401 })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({ "status": 200, "code": 0 })),
                    )
                }),
            )
            .route(
                "/1/clouddrive/file/sort",
                get(
                    |State(st): State<MockQuarkState>, headers: HeaderMap| async move {
                        if let Some(c) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
                            st.seen_cookies.lock().await.push(c.to_string());
                        }
                        if let Some(r) = headers.get(REFERER).and_then(|v| v.to_str().ok()) {
                            st.seen_referers.lock().await.push(r.to_string());
                        }
                        if st.deleted.load(Ordering::SeqCst) {
                            return Json(serde_json::json!({
                                "status": 200,
                                "code": 0,
                                "data": { "list": [] }
                            }));
                        }
                        Json(serde_json::json!({
                            "status": 200,
                            "code": 0,
                            "data": {
                                "list": [{
                                    "fid": "fid-movie",
                                    "file_name": "clip.mp4",
                                    "size": 10,
                                    "dir": false,
                                    "updated_at": 1700000000000_i64
                                }]
                            }
                        }))
                    },
                ),
            )
            .route(
                "/1/clouddrive/file/download",
                post(
                    move |State(st): State<MockQuarkState>, headers: HeaderMap| async move {
                        if let Some(c) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
                            st.seen_cookies.lock().await.push(c.to_string());
                        }
                        if let Some(r) = headers.get(REFERER).and_then(|v| v.to_str().ok()) {
                            st.seen_referers.lock().await.push(r.to_string());
                        }
                        Json(serde_json::json!({
                            "status": 200,
                            "code": 0,
                            "data": [{ "download_url": format!("http://{addr}/stream/clip.mp4") }]
                        }))
                    },
                ),
            )
            .route(
                "/stream/clip.mp4",
                get(
                    |State(st): State<MockQuarkState>, headers: HeaderMap| async move {
                        if let Some(c) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
                            st.seen_cookies.lock().await.push(c.to_string());
                        }
                        if let Some(r) = headers.get(REFERER).and_then(|v| v.to_str().ok()) {
                            st.seen_referers.lock().await.push(r.to_string());
                        }
                        let payload = b"abcdefghij";
                        let range_hdr = headers
                            .get(RANGE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("bytes=0-9");
                        let (s, e) = range_hdr
                            .strip_prefix("bytes=")
                            .unwrap()
                            .split_once('-')
                            .unwrap();
                        let start: usize = s.parse().unwrap();
                        let end: usize = e.parse().unwrap();
                        (
                            StatusCode::PARTIAL_CONTENT,
                            Bytes::copy_from_slice(&payload[start..=end]),
                        )
                    },
                ),
            )
            .route(
                "/1/clouddrive/file",
                post(|| async {
                    Json(serde_json::json!({
                        "status": 200,
                        "code": 0,
                        "data": { "fid": "fid-dir" }
                    }))
                }),
            )
            .route(
                "/1/clouddrive/file/delete",
                post(|State(st): State<MockQuarkState>| async move {
                    st.deleted.store(true, Ordering::SeqCst);
                    Json(serde_json::json!({ "status": 200, "code": 0 }))
                }),
            )
            .with_state(state.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = QuarkDriverConfig {
            cookie: SecretString::new("__pus=test-quark-cookie"),
            root_fid: Some("0".to_string()),
            referer: Some("https://pan.quark.cn/custom".to_string()),
            user_agent: None,
            heartbeat_interval_secs: Some(0),
        };
        let driver =
            QuarkDriver::with_api_base("quark-test", &cfg, format!("http://{addr}")).unwrap();

        driver.check_heartbeat().await.unwrap();
        assert!(driver.is_cookie_alive());

        let list = driver.list(&VfsPath::root()).await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "clip.mp4");

        let slice = driver
            .read_range(
                &VfsPath::parse("/clip.mp4").unwrap(),
                ReadRange::slice(2, 4),
            )
            .await
            .unwrap();
        assert_eq!(slice.as_ref(), b"cdef");

        // Verify Cookie & Referer were injected across API + Proxy Stream requests
        {
            let cookies = state.seen_cookies.lock().await;
            assert!(cookies.len() >= 3);
            assert!(cookies.iter().all(|c| c == "__pus=test-quark-cookie"));
            let referers = state.seen_referers.lock().await;
            assert!(referers.iter().all(|r| r == "https://pan.quark.cn/custom"));
        }

        let created_dir = driver
            .mkdir(&VfsPath::parse("/movies").unwrap())
            .await
            .unwrap();
        assert_eq!(created_dir.kind, EntryKind::Directory);

        driver
            .delete(&VfsPath::parse("/clip.mp4").unwrap())
            .await
            .unwrap();

        // An expired cookie warns, answers CredentialExpired and turns is_cookie_alive() false
        state.expire_cookie.store(true, Ordering::SeqCst);
        let err = driver.check_heartbeat().await.unwrap_err();
        assert!(matches!(err, VfsError::CredentialExpired(_)));
        assert!(!driver.is_cookie_alive());

        server.abort();
    }

    #[tokio::test]
    async fn quark_list_follows_pagination_beyond_the_first_page() {
        let seen_pages = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorder = Arc::clone(&seen_pages);
        let app = Router::new().route(
            "/1/clouddrive/file/sort",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let recorder = Arc::clone(&recorder);
                async move {
                    let page: usize = q.get("_page").and_then(|v| v.parse().ok()).unwrap_or(1);
                    let size: usize = q.get("_size").and_then(|v| v.parse().ok()).unwrap_or(0);
                    recorder
                        .lock()
                        .await
                        .push(q.get("_page").cloned().unwrap_or_default());
                    // Two full pages followed by a short one.
                    let (start, len) = match page {
                        1 => (0, size),
                        2 => (size, size),
                        _ => (2 * size, 7),
                    };
                    let list = (start..start + len)
                        .map(|i| {
                            serde_json::json!({
                                "fid": format!("fid-{i}"),
                                "file_name": format!("file-{i:05}.txt"),
                                "size": 1,
                                "dir": false,
                                "updated_at": 1700000000000_i64
                            })
                        })
                        .collect::<Vec<_>>();
                    Json(serde_json::json!({ "status": 200, "code": 0, "data": { "list": list } }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = QuarkDriverConfig {
            cookie: SecretString::new("__pus=page-test"),
            root_fid: Some("0".to_string()),
            referer: None,
            user_agent: None,
            heartbeat_interval_secs: Some(0),
        };
        let driver =
            QuarkDriver::with_api_base("quark-page-test", &cfg, format!("http://{addr}")).unwrap();

        let entries = driver.list(&VfsPath::root()).await.unwrap();
        assert_eq!(entries.len(), 2 * QUARK_PAGE_SIZE + 7);
        let mut names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), entries.len(), "entries must be unique");
        assert_eq!(*seen_pages.lock().await, vec!["1", "2", "3"]);
    }

    #[tokio::test]
    async fn quark_failures_never_carry_credentials() {
        use crate::test_support::{refused_address, serve};

        const SECRET: &str = "SENTINEL-7f3a";

        // The listing answers; every other call is hung up on, so that it fails on the way
        // out.
        let base = serve(Arc::new(|request: &str| {
            if !request.starts_with("GET /1/clouddrive/file/sort") {
                return None;
            }
            Some(
                serde_json::json!({
                    "status": 200,
                    "code": 0,
                    "data": {
                        "list": [{
                            "fid": "fid-file",
                            "file_name": "clip.bin",
                            "size": 10,
                            "dir": false,
                            "updated_at": 1700000000000_i64
                        }]
                    }
                })
                .to_string(),
            )
        }))
        .await;

        let cfg = QuarkDriverConfig {
            cookie: SecretString::new(format!("__pus={SECRET}")),
            root_fid: Some("0".to_string()),
            referer: None,
            user_agent: None,
            heartbeat_interval_secs: Some(0),
        };
        let root = VfsPath::parse("/").unwrap();
        let file = VfsPath::parse("/clip.bin").unwrap();

        let hung_up = QuarkDriver::with_api_base("quark-hung-up", &cfg, &base).unwrap();
        let mut failures = vec![
            hung_up
                .read_range(
                    &file,
                    ReadRange {
                        offset: 0,
                        length: Some(10),
                    },
                )
                .await
                .map(|_| ()),
            hung_up
                .write(&file, Bytes::from_static(b"0123456789"))
                .await
                .map(|_| ()),
            hung_up
                .mkdir(&VfsPath::parse("/dir").unwrap())
                .await
                .map(|_| ()),
            hung_up.delete(&file).await,
            hung_up
                .rename(&file, &VfsPath::parse("/renamed.bin").unwrap())
                .await
                .map(|_| ()),
            hung_up
                .copy(&file, &VfsPath::parse("/copied.bin").unwrap())
                .await
                .map(|_| ()),
        ];

        // Nothing answers.
        let offline =
            QuarkDriver::with_api_base("quark-offline", &cfg, refused_address().await).unwrap();
        failures.push(offline.check_heartbeat().await);
        failures.push(offline.list(&root).await.map(|_| ()));
        failures.push(offline.delete(&file).await);

        let mut texts = Vec::new();
        for failure in failures {
            let error = failure.expect_err("a call against this Quark must fail");
            let text = error.to_string();
            eprintln!("{text}");
            assert!(!text.contains(SECRET), "{text}");
            assert!(!text.contains("127.0.0.1"), "{text}");
            texts.push(text);
        }
        for expected in [
            "quark heartbeat failed",
            "quark list failed",
            "quark download URL request failed",
            "quark upload pre failed",
            "quark mkdir failed",
            "quark delete failed",
            "quark rename failed",
            "quark copy failed",
        ] {
            assert!(
                texts.iter().any(|text| text.contains(expected)),
                "no failure from {expected}"
            );
        }
    }

    #[tokio::test]
    async fn a_delete_quark_refuses_is_not_a_success() {
        use crate::test_support::serve;

        // Quark answers 200 and says no in the body.
        let base = serve(Arc::new(|request: &str| {
            if request.starts_with("GET /1/clouddrive/file/sort") {
                return Some(
                    serde_json::json!({
                        "status": 200,
                        "code": 0,
                        "data": {
                            "list": [{
                                "fid": "fid-file",
                                "file_name": "clip.bin",
                                "size": 10,
                                "dir": false,
                                "updated_at": 1700000000000_i64
                            }]
                        }
                    })
                    .to_string(),
                );
            }
            assert!(
                request.starts_with("POST /1/clouddrive/file/delete"),
                "{request}"
            );
            Some(
                serde_json::json!({
                    "status": 200,
                    "code": 23008,
                    "message": "file not exist"
                })
                .to_string(),
            )
        }))
        .await;

        let cfg = QuarkDriverConfig {
            cookie: SecretString::new("__pus=delete-test"),
            root_fid: Some("0".to_string()),
            referer: None,
            user_agent: None,
            heartbeat_interval_secs: Some(0),
        };
        let driver = QuarkDriver::with_api_base("quark-refused-delete", &cfg, &base).unwrap();
        let error = driver
            .delete(&VfsPath::parse("/clip.bin").unwrap())
            .await
            .expect_err("a refused delete must fail");
        assert!(
            matches!(error, VfsError::NotFound(ref message) if message == "file not exist"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn download_uses_quark_desktop_ua_absorbs_puus_cookie_and_surfaces_api_errors() {
        use axum::http::{header::SET_COOKIE, HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::{get, post};
        use axum::{Json, Router};
        use tokio::sync::Mutex;

        #[derive(Default)]
        struct Seen {
            download_uas: Mutex<Vec<String>>,
            stream_uas: Mutex<Vec<String>>,
            stream_cookies: Mutex<Vec<String>>,
            rotated: StdMutex<Vec<(String, String)>>,
        }

        struct Sink(Arc<Seen>);
        impl CredentialSink for Sink {
            fn rotated(&self, field: &str, value: SecretString) {
                self.0
                    .rotated
                    .lock()
                    .unwrap()
                    .push((field.to_string(), value.expose_secret().to_string()));
            }
        }

        let seen = Arc::new(Seen::default());
        let mode = Arc::new(StdMutex::new(0_u8)); // 0: ok + Set-Cookie, 1: 400 size limit, 2: 400 require login

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let seen_dl = Arc::clone(&seen);
        let mode_dl = Arc::clone(&mode);
        let seen_stream = Arc::clone(&seen);
        let app = Router::new()
            .route(
                "/1/clouddrive/file/sort",
                get(|| async {
                    Json(serde_json::json!({
                        "status": 200,
                        "code": 0,
                        "data": {
                            "list": [{
                                "fid": "fid-video",
                                "file_name": "video.mp4",
                                "size": 5,
                                "dir": false,
                                "updated_at": 1700000000000_i64
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/1/clouddrive/file/download",
                post(move |headers: HeaderMap| {
                    let seen = Arc::clone(&seen_dl);
                    let mode = Arc::clone(&mode_dl);
                    async move {
                        let ua = headers
                            .get(USER_AGENT)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        seen.download_uas.lock().await.push(ua);
                        match *mode.lock().unwrap() {
                            0 => (
                                StatusCode::OK,
                                [(SET_COOKIE, "__puus=fresh-puus; Path=/; HttpOnly")],
                                Json(serde_json::json!({
                                    "status": 200,
                                    "code": 0,
                                    "data": [{ "download_url": format!("http://{addr}/cdn/video.mp4") }]
                                })),
                            )
                                .into_response(),
                            1 => (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({
                                    "status": 400,
                                    "code": 23018,
                                    "message": "download file size limit"
                                })),
                            )
                                .into_response(),
                            _ => (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({
                                    "status": 400,
                                    "code": 31001,
                                    "message": "require login"
                                })),
                            )
                                .into_response(),
                        }
                    }
                }),
            )
            .route(
                "/cdn/video.mp4",
                get(move |headers: HeaderMap| {
                    let seen = Arc::clone(&seen_stream);
                    async move {
                        if let Some(ua) = headers.get(USER_AGENT).and_then(|v| v.to_str().ok()) {
                            seen.stream_uas.lock().await.push(ua.to_string());
                        }
                        if let Some(cookie) = headers.get(COOKIE).and_then(|v| v.to_str().ok()) {
                            seen.stream_cookies.lock().await.push(cookie.to_string());
                        }
                        (StatusCode::PARTIAL_CONTENT, Bytes::from_static(b"hello")).into_response()
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = QuarkDriverConfig {
            cookie: SecretString::new("__pus=abc; __puus=old-puus"),
            root_fid: Some("0".to_string()),
            referer: None,
            user_agent: None,
            heartbeat_interval_secs: Some(0),
        };
        let driver =
            QuarkDriver::with_api_base("quark-dl-test", &cfg, format!("http://{addr}")).unwrap();
        driver.set_credential_sink(Arc::new(Sink(Arc::clone(&seen))));

        let file = VfsPath::parse("/video.mp4").unwrap();
        let bytes = driver.read_range(&file, ReadRange::full()).await.unwrap();
        assert_eq!(bytes, Bytes::from_static(b"hello"));

        let dl_uas = seen.download_uas.lock().await;
        assert!(dl_uas[0].contains("quark-cloud-drive/"), "{}", dl_uas[0]);
        let st_uas = seen.stream_uas.lock().await;
        assert!(st_uas[0].contains("quark-cloud-drive/"), "{}", st_uas[0]);
        let st_cookies = seen.stream_cookies.lock().await;
        assert_eq!(st_cookies[0], "__pus=abc; __puus=fresh-puus");
        let rotated = seen.rotated.lock().unwrap().clone();
        assert_eq!(
            rotated,
            vec![(
                "cookie".to_string(),
                "__pus=abc; __puus=fresh-puus".to_string()
            )]
        );
        drop(dl_uas);
        drop(st_uas);
        drop(st_cookies);

        // Mode 1: HTTP 400 with Quark error JSON surfaces code and message.
        driver.invalidate_cache().await;
        *mode.lock().unwrap() = 1;
        let err = driver
            .read_range(&file, ReadRange::full())
            .await
            .expect_err("HTTP 400 must fail");
        let text = err.to_string();
        assert!(
            text.contains("23018") && text.contains("download file size limit"),
            "{text}"
        );
        assert!(driver.is_cookie_alive());

        // Mode 2: HTTP 400 with code 31001 marks cookie expired and returns CredentialExpired.
        driver.invalidate_cache().await;
        *mode.lock().unwrap() = 2;
        let err = driver
            .read_range(&file, ReadRange::full())
            .await
            .expect_err("code 31001 must fail");
        assert!(
            matches!(err, VfsError::CredentialExpired(ref msg) if msg == "require login"),
            "{err}"
        );
        assert!(!driver.is_cookie_alive());
    }

    #[tokio::test]
    async fn download_url_is_cached_across_range_reads_and_refreshed_on_cdn_expiry() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::{get, post};
        use axum::{Json, Router};

        let link_calls = Arc::new(AtomicU64::new(0));
        let expire_first_cdn = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let link_calls_dl = Arc::clone(&link_calls);
        let expire_cdn = Arc::clone(&expire_first_cdn);
        let app = Router::new()
            .route(
                "/1/clouddrive/file/sort",
                get(|| async {
                    Json(serde_json::json!({
                        "status": 200,
                        "code": 0,
                        "data": {
                            "list": [{
                                "fid": "fid-seek",
                                "file_name": "movie.mp4",
                                "size": 10,
                                "dir": false,
                                "updated_at": 1700000000000_i64
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/1/clouddrive/file/download",
                post(move || {
                    let calls = Arc::clone(&link_calls_dl);
                    async move {
                        let gen = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        Json(serde_json::json!({
                            "status": 200,
                            "code": 0,
                            "data": [{ "download_url": format!("http://{addr}/cdn/{gen}/movie.mp4") }]
                        }))
                    }
                }),
            )
            .route(
                "/cdn/1/movie.mp4",
                get(move |headers: HeaderMap| {
                    let expired = Arc::clone(&expire_cdn);
                    async move {
                        if expired.load(Ordering::SeqCst) {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        slice_response(&headers, b"0123456789")
                    }
                }),
            )
            .route(
                "/cdn/2/movie.mp4",
                get(|headers: HeaderMap| async move { slice_response(&headers, b"0123456789") }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        fn slice_response(headers: &HeaderMap, payload: &[u8]) -> axum::response::Response {
            use axum::response::IntoResponse;

            let range_hdr = headers
                .get(RANGE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("bytes=0-9");
            let (s, e) = range_hdr
                .strip_prefix("bytes=")
                .unwrap()
                .split_once('-')
                .unwrap();
            let start: usize = s.parse().unwrap();
            let end: usize = e.parse().unwrap();
            (
                StatusCode::PARTIAL_CONTENT,
                Bytes::copy_from_slice(&payload[start..=end]),
            )
                .into_response()
        }

        let cfg = QuarkDriverConfig {
            cookie: SecretString::new("__pus=cache-test; __puus=ok"),
            root_fid: Some("0".to_string()),
            referer: None,
            user_agent: None,
            heartbeat_interval_secs: Some(0),
        };
        let driver =
            QuarkDriver::with_api_base("quark-url-cache", &cfg, format!("http://{addr}")).unwrap();
        let file = VfsPath::parse("/movie.mp4").unwrap();

        // Two distinct seeks reuse the same cached download_url (only 1 /file/download call).
        let head = driver
            .read_range(&file, ReadRange::slice(0, 4))
            .await
            .unwrap();
        let tail = driver
            .read_range(&file, ReadRange::slice(6, 4))
            .await
            .unwrap();
        assert_eq!(head, Bytes::from_static(b"0123"));
        assert_eq!(tail, Bytes::from_static(b"6789"));
        assert_eq!(link_calls.load(Ordering::SeqCst), 1);

        // When CDN URL #1 expires (403), QuarkDriver invalidates, fetches CDN URL #2 once, and succeeds.
        expire_first_cdn.store(true, Ordering::SeqCst);
        let mid = driver
            .read_range(&file, ReadRange::slice(2, 4))
            .await
            .unwrap();
        assert_eq!(mid, Bytes::from_static(b"2345"));
        assert_eq!(link_calls.load(Ordering::SeqCst), 2);
        assert!(driver.is_cookie_alive());
    }
}
