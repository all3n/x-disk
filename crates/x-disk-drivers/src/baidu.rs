use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::stream::{self, StreamExt};
use md5::{Digest, Md5};
use moka::future::Cache;
use reqwest::header::{CONTENT_TYPE, RANGE, USER_AGENT};
use reqwest::Client;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use x_disk_core::{ByteStream, CredentialSink, StorageDriver, VfsPath};
use x_disk_spec::{
    BaiduDriverConfig, CredentialStatus, DriverCapabilities, DriverKind, EntryKind, EntryMeta,
    ProxyProfile, ReadRange, VfsError, VfsResult,
};

#[cfg(test)]
mod conformance;

use crate::proxy::{build_http_client, request_failed};
use crate::spool::{spool_body, StagingFile};
use crate::token::{send_again, TokenManager, TokenProvider};

const DEFAULT_BAIDU_OAUTH_ENDPOINT: &str = "https://openapi.baidu.com/oauth/2.0/token";
const DEFAULT_BAIDU_API_BASE: &str = "https://pan.baidu.com";
const DEFAULT_BAIDU_UPLOAD_BASE: &str = "https://d.pcs.baidu.com";
const DEFAULT_BAIDU_USER_AGENT: &str = "pan.baidu.com";
const DEFAULT_CHUNK_SIZE_BYTES: u64 = 4 * 1024 * 1024;
/// Block size of an upload. `precreate` needs the MD5 of every block up front, so blocks are
/// hashed and then uploaded one at a time.
const UPLOAD_BLOCK_BYTES: u64 = 4 * 1024 * 1024;
/// Boundary of the `multipart/form-data` body a block is sent in.
const UPLOAD_BOUNDARY: &str = "----xdisk-baidu-boundary-9a3f";
/// Page size for Baidu's `xpan/file?method=list` endpoint.
const BAIDU_PAGE_SIZE: usize = 1000;
/// Safety cap in case a misbehaving upstream keeps returning full pages.
const BAIDU_MAX_PAGES: usize = 100;
/// Freshness window for path -> entry metadata, matching the VFS metadata TTL.
const BAIDU_ENTRY_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const DEFAULT_CONCURRENCY: usize = 4;
#[derive(Debug, Clone)]
struct BaiduEntry {
    fs_id: u64,
    size: u64,
    is_dir: bool,
    mtime_secs: i64,
    md5: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BaiduListResp {
    #[serde(default)]
    errno: i64,
    #[serde(default)]
    list: Vec<BaiduRawFile>,
}

#[derive(Debug, Deserialize)]
struct BaiduRawFile {
    fs_id: u64,
    #[serde(default)]
    server_filename: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    isdir: u8,
    #[serde(default)]
    server_mtime: i64,
    md5: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BaiduFileMetasResp {
    #[serde(default)]
    errno: i64,
    #[serde(default)]
    list: Vec<BaiduFileMetaItem>,
}

#[derive(Debug, Deserialize)]
struct BaiduFileMetaItem {
    dlink: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BaiduFilemanagerResp {
    #[serde(default)]
    errno: i64,
    #[serde(default)]
    info: Vec<BaiduFilemanagerInfo>,
}

#[derive(Debug, Deserialize)]
struct BaiduFilemanagerInfo {
    #[serde(default)]
    errno: i64,
    #[serde(default)]
    status: i64,
}

#[derive(Debug, Deserialize)]
struct BaiduSuperfileResp {
    #[serde(default)]
    errno: Option<i64>,
    #[serde(default)]
    error_code: Option<i64>,
    #[serde(default)]
    error_msg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BaiduErrnoResp {
    #[serde(default)]
    errno: i64,
    #[serde(default)]
    uploadid: Option<String>,
    #[serde(default)]
    fs_id: Option<u64>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    mtime: Option<i64>,
    #[serde(default)]
    md5: Option<String>,
}

/// Native Rust Baidu Netdisk (`xpan`) storage driver with fixed User-Agent Proxy Stream
/// and concurrent chunked Range fetching.
pub struct BaiduDriver {
    id: String,
    api_base: String,
    upload_base: String,
    root_path: String,
    user_agent: String,
    chunk_size_bytes: u64,
    concurrency: usize,
    http: Client,
    token_manager: TokenManager,
    entry_cache: Cache<String, BaiduEntry>,
}

impl BaiduDriver {
    /// Creates a new [`BaiduDriver`] targeting the official Baidu Netdisk API endpoints.
    pub fn new(id: impl Into<String>, cfg: &BaiduDriverConfig) -> VfsResult<Self> {
        Self::new_with_proxy(id, cfg, None)
    }

    /// Creates a new [`BaiduDriver`] with an optional outbound HTTP/SOCKS5 proxy.
    pub fn new_with_proxy(
        id: impl Into<String>,
        cfg: &BaiduDriverConfig,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Self> {
        Self::with_endpoints_and_proxy(
            id,
            cfg,
            DEFAULT_BAIDU_OAUTH_ENDPOINT,
            DEFAULT_BAIDU_API_BASE,
            DEFAULT_BAIDU_UPLOAD_BASE,
            proxy,
        )
    }

    /// Creates a [`BaiduDriver`] with custom endpoints (primarily for local integration tests).
    pub fn with_endpoints(
        id: impl Into<String>,
        cfg: &BaiduDriverConfig,
        oauth_endpoint: impl Into<String>,
        api_base: impl Into<String>,
        upload_base: impl Into<String>,
    ) -> VfsResult<Self> {
        Self::with_endpoints_and_proxy(id, cfg, oauth_endpoint, api_base, upload_base, None)
    }

    /// Creates a [`BaiduDriver`] with custom endpoints and an optional outbound proxy.
    pub fn with_endpoints_and_proxy(
        id: impl Into<String>,
        cfg: &BaiduDriverConfig,
        oauth_endpoint: impl Into<String>,
        api_base: impl Into<String>,
        upload_base: impl Into<String>,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Self> {
        if cfg.app_key.trim().is_empty()
            || cfg.secret_key.expose_secret().trim().is_empty()
            || cfg.refresh_token.expose_secret().trim().is_empty()
        {
            return Err(VfsError::InvalidPath(
                "Baidu app_key, secret_key, and refresh_token must not be empty".to_string(),
            ));
        }

        let root_path = normalize_root_prefix(cfg.root_path.as_deref());
        let user_agent = cfg
            .user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BAIDU_USER_AGENT)
            .to_string();
        let chunk_size_bytes = cfg
            .chunk_size_bytes
            .unwrap_or(DEFAULT_CHUNK_SIZE_BYTES)
            .max(1);
        let concurrency = cfg.concurrency.unwrap_or(DEFAULT_CONCURRENCY).clamp(1, 16);
        let http = build_http_client(proxy)?;

        Ok(Self {
            id: id.into(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
            upload_base: upload_base.into().trim_end_matches('/').to_string(),
            root_path,
            user_agent,
            chunk_size_bytes,
            concurrency,
            http: http.clone(),
            token_manager: TokenManager::new(
                TokenProvider::baidu(cfg, oauth_endpoint),
                cfg.refresh_token.clone(),
                http,
            ),
            entry_cache: Cache::builder()
                .max_capacity(20_000)
                .time_to_live(BAIDU_ENTRY_CACHE_TTL)
                .build(),
        })
    }

    fn remote_path(&self, path: &VfsPath) -> String {
        if path.is_root() {
            if self.root_path.is_empty() {
                "/".to_string()
            } else {
                self.root_path.clone()
            }
        } else if self.root_path.is_empty() {
            path.as_str().to_string()
        } else {
            format!("{}{}", self.root_path, path.as_str())
        }
    }

    /// Lists `path` page by page; a page shorter than the requested limit ends the listing.
    async fn list_remote(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        self.token_manager
            .authorized(|| self.list_pages(path))
            .await
    }

    async fn list_pages(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let token = self.token_manager.access_token().await?;
        let dir = self.remote_path(path);
        let url = format!("{}/rest/2.0/xpan/file", self.api_base);
        let limit = BAIDU_PAGE_SIZE.to_string();

        let mut out = Vec::new();
        let mut start = 0usize;
        for _ in 0..BAIDU_MAX_PAGES {
            let start_str = start.to_string();
            let resp = send_again(
                self.http
                    .get(&url)
                    .header(USER_AGENT, &self.user_agent)
                    .query(&[
                        ("method", "list"),
                        ("dir", dir.as_str()),
                        ("order", "name"),
                        ("start", start_str.as_str()),
                        ("limit", limit.as_str()),
                        ("access_token", token.as_str()),
                    ]),
                "baidu list",
            )
            .await?;

            let resp = check_baidu_http(resp, "baidu list")?;

            let parsed: BaiduListResp = resp
                .json()
                .await
                .map_err(|e| request_failed("baidu list JSON invalid", e))?;
            map_baidu_errno(parsed.errno, path.as_str())?;

            let page_len = parsed.list.len();
            for raw in parsed.list {
                let child_path = path.join(&raw.server_filename)?;
                let is_dir = raw.isdir == 1;
                let entry = BaiduEntry {
                    fs_id: raw.fs_id,
                    size: if is_dir { 0 } else { raw.size },
                    is_dir,
                    mtime_secs: raw.server_mtime,
                    md5: raw.md5.clone(),
                };
                self.entry_cache
                    .insert(child_path.as_str().to_string(), entry.clone())
                    .await;
                out.push(entry_to_meta(&child_path, &entry));
            }
            if page_len < BAIDU_PAGE_SIZE {
                break;
            }
            start += BAIDU_PAGE_SIZE;
        }
        Ok(out)
    }

    /// Fails with `NotFound` when the parent of `path` is missing and with `NotADirectory` when
    /// it is a file: the xpan API answers both with `errno -9`, so the difference has to be
    /// resolved before a create leaks it.
    async fn ensure_parent_is_dir(&self, path: &VfsPath) -> VfsResult<()> {
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        match self.resolve_entry(&parent).await {
            Ok(entry) if !entry.is_dir => Err(VfsError::NotADirectory(parent.to_string())),
            Ok(_) => Ok(()),
            Err(VfsError::NotFound(_)) => Err(VfsError::NotFound(parent.to_string())),
            Err(err) => Err(err),
        }
    }

    async fn resolve_entry(&self, path: &VfsPath) -> VfsResult<BaiduEntry> {
        if path.is_root() {
            return Ok(BaiduEntry {
                fs_id: 0,
                size: 0,
                is_dir: true,
                mtime_secs: 0,
                md5: None,
            });
        }
        if let Some(cached) = self.entry_cache.get(path.as_str()).await {
            return Ok(cached);
        }
        let parent = path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(path.to_string()))?;
        let _ = self.list_remote(&parent).await?;
        self.entry_cache
            .get(path.as_str())
            .await
            .ok_or_else(|| VfsError::NotFound(path.to_string()))
    }

    async fn read_chunks(&self, fs_id: u64, ranges: &[(u64, u64)]) -> VfsResult<Vec<Bytes>> {
        let dlink = self.dlink_of(fs_id).await?;
        let chunks: Vec<VfsResult<Bytes>> = stream::iter(ranges.iter().copied())
            .map(|(s, e)| {
                let link = &dlink;
                async move { self.fetch_chunk(link, s, e).await }
            })
            .buffered(self.concurrency)
            .collect()
            .await;

        let mut out = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            out.push(chunk?);
        }
        Ok(out)
    }

    async fn dlink_of(&self, fs_id: u64) -> VfsResult<String> {
        let token = self.token_manager.access_token().await?;
        let url = format!("{}/rest/2.0/xpan/multimedia", self.api_base);
        let fsids = format!("[{fs_id}]");

        let resp = send_again(
            self.http
                .get(&url)
                .header(USER_AGENT, &self.user_agent)
                .query(&[
                    ("method", "filemetas"),
                    ("fsids", fsids.as_str()),
                    ("dlink", "1"),
                    ("access_token", token.as_str()),
                ]),
            "baidu filemetas",
        )
        .await?;

        let resp = check_baidu_http(resp, "baidu filemetas")?;

        let parsed: BaiduFileMetasResp = resp
            .json()
            .await
            .map_err(|e| request_failed("baidu filemetas JSON invalid", e))?;
        map_baidu_errno(parsed.errno, "filemetas")?;

        let raw_dlink = parsed
            .list
            .into_iter()
            .next()
            .and_then(|item| item.dlink)
            .ok_or_else(|| VfsError::NotFound("missing dlink for fs_id".to_string()))?;

        if raw_dlink.contains("access_token=") {
            Ok(raw_dlink)
        } else if raw_dlink.contains('?') {
            Ok(format!("{raw_dlink}&access_token={token}"))
        } else {
            Ok(format!("{raw_dlink}?access_token={token}"))
        }
    }

    async fn fetch_chunk(&self, dlink: &str, start: u64, end_inclusive: u64) -> VfsResult<Bytes> {
        let range_hdr = format!("bytes={start}-{end_inclusive}");
        let resp = send_again(
            self.http
                .get(dlink)
                .header(USER_AGENT, &self.user_agent)
                .header(RANGE, range_hdr),
            "baidu range read",
        )
        .await?;

        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(VfsError::CredentialExpired(format!(
                "baidu download link rejected with HTTP {status}"
            )));
        }
        if status.as_u16() == 429 {
            return Err(VfsError::RateLimited {
                retry_after_secs: Some(5),
            });
        }
        if !status.is_success() {
            return Err(VfsError::Backend(format!(
                "baidu download returned HTTP {status}"
            )));
        }

        let bytes = resp
            .bytes()
            .await
            .map_err(|e| request_failed("baidu chunk body failed", e))?;
        let expected_len = (end_inclusive - start + 1) as usize;
        if status == reqwest::StatusCode::OK && bytes.len() > expected_len {
            let s = start as usize;
            let e = (s + expected_len).min(bytes.len());
            return Ok(bytes.slice(s..e));
        }
        Ok(bytes)
    }
}

/// Instantiates a [`BaiduDriver`] wrapped in `Arc<dyn StorageDriver>`.
pub fn build_baidu_driver(
    id: impl Into<String>,
    cfg: &BaiduDriverConfig,
) -> VfsResult<Arc<dyn StorageDriver>> {
    build_baidu_driver_with_proxy(id, cfg, None)
}

/// Instantiates a [`BaiduDriver`] configured with an optional outbound proxy.
pub fn build_baidu_driver_with_proxy(
    id: impl Into<String>,
    cfg: &BaiduDriverConfig,
    proxy: Option<&ProxyProfile>,
) -> VfsResult<Arc<dyn StorageDriver>> {
    Ok(Arc::new(BaiduDriver::new_with_proxy(id, cfg, proxy)?))
}

#[async_trait]
impl StorageDriver for BaiduDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::Baidu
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
        let direct = self.list_remote(path).await;
        // Only a failed or empty listing is ambiguous: tell a genuinely empty directory
        // apart from a file or a missing path by consulting the parent listing.
        let ambiguous = match &direct {
            Err(VfsError::NotFound(_)) => true,
            Ok(entries) => entries.is_empty(),
            _ => false,
        };
        if ambiguous && !path.is_root() {
            match self.resolve_entry(path).await {
                Ok(entry) if entry.is_dir => {}
                Ok(_) => return Err(VfsError::NotADirectory(path.to_string())),
                Err(err) => return Err(err),
            }
        }
        direct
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

        let mut ranges = Vec::new();
        let mut cursor = range.offset;
        while cursor < end {
            let next_end = cursor.saturating_add(self.chunk_size_bytes).min(end);
            ranges.push((cursor, next_end - 1));
            cursor = next_end;
        }

        let chunks = self
            .token_manager
            .authorized(|| self.read_chunks(entry.fs_id, &ranges))
            .await?;

        let mut assembled = BytesMut::with_capacity((end - range.offset) as usize);
        for chunk in chunks {
            assembled.extend_from_slice(&chunk);
        }
        Ok(assembled.freeze())
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        self.ensure_uploadable(path).await?;
        let size = data.len() as u64;
        self.upload(path, &mut UploadSource::Memory(&data), size)
            .await
    }

    /// Streams `body` into `path`. The xpan upload needs every block's MD5 before it starts,
    /// so the bytes are spooled to a temporary file first: memory stays at one block whatever
    /// the size, and the file is removed whether the upload succeeds or fails.
    async fn write_stream(
        &self,
        path: &VfsPath,
        mut body: ByteStream,
        _size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        self.ensure_uploadable(path).await?;
        let staging = StagingFile::in_temp_dir().await?;
        let mut file = staging.open().await?;
        let size = spool_body(&mut file, &mut body).await?;
        self.upload(path, &mut UploadSource::Spooled(&mut file), size)
            .await
    }

    /// Copies the file `from` to `to` inside the account (`filemanager` with `opera=copy`).
    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        self.ensure_uploadable(to).await?;
        let entry = self.resolve_entry(from).await?;
        if entry.is_dir {
            // Directories are walked and copied file by file by the VFS.
            return Err(VfsError::Unsupported("copying a directory".to_string()));
        }
        self.filemanager("copy", from, to).await?;
        self.entry_cache.invalidate(to.as_str()).await;
        self.stat(to).await
    }

    /// Moves or renames `from` to `to` inside the account (`filemanager` with `opera=move`).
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
        if let Ok(existing) = self.resolve_entry(to).await {
            if existing.is_dir {
                return Err(VfsError::IsADirectory(to.to_string()));
            }
        } else {
            self.ensure_parent_is_dir(to).await?;
        }
        self.filemanager("move", from, to).await?;
        self.invalidate_entry_tree(from).await;
        self.entry_cache.invalidate(to.as_str()).await;
        self.stat(to).await
    }

    fn start(&self) {
        self.token_manager.renew_ahead();
    }

    fn set_credential_sink(&self, sink: Arc<dyn CredentialSink>) {
        self.token_manager.set_sink(sink);
    }

    fn credentials(&self) -> Option<CredentialStatus> {
        Some(self.token_manager.credentials())
    }

    async fn check_credentials(&self) -> VfsResult<()> {
        self.token_manager.check().await
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if path.is_root() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        match self.resolve_entry(path).await {
            Ok(_) => return Err(VfsError::AlreadyExists(path.to_string())),
            Err(VfsError::NotFound(_)) => self.ensure_parent_is_dir(path).await?,
            Err(err) => return Err(err),
        }

        let entry = self
            .token_manager
            .authorized(|| self.create_directory(path))
            .await?;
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

        self.token_manager.authorized(|| self.remove(path)).await?;

        if entry.is_dir {
            self.invalidate_entry_tree(path).await;
        } else {
            self.entry_cache.invalidate(path.as_str()).await;
        }
        Ok(())
    }

    async fn invalidate_cache(&self) {
        self.entry_cache.invalidate_all();
    }
}

impl BaiduDriver {
    async fn create_directory(&self, path: &VfsPath) -> VfsResult<BaiduEntry> {
        let token = self.token_manager.access_token().await?;
        let remote = self.remote_path(path);
        let url = format!("{}/rest/2.0/xpan/file", self.api_base);

        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, &self.user_agent)
            .query(&[("method", "create"), ("access_token", token.as_str())])
            .form(&[("path", remote.as_str()), ("isdir", "1"), ("rtype", "0")])
            .send()
            .await
            .map_err(|e| request_failed("baidu mkdir failed", e))?;
        let resp = check_baidu_http(resp, "baidu mkdir")?;

        let parsed: BaiduErrnoResp = resp
            .json()
            .await
            .map_err(|e| request_failed("baidu mkdir JSON invalid", e))?;
        map_baidu_errno(parsed.errno, path.as_str())?;

        Ok(BaiduEntry {
            fs_id: parsed.fs_id.unwrap_or(0),
            size: 0,
            is_dir: true,
            mtime_secs: parsed.mtime.unwrap_or(0),
            md5: None,
        })
    }

    async fn remove(&self, path: &VfsPath) -> VfsResult<()> {
        let token = self.token_manager.access_token().await?;
        let remote = self.remote_path(path);
        let filelist = serde_json::to_string(&vec![remote])
            .map_err(|e| VfsError::Internal(format!("filelist encode error: {e}")))?;
        let url = format!("{}/rest/2.0/xpan/file", self.api_base);

        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, &self.user_agent)
            .query(&[
                ("method", "filemanager"),
                ("opera", "delete"),
                ("access_token", token.as_str()),
            ])
            .form(&[("async", "0"), ("filelist", filelist.as_str())])
            .send()
            .await
            .map_err(|e| request_failed("baidu delete failed", e))?;
        let resp = check_baidu_http(resp, "baidu delete")?;

        let parsed: BaiduFilemanagerResp = resp
            .json()
            .await
            .map_err(|e| request_failed("baidu delete JSON invalid", e))?;
        check_filemanager_resp(&parsed, "delete", path.as_str(), path.as_str())
    }

    /// Makes sure an upload may store a file at `path`: not the root, no directory there and a
    /// directory as parent.
    async fn ensure_uploadable(&self, path: &VfsPath) -> VfsResult<()> {
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        match self.resolve_entry(path).await {
            Ok(existing) if existing.is_dir => {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
            Ok(_) => {}
            // The parent listing failed: say why the parent cannot hold the file.
            Err(VfsError::NotFound(_)) => self.ensure_parent_is_dir(path).await?,
            Err(err) => return Err(err),
        }
        Ok(())
    }

    /// Stores `size` bytes of `source` at `path`: `precreate` with the MD5 of every block, one
    /// `superfile2` request per block, then `create`. A step the drive refused for the token's
    /// sake was not processed, so it is simply sent again with a new token.
    async fn upload(
        &self,
        path: &VfsPath,
        source: &mut UploadSource<'_>,
        size: u64,
    ) -> VfsResult<EntryMeta> {
        let blocks = blocks_of(size, UPLOAD_BLOCK_BYTES);
        let mut digests = Vec::with_capacity(blocks);
        for index in 0..blocks {
            let block = source.block(index, UPLOAD_BLOCK_BYTES).await?;
            digests.push(hex::encode(Md5::digest(&block)));
        }
        let block_list = serde_json::to_string(&digests)
            .map_err(|e| VfsError::Internal(format!("block_list encode error: {e}")))?;

        let remote = self.remote_path(path);

        // 1. Precreate
        let pre_parsed = self
            .token_manager
            .authorized(|| self.precreate(path, &remote, size, &block_list))
            .await?;
        let uploadid = pre_parsed
            .uploadid
            .ok_or_else(|| VfsError::Backend("baidu precreate missing uploadid".to_string()))?;

        // 2. One superfile2 request per block, in order.
        for index in 0..blocks {
            let block = source.block(index, UPLOAD_BLOCK_BYTES).await?;
            self.token_manager
                .authorized(|| self.send_block(&remote, &uploadid, index, &block))
                .await?;
        }

        // 3. Create / commit file
        let created = self
            .token_manager
            .authorized(|| self.commit(path, &remote, size, &uploadid, &block_list))
            .await?;

        let entry = BaiduEntry {
            fs_id: created.fs_id.unwrap_or(0),
            size: created.size.unwrap_or(size),
            is_dir: false,
            mtime_secs: created.mtime.unwrap_or(0),
            md5: created.md5.or_else(|| digests.first().cloned()),
        };
        self.entry_cache
            .insert(path.as_str().to_string(), entry.clone())
            .await;
        Ok(entry_to_meta(path, &entry))
    }

    /// Step 1 of an upload: tells the drive what is coming, and is told where to put it.
    async fn precreate(
        &self,
        path: &VfsPath,
        remote: &str,
        size: u64,
        block_list: &str,
    ) -> VfsResult<BaiduErrnoResp> {
        let token = self.token_manager.access_token().await?;
        let api = format!("{}/rest/2.0/xpan/file", self.api_base);
        let size_str = size.to_string();

        let resp = self
            .http
            .post(&api)
            .header(USER_AGENT, &self.user_agent)
            .query(&[("method", "precreate"), ("access_token", token.as_str())])
            .form(&[
                ("path", remote),
                ("size", size_str.as_str()),
                ("isdir", "0"),
                ("autoinit", "1"),
                ("rtype", "3"),
                ("block_list", block_list),
            ])
            .send()
            .await
            .map_err(|e| request_failed("baidu precreate failed", e))?;
        let resp = check_baidu_http(resp, "baidu precreate")?;
        let parsed: BaiduErrnoResp = resp
            .json()
            .await
            .map_err(|e| request_failed("baidu precreate JSON invalid", e))?;
        map_baidu_errno(parsed.errno, path.as_str())?;
        Ok(parsed)
    }

    /// Step 2 of an upload, once per block.
    async fn send_block(
        &self,
        remote: &str,
        uploadid: &str,
        index: usize,
        block: &Bytes,
    ) -> VfsResult<()> {
        let token = self.token_manager.access_token().await?;
        let partseq = index.to_string();
        let upload_url = format!("{}/rest/2.0/pcs/superfile2", self.upload_base);
        let up_resp = self
            .http
            .post(&upload_url)
            .header(USER_AGENT, &self.user_agent)
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={UPLOAD_BOUNDARY}"),
            )
            .query(&[
                ("method", "upload"),
                ("type", "tmpfile"),
                ("path", remote),
                ("uploadid", uploadid),
                ("partseq", partseq.as_str()),
                ("access_token", token.as_str()),
            ])
            .body(multipart_body(block))
            .send()
            .await
            .map_err(|e| request_failed("baidu upload failed", e))?;
        let up_resp = check_baidu_http(up_resp, "baidu superfile2")?;
        let parsed: BaiduSuperfileResp = up_resp
            .json()
            .await
            .map_err(|e| request_failed("baidu superfile2 JSON invalid", e))?;
        if let Some(errno) = parsed.errno.filter(|&e| e != 0) {
            map_baidu_errno(errno, remote)?;
        }
        if let Some(code) = parsed.error_code.filter(|&e| e != 0) {
            map_baidu_errno(code, parsed.error_msg.as_deref().unwrap_or(remote))?;
        }
        Ok(())
    }

    /// Step 3 of an upload: puts the blocks together as the file.
    async fn commit(
        &self,
        path: &VfsPath,
        remote: &str,
        size: u64,
        uploadid: &str,
        block_list: &str,
    ) -> VfsResult<BaiduErrnoResp> {
        let token = self.token_manager.access_token().await?;
        let api = format!("{}/rest/2.0/xpan/file", self.api_base);
        let size_str = size.to_string();

        let resp = self
            .http
            .post(&api)
            .header(USER_AGENT, &self.user_agent)
            .query(&[("method", "create"), ("access_token", token.as_str())])
            .form(&[
                ("path", remote),
                ("size", size_str.as_str()),
                ("isdir", "0"),
                ("rtype", "3"),
                ("uploadid", uploadid),
                ("block_list", block_list),
            ])
            .send()
            .await
            .map_err(|e| request_failed("baidu create failed", e))?;
        let resp = check_baidu_http(resp, "baidu create")?;
        let parsed: BaiduErrnoResp = resp
            .json()
            .await
            .map_err(|e| request_failed("baidu create JSON invalid", e))?;
        map_baidu_errno(parsed.errno, path.as_str())?;
        Ok(parsed)
    }

    /// Runs `filemanager` with `opera` over the one path `from`, landing it in the directory
    /// of `to` under the name of `to`.
    async fn filemanager(&self, opera: &str, from: &VfsPath, to: &VfsPath) -> VfsResult<()> {
        self.token_manager
            .authorized(|| self.filemanager_once(opera, from, to))
            .await
    }

    async fn filemanager_once(&self, opera: &str, from: &VfsPath, to: &VfsPath) -> VfsResult<()> {
        let token = self.token_manager.access_token().await?;
        // The API names the destination by its folder and, optionally, a new file name.
        let Some(parent) = to.parent() else {
            return Err(VfsError::InvalidPath(to.to_string()));
        };
        let entry = serde_json::json!({
            "path": self.remote_path(from),
            "dest": self.remote_path(&parent),
            "newname": to.file_name().unwrap_or_default(),
        });
        let filelist = serde_json::to_string(&vec![entry])
            .map_err(|e| VfsError::Internal(format!("filelist encode error: {e}")))?;
        let url = format!("{}/rest/2.0/xpan/file", self.api_base);

        let resp = self
            .http
            .post(&url)
            .header(USER_AGENT, &self.user_agent)
            .query(&[
                ("method", "filemanager"),
                ("opera", opera),
                ("async", "0"),
                ("access_token", token.as_str()),
            ])
            .form(&[("filelist", filelist.as_str())])
            .send()
            .await
            .map_err(|e| request_failed(format!("baidu {opera} failed"), e))?;

        let resp = check_baidu_http(resp, &format!("baidu {opera}"))?;
        let parsed: BaiduFilemanagerResp = resp
            .json()
            .await
            .map_err(|e| request_failed(format!("baidu {opera} JSON invalid"), e))?;
        check_filemanager_resp(&parsed, opera, from.as_str(), to.as_str())
    }

    /// Drops the cached entry of `path` and, because removing a directory removes its children
    /// as well, every cached descendant.
    async fn invalidate_entry_tree(&self, path: &VfsPath) {
        self.entry_cache.invalidate(path.as_str()).await;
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
}

/// Where an upload reads its blocks from.
enum UploadSource<'a> {
    Memory(&'a Bytes),
    Spooled(&'a mut tokio::fs::File),
}

impl UploadSource<'_> {
    /// Block `index` of `block_size` bytes each; the last one may be shorter.
    async fn block(&mut self, index: usize, block_size: u64) -> VfsResult<Bytes> {
        match self {
            Self::Memory(data) => {
                let start = (index as u64 * block_size) as usize;
                Ok(data.slice(start..start.saturating_add(block_size as usize).min(data.len())))
            }
            Self::Spooled(file) => read_block(file, index, block_size).await,
        }
    }
}

/// Reads block `index` out of a spooled upload; the last block of a file may be shorter.
async fn read_block(file: &mut tokio::fs::File, index: usize, block_size: u64) -> VfsResult<Bytes> {
    let start = index as u64 * block_size;
    let len = block_size.min(
        file.metadata()
            .await
            .map_err(spool_err)?
            .len()
            .saturating_sub(start),
    ) as usize;
    file.seek(SeekFrom::Start(start)).await.map_err(spool_err)?;
    let mut block = vec![0u8; len];
    file.read_exact(&mut block).await.map_err(spool_err)?;
    Ok(Bytes::from(block))
}

fn spool_err(err: std::io::Error) -> VfsError {
    VfsError::Backend(format!("upload staging file failed: {err}"))
}

/// How many blocks of `block_size` bytes hold `size` bytes; an empty upload is one empty block.
fn blocks_of(size: u64, block_size: u64) -> usize {
    size.div_ceil(block_size).max(1) as usize
}

/// The `multipart/form-data` body carrying one block to `superfile2`.
fn multipart_body(data: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(data.len() + 256);
    body.extend_from_slice(
        format!(
            "--{UPLOAD_BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{UPLOAD_BOUNDARY}--\r\n").as_bytes());
    body
}

fn normalize_root_prefix(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("").trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        String::new()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

/// Checks a Baidu `xpan` HTTP response for token expiry, rate limits, and non-success statuses.
fn check_baidu_http(answer: reqwest::Response, what: &str) -> VfsResult<reqwest::Response> {
    let status = answer.status();
    if status.as_u16() == 401 {
        return Err(VfsError::CredentialExpired(format!("{what} HTTP {status}")));
    }
    if status.as_u16() == 429 {
        return Err(VfsError::RateLimited {
            retry_after_secs: Some(5),
        });
    }
    if !status.is_success() {
        return Err(VfsError::Backend(format!("{what} returned HTTP {status}")));
    }
    Ok(answer)
}

fn check_filemanager_resp(
    parsed: &BaiduFilemanagerResp,
    opera: &str,
    from: &str,
    to: &str,
) -> VfsResult<()> {
    map_baidu_errno(parsed.errno, to)?;
    for info in &parsed.info {
        // A failed entry hides behind the request-wide `errno` being zero.
        map_baidu_errno(info.errno, from)?;
        if info.status != 0 {
            return Err(VfsError::Backend(format!(
                "baidu {opera} reported status {} for {from}",
                info.status
            )));
        }
    }
    Ok(())
}

fn entry_to_meta(path: &VfsPath, entry: &BaiduEntry) -> EntryMeta {
    EntryMeta {
        path: path.as_str().to_string(),
        name: path.file_name().unwrap_or("/").to_string(),
        kind: if entry.is_dir {
            EntryKind::Directory
        } else {
            EntryKind::File
        },
        size: entry.size,
        etag: entry.md5.clone(),
        mime_type: None,
        modified_at_ms: (entry.mtime_secs > 0).then_some(entry.mtime_secs * 1000),
    }
}

fn map_baidu_errno(errno: i64, ctx: &str) -> VfsResult<()> {
    match errno {
        0 => Ok(()),
        -6 | 110 | 111 => Err(VfsError::CredentialExpired(format!(
            "baidu errno {errno} on {ctx}"
        ))),
        -9 | 31066 => Err(VfsError::NotFound(ctx.to_string())),
        -8 | 31061 => Err(VfsError::AlreadyExists(ctx.to_string())),
        31034 | 31045 => Err(VfsError::RateLimited {
            retry_after_secs: Some(5),
        }),
        other => Err(VfsError::Backend(format!(
            "baidu API error errno={other} ({ctx})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::sync::Mutex;

    use super::*;
    use x_disk_spec::SecretString;

    #[derive(Clone)]
    struct MockBaiduState {
        oauth_calls: Arc<AtomicUsize>,
        seen_uas: Arc<Mutex<Vec<String>>>,
        seen_ranges: Arc<Mutex<Vec<String>>>,
        force_errno_auth_expired: Arc<std::sync::atomic::AtomicBool>,
        deleted: Arc<std::sync::atomic::AtomicBool>,
    }

    /// How the mock Baidu answers a request, given as `METHOD /path?query`.
    type DriveAnswer = Arc<dyn Fn(&str) -> (StatusCode, serde_json::Value) + Send + Sync>;

    /// A Baidu that answers every request from `answer`, and a log of what it was asked.
    async fn drive_mock(answer: DriveAnswer) -> (String, Arc<Mutex<Vec<String>>>) {
        #[derive(Clone)]
        struct Served {
            answer: DriveAnswer,
            log: Arc<Mutex<Vec<String>>>,
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .fallback(
                |State(served): State<Served>, request: axum::extract::Request| async move {
                    use axum::response::IntoResponse as _;

                    let line = format!("{} {}", request.method(), request.uri());
                    served.log.lock().await.push(line.clone());
                    let (status, body) = (served.answer)(&line);
                    (status, Json(body)).into_response()
                },
            )
            .with_state(Served {
                answer,
                log: Arc::clone(&log),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock baidu");
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, log)
    }

    async fn asked(log: &Arc<Mutex<Vec<String>>>, starting_with: &str) -> Vec<String> {
        log.lock()
            .await
            .iter()
            .filter(|line| line.starts_with(starting_with))
            .cloned()
            .collect()
    }

    fn a_config() -> BaiduDriverConfig {
        BaiduDriverConfig {
            app_key: "cid".to_string(),
            secret_key: SecretString::new("csecret"),
            refresh_token: SecretString::new("rt-0"),
            root_path: None,
            user_agent: None,
            chunk_size_bytes: None,
            concurrency: None,
        }
    }

    #[tokio::test]
    async fn a_read_the_drive_was_too_busy_for_is_sent_again_and_a_change_is_not() {
        let lists = Arc::new(AtomicUsize::new(0));
        let (base, log) = drive_mock(Arc::new(move |line: &str| {
            if line.starts_with("GET /oauth/token") {
                return (
                    StatusCode::OK,
                    serde_json::json!({ "access_token": "bd-tok", "expires_in": 3600 }),
                );
            }
            if line.starts_with("GET /rest/2.0/xpan/file?method=list") {
                // Too busy once.
                if lists.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({}));
                }
                return (
                    StatusCode::OK,
                    serde_json::json!({ "errno": 0, "list": [] }),
                );
            }
            if line.starts_with("POST ") && line.contains("method=precreate") {
                return (StatusCode::SERVICE_UNAVAILABLE, serde_json::json!({}));
            }
            (
                StatusCode::OK,
                serde_json::json!({ "errno": 0, "list": [] }),
            )
        }))
        .await;
        let driver = BaiduDriver::with_endpoints(
            "baidu-busy",
            &a_config(),
            format!("{base}/oauth/token"),
            &base,
            &base,
        )
        .unwrap();

        // The listing went through on the second try, and the caller saw none of it.
        assert!(driver.list(&VfsPath::root()).await.unwrap().is_empty());
        assert_eq!(
            asked(&log, "GET /rest/2.0/xpan/file?method=list")
                .await
                .len(),
            2
        );

        // A change that ran into the same answer is not made again: it may have been taken.
        let error = driver
            .write(
                &VfsPath::parse("/new.bin").unwrap(),
                Bytes::from_static(b"0123456789"),
            )
            .await
            .expect_err("the drive stayed too busy");
        assert!(matches!(error, VfsError::Backend(_)), "{error}");
        let precreates: Vec<String> =
            asked(&log, "POST /rest/2.0/xpan/file?method=precreate").await;
        assert_eq!(precreates.len(), 1, "{precreates:?}");
    }

    #[tokio::test]
    async fn a_token_the_drive_refused_is_renewed_and_the_request_made_again() {
        let grants = Arc::new(AtomicUsize::new(0));
        let creates = Arc::new(AtomicUsize::new(0));
        let granted = Arc::clone(&grants);
        let (base, log) = drive_mock(Arc::new(move |line: &str| {
            if line.starts_with("GET /oauth/token") {
                let n = granted.fetch_add(1, Ordering::SeqCst) + 1;
                return (
                    StatusCode::OK,
                    serde_json::json!({ "access_token": format!("bd-{n}"), "expires_in": 3600 }),
                );
            }
            if line.starts_with("GET /rest/2.0/xpan/file?method=list") {
                // The drive takes any token but the first, and says so in the body.
                if line.ends_with("access_token=bd-1") {
                    return (StatusCode::OK, serde_json::json!({ "errno": 110 }));
                }
                return (
                    StatusCode::OK,
                    serde_json::json!({
                        "errno": 0,
                        "list": [{
                            "fs_id": 42,
                            "server_filename": "demo.bin",
                            "size": 10,
                            "isdir": 0,
                            "server_mtime": 1700000000,
                            "md5": "abc"
                        }]
                    }),
                );
            }
            if line.starts_with("POST /rest/2.0/xpan/file?method=create") {
                // A change is refused at the door the first time, with nothing said.
                if creates.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (StatusCode::UNAUTHORIZED, serde_json::json!({}));
                }
                return (
                    StatusCode::OK,
                    serde_json::json!({ "errno": 0, "fs_id": 7, "mtime": 1700000001 }),
                );
            }
            (
                StatusCode::OK,
                serde_json::json!({ "errno": 0, "list": [] }),
            )
        }))
        .await;
        let driver = BaiduDriver::with_endpoints(
            "baidu-refusing",
            &a_config(),
            format!("{base}/oauth/token"),
            &base,
            &base,
        )
        .unwrap();

        // The read: refused once in the body, made again with the next token.
        let listed = driver.list(&VfsPath::root()).await.unwrap();
        assert_eq!(listed.len(), 1);
        let lists = asked(&log, "GET /rest/2.0/xpan/file?method=list").await;
        assert_eq!(lists.len(), 2, "{lists:?}");
        assert!(lists[0].ends_with("access_token=bd-1"), "{lists:?}");
        assert!(lists[1].ends_with("access_token=bd-2"), "{lists:?}");

        // The change: refused once at the door, made again with a token renewed for it.
        driver
            .mkdir(&VfsPath::parse("/dir").unwrap())
            .await
            .unwrap();
        let made = asked(&log, "POST /rest/2.0/xpan/file?method=create").await;
        assert_eq!(made.len(), 2, "{made:?}");
        assert!(made[0].ends_with("access_token=bd-2"), "{made:?}");
        assert!(made[1].ends_with("access_token=bd-3"), "{made:?}");
        assert_eq!(grants.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn baidu_driver_oauth_concurrent_chunked_range_and_crud() {
        let state = MockBaiduState {
            oauth_calls: Arc::new(AtomicUsize::new(0)),
            seen_uas: Arc::new(Mutex::new(Vec::new())),
            seen_ranges: Arc::new(Mutex::new(Vec::new())),
            force_errno_auth_expired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            deleted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        let app = Router::new()
            .route(
                "/oauth/token",
                get(|State(st): State<MockBaiduState>| async move {
                    let n = st.oauth_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    Json(serde_json::json!({
                        "access_token": format!("bd-tok-{n}"),
                        "expires_in": 3600
                    }))
                }),
            )
            .route(
                "/rest/2.0/xpan/file",
                get(
                    |State(st): State<MockBaiduState>,
                     headers: HeaderMap,
                     Query(q): Query<HashMap<String, String>>| async move {
                        if let Some(ua) = headers.get(USER_AGENT).and_then(|v| v.to_str().ok()) {
                            st.seen_uas.lock().await.push(ua.to_string());
                        }
                        if st.force_errno_auth_expired.load(Ordering::SeqCst) {
                            return Json(serde_json::json!({ "errno": -6 }));
                        }
                        let method = q.get("method").map(String::as_str).unwrap_or("");
                        if method == "list" && !st.deleted.load(Ordering::SeqCst) {
                            return Json(serde_json::json!({
                                "errno": 0,
                                "list": [{
                                    "fs_id": 42,
                                    "server_filename": "demo.bin",
                                    "size": 10,
                                    "isdir": 0,
                                    "server_mtime": 1700000000,
                                    "md5": "abc"
                                }]
                            }));
                        }
                        Json(serde_json::json!({ "errno": 0, "list": [] }))
                    },
                )
                .post(
                    |State(st): State<MockBaiduState>,
                     Query(q): Query<HashMap<String, String>>| async move {
                        let method = q.get("method").map(String::as_str).unwrap_or("");
                        match method {
                            "precreate" => Json(serde_json::json!({
                                "errno": 0,
                                "uploadid": "up-1"
                            })),
                            "create" => Json(serde_json::json!({
                                "errno": 0,
                                "fs_id": 99,
                                "size": 5,
                                "mtime": 1700000001
                            })),
                            "filemanager" => {
                                st.deleted.store(true, Ordering::SeqCst);
                                Json(serde_json::json!({ "errno": 0 }))
                            }
                            _ => Json(serde_json::json!({ "errno": 0 })),
                        }
                    },
                ),
            )
            .route(
                "/rest/2.0/xpan/multimedia",
                get(
                    |State(st): State<MockBaiduState>,
                     axum::extract::OriginalUri(uri): axum::extract::OriginalUri| async move {
                        let _ = uri;
                        let host = st.oauth_calls.load(Ordering::SeqCst);
                        let _ = host;
                        Json(serde_json::json!({ "errno": 0 }))
                    },
                ),
            )
            .route(
                "/rest/2.0/pcs/superfile2",
                post(|| async { Json(serde_json::json!({ "md5": "5d41402abc4b2a76b9719d911017c592" })) }),
            )
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Build full router that knows its bound `addr` for `dlink`.
        let download_state = state.clone();
        let full_app = app.route(
            "/dlink",
            get(move |headers: HeaderMap| {
                let st = download_state.clone();
                async move {
                    if let Some(ua) = headers.get(USER_AGENT).and_then(|v| v.to_str().ok()) {
                        st.seen_uas.lock().await.push(ua.to_string());
                    }
                    let payload = b"0123456789";
                    let range_hdr = headers
                        .get(RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("bytes=0-9")
                        .to_string();
                    st.seen_ranges.lock().await.push(range_hdr.clone());
                    let spec = range_hdr.strip_prefix("bytes=").unwrap();
                    let (s, e) = spec.split_once('-').unwrap();
                    let start: usize = s.parse().unwrap();
                    let end: usize = e.parse().unwrap();
                    (
                        StatusCode::PARTIAL_CONTENT,
                        Bytes::copy_from_slice(&payload[start..=end]),
                    )
                }
            }),
        );

        let full_app = Router::new()
            .route(
                "/rest/2.0/xpan/multimedia",
                get(move || async move {
                    Json(serde_json::json!({
                        "errno": 0,
                        "list": [{ "dlink": format!("http://{addr}/dlink") }]
                    }))
                }),
            )
            .fallback_service(full_app);

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, full_app).await;
        });

        let cfg = BaiduDriverConfig {
            app_key: "ak".to_string(),
            secret_key: SecretString::new("sk"),
            refresh_token: SecretString::new("rt"),
            root_path: Some("/apps/x-disk".to_string()),
            user_agent: Some("x-disk-baidu-ua".to_string()),
            chunk_size_bytes: Some(4),
            concurrency: Some(2),
        };
        let driver = BaiduDriver::with_endpoints(
            "baidu-test",
            &cfg,
            format!("http://{addr}/oauth/token"),
            format!("http://{addr}"),
            format!("http://{addr}"),
        )
        .unwrap();

        let entries = driver.list(&VfsPath::root()).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "demo.bin");

        // 10-byte file with chunk_size=4 -> 3 concurrent Range requests: 0-3, 4-7, 8-9
        let full = driver
            .read_range(&VfsPath::parse("/demo.bin").unwrap(), ReadRange::full())
            .await
            .unwrap();
        assert_eq!(full.as_ref(), b"0123456789");

        let ranges = state.seen_ranges.lock().await.clone();
        assert_eq!(ranges.len(), 3);
        assert!(state
            .seen_uas
            .lock()
            .await
            .iter()
            .all(|ua| ua == "x-disk-baidu-ua"));

        // mkdir + write + delete
        let dir = driver
            .mkdir(&VfsPath::parse("/sub").unwrap())
            .await
            .unwrap();
        assert_eq!(dir.kind, EntryKind::Directory);

        let written = driver
            .write(
                &VfsPath::parse("/sub/new.txt").unwrap(),
                Bytes::from_static(b"hello"),
            )
            .await
            .unwrap();
        assert_eq!(written.size, 5);

        driver
            .delete(&VfsPath::parse("/demo.bin").unwrap())
            .await
            .unwrap();

        // errno -6 is CredentialExpired
        state.force_errno_auth_expired.store(true, Ordering::SeqCst);
        let auth_err = driver.list(&VfsPath::root()).await.unwrap_err();
        assert!(matches!(auth_err, VfsError::CredentialExpired(_)));

        server.abort();
    }

    #[tokio::test]
    async fn baidu_list_paginates_and_classifies_unlistable_paths() {
        // Records `(dir, start)` of every `method=list` request.
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);

        let app = Router::new()
            .route(
                "/oauth/token",
                get(|| async {
                    Json(serde_json::json!({ "access_token": "bd-tok", "expires_in": 3600 }))
                }),
            )
            .route(
                "/rest/2.0/xpan/file",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let recorder = Arc::clone(&recorder);
                    async move {
                        let dir = q.get("dir").cloned().unwrap_or_default();
                        let start = q.get("start").cloned().unwrap_or_default();
                        recorder.lock().await.push((dir.clone(), start.clone()));
                        let entry = |name: &str, fs_id: u64, isdir: u8| {
                            serde_json::json!({
                                "fs_id": fs_id,
                                "server_filename": name,
                                "size": 10,
                                "isdir": isdir,
                                "server_mtime": 1700000000,
                                "md5": "abc"
                            })
                        };
                        match (dir.as_str(), start.as_str()) {
                            ("/apps/x-disk", _) => Json(serde_json::json!({
                                "errno": 0,
                                "list": [
                                    entry("big", 1, 1),
                                    entry("empty", 2, 1),
                                    entry("file.txt", 3, 0)
                                ]
                            })),
                            // 1300 children: one full page plus a short one.
                            ("/apps/x-disk/big", "0") => {
                                let list = (0..BAIDU_PAGE_SIZE)
                                    .map(|i| entry(&format!("item-{i:05}.bin"), i as u64, 0))
                                    .collect::<Vec<_>>();
                                Json(serde_json::json!({ "errno": 0, "list": list }))
                            }
                            ("/apps/x-disk/big", _) => {
                                let list = (0..300)
                                    .map(|i| entry(&format!("tail-{i:05}.bin"), i as u64, 0))
                                    .collect::<Vec<_>>();
                                Json(serde_json::json!({ "errno": 0, "list": list }))
                            }
                            ("/apps/x-disk/empty", "0") => {
                                Json(serde_json::json!({ "errno": 0, "list": [] }))
                            }
                            _ => Json(serde_json::json!({ "errno": -9 })),
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = BaiduDriverConfig {
            app_key: "ak".to_string(),
            secret_key: SecretString::new("sk"),
            refresh_token: SecretString::new("rt"),
            root_path: Some("/apps/x-disk".to_string()),
            user_agent: None,
            chunk_size_bytes: None,
            concurrency: None,
        };
        let driver = BaiduDriver::with_endpoints(
            "baidu-list-test",
            &cfg,
            format!("http://{addr}/oauth/token"),
            format!("http://{addr}"),
            format!("http://{addr}"),
        )
        .unwrap();

        // Pagination: a directory larger than one page is returned complete.
        let big = driver.list(&VfsPath::parse("/big").unwrap()).await.unwrap();
        assert_eq!(big.len(), BAIDU_PAGE_SIZE + 300);
        assert_eq!(
            *seen.lock().await,
            vec![
                ("/apps/x-disk/big".to_string(), "0".to_string()),
                ("/apps/x-disk/big".to_string(), BAIDU_PAGE_SIZE.to_string()),
            ]
        );

        seen.lock().await.clear();
        let error = driver
            .list(&VfsPath::parse("/file.txt").unwrap())
            .await
            .expect_err("listing a file must fail");
        assert!(matches!(error, VfsError::NotADirectory(_)));

        seen.lock().await.clear();
        let error = driver
            .list(&VfsPath::parse("/missing").unwrap())
            .await
            .expect_err("listing a missing path must fail");
        assert!(matches!(error, VfsError::NotFound(_)));

        seen.lock().await.clear();
        let empty = driver
            .list(&VfsPath::parse("/empty").unwrap())
            .await
            .unwrap();
        assert!(empty.is_empty());

        // A healthy non-root directory never triggers a parent pre-resolve: every
        // request targets the listed directory itself.
        seen.lock().await.clear();
        driver.list(&VfsPath::parse("/big").unwrap()).await.unwrap();
        let requests = seen.lock().await.clone();
        assert_eq!(requests.len(), 2, "one request per page, nothing else");
        assert!(requests.iter().all(|(dir, _)| dir == "/apps/x-disk/big"));
    }

    #[tokio::test]
    async fn baidu_failures_never_carry_credentials() {
        use crate::test_support::{refused_address, serve};

        const SECRET: &str = "SENTINEL-7f3a";

        // The token endpoint, the listing and the first step of an upload answer. Every other
        // call is hung up on, so that it fails on the way out, with the credential in its
        // address.
        let base = serve(Arc::new(|request: &str| {
            let body = if request.starts_with("GET /oauth/token") {
                serde_json::json!({
                    "access_token": format!("{SECRET}-ACCESS"),
                    "expires_in": 3600
                })
            } else if request.starts_with("GET /rest/2.0/xpan/file?")
                && request.contains("method=list")
            {
                serde_json::json!({
                    "errno": 0,
                    "list": [{
                        "fs_id": 42,
                        "server_filename": "demo.bin",
                        "size": 10,
                        "isdir": 0,
                        "server_mtime": 1700000000,
                        "md5": "abc"
                    }]
                })
            } else if request.starts_with("POST /rest/2.0/xpan/file?")
                && request.contains("method=precreate")
            {
                serde_json::json!({ "errno": 0, "uploadid": "up-1" })
            } else {
                return None;
            };
            Some(body.to_string())
        }))
        .await;

        // Every credential is a sentinel, so that one is recognized wherever it shows up.
        let cfg = BaiduDriverConfig {
            app_key: format!("{SECRET}-APP"),
            secret_key: SecretString::new(format!("{SECRET}-SECRET")),
            refresh_token: SecretString::new(format!("{SECRET}-REFRESH")),
            root_path: None,
            user_agent: None,
            chunk_size_bytes: None,
            concurrency: None,
        };
        let root = VfsPath::parse("/").unwrap();
        let file = VfsPath::parse("/demo.bin").unwrap();

        let hung_up = BaiduDriver::with_endpoints(
            "baidu-hung-up",
            &cfg,
            format!("{base}/oauth/token"),
            &base,
            &base,
        )
        .unwrap();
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

        // Nothing answers, then only the token endpoint does.
        let dead = refused_address().await;
        let offline =
            BaiduDriver::with_endpoints("baidu-offline", &cfg, &dead, &dead, &dead).unwrap();
        failures.push(offline.list(&root).await.map(|_| ()));
        let half_online = BaiduDriver::with_endpoints(
            "baidu-half-online",
            &cfg,
            format!("{base}/oauth/token"),
            &dead,
            &dead,
        )
        .unwrap();
        failures.push(half_online.list(&root).await.map(|_| ()));

        let mut texts = Vec::new();
        for failure in failures {
            let error = failure.expect_err("a call against this Baidu must fail");
            let text = error.to_string();
            eprintln!("{text}");
            assert!(!text.contains(SECRET), "{text}");
            assert!(!text.contains("127.0.0.1"), "{text}");
            texts.push(text);
        }
        for expected in [
            "baidu oauth request failed",
            "baidu list failed",
            "baidu filemetas failed",
            "baidu upload failed",
            "baidu mkdir failed",
            "baidu delete failed",
            "baidu move failed",
            "baidu copy failed",
        ] {
            assert!(
                texts.iter().any(|text| text.contains(expected)),
                "no failure from {expected}"
            );
        }
    }
}
