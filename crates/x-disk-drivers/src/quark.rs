use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use moka::future::Cache;
use reqwest::header::{COOKIE, ORIGIN, RANGE, REFERER, USER_AGENT};
use reqwest::Client;
use serde::Deserialize;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ProxyProfile, QuarkDriverConfig,
    ReadRange, SecretString, VfsError, VfsResult,
};

#[cfg(test)]
mod conformance;

use crate::proxy::build_http_client;

const DEFAULT_QUARK_API_BASE: &str = "https://drive-pc.quark.cn";
const DEFAULT_QUARK_REFERER: &str = "https://pan.quark.cn/";
const DEFAULT_QUARK_USER_AGENT: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 1800;
/// Page size for Quark's `file/sort` endpoint.
const QUARK_PAGE_SIZE: usize = 200;
/// Safety cap in case a misbehaving upstream keeps returning full pages.
const MAX_LIST_PAGES: usize = 500;
/// Freshness window for path -> `fid` / metadata entries, matching the VFS metadata TTL.
const ENTRY_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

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
struct QuarkCreateData {
    fid: Option<String>,
    upload_url: Option<String>,
    task_id: Option<String>,
}

/// Native Rust Quark Netdisk storage driver with Cookie keepalive heartbeat alerts
/// and forced `Referer` + `Cookie` Proxy Stream downloads.
pub struct QuarkDriver {
    id: String,
    api_base: String,
    cookie: SecretString,
    root_fid: String,
    referer: String,
    user_agent: String,
    http: Client,
    entry_cache: Cache<String, QuarkEntry>,
    /// Folders whose children were listed lately, so a name missing from `entry_cache` below
    /// them is known to be absent.
    listed_dirs: Cache<String, ()>,
    cookie_alive: Arc<AtomicBool>,
    heartbeat_handle: Option<JoinHandle<()>>,
}

impl Drop for QuarkDriver {
    fn drop(&mut self) {
        if let Some(handle) = self.heartbeat_handle.take() {
            handle.abort();
        }
    }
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
        if cfg.cookie.expose_secret().trim().is_empty() {
            return Err(VfsError::InvalidPath(
                "Quark cookie must not be empty".to_string(),
            ));
        }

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
        let cookie_alive = Arc::new(AtomicBool::new(true));

        let hb_secs = cfg
            .heartbeat_interval_secs
            .unwrap_or(DEFAULT_HEARTBEAT_INTERVAL_SECS);
        let heartbeat_handle = if hb_secs > 0 {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let hb_id = driver_id.clone();
                let hb_base = api_base.clone();
                let hb_cookie = cfg.cookie.clone();
                let hb_referer = referer.clone();
                let hb_ua = user_agent.clone();
                let hb_http = http.clone();
                let hb_alive = Arc::clone(&cookie_alive);
                Some(handle.spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_secs(hb_secs));
                    ticker.tick().await;
                    loop {
                        ticker.tick().await;
                        let _ = run_heartbeat_probe(
                            &hb_id,
                            &hb_http,
                            &hb_base,
                            &hb_cookie,
                            &hb_referer,
                            &hb_ua,
                            &hb_alive,
                        )
                        .await;
                    }
                }))
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            id: driver_id,
            api_base,
            cookie: cfg.cookie.clone(),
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
            cookie_alive,
            heartbeat_handle,
        })
    }

    /// Returns `true` if the most recent API/heartbeat check confirmed the Cookie is still valid.
    pub fn is_cookie_alive(&self) -> bool {
        self.cookie_alive.load(Ordering::SeqCst)
    }

    /// Runs an immediate Cookie keepalive probe against Quark Drive, emitting a warning log
    /// and returning [`VfsError::AuthExpired`] if the Cookie has expired.
    pub async fn check_heartbeat(&self) -> VfsResult<()> {
        run_heartbeat_probe(
            &self.id,
            &self.http,
            &self.api_base,
            &self.cookie,
            &self.referer,
            &self.user_agent,
            &self.cookie_alive,
        )
        .await
    }

    fn apply_quark_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.header(COOKIE, self.cookie.expose_secret())
            .header(REFERER, &self.referer)
            .header(ORIGIN, "https://pan.quark.cn")
            .header(USER_AGENT, &self.user_agent)
    }

    /// Lists `dir_fid` page by page; a page shorter than the requested size ends the listing.
    async fn list_by_fid(&self, dir_path: &VfsPath, dir_fid: &str) -> VfsResult<Vec<EntryMeta>> {
        let url = format!("{}/1/clouddrive/file/sort", self.api_base);
        let mut out = Vec::new();
        for page in 1..=MAX_LIST_PAGES {
            let page_str = page.to_string();
            let resp = self
                .apply_quark_headers(self.http.get(&url))
                .query(&[
                    ("pr", "ucpro"),
                    ("fr", "pc"),
                    ("pdir_fid", dir_fid),
                    ("_page", page_str.as_str()),
                    ("_size", QUARK_PAGE_SIZE.to_string().as_str()),
                    ("_sort", "file_type:asc,file_name:asc"),
                ])
                .send()
                .await
                .map_err(|e| VfsError::Backend(format!("quark list failed: {e}")))?;

            let status = resp.status();
            if status.as_u16() == 401 || status.as_u16() == 403 {
                self.mark_expired();
                return Err(VfsError::AuthExpired(format!(
                    "quark list rejected with HTTP {status}"
                )));
            }
            if !status.is_success() {
                return Err(VfsError::Backend(format!(
                    "quark list returned HTTP {status}"
                )));
            }

            let parsed: QuarkSortResp = resp
                .json()
                .await
                .map_err(|e| VfsError::Backend(format!("quark list JSON invalid: {e}")))?;
            if let Err(err) =
                check_quark_status(parsed.code, parsed.status, parsed.message.as_deref())
            {
                if matches!(err, VfsError::AuthExpired(_)) {
                    self.mark_expired();
                }
                return Err(err);
            }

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

    /// Drops the cached entry of `path` and, because removing a directory removes its children
    /// as well, every cached descendant.
    async fn invalidate_entry_tree(&self, path: &VfsPath) {
        self.entry_cache.invalidate(path.as_str()).await;
        self.listed_dirs.invalidate(path.as_str()).await;
        let prefix = format!("{}/", path.as_str());
        let descendants: Vec<String> = self
            .entry_cache
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .map(|(key, _)| key.to_string())
            .collect();
        for key in descendants {
            self.entry_cache.invalidate(&key).await;
        }
    }

    fn mark_expired(&self) {
        self.cookie_alive.store(false, Ordering::SeqCst);
        warn!(
            driver_id = %self.id,
            event = "quark_cookie_expired",
            "Quark cookie expired; update secret and remount"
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

        let dl_api = format!("{}/1/clouddrive/file/download", self.api_base);
        let dl_resp = self
            .apply_quark_headers(self.http.post(&dl_api))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({ "fids": [entry.fid] }))
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark download URL request failed: {e}")))?;

        let status = dl_resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            self.mark_expired();
            return Err(VfsError::AuthExpired(format!(
                "quark download API HTTP {status}"
            )));
        }
        if !status.is_success() {
            return Err(VfsError::Backend(format!(
                "quark download API returned HTTP {status}"
            )));
        }

        let parsed: QuarkDownloadResp = dl_resp
            .json()
            .await
            .map_err(|e| VfsError::Backend(format!("quark download JSON invalid: {e}")))?;
        if let Err(err) = check_quark_status(parsed.code, parsed.status, parsed.message.as_deref())
        {
            if matches!(err, VfsError::AuthExpired(_)) {
                self.mark_expired();
            }
            return Err(err);
        }

        let download_url = parsed
            .data
            .into_iter()
            .next()
            .and_then(|d| d.download_url)
            .ok_or_else(|| VfsError::NotFound("missing quark download_url".to_string()))?;

        let end_inclusive = end - 1;
        let range_hdr = format!("bytes={}-{end_inclusive}", range.offset);
        let stream_resp = self
            .apply_quark_headers(self.http.get(&download_url))
            .header(RANGE, range_hdr)
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark stream download failed: {e}")))?;

        let stream_status = stream_resp.status();
        if stream_status.as_u16() == 401 || stream_status.as_u16() == 403 {
            self.mark_expired();
            return Err(VfsError::AuthExpired(format!(
                "quark download stream rejected with HTTP {stream_status}"
            )));
        }
        if stream_status.as_u16() == 429 {
            return Err(VfsError::RateLimited {
                retry_after_secs: Some(5),
            });
        }
        if !stream_status.is_success() {
            return Err(VfsError::Backend(format!(
                "quark stream returned HTTP {stream_status}"
            )));
        }

        let bytes = stream_resp
            .bytes()
            .await
            .map_err(|e| VfsError::Backend(format!("quark stream body failed: {e}")))?;
        let expected_len = (end - range.offset) as usize;
        if stream_status == reqwest::StatusCode::OK && bytes.len() > expected_len {
            let s = range.offset as usize;
            let e = (s + expected_len).min(bytes.len());
            return Ok(bytes.slice(s..e));
        }
        Ok(bytes)
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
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

        let pre_url = format!("{}/1/clouddrive/file/upload/pre", self.api_base);
        let pre_resp = self
            .apply_quark_headers(self.http.post(&pre_url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "pdir_fid": parent_entry.fid,
                "file_name": file_name,
                "size": data.len(),
                "format_type": "application/octet-stream"
            }))
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark upload pre failed: {e}")))?;
        let pre_parsed: QuarkGenericResp = pre_resp
            .json()
            .await
            .map_err(|e| VfsError::Backend(format!("quark upload pre JSON invalid: {e}")))?;
        check_quark_status(
            pre_parsed.code,
            pre_parsed.status,
            pre_parsed.message.as_deref(),
        )?;

        let data_obj = pre_parsed.data.ok_or_else(|| {
            VfsError::Unsupported("quark upload pre returned no data".to_string())
        })?;
        let upload_url = data_obj.upload_url.ok_or_else(|| {
            VfsError::Unsupported("quark upload requires signed upload_url".to_string())
        })?;
        let fid = data_obj.fid.unwrap_or_default();

        let put_resp = self
            .http
            .put(&upload_url)
            .body(data.clone())
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark upload PUT failed: {e}")))?;
        if !put_resp.status().is_success() {
            return Err(VfsError::Backend(format!(
                "quark upload PUT returned HTTP {}",
                put_resp.status()
            )));
        }

        let finish_url = format!("{}/1/clouddrive/file/upload/finish", self.api_base);
        let fin_resp = self
            .apply_quark_headers(self.http.post(&finish_url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "obj_key": fid,
                "task_id": data_obj.task_id,
            }))
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark upload finish failed: {e}")))?;
        if !fin_resp.status().is_success() {
            return Err(VfsError::Backend(format!(
                "quark upload finish returned HTTP {}",
                fin_resp.status()
            )));
        }

        let entry = QuarkEntry {
            fid,
            size: data.len() as u64,
            is_dir: false,
            updated_at_ms: None,
        };
        self.entry_cache
            .insert(path.as_str().to_string(), entry.clone())
            .await;
        Ok(entry_to_meta(path, &entry))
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
        let resp = self
            .apply_quark_headers(self.http.post(&url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "pdir_fid": parent_entry.fid,
                "file_name": file_name,
                "dir_path": "",
                "dir_init_lock": false
            }))
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark mkdir failed: {e}")))?;

        let parsed: QuarkGenericResp = resp
            .json()
            .await
            .map_err(|e| VfsError::Backend(format!("quark mkdir JSON invalid: {e}")))?;
        check_quark_status(parsed.code, parsed.status, parsed.message.as_deref())?;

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
        let resp = self
            .apply_quark_headers(self.http.post(&url))
            .query(&[("pr", "ucpro"), ("fr", "pc")])
            .json(&serde_json::json!({
                "action_type": 2,
                "filelist": [entry.fid],
                "exclude_fids": []
            }))
            .send()
            .await
            .map_err(|e| VfsError::Backend(format!("quark delete failed: {e}")))?;

        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            self.mark_expired();
            return Err(VfsError::AuthExpired(format!("quark delete HTTP {status}")));
        }
        if !status.is_success() {
            return Err(VfsError::Backend(format!(
                "quark delete returned HTTP {status}"
            )));
        }

        if entry.is_dir {
            self.invalidate_entry_tree(path).await;
        } else {
            self.entry_cache.invalidate(path.as_str()).await;
        }
        Ok(())
    }

    async fn invalidate_cache(&self) {
        self.entry_cache.invalidate_all();
        self.listed_dirs.invalidate_all();
    }
}

async fn run_heartbeat_probe(
    driver_id: &str,
    http: &Client,
    api_base: &str,
    cookie: &SecretString,
    referer: &str,
    user_agent: &str,
    cookie_alive: &AtomicBool,
) -> VfsResult<()> {
    let url = format!("{api_base}/1/clouddrive/member");
    let resp = http
        .get(&url)
        .query(&[("pr", "ucpro"), ("fr", "pc")])
        .header(COOKIE, cookie.expose_secret())
        .header(REFERER, referer)
        .header(ORIGIN, "https://pan.quark.cn")
        .header(USER_AGENT, user_agent)
        .send()
        .await
        .map_err(|e| VfsError::Backend(format!("quark heartbeat failed: {e}")))?;

    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        cookie_alive.store(false, Ordering::SeqCst);
        warn!(
            driver_id = %driver_id,
            event = "quark_cookie_expired",
            "Quark cookie expired; update secret and remount"
        );
        return Err(VfsError::AuthExpired("quark cookie expired".to_string()));
    }
    if !status.is_success() {
        return Err(VfsError::Backend(format!(
            "quark heartbeat returned HTTP {status}"
        )));
    }

    cookie_alive.store(true, Ordering::SeqCst);
    debug!(driver_id = %driver_id, "quark cookie heartbeat ok");
    Ok(())
}

fn check_quark_status(code: i64, status: i64, msg: Option<&str>) -> VfsResult<()> {
    if (code == 0 || code == 200) && (status == 0 || status == 200) {
        return Ok(());
    }
    if status == 401 || status == 403 || code == 41001 || code == 10001 {
        return Err(VfsError::AuthExpired(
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
    use std::sync::atomic::AtomicBool;

    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::sync::Mutex;

    use super::*;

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

        // Expired cookie triggers warning + AuthExpired + is_cookie_alive() == false
        state.expire_cookie.store(true, Ordering::SeqCst);
        let err = driver.check_heartbeat().await.unwrap_err();
        assert!(matches!(err, VfsError::AuthExpired(_)));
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
}
