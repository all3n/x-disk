use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::{stream, StreamExt};
use moka::future::Cache;
use opendal::raw::{parse_datetime_from_rfc3339, HttpClient};
use opendal::services::Gdrive;
use opendal::Operator;
use reqwest::Client;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::RwLock;
use tracing::debug;
use x_disk_core::{ByteStream, StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, GDriveDriverConfig, ProxyProfile,
    ReadRange, SecretString, VfsError, VfsResult,
};

use crate::opendal_adapter::{map_opendal_err, OpenDalDriver};
use crate::proxy::{build_http_client, request_failed};
use crate::spool::{spool_body, StagingFile};

const DEFAULT_GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(60);
/// Base URL of the Google Drive v3 REST API.
const DRIVE_API_BASE: &str = "https://www.googleapis.com/drive/v3";
/// `File` fields requested for entries created or rewritten natively.
const DRIVE_FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime";
/// Page size of native `files.list` calls (the Drive API maximum).
const DRIVE_PAGE_SIZE: usize = 1000;
const DRIVE_FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// Freshness window of native `path -> FileID` metadata. Every parent listing overwrites its
/// children, so the mapping heals as soon as the directory is listed again.
const NATIVE_ENTRY_TTL: Duration = Duration::from_secs(60 * 60);
const NATIVE_ENTRY_CAPACITY: u64 = 64_000;
/// How long a listed directory is trusted to know which children exist. It matches the VFS
/// listing TTL, so both agree on what a directory contains.
const LISTED_CHILDREN_TTL: Duration = Duration::from_secs(5 * 60);
/// Bytes a resumable upload sends per request: a multiple of the 256 KiB Drive insists on, and
/// the most an upload ever holds in memory.
const RESUMABLE_CHUNK: usize = 8 * 1024 * 1024;
/// How often one piece of a resumable upload is sent when Drive answers with a hiccup.
const RESUMABLE_ATTEMPTS: usize = 3;

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Instant,
}

#[derive(Debug, Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

#[derive(Debug, Deserialize)]
struct OAuthErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

fn default_expires_in() -> u64 {
    3600
}

/// Manages Google OAuth 2.0 access token caching and automatic refresh-token rotation.
pub struct OAuthTokenManager {
    client_id: String,
    client_secret: SecretString,
    refresh_token: SecretString,
    token_endpoint: String,
    http: Client,
    cached: RwLock<Option<CachedToken>>,
}

impl OAuthTokenManager {
    /// Creates a token manager targeting the standard Google OAuth 2.0 token endpoint.
    pub fn from_config(cfg: &GDriveDriverConfig) -> Self {
        Self::with_endpoint(cfg, DEFAULT_GOOGLE_TOKEN_ENDPOINT)
    }

    /// Creates a token manager targeting a custom OAuth 2.0 token endpoint (useful for tests).
    pub fn with_endpoint(cfg: &GDriveDriverConfig, token_endpoint: impl Into<String>) -> Self {
        Self::with_endpoint_and_client(cfg, token_endpoint, Client::new())
    }

    /// Creates a token manager targeting `token_endpoint` using an explicit `reqwest::Client`.
    pub fn with_endpoint_and_client(
        cfg: &GDriveDriverConfig,
        token_endpoint: impl Into<String>,
        http: Client,
    ) -> Self {
        Self {
            client_id: cfg.client_id.clone(),
            client_secret: cfg.client_secret.clone(),
            refresh_token: cfg.refresh_token.clone(),
            token_endpoint: token_endpoint.into(),
            http,
            cached: RwLock::new(None),
        }
    }

    /// Returns a valid OAuth 2.0 access token, refreshing it automatically when expired or absent.
    pub async fn access_token(&self) -> VfsResult<String> {
        {
            let guard = self.cached.read().await;
            if let Some(tok) = &*guard {
                if Instant::now() + TOKEN_REFRESH_MARGIN < tok.expires_at {
                    return Ok(tok.access_token.clone());
                }
            }
        }
        self.force_refresh().await
    }

    /// Invalidates any cached access token and exchanges the refresh token for a fresh one.
    pub async fn force_refresh(&self) -> VfsResult<String> {
        let mut guard = self.cached.write().await;
        if let Some(tok) = &*guard {
            if Instant::now() + TOKEN_REFRESH_MARGIN < tok.expires_at {
                return Ok(tok.access_token.clone());
            }
        }

        let resp = self
            .http
            .post(&self.token_endpoint)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.expose_secret()),
                ("refresh_token", self.refresh_token.expose_secret()),
                ("grant_type", "refresh_token"),
            ])
            .send()
            .await
            .map_err(|e| request_failed("oauth token request failed", e))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| request_failed("oauth token body read failed", e))?;

        if !status.is_success() {
            let parsed = serde_json::from_str::<OAuthErrorResponse>(&body).ok();
            let err_code = parsed.as_ref().and_then(|e| e.error.as_deref());
            if status.as_u16() == 401 || err_code == Some("invalid_grant") {
                return Err(VfsError::CredentialExpired(
                    parsed
                        .and_then(|e| e.error_description)
                        .unwrap_or_else(|| "Google OAuth refresh token expired".to_string()),
                ));
            }
            return Err(VfsError::Backend(format!(
                "oauth token endpoint returned HTTP {status}"
            )));
        }

        let parsed: OAuthTokenResponse = serde_json::from_str(&body)
            .map_err(|e| VfsError::Backend(format!("invalid oauth token JSON: {e}")))?;
        let ttl = Duration::from_secs(parsed.expires_in);
        let entry = CachedToken {
            access_token: parsed.access_token.clone(),
            expires_at: Instant::now() + ttl,
        };
        *guard = Some(entry);
        Ok(parsed.access_token)
    }

    /// Clears the in-memory cached token so the next request triggers a fresh exchange.
    pub async fn invalidate(&self) {
        let mut guard = self.cached.write().await;
        *guard = None;
    }
}

/// Per-path Google Drive identity and metadata (path is relative to the mount root).
#[derive(Debug, Clone)]
struct GdEntry {
    id: String,
    is_dir: bool,
    /// `None` for Google-native documents, which have no download size.
    size: Option<u64>,
    modified_at_ms: Option<i64>,
    mime_type: Option<String>,
}

impl GdEntry {
    fn to_meta(&self, path: &VfsPath) -> EntryMeta {
        EntryMeta {
            path: path.as_str().to_string(),
            name: path.file_name().unwrap_or("/").to_string(),
            kind: if self.is_dir {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            size: self.size.unwrap_or(0),
            etag: Some(self.id.clone()),
            mime_type: self.mime_type.clone(),
            modified_at_ms: self.modified_at_ms,
        }
    }
}

/// Subset of the Drive API `File` resource returned by `files.list` / `files.get`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    /// Decimal string; absent for folders and Google-native documents.
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    modified_time: Option<String>,
}

impl DriveFile {
    fn into_entry(self) -> GdEntry {
        let is_dir = self.mime_type.as_deref() == Some(DRIVE_FOLDER_MIME);
        GdEntry {
            id: self.id,
            is_dir,
            size: if is_dir {
                Some(0)
            } else {
                self.size.as_deref().and_then(|size| size.parse().ok())
            },
            modified_at_ms: self
                .modified_time
                .as_deref()
                .and_then(|raw| parse_datetime_from_rfc3339(raw).ok())
                .map(|at| at.timestamp_millis()),
            mime_type: self.mime_type,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFileList {
    #[serde(default)]
    files: Vec<DriveFile>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DriveSizeOnly {
    #[serde(default)]
    size: Option<String>,
}

/// Google Drive storage driver: every operation talks to the Drive API directly with a native
/// `Path <-> FileID` cache, so a directory listing costs one request per page and a mutation
/// costs a single request once its parent was listed. Streamed uploads go through resumable
/// upload sessions in bounded pieces; copies and moves are `files.copy` / `files.update`. The
/// read paths keep Apache OpenDAL `services-gdrive` as a fallback, whose operator is reused
/// across calls.
pub struct GDriveDriver {
    id: String,
    root_folder_id: Option<String>,
    token_manager: OAuthTokenManager,
    /// Drive API base URL; only overridden by tests pointing at a mock server.
    api_base: String,
    /// Upload endpoint that belongs to `api_base` (Drive splits metadata and media endpoints).
    upload_base: String,
    /// HTTP client for native Drive API calls (same proxy settings as the token manager).
    http: Client,
    /// HTTP client shared by every OpenDAL operator built for this driver.
    op_http: HttpClient,
    /// Rebuilt only when the OAuth access token rotates or caches are explicitly dropped.
    operator: RwLock<Option<(String, Arc<OpenDalDriver>)>>,
    /// Native `path -> FileID` / metadata cache, overwritten by every parent listing.
    entries: Cache<String, GdEntry>,
    /// Names of the children of every directory listed recently. It is one entry per directory,
    /// so a name missing from it is known not to exist without a lookup request.
    dir_children: Cache<String, Arc<HashSet<String>>>,
}

impl GDriveDriver {
    /// Creates a new `GDriveDriver` from validated configuration.
    pub fn new(id: impl Into<String>, cfg: &GDriveDriverConfig) -> VfsResult<Self> {
        Self::new_with_proxy(id, cfg, None)
    }

    /// Creates a Google Drive driver with an optional HTTP/SOCKS5 outbound proxy.
    pub fn new_with_proxy(
        id: impl Into<String>,
        cfg: &GDriveDriverConfig,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Self> {
        let http = build_http_client(proxy)?;
        Self::with_components(
            id,
            cfg,
            DEFAULT_GOOGLE_TOKEN_ENDPOINT,
            DRIVE_API_BASE,
            http.clone(),
            HttpClient::with(http),
        )
    }

    /// Assembles a driver from explicit OAuth and Drive API endpoints and HTTP components
    /// (useful for tests).
    fn with_components(
        id: impl Into<String>,
        cfg: &GDriveDriverConfig,
        token_endpoint: impl Into<String>,
        api_base: impl Into<String>,
        http: Client,
        op_http: HttpClient,
    ) -> VfsResult<Self> {
        if cfg.client_id.trim().is_empty()
            || cfg.client_secret.expose_secret().trim().is_empty()
            || cfg.refresh_token.expose_secret().trim().is_empty()
        {
            return Err(VfsError::InvalidPath(
                "Google Drive client_id, client_secret, and refresh_token must not be empty"
                    .to_string(),
            ));
        }

        let api_base = api_base.into().trim_end_matches('/').to_string();
        let upload_base = upload_base_for(&api_base);
        Ok(Self {
            id: id.into(),
            root_folder_id: cfg.root_folder_id.clone(),
            token_manager: OAuthTokenManager::with_endpoint_and_client(
                cfg,
                token_endpoint,
                http.clone(),
            ),
            api_base,
            upload_base,
            http,
            op_http,
            operator: RwLock::new(None),
            entries: Cache::builder()
                .max_capacity(NATIVE_ENTRY_CAPACITY)
                .time_to_live(NATIVE_ENTRY_TTL)
                .build(),
            dir_children: Cache::builder().time_to_live(LISTED_CHILDREN_TTL).build(),
        })
    }

    fn build_operator(&self, access_token: &str) -> VfsResult<Arc<OpenDalDriver>> {
        let mut builder = Gdrive::default().access_token(access_token);
        if let Some(root_id) = &self.root_folder_id {
            let trimmed = root_id.trim();
            if !trimmed.is_empty() {
                builder = builder.root(trimmed);
            }
        }
        let op = Operator::new(builder).map_err(map_opendal_err)?.finish();
        op.update_http_client(|_| self.op_http.clone());
        Ok(Arc::new(OpenDalDriver::new(
            self.id.clone(),
            DriverKind::GDrive,
            op,
            self.capabilities(),
        )))
    }

    /// Returns the shared operator, rebuilding it only when the OAuth access token rotated.
    async fn operator(&self) -> VfsResult<Arc<OpenDalDriver>> {
        let token = self.token_manager.access_token().await?;
        {
            let cached = self.operator.read().await;
            if let Some((cached_token, driver)) = cached.as_ref() {
                if *cached_token == token {
                    return Ok(Arc::clone(driver));
                }
            }
        }

        let mut guard = self.operator.write().await;
        if let Some((cached_token, driver)) = guard.as_ref() {
            if *cached_token == token {
                return Ok(Arc::clone(driver));
            }
        }
        let driver = self.build_operator(&token)?;
        *guard = Some((token, Arc::clone(&driver)));
        Ok(driver)
    }

    /// Discards the shared operator (and with it OpenDAL's `Path <-> FileID` cache).
    async fn drop_operator(&self) {
        *self.operator.write().await = None;
    }

    async fn with_refresh<T, F, Fut>(&self, op: F) -> VfsResult<T>
    where
        F: Fn(Arc<OpenDalDriver>) -> Fut,
        Fut: std::future::Future<Output = VfsResult<T>>,
    {
        let driver = self.operator().await?;
        match op(driver).await {
            Err(VfsError::CredentialExpired(_)) | Err(VfsError::PermissionDenied(_)) => {
                self.token_manager.invalidate().await;
                let fresh_token = self.token_manager.force_refresh().await?;
                let retry_driver = self.build_operator(&fresh_token)?;
                *self.operator.write().await = Some((fresh_token, Arc::clone(&retry_driver)));
                op(retry_driver).await
            }
            other => other,
        }
    }

    /// Runs an OpenDAL-backed operation through the shared operator.
    async fn opendal<T, F, Fut>(&self, path: &VfsPath, op: F) -> VfsResult<T>
    where
        F: Fn(Arc<OpenDalDriver>, VfsPath) -> Fut,
        Fut: std::future::Future<Output = VfsResult<T>>,
    {
        self.with_refresh(|d| {
            let p = path.clone();
            op(d, p)
        })
        .await
    }

    /// Serves an operation through the native Drive API path. Only unexpected backend failures
    /// fall back to OpenDAL, so protocol-level results (not found, permission, range) are never
    /// requested twice.
    async fn native_or_fallback<T, N, Nf, F, Ff>(
        &self,
        path: &VfsPath,
        native: N,
        fallback: F,
    ) -> VfsResult<T>
    where
        N: FnOnce() -> Nf,
        Nf: std::future::Future<Output = VfsResult<T>>,
        F: FnOnce() -> Ff,
        Ff: std::future::Future<Output = VfsResult<T>>,
    {
        match native().await {
            Err(VfsError::Backend(msg)) => {
                debug!(
                    path = %path,
                    error = %msg,
                    "native google drive call failed; retrying through OpenDAL"
                );
                fallback().await
            }
            other => other,
        }
    }

    /// Makes sure an access token is available before a native call, so an unreachable token
    /// endpoint is reported as-is instead of being requested again through the OpenDAL fallback.
    async fn ensure_token(&self) -> VfsResult<()> {
        self.token_manager.access_token().await.map(|_| ())
    }

    fn root_entry(&self) -> GdEntry {
        let id = self
            .root_folder_id
            .as_deref()
            .map(str::trim)
            .filter(|root| !root.is_empty())
            .unwrap_or("root")
            .to_string();
        GdEntry {
            id,
            is_dir: true,
            size: Some(0),
            modified_at_ms: None,
            mime_type: Some(DRIVE_FOLDER_MIME.to_string()),
        }
    }

    /// Performs an authenticated Drive API GET.
    async fn drive_get(
        &self,
        url: &str,
        query: &[(&str, &str)],
        range_header: Option<&str>,
    ) -> VfsResult<reqwest::Response> {
        self.drive_request(reqwest::Method::GET, url, query, None, range_header)
            .await
    }

    /// Performs an authenticated Drive API request. A `401` / `403` is retried once with a
    /// freshly exchanged access token; the rejected request was never processed, so this is
    /// safe for mutations as well.
    async fn drive_request(
        &self,
        method: reqwest::Method,
        url: &str,
        query: &[(&str, &str)],
        payload: Option<DrivePayload>,
        range_header: Option<&str>,
    ) -> VfsResult<reqwest::Response> {
        let mut headers = Vec::new();
        if let Some(range) = range_header {
            headers.push((reqwest::header::RANGE, header_value(range, "Range")?));
        }
        self.send_with_token(method, url, query, payload, &headers)
            .await
    }

    /// [`drive_request`](Self::drive_request) with any further `headers`.
    async fn send_with_token(
        &self,
        method: reqwest::Method,
        url: &str,
        query: &[(&str, &str)],
        payload: Option<DrivePayload>,
        headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    ) -> VfsResult<reqwest::Response> {
        let mut refreshed = false;
        loop {
            let token = self.token_manager.access_token().await?;
            let mut request = self
                .http
                .request(method.clone(), url)
                .bearer_auth(&token)
                .query(query);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            if let Some(payload) = payload.clone() {
                let content_length = payload.content_length();
                request = request
                    .header(reqwest::header::CONTENT_TYPE, payload.content_type())
                    .header(reqwest::header::CONTENT_LENGTH, content_length)
                    .body(payload.into_body());
            }
            let resp = request
                .send()
                .await
                .map_err(|e| request_failed("google drive request failed", e))?;
            if refreshed || !matches!(resp.status().as_u16(), 401 | 403) {
                return Ok(resp);
            }
            self.token_manager.invalidate().await;
            self.token_manager.force_refresh().await?;
            refreshed = true;
        }
    }

    /// Returns the response body, or the matching [`VfsError`] for a failed Drive response.
    async fn checked_bytes(&self, resp: reqwest::Response, path: &VfsPath) -> VfsResult<Bytes> {
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(drive_error(status, &body, path));
        }
        resp.bytes()
            .await
            .map_err(|e| request_failed("google drive response body failed", e))
    }

    /// Decodes the `File` resource a successful create, upload or rewrite answers with.
    async fn decode_file(
        &self,
        resp: reqwest::Response,
        path: &VfsPath,
        operation: &str,
    ) -> VfsResult<DriveFile> {
        let body = self.checked_bytes(resp, path).await?;
        serde_json::from_slice(&body)
            .map_err(|e| VfsError::Backend(format!("google drive {operation} JSON invalid: {e}")))
    }

    /// Resolves a path that has to be an existing directory.
    async fn dir_entry(&self, path: &VfsPath) -> VfsResult<GdEntry> {
        let entry = self.resolve_entry(path).await?;
        if entry.is_dir {
            Ok(entry)
        } else {
            Err(VfsError::NotADirectory(path.to_string()))
        }
    }

    /// Looks up the direct child called `name` under `parent_id`.
    async fn query_child(
        &self,
        parent_id: &str,
        name: &str,
        path: &VfsPath,
    ) -> VfsResult<Option<GdEntry>> {
        let query = format!(
            "name = '{}' and '{parent_id}' in parents and trashed = false",
            escape_drive_query(name)
        );
        let resp = self
            .drive_get(
                &format!("{}/files", self.api_base),
                &[
                    ("q", query.as_str()),
                    ("fields", "files(id,name,mimeType,size,modifiedTime)"),
                    ("pageSize", "1"),
                    ("supportsAllDrives", "true"),
                ],
                None,
            )
            .await?;
        let body = self.checked_bytes(resp, path).await?;
        let page: DriveFileList = serde_json::from_slice(&body)
            .map_err(|e| VfsError::Backend(format!("google drive lookup JSON invalid: {e}")))?;
        Ok(page.files.into_iter().next().map(DriveFile::into_entry))
    }

    /// Resolves `path` to its Drive identity. Cached segments cost nothing and each uncached
    /// segment costs a single name lookup whose result is remembered.
    async fn resolve_entry(&self, path: &VfsPath) -> VfsResult<GdEntry> {
        if path.is_root() {
            return Ok(self.root_entry());
        }
        if let Some(cached) = self.entries.get(path.as_str()).await {
            return Ok(cached);
        }

        let mut cursor = VfsPath::root();
        let mut current = self.root_entry();
        for segment in path.segments() {
            cursor = cursor.join(segment)?;
            let next = match self.entries.get(cursor.as_str()).await {
                Some(cached) => cached,
                None => {
                    if !current.is_dir {
                        return Err(VfsError::NotADirectory(path.to_string()));
                    }
                    let Some(found) = self.query_child(&current.id, segment, &cursor).await? else {
                        return Err(VfsError::NotFound(path.to_string()));
                    };
                    self.entries
                        .insert(cursor.as_str().to_string(), found.clone())
                        .await;
                    found
                }
            };
            current = next;
        }
        Ok(current)
    }

    /// Lists `path` directly through the Drive API: one request per page, and every child's
    /// identity and metadata is remembered for later `stat` and range reads.
    async fn list_native(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let dir = self.resolve_entry(path).await?;
        if !dir.is_dir {
            return Err(VfsError::NotADirectory(path.to_string()));
        }

        let query = format!("'{}' in parents and trashed = false", dir.id);
        let page_size = DRIVE_PAGE_SIZE.to_string();
        let mut entries = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut params: Vec<(&str, &str)> = vec![
                ("q", query.as_str()),
                (
                    "fields",
                    "nextPageToken,files(id,name,mimeType,size,modifiedTime)",
                ),
                ("pageSize", page_size.as_str()),
                ("supportsAllDrives", "true"),
            ];
            if let Some(token) = page_token.as_deref() {
                params.push(("pageToken", token));
            }
            let resp = self
                .drive_get(&format!("{}/files", self.api_base), &params, None)
                .await?;
            let body = self.checked_bytes(resp, path).await?;
            let page: DriveFileList = serde_json::from_slice(&body).map_err(|e| {
                VfsError::Backend(format!("google drive listing JSON invalid: {e}"))
            })?;
            for file in page.files {
                let Some(name) = file.name.clone().filter(|name| !name.is_empty()) else {
                    continue;
                };
                let child_path = path.join(&name)?;
                let entry = file.into_entry();
                entries.push(entry.to_meta(&child_path));
                self.entries
                    .insert(child_path.as_str().to_string(), entry)
                    .await;
            }
            match page.next_page_token {
                Some(next) if !next.is_empty() => page_token = Some(next),
                _ => break,
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let names: HashSet<String> = entries.iter().map(|entry| entry.name.clone()).collect();
        self.dir_children
            .insert(path.as_str().to_string(), Arc::new(names))
            .await;
        Ok(entries)
    }

    /// Reads a byte range through `alt=media`, letting Drive clamp the range at EOF.
    async fn read_native(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let entry = self.resolve_entry(path).await?;
        if entry.is_dir {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        let ranged = range.offset > 0 || range.length.is_some();
        let range_header = match (range.offset, range.length) {
            (offset, Some(len)) => Some(format!(
                "bytes={offset}-{}",
                offset.saturating_add(len).saturating_sub(1)
            )),
            (offset, None) if offset > 0 => Some(format!("bytes={offset}-")),
            _ => None,
        };

        let url = format!("{}/files/{}", self.api_base, entry.id);
        let resp = self
            .drive_get(
                &url,
                &[("alt", "media"), ("supportsAllDrives", "true")],
                range_header.as_deref(),
            )
            .await?;
        let status = resp.status();

        if status.as_u16() == 416 {
            // Ask for the authoritative size before classifying the unsatisfiable range.
            let resp = self
                .drive_get(
                    &url,
                    &[("fields", "size"), ("supportsAllDrives", "true")],
                    None,
                )
                .await?;
            let body = self.checked_bytes(resp, path).await?;
            let size = serde_json::from_slice::<DriveSizeOnly>(&body)
                .map_err(|e| VfsError::Backend(format!("google drive metadata JSON invalid: {e}")))?
                .size
                .and_then(|size| size.parse().ok())
                .unwrap_or(0);
            // Reading past EOF is out of range; only an empty file read from its start
            // legitimately yields no bytes here.
            if range.offset > size || (size > 0 && range.offset == size && range.length.is_some()) {
                return Err(VfsError::InvalidRange {
                    offset: range.offset,
                    size,
                });
            }
            return Ok(Bytes::new());
        }

        let bytes = self.checked_bytes(resp, path).await?;
        if ranged && status != reqwest::StatusCode::PARTIAL_CONTENT {
            // The server ignored the range header: apply it locally.
            let start = (range.offset as usize).min(bytes.len());
            let end = match range.length {
                Some(len) => start.saturating_add(len as usize).min(bytes.len()),
                None => bytes.len(),
            };
            return Ok(bytes.slice(start..end));
        }
        Ok(bytes)
    }

    /// Drops the cached identity of `path` and, because removing a directory removes its
    /// children as well, of every cached descendant.
    async fn invalidate_entry_tree(&self, path: &VfsPath) {
        invalidate_subtree(&self.entries, path).await;
        invalidate_subtree(&self.dir_children, path).await;
    }

    /// Whether `name` below `dir` is known not to exist: the directory was listed recently and
    /// the name was not among its children.
    async fn is_listed_absent(&self, dir: &VfsPath, name: &str) -> bool {
        self.dir_children
            .get(dir.as_str())
            .await
            .is_some_and(|names| !names.contains(name))
    }

    /// Adds or removes a child of a directory whose listing is cached, so it stays authoritative.
    async fn update_listed_children(&self, dir: &VfsPath, name: &str, present: bool) {
        if let Some(names) = self.dir_children.get(dir.as_str()).await {
            let mut names = Arc::unwrap_or_clone(names);
            if present {
                names.insert(name.to_string());
            } else {
                names.remove(name);
            }
            self.dir_children
                .insert(dir.as_str().to_string(), Arc::new(names))
                .await;
        }
    }

    /// Creates the folder `path` under its already resolved parent.
    async fn mkdir_native(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if path.is_root() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        let (parent_path, name) = parent_and_name(path);
        // Same contract as every other driver: anything already sitting at `path` conflicts.
        if !self.is_listed_absent(&parent_path, name).await {
            match self.resolve_entry(path).await {
                Ok(_) => return Err(VfsError::AlreadyExists(path.to_string())),
                Err(VfsError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }
        let parent = self.dir_entry(&parent_path).await?;

        let url = format!("{}/files", self.api_base);
        let body = serde_json::json!({
            "name": name,
            "mimeType": DRIVE_FOLDER_MIME,
            "parents": [parent.id.as_str()],
        });
        let resp = self
            .drive_request(
                reqwest::Method::POST,
                &url,
                &[("fields", DRIVE_FILE_FIELDS), ("supportsAllDrives", "true")],
                Some(DrivePayload::Json(Bytes::from(body.to_string()))),
                None,
            )
            .await?;
        let entry = self
            .decode_file(resp, path, "create folder")
            .await?
            .into_entry();
        let meta = entry.to_meta(path);
        self.entries.insert(path.as_str().to_string(), entry).await;
        self.update_listed_children(&parent_path, name, true).await;
        Ok(meta)
    }

    /// Moves `path` to the trash. A folder takes everything below it with it, like every other
    /// driver's recursive delete, and the owner can still restore it.
    async fn delete_native(&self, path: &VfsPath) -> VfsResult<()> {
        if path.is_root() {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        let (parent_path, name) = parent_and_name(path);
        // A directory listed recently already knows whether the name exists.
        let entry = if self.is_listed_absent(&parent_path, name).await {
            return Err(VfsError::NotFound(path.to_string()));
        } else {
            self.resolve_entry(path).await?
        };
        let url = format!("{}/files/{}", self.api_base, entry.id);
        let resp = self
            .drive_request(
                reqwest::Method::PATCH,
                &url,
                &[("fields", "id"), ("supportsAllDrives", "true")],
                Some(DrivePayload::Json(Bytes::from_static(
                    br#"{"trashed":true}"#,
                ))),
                None,
            )
            .await?;
        self.checked_bytes(resp, path).await?;
        self.invalidate_entry_tree(path).await;
        self.update_listed_children(&parent_path, name, false).await;
        // OpenDAL keeps its own `Path <-> FileID` map for the read fallback; none of it may
        // outlive the removed subtree.
        self.drop_operator().await;
        Ok(())
    }

    /// Stores `data` at `path`: a new revision when the file exists, a new file otherwise.
    async fn write_native(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        let target = self.write_target(path).await?;
        let file = self.store_at(&target, path, data).await?;
        self.finish_write(&target, path, file).await
    }

    /// Streams `body` into `path` through a resumable upload session, `RESUMABLE_CHUNK` bytes
    /// per request. Drive cuts such an upload to the byte, so the total length has to be known:
    /// a body that arrives without one is parked on disk first and streamed back from there.
    async fn write_stream_native(
        &self,
        path: &VfsPath,
        mut body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        let target = self.write_target(path).await?;
        // Keeps the parked file alive until the last piece has left it.
        let mut staging = None;
        let (mut body, size): (ByteStream, u64) = match size_hint {
            Some(size) => (body, size),
            None => {
                let park = StagingFile::in_temp_dir().await?;
                let mut file = park.open().await?;
                let size = spool_body(&mut file, &mut body).await?;
                file.rewind().await.map_err(|err| {
                    VfsError::Backend(format!("upload staging file failed: {err}"))
                })?;
                staging = Some(park);
                (spooled_chunks(file), size)
            }
        };
        if size == 0 {
            // An empty file needs no session.
            let file = self.store_at(&target, path, Bytes::new()).await?;
            return self.finish_write(&target, path, file).await;
        }
        let session = self.open_session(&target, size).await?;
        let file = self
            .upload_resumable(&session, path, &mut body, size)
            .await?;
        drop(staging);
        self.finish_write(&target, path, file).await
    }

    /// Where a write to `path` lands: its folder, its name and the file already there.
    async fn write_target<'a>(&self, path: &'a VfsPath) -> VfsResult<WriteTarget<'a>> {
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let (parent_path, name) = parent_and_name(path);
        let parent = self.dir_entry(&parent_path).await?;
        let existing = if self.is_listed_absent(&parent_path, name).await {
            None
        } else {
            match self.resolve_entry(path).await {
                Ok(entry) if entry.is_dir => {
                    return Err(VfsError::IsADirectory(path.to_string()));
                }
                Ok(entry) => Some(entry),
                Err(VfsError::NotFound(_)) => None,
                Err(err) => return Err(err),
            }
        };
        Ok(WriteTarget {
            parent_path,
            parent,
            name,
            existing,
        })
    }

    /// Stores `data` at the target through the simple upload of the Drive API.
    async fn store_at(
        &self,
        target: &WriteTarget<'_>,
        path: &VfsPath,
        data: Bytes,
    ) -> VfsResult<DriveFile> {
        match &target.existing {
            Some(entry) => {
                let url = format!("{}/files/{}", self.upload_base, entry.id);
                let query = [
                    ("uploadType", "media"),
                    ("fields", DRIVE_FILE_FIELDS),
                    ("supportsAllDrives", "true"),
                ];
                let resp = self
                    .drive_request(
                        reqwest::Method::PATCH,
                        &url,
                        &query,
                        Some(DrivePayload::Media(data.clone())),
                        None,
                    )
                    .await?;
                match self.decode_file(resp, path, "rewrite").await {
                    Err(VfsError::NotFound(_)) => {
                        // The cached id no longer resolves (the file was removed elsewhere), so
                        // storing the content means creating it again.
                        self.entries.invalidate(path.as_str()).await;
                        self.create_file(&target.parent, target.name, path, data)
                            .await
                    }
                    result => result,
                }
            }
            None => {
                self.create_file(&target.parent, target.name, path, data)
                    .await
            }
        }
    }

    /// Remembers the file a finished write produced, under its path and below its folder.
    async fn finish_write(
        &self,
        target: &WriteTarget<'_>,
        path: &VfsPath,
        file: DriveFile,
    ) -> VfsResult<EntryMeta> {
        let entry = file.into_entry();
        let meta = entry.to_meta(path);
        self.entries.insert(path.as_str().to_string(), entry).await;
        self.update_listed_children(&target.parent_path, target.name, true)
            .await;
        Ok(meta)
    }

    /// Opens a resumable upload session for `total` bytes at the target and returns its URI.
    async fn open_session(&self, target: &WriteTarget<'_>, total: u64) -> VfsResult<String> {
        let query = [
            ("uploadType", "resumable"),
            ("fields", DRIVE_FILE_FIELDS),
            ("supportsAllDrives", "true"),
        ];
        let headers = [
            (
                reqwest::header::HeaderName::from_static("x-upload-content-type"),
                header_value("application/octet-stream", "X-Upload-Content-Type")?,
            ),
            (
                reqwest::header::HeaderName::from_static("x-upload-content-length"),
                header_value(&total.to_string(), "X-Upload-Content-Length")?,
            ),
        ];
        match &target.existing {
            // A rewrite needs no metadata; an empty patch body is still a JSON document.
            Some(entry) => {
                let url = format!("{}/files/{}", self.upload_base, entry.id);
                self.session_uri(reqwest::Method::PATCH, &url, &query, &headers, "{}")
                    .await
            }
            None => {
                let metadata = serde_json::json!({
                    "name": target.name,
                    "parents": [target.parent.id.as_str()],
                });
                let url = format!("{}/files", self.upload_base);
                self.session_uri(
                    reqwest::Method::POST,
                    &url,
                    &query,
                    &headers,
                    &metadata.to_string(),
                )
                .await
            }
        }
    }

    /// Announces an upload with `metadata` and returns the URI of the session Drive opened.
    async fn session_uri(
        &self,
        method: reqwest::Method,
        url: &str,
        query: &[(&str, &str)],
        headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
        metadata: &str,
    ) -> VfsResult<String> {
        let resp = self
            .send_with_token(
                method,
                url,
                query,
                Some(DrivePayload::Json(Bytes::from(metadata.to_string()))),
                headers,
            )
            .await?;
        let status = resp.status();
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(drive_error(status, &body, &VfsPath::root()));
        }
        location.ok_or_else(|| {
            VfsError::Backend(
                "google drive opened a resumable upload without a location".to_string(),
            )
        })
    }

    /// Pushes `body` into the session `session`, one piece per request, and returns the file
    /// Drive reports once it has every byte. A session that does not complete is cancelled.
    async fn upload_resumable(
        &self,
        session: &str,
        path: &VfsPath,
        body: &mut ByteStream,
        total: u64,
    ) -> VfsResult<DriveFile> {
        let outcome = self.push_pieces(session, path, body, total).await;
        if outcome.is_err() {
            // Drive would keep the half upload around for a week otherwise.
            let _ = self
                .send_with_token(reqwest::Method::DELETE, session, &[], None, &[])
                .await;
        }
        outcome
    }

    async fn push_pieces(
        &self,
        session: &str,
        path: &VfsPath,
        body: &mut ByteStream,
        total: u64,
    ) -> VfsResult<DriveFile> {
        let mut buffered = BytesMut::new();
        let mut sent = 0u64;
        let mut ended = false;
        loop {
            // Fill up one piece; the piece that ends the body may be shorter.
            while !ended && buffered.len() < RESUMABLE_CHUNK {
                match body.next().await {
                    Some(chunk) => buffered.extend_from_slice(&chunk?),
                    None => ended = true,
                }
            }
            let held = sent + buffered.len() as u64;
            // With every announced byte in hand the body has to end here.
            if !ended && held >= total {
                loop {
                    match body.next().await {
                        None => {
                            ended = true;
                            break;
                        }
                        Some(Ok(chunk)) if chunk.is_empty() => continue,
                        Some(Ok(_)) => {
                            return Err(VfsError::Backend(format!(
                                "{path}: upload body is longer than the {total} bytes announced"
                            )))
                        }
                        Some(Err(err)) => return Err(err),
                    }
                }
            }
            let complete = ended && held == total;
            if !complete && (ended || held > total) {
                let held = if ended { held } else { total };
                return Err(VfsError::Backend(format!(
                    "{path}: upload body held {held} bytes, {total} were announced"
                )));
            }
            // Every piece but the last is exactly one chunk: Drive wants multiples of 256 KiB.
            let piece = if complete {
                buffered.split().freeze()
            } else {
                buffered.split_to(RESUMABLE_CHUNK).freeze()
            };
            let piece_len = piece.len() as u64;
            let last = sent + piece_len - 1;
            let content_range = format!("bytes {sent}-{last}/{total}");
            let resp = self.put_piece(session, piece, &content_range).await?;
            let status = resp.status();
            if complete {
                return self.decode_file(resp, path, "upload").await;
            }
            if status.as_u16() != 308 {
                let body = resp.text().await.unwrap_or_default();
                return Err(drive_error(status, &body, path));
            }
            // Drive says how far it got; it has to agree with what was sent.
            let stored = resp
                .headers()
                .get(reqwest::header::RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("bytes=0-"))
                .and_then(|last| last.parse::<u64>().ok());
            match stored {
                Some(stored) if stored == last => {}
                _ => {
                    return Err(VfsError::Backend(format!(
                        "{path}: resumable upload stored {stored:?} bytes, {piece_len} were sent"
                    )))
                }
            }
            sent = last + 1;
        }
    }

    /// Puts one piece to the session, sending it again when Drive answers with a hiccup.
    async fn put_piece(
        &self,
        session: &str,
        piece: Bytes,
        content_range: &str,
    ) -> VfsResult<reqwest::Response> {
        let headers = [
            (
                reqwest::header::CONTENT_TYPE,
                header_value("application/octet-stream", "Content-Type")?,
            ),
            (
                reqwest::header::HeaderName::from_static("content-range"),
                header_value(content_range, "Content-Range")?,
            ),
        ];
        let mut attempt = 0;
        loop {
            attempt += 1;
            let result = self
                .send_with_token(
                    reqwest::Method::PUT,
                    session,
                    &[],
                    Some(DrivePayload::Media(piece.clone())),
                    &headers,
                )
                .await;
            let again = match &result {
                // The request did not get through, or Drive asked to come back later.
                Err(VfsError::Backend(_)) => true,
                Ok(resp) => matches!(resp.status().as_u16(), 429 | 500..=599),
                _ => false,
            };
            if again && attempt < RESUMABLE_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(100 * (1 << attempt))).await;
                continue;
            }
            return result;
        }
    }

    /// Copies the file `from` to `to` inside Drive (`files.copy`): no byte is downloaded.
    async fn copy_native(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let entry = self.resolve_entry(from).await?;
        if entry.is_dir {
            // Directories are walked and copied file by file by the VFS.
            return Err(VfsError::Unsupported("copying a directory".to_string()));
        }
        let target = self.write_target(to).await?;
        // Drive would keep two files of the same name; the contract says the copy replaces one.
        if target.existing.is_some() {
            self.delete_native(to).await?;
        }
        let body = serde_json::json!({
            "name": target.name,
            "parents": [target.parent.id.as_str()],
        });
        let url = format!("{}/files/{}/copy", self.api_base, entry.id);
        let resp = self
            .drive_request(
                reqwest::Method::POST,
                &url,
                &[("fields", DRIVE_FILE_FIELDS), ("supportsAllDrives", "true")],
                Some(DrivePayload::Json(Bytes::from(body.to_string()))),
                None,
            )
            .await?;
        let file = self.decode_file(resp, to, "copy").await?;
        self.finish_write(&target, to, file).await
    }

    /// Moves or renames `from` to `to` inside Drive (`files.update`); a folder takes everything
    /// below it along in the one request.
    async fn rename_native(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if from.is_root() {
            return Err(VfsError::PermissionDenied(from.to_string()));
        }
        if from == to {
            return self
                .resolve_entry(from)
                .await
                .map(|entry| entry.to_meta(from));
        }
        let entry = self.resolve_entry(from).await?;
        let (source_path, source_name) = parent_and_name(from);
        if entry.is_dir && to.strip_prefix(from).is_some() {
            return Err(VfsError::InvalidPath(format!("{to} is inside {from}")));
        }
        let source_parent = self.dir_entry(&source_path).await?;
        let target = self.write_target(to).await?;
        // A file in the way gives way, as with every other driver's move.
        if target.existing.is_some() {
            self.delete_native(to).await?;
        }
        let mut body = serde_json::json!({ "name": target.name });
        if target.parent.id != source_parent.id {
            body["addParents"] = serde_json::json!([target.parent.id.as_str()]);
            body["removeParents"] = serde_json::json!([source_parent.id.as_str()]);
        }
        let url = format!("{}/files/{}", self.api_base, entry.id);
        let resp = self
            .drive_request(
                reqwest::Method::PATCH,
                &url,
                &[("fields", DRIVE_FILE_FIELDS), ("supportsAllDrives", "true")],
                Some(DrivePayload::Json(Bytes::from(body.to_string()))),
                None,
            )
            .await?;
        let file = self.decode_file(resp, to, "move").await?;
        let entry = file.into_entry();
        let meta = entry.to_meta(to);
        self.invalidate_entry_tree(from).await;
        self.entries.insert(to.as_str().to_string(), entry).await;
        self.update_listed_children(&source_path, source_name, false)
            .await;
        self.update_listed_children(&target.parent_path, target.name, true)
            .await;
        // OpenDAL keeps its own `Path <-> FileID` map for the read fallback; none of it may
        // outlive the subtree that moved.
        self.drop_operator().await;
        Ok(meta)
    }

    /// Creates `name` under `parent` with `data` as its content (Drive simple upload).
    async fn create_file(
        &self,
        parent: &GdEntry,
        name: &str,
        path: &VfsPath,
        data: Bytes,
    ) -> VfsResult<DriveFile> {
        let metadata = serde_json::json!({ "name": name, "parents": [parent.id.as_str()] });
        let url = format!("{}/files", self.upload_base);
        let query = [
            ("uploadType", "multipart"),
            ("fields", DRIVE_FILE_FIELDS),
            ("supportsAllDrives", "true"),
        ];
        let resp = self
            .drive_request(
                reqwest::Method::POST,
                &url,
                &query,
                Some(DrivePayload::multipart(metadata.to_string(), data)),
                None,
            )
            .await?;
        self.decode_file(resp, path, "upload").await
    }
}

/// What a write addresses: its folder, its name and the file already there.
struct WriteTarget<'a> {
    parent_path: VfsPath,
    parent: GdEntry,
    name: &'a str,
    existing: Option<GdEntry>,
}

/// A header value, or an internal error naming the header it was meant for.
fn header_value(raw: &str, header: &str) -> VfsResult<reqwest::header::HeaderValue> {
    raw.parse()
        .map_err(|_| VfsError::Internal(format!("{header} header could not be built from {raw:?}")))
}

/// The parked upload read back in chunks of 1 MiB from wherever its cursor is, never as a whole.
fn spooled_chunks(file: tokio::fs::File) -> ByteStream {
    const PIECE: usize = 1024 * 1024;
    stream::unfold(file, |mut file| async move {
        let mut buffer = vec![0u8; PIECE];
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]).await {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(err) => {
                    let error = VfsError::Backend(format!("upload staging file failed: {err}"));
                    return Some((Err(error), file));
                }
            }
        }
        if filled == 0 {
            return None;
        }
        buffer.truncate(filled);
        Some((Ok(Bytes::from(buffer)), file))
    })
    .boxed()
}

/// Splits a non-root path into its parent directory and file name.
fn parent_and_name(path: &VfsPath) -> (VfsPath, &str) {
    (
        path.parent().unwrap_or_else(VfsPath::root),
        path.file_name().unwrap_or_default(),
    )
}

/// Drops `path` and everything below it from a path-keyed cache.
async fn invalidate_subtree<V>(cache: &Cache<String, V>, path: &VfsPath)
where
    V: Clone + Send + Sync + 'static,
{
    cache.invalidate(path.as_str()).await;
    if path.is_root() {
        return;
    }
    let prefix = format!("{}/", path.as_str());
    let descendants: Vec<String> = cache
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in descendants {
        cache.invalidate(&key).await;
    }
}

/// Derives the Drive upload endpoint that belongs to a Drive API base URL:
/// `https://www.googleapis.com/drive/v3` -> `https://www.googleapis.com/upload/drive/v3`.
fn upload_base_for(api_base: &str) -> String {
    api_base
        .strip_suffix("/drive/v3")
        .map(|origin| format!("{origin}/upload/drive/v3"))
        .unwrap_or_else(|| format!("{api_base}/upload"))
}

/// Boundary of a `multipart/related` upload. It mixes the clock with a per-process sequence,
/// which keeps it unique per request without having to scan the media for a collision.
fn upload_boundary() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!(
        "x-disk-{nanos:x}-{:x}",
        SEQUENCE.fetch_add(1, AtomicOrdering::Relaxed)
    )
}

/// Body of a Drive API request. It stays cheap to rebuild, so a request rejected for an expired
/// token can be sent again.
#[derive(Clone)]
enum DrivePayload {
    Json(Bytes),
    /// `uploadType=media`: the bytes become the new content of an existing file.
    Media(Bytes),
    /// `uploadType=multipart`: metadata and media in one `multipart/related` body.
    Multipart {
        metadata: String,
        data: Bytes,
        boundary: String,
    },
}

impl DrivePayload {
    fn multipart(metadata: String, data: Bytes) -> Self {
        Self::Multipart {
            metadata,
            data,
            boundary: upload_boundary(),
        }
    }

    fn content_type(&self) -> String {
        match self {
            Self::Json(_) => "application/json; charset=UTF-8".to_string(),
            Self::Media(_) => "application/octet-stream".to_string(),
            Self::Multipart { boundary, .. } => format!("multipart/related; boundary={boundary}"),
        }
    }

    fn content_length(&self) -> usize {
        match self {
            Self::Json(bytes) | Self::Media(bytes) => bytes.len(),
            Self::Multipart {
                metadata,
                data,
                boundary,
            } => {
                let (head, tail) = Self::multipart_frames(metadata, boundary);
                head.len() + data.len() + tail.len()
            }
        }
    }

    /// The text frames around the media part of a `multipart/related` upload.
    fn multipart_frames(metadata: &str, boundary: &str) -> (String, String) {
        (
            format!(
                "--{boundary}\r\n\
                 Content-Type: application/json; charset=UTF-8\r\n\
                 \r\n\
                 {metadata}\r\n\
                 --{boundary}\r\n\
                 Content-Type: application/octet-stream\r\n\
                 \r\n"
            ),
            format!("\r\n--{boundary}--\r\n"),
        )
    }

    fn into_body(self) -> reqwest::Body {
        match self {
            Self::Json(bytes) | Self::Media(bytes) => bytes.into(),
            Self::Multipart {
                metadata,
                data,
                boundary,
            } => {
                // The media travels as its own frame instead of being copied into one contiguous
                // buffer next to the bytes the caller already holds.
                let (head, tail) = Self::multipart_frames(&metadata, &boundary);
                let frames = [Bytes::from(head), data, Bytes::from(tail)];
                reqwest::Body::wrap_stream(
                    futures::stream::iter(frames).map(Ok::<_, std::convert::Infallible>),
                )
            }
        }
    }
}

/// Escapes a file name for use inside a Drive API query string literal.
fn escape_drive_query(name: &str) -> String {
    name.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Maps a failed Drive API response onto the unified VFS error contract.
fn drive_error(status: reqwest::StatusCode, body: &str, path: &VfsPath) -> VfsError {
    match status.as_u16() {
        404 => VfsError::NotFound(path.to_string()),
        401 => VfsError::CredentialExpired(
            "google drive rejected the access token (HTTP 401)".to_string(),
        ),
        403 if is_drive_rate_limited(body) => VfsError::RateLimited {
            retry_after_secs: None,
        },
        403 => {
            VfsError::PermissionDenied(format!("google drive denied access to {path} (HTTP 403)"))
        }
        429 => VfsError::RateLimited {
            retry_after_secs: None,
        },
        _ => VfsError::Backend(format!("google drive returned HTTP {status} for {path}")),
    }
}

fn is_drive_rate_limited(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("ratelimit") || lower.contains("rate limit") || lower.contains("quotaexceeded")
}

/// Instantiates a [`GDriveDriver`] wrapped in `Arc<dyn StorageDriver>`.
pub fn build_gdrive_driver(
    id: impl Into<String>,
    cfg: &GDriveDriverConfig,
) -> VfsResult<Arc<dyn StorageDriver>> {
    build_gdrive_driver_with_proxy(id, cfg, None)
}

/// Instantiates a [`GDriveDriver`] configured with an optional outbound proxy.
pub fn build_gdrive_driver_with_proxy(
    id: impl Into<String>,
    cfg: &GDriveDriverConfig,
    proxy: Option<&ProxyProfile>,
) -> VfsResult<Arc<dyn StorageDriver>> {
    Ok(Arc::new(GDriveDriver::new_with_proxy(id, cfg, proxy)?))
}

#[async_trait]
impl StorageDriver for GDriveDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::GDrive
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
        self.ensure_token().await?;
        self.native_or_fallback(
            path,
            || async {
                self.resolve_entry(path)
                    .await
                    .map(|entry| entry.to_meta(path))
            },
            || self.opendal(path, |d, p| async move { d.stat(&p).await }),
        )
        .await
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        self.ensure_token().await?;
        self.native_or_fallback(
            path,
            || self.list_native(path),
            || self.opendal(path, |d, p| async move { d.list(&p).await }),
        )
        .await
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        self.ensure_token().await?;
        self.native_or_fallback(
            path,
            || self.read_native(path, range),
            || {
                self.opendal(
                    path,
                    move |d, p| async move { d.read_range(&p, range).await },
                )
            },
        )
        .await
    }

    // Mutations stay on the native path only. Unlike a read, a mutation whose request failed
    // midway must not be replayed through OpenDAL: Drive would create a second folder or file
    // under the same name.
    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        self.ensure_token().await?;
        self.write_native(path, data).await
    }

    async fn write_stream(
        &self,
        path: &VfsPath,
        body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        self.ensure_token().await?;
        self.write_stream_native(path, body, size_hint).await
    }

    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        self.ensure_token().await?;
        self.copy_native(from, to).await
    }

    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        self.ensure_token().await?;
        self.rename_native(from, to).await
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.ensure_token().await?;
        self.mkdir_native(path).await
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        self.ensure_token().await?;
        self.delete_native(path).await
    }

    async fn invalidate_cache(&self) {
        self.drop_operator().await;
        self.entries.invalidate_all();
        self.dir_children.invalidate_all();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
    use axum::http::{header, HeaderMap, StatusCode};
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, patch, post};
    use axum::{Json, Router};
    use futures::{stream, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{Mutex, Notify};
    use x_disk_core::conformance::{
        run_conformance_suite, run_copy_move_conformance, run_streaming_conformance,
    };

    use super::*;
    use crate::spool::test_support::{assert_staging_removed, staging_files};

    #[tokio::test]
    async fn oauth_token_manager_fetches_caches_and_rotates_via_local_mock() {
        let counter = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/token",
                post(|State(cnt): State<Arc<AtomicUsize>>| async move {
                    let n = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "access_token": format!("access-tok-{n}"),
                            "expires_in": 3600
                        })),
                    )
                }),
            )
            .with_state(Arc::clone(&counter));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock oauth");
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = GDriveDriverConfig {
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csecret"),
            refresh_token: SecretString::new("rtoken"),
            root_folder_id: None,
        };
        let mgr = OAuthTokenManager::with_endpoint(&cfg, format!("http://{addr}/token"));

        assert_eq!(mgr.access_token().await.unwrap(), "access-tok-1");
        assert_eq!(mgr.access_token().await.unwrap(), "access-tok-1");
        assert_eq!(counter.load(Ordering::SeqCst), 1);

        mgr.invalidate().await;
        assert_eq!(mgr.access_token().await.unwrap(), "access-tok-2");
        assert_eq!(counter.load(Ordering::SeqCst), 2);

        server.abort();
    }

    /// Routes OpenDAL's hard-coded `googleapis.com` requests to a local mock server.
    #[derive(Clone)]
    struct MockGoogleFetcher {
        inner: reqwest::Client,
        base: String,
    }

    impl opendal::raw::HttpFetch for MockGoogleFetcher {
        async fn fetch(
            &self,
            req: http::Request<opendal::Buffer>,
        ) -> opendal::Result<http::Response<opendal::raw::HttpBody>> {
            let (mut parts, body) = req.into_parts();
            let path_and_query = parts
                .uri
                .path_and_query()
                .map(|value| value.as_str().to_string())
                .unwrap_or_default();
            parts.uri = format!("{}{}", self.base, path_and_query)
                .parse()
                .expect("mock uri must be valid");
            self.inner
                .fetch(http::Request::from_parts(parts, body))
                .await
        }
    }

    #[derive(Clone, Debug)]
    struct MockNode {
        name: String,
        parent: String,
        /// `None` for folders; `Some(content)` for regular files.
        content: Option<Vec<u8>>,
        modified: Option<String>,
        trashed: bool,
        /// Zero bytes the file holds beyond `content`, for sizes the mock refuses to allocate.
        bulk: u64,
    }

    impl MockNode {
        fn folder(name: &str, parent: &str) -> Self {
            Self {
                name: name.to_string(),
                parent: parent.to_string(),
                content: None,
                modified: None,
                trashed: false,
                bulk: 0,
            }
        }

        /// The size Drive reports for the node.
        fn size(&self) -> u64 {
            self.content
                .as_ref()
                .map_or(0, |content| content.len() as u64)
                + self.bulk
        }

        fn file(name: &str, parent: &str, content: &[u8], modified: Option<&str>) -> Self {
            Self {
                content: Some(content.to_vec()),
                modified: modified.map(str::to_string),
                ..Self::folder(name, parent)
            }
        }

        fn is_folder(&self) -> bool {
            self.content.is_none()
        }
    }

    #[derive(Default)]
    struct MockState {
        nodes: HashMap<String, MockNode>,
        /// Id the next create call hands out.
        next_id: usize,
    }

    impl MockState {
        /// The node behind `id` unless it sits in the trash.
        fn live(&self, id: &str) -> Option<&MockNode> {
            self.nodes.get(id).filter(|node| !node.trashed)
        }

        /// Live children of a folder, in name order like the pages the driver consumes.
        fn children(&self, parent: &str) -> Vec<String> {
            let mut children: Vec<String> = self
                .nodes
                .iter()
                .filter(|(_, node)| node.parent == parent && !node.trashed)
                .map(|(id, _)| id.clone())
                .collect();
            children.sort_by(|a, b| self.nodes[a].name.cmp(&self.nodes[b].name));
            children
        }

        /// Stores `node` under a fresh id.
        fn insert(&mut self, node: MockNode) -> String {
            self.next_id += 1;
            let id = format!("id-created-{}", self.next_id);
            self.nodes.insert(id.clone(), node);
            id
        }
    }

    fn file_json_of(state: &MockState, id: &str) -> Option<serde_json::Value> {
        let node = state.live(id)?;
        Some(serde_json::json!({
            "id": id,
            "name": node.name,
            "mimeType": if node.content.is_none() {
                "application/vnd.google-apps.folder"
            } else {
                "application/octet-stream"
            },
            "size": node.content.as_ref().map(|_| node.size().to_string()),
            "modifiedTime": node.modified,
        }))
    }

    #[derive(Clone, Default)]
    struct MockDrive {
        state: Arc<Mutex<MockState>>,
        name_queries: Arc<AtomicUsize>,
        stats: Arc<AtomicUsize>,
        lists: Arc<AtomicUsize>,
        media: Arc<AtomicUsize>,
        /// Every request in arrival order, as `METHOD path?query`.
        requests: Arc<Mutex<Vec<String>>>,
        /// Fails the requests only the native client sends (`supportsAllDrives=true`) with a 500.
        fail_native: Arc<AtomicBool>,
        /// Answers the next upload with `401` without storing anything.
        reject_next_upload: Arc<AtomicBool>,
        /// Resumable upload sessions, by the id their URI carries.
        sessions: Arc<SessionLog>,
        /// `files/{id}/copy` requests received.
        copies: Arc<AtomicUsize>,
        /// Answers the next session piece with a `503` and keeps nothing of it.
        fail_next_piece: Arc<AtomicBool>,
        /// Origin the URIs of upload sessions point back at.
        origin: Arc<Mutex<String>>,
    }

    /// `(first byte, last byte, total)` of one piece of a resumable upload.
    type SessionPiece = (Option<u64>, u64, Option<u64>);

    /// What the mock saw of resumable upload sessions.
    #[derive(Default)]
    struct SessionLog {
        open: Mutex<HashMap<String, MockSession>>,
        /// `(first byte, last byte, total)` of every piece received, in arrival order.
        chunks: Mutex<Vec<SessionPiece>>,
        /// Bytes the sessions received so far.
        received: Arc<AtomicUsize>,
        /// Raised whenever a session receives a piece.
        arrived: Arc<Notify>,
    }

    #[derive(Clone, Debug)]
    enum SessionTarget {
        Create { parent: String, name: String },
        Rewrite(String),
    }

    #[derive(Clone, Debug)]
    struct MockSession {
        target: SessionTarget,
        /// The length the session was opened for, when it was announced.
        total: Option<u64>,
        received: Vec<u8>,
    }

    impl MockDrive {
        /// `(name lookups, file metadata gets, children pages, media downloads)`.
        fn counts(&self) -> (usize, usize, usize, usize) {
            (
                self.name_queries.load(Ordering::SeqCst),
                self.stats.load(Ordering::SeqCst),
                self.lists.load(Ordering::SeqCst),
                self.media.load(Ordering::SeqCst),
            )
        }

        /// `(name lookups, file metadata gets, children pages)`; the OpenDAL path never reads media.
        fn counts3(&self) -> (usize, usize, usize) {
            let (queries, stats, lists, _) = self.counts();
            (queries, stats, lists)
        }

        fn reset(&self) {
            self.name_queries.store(0, Ordering::SeqCst);
            self.stats.store(0, Ordering::SeqCst);
            self.lists.store(0, Ordering::SeqCst);
            self.media.store(0, Ordering::SeqCst);
        }

        /// `METHOD path?query` of every Drive request received so far.
        async fn requests(&self) -> Vec<String> {
            self.requests
                .lock()
                .await
                .iter()
                .filter(|request| !request.ends_with(" /token"))
                .cloned()
                .collect()
        }

        /// Drive requests since `mark`, with the query stripped.
        async fn calls_since(&self, mark: usize) -> Vec<String> {
            self.requests().await[mark..]
                .iter()
                .map(|request| request.split('?').next().unwrap_or_default().to_string())
                .collect()
        }

        async fn file_json(&self, id: &str) -> Option<serde_json::Value> {
            file_json_of(&*self.state.lock().await, id)
        }

        /// The live node called `name` directly below the folder `parent`.
        async fn child(&self, parent: &str, name: &str) -> Option<(String, MockNode)> {
            let state = self.state.lock().await;
            state
                .children(parent)
                .into_iter()
                .find(|id| state.nodes[id].name == name)
                .map(|id| (id.clone(), state.nodes[&id].clone()))
        }

        /// Moves `id` below the trash without going through the API, like another client would.
        async fn trash_externally(&self, id: &str) {
            self.state.lock().await.nodes.get_mut(id).unwrap().trashed = true;
        }

        /// Unescapes a Drive query string literal produced by `escape_drive_query`.
        fn split_query_literal<'a>(&self, rest: &'a str) -> Option<(String, &'a str)> {
            let mut name = String::new();
            let mut chars = rest.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '\\' => name.extend(chars.next()),
                    '\'' => return Some((name, chars.as_str())),
                    _ => name.push(ch),
                }
            }
            None
        }
    }

    fn parse_range_header(value: Option<&str>) -> Option<(usize, Option<usize>)> {
        let spec = value?.strip_prefix("bytes=")?;
        let (start, end) = spec.split_once('-')?;
        Some((start.parse().ok()?, end.parse().ok()))
    }

    async fn record_request(State(drive): State<MockDrive>, req: Request, next: Next) -> Response {
        if let Some(target) = req.uri().path_and_query() {
            drive
                .requests
                .lock()
                .await
                .push(format!("{} {target}", req.method()));
        }
        next.run(req).await
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Splits a Drive `multipart/related` upload into its `(headers, content)` parts; the
    /// metadata part comes first, the media part second.
    fn split_multipart(content_type: &str, body: &[u8]) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
        let boundary = content_type
            .split("boundary=")
            .nth(1)?
            .split(';')
            .next()?
            .trim()
            .trim_matches('"');
        let delimiter = format!("--{boundary}");
        let mut parts = Vec::new();
        let mut rest = body.strip_prefix(delimiter.as_bytes())?;
        while !rest.starts_with(b"--") {
            rest = rest.strip_prefix(b"\r\n")?;
            let end = find(rest, format!("\r\n{delimiter}").as_bytes())?;
            let split = find(&rest[..end], b"\r\n\r\n")?;
            parts.push((rest[..split].to_vec(), rest[split + 4..end].to_vec()));
            rest = &rest[end + 2 + delimiter.len()..];
        }
        (!parts.is_empty()).then_some(parts)
    }

    /// `GET /drive/v3/files/{id}`: the metadata of a file, or its media with `alt=media`.
    async fn get_file(
        State(drive): State<MockDrive>,
        Path(id): Path<String>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        let Some(node) = drive.state.lock().await.live(&id).cloned() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if q.get("alt").map(String::as_str) == Some("media") {
            drive.media.fetch_add(1, Ordering::SeqCst);
            let total = node.size();
            let content = node.content.unwrap_or_default();
            let range = parse_range_header(
                headers
                    .get(header::RANGE)
                    .and_then(|value| value.to_str().ok()),
            );
            let (status, start, end) = match range {
                None => (StatusCode::OK, 0u64, total),
                Some((start, _)) if start as u64 >= total => {
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                    )
                        .into_response();
                }
                Some((start, end)) => {
                    let last = end.map_or(total - 1, |end| (end as u64).min(total - 1));
                    (StatusCode::PARTIAL_CONTENT, start as u64, last + 1)
                }
            };
            // The bytes the node really holds, then the bulk region as zeros.
            let mut served = BytesMut::with_capacity((end - start) as usize);
            let held = end.min(content.len() as u64) as usize;
            if (start as usize) < held {
                served.extend_from_slice(&content[start as usize..held]);
            }
            served.resize((end - start) as usize, 0);
            let mut response = (
                status,
                [(header::CONTENT_TYPE, "application/octet-stream")],
                served.freeze(),
            )
                .into_response();
            if status == StatusCode::PARTIAL_CONTENT {
                response.headers_mut().insert(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{}", end - 1, total)
                        .parse()
                        .unwrap(),
                );
            }
            return response;
        }

        drive.stats.fetch_add(1, Ordering::SeqCst);
        let state = drive.state.lock().await;
        let file = file_json_of(&state, &id).expect("node is live");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// `GET /drive/v3/files`: a child lookup by name, or one page of a folder's children.
    async fn list_files(
        State(drive): State<MockDrive>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        let query = q.get("q").cloned().unwrap_or_default();
        if q.contains_key("supportsAllDrives") && drive.fail_native.load(Ordering::SeqCst) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": { "message": "backend unavailable" } })),
            )
                .into_response();
        }

        // Child lookup: `name = 'x' and 'parent' in parents and trashed = false`.
        if let Some(rest) = query.strip_prefix("name = '") {
            drive.name_queries.fetch_add(1, Ordering::SeqCst);
            let Some((name, rest)) = drive.split_query_literal(rest) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let Some(parent) = rest
                .strip_prefix(" and '")
                .and_then(|tail| tail.split_once('\''))
                .map(|(parent, _)| parent)
            else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let mut files = Vec::new();
            if let Some((id, _)) = drive.child(parent, &name).await {
                files.push(drive.file_json(&id).await.expect("child is live"));
            }
            return Json(serde_json::json!({ "files": files })).into_response();
        }

        // Children page: `'parent' in parents and trashed = false`. Pages are capped at three
        // entries so that pagination is exercised.
        drive.lists.fetch_add(1, Ordering::SeqCst);
        let Some(parent) = query
            .strip_prefix('\'')
            .and_then(|rest| rest.split_once('\''))
            .map(|(parent, _)| parent)
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let page_size = q
            .get("pageSize")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(100)
            .min(3);
        let start = q
            .get("pageToken")
            .and_then(|token| token.parse::<usize>().ok())
            .unwrap_or(0);
        let children = drive.state.lock().await.children(parent);
        let end = start.saturating_add(page_size).min(children.len());
        let mut files = Vec::new();
        for id in &children[start..end] {
            files.push(drive.file_json(id).await.expect("child is live"));
        }
        let next_page_token = (end < children.len()).then_some(end.to_string());
        Json(serde_json::json!({ "files": files, "nextPageToken": next_page_token }))
            .into_response()
    }

    /// `POST /drive/v3/files`: creates a folder below its parent.
    async fn create_folder(
        State(drive): State<MockDrive>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let Some(name) = body["name"].as_str() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(parent) = body["parents"]
            .as_array()
            .and_then(|parents| parents.first())
            .and_then(|parent| parent.as_str())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if body["mimeType"] != DRIVE_FOLDER_MIME {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let mut state = drive.state.lock().await;
        if !state.live(parent).is_some_and(MockNode::is_folder) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let id = state.insert(MockNode::folder(name, parent));
        let file = file_json_of(&state, &id).expect("just inserted");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// `PATCH /drive/v3/files/{id}`: moves a node, and everything below it, to the trash, or
    /// gives it a new name and other parents.
    async fn trash_file(
        State(drive): State<MockDrive>,
        Path(id): Path<String>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        if body["trashed"] != serde_json::json!(true) {
            return patch_file(State(drive), Path(id), Json(body)).await;
        }
        let mut state = drive.state.lock().await;
        if state.live(&id).is_none() {
            return StatusCode::NOT_FOUND.into_response();
        }
        let mut removed = vec![id.clone()];
        loop {
            let before = removed.len();
            let parents = removed.clone();
            for (node_id, node) in &state.nodes {
                if parents.contains(&node.parent) && !removed.contains(node_id) {
                    removed.push(node_id.clone());
                }
            }
            if removed.len() == before {
                break;
            }
        }
        for node_id in &removed {
            state.nodes.get_mut(node_id).unwrap().trashed = true;
        }
        (StatusCode::OK, Json(serde_json::json!({ "id": id }))).into_response()
    }

    /// `PATCH /drive/v3/files/{id}` without `trashed`: a rename, a move to other parents, or both.
    async fn patch_file(
        State(drive): State<MockDrive>,
        Path(id): Path<String>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        let mut state = drive.state.lock().await;
        if state.live(&id).is_none() {
            return StatusCode::NOT_FOUND.into_response();
        }
        if let Some(name) = body["name"].as_str() {
            state.nodes.get_mut(&id).unwrap().name = name.to_string();
        }
        let added = body["addParents"]
            .as_array()
            .and_then(|parents| parents.first())
            .and_then(|parent| parent.as_str());
        if let Some(parent) = added {
            if !state.live(parent).is_some_and(MockNode::is_folder) {
                return StatusCode::NOT_FOUND.into_response();
            }
            state.nodes.get_mut(&id).unwrap().parent = parent.to_string();
        }
        let file = file_json_of(&state, &id).expect("node is live");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// `POST /drive/v3/files/{id}/copy`: a file or folder, with everything below it, under a
    /// new id inside another (or the same) folder.
    async fn copy_file(
        State(drive): State<MockDrive>,
        Path(id): Path<String>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        drive.copies.fetch_add(1, Ordering::SeqCst);
        let (Some(name), Some(parent)) = (
            body["name"].as_str(),
            body["parents"]
                .as_array()
                .and_then(|parents| parents.first())
                .and_then(|parent| parent.as_str()),
        ) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut state = drive.state.lock().await;
        if state.live(&id).is_none() || !state.live(parent).is_some_and(MockNode::is_folder) {
            return StatusCode::NOT_FOUND.into_response();
        }
        // Parents first, so that every copy finds the copy of its parent.
        let mut tree = vec![id.clone()];
        let mut index = 0;
        while index < tree.len() {
            let parent = tree[index].clone();
            index += 1;
            tree.extend(
                state
                    .nodes
                    .iter()
                    .filter(|(_, node)| node.parent == parent && !node.trashed)
                    .map(|(id, _)| id.clone())
                    .collect::<Vec<_>>(),
            );
        }
        let mut fresh: HashMap<String, String> = HashMap::new();
        let mut copy = None;
        for old in tree {
            let source = state.nodes[&old].clone();
            let copy_parent = if old == id {
                parent.to_string()
            } else {
                fresh[&source.parent].clone()
            };
            let new = state.insert(MockNode {
                name: if old == id {
                    name.to_string()
                } else {
                    source.name.clone()
                },
                parent: copy_parent,
                content: source.content.clone(),
                modified: source.modified.clone(),
                trashed: false,
                bulk: source.bulk,
            });
            fresh.insert(old, new.clone());
            copy = Some(new);
        }
        let file = file_json_of(&state, &copy.expect("one node at least")).expect("just inserted");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// `POST /upload/drive/v3/files?uploadType=multipart`: metadata and media, creates a file.
    async fn upload_multipart(
        State(drive): State<MockDrive>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        if q.get("uploadType").map(String::as_str) == Some("resumable") {
            return open_session(State(drive), None, headers, body).await;
        }
        if q.get("uploadType").map(String::as_str) != Some("multipart") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        if drive.reject_next_upload.swap(false, Ordering::SeqCst) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let Some(parts) =
            content_type.and_then(|content_type| split_multipart(content_type, &body))
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Ok(metadata) = serde_json::from_slice::<serde_json::Value>(&parts[0].1) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(name) = metadata["name"].as_str() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(parent) = metadata["parents"]
            .as_array()
            .and_then(|parents| parents.first())
            .and_then(|parent| parent.as_str())
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut state = drive.state.lock().await;
        if !state.live(parent).is_some_and(MockNode::is_folder) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let id = state.insert(MockNode::file(
            name,
            parent,
            &parts[1].1,
            Some(UPLOAD_MTIME),
        ));
        let file = file_json_of(&state, &id).expect("just inserted");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// `PATCH /upload/drive/v3/files/{id}?uploadType=media`: replaces the content of a file.
    async fn upload_media(
        State(drive): State<MockDrive>,
        Path(id): Path<String>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        if q.get("uploadType").map(String::as_str) == Some("resumable") {
            return open_session(State(drive), Some(id), headers, body).await;
        }
        if q.get("uploadType").map(String::as_str) != Some("media") {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let mut state = drive.state.lock().await;
        if state.live(&id).is_none_or(MockNode::is_folder) {
            return StatusCode::NOT_FOUND.into_response();
        }
        let node = state.nodes.get_mut(&id).unwrap();
        node.content = Some(body.to_vec());
        node.modified = Some(UPLOAD_MTIME.to_string());
        let file = file_json_of(&state, &id).expect("node is live");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// Modification time the mock stamps on every uploaded or rewritten file.
    const UPLOAD_MTIME: &str = "2026-01-02T03:04:05.000Z";

    /// Opens a resumable upload session: for a new file below the folder the metadata names
    /// (`rewrite` is `None`), or to replace the content of the file `rewrite`.
    async fn open_session(
        State(drive): State<MockDrive>,
        rewrite: Option<String>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let target = match rewrite {
            Some(id) => {
                if drive
                    .state
                    .lock()
                    .await
                    .live(&id)
                    .is_none_or(MockNode::is_folder)
                {
                    return StatusCode::NOT_FOUND.into_response();
                }
                SessionTarget::Rewrite(id)
            }
            None => {
                let Ok(metadata) = serde_json::from_slice::<serde_json::Value>(&body) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let (Some(name), Some(parent)) = (
                    metadata["name"].as_str(),
                    metadata["parents"]
                        .as_array()
                        .and_then(|parents| parents.first())
                        .and_then(|parent| parent.as_str()),
                ) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let state = drive.state.lock().await;
                if !state.live(parent).is_some_and(MockNode::is_folder) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                SessionTarget::Create {
                    parent: parent.to_string(),
                    name: name.to_string(),
                }
            }
        };
        let total = headers
            .get("x-upload-content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let id = {
            let mut state = drive.state.lock().await;
            state.next_id += 1;
            format!("session-{}", state.next_id)
        };
        let origin = drive.origin.lock().await.clone();
        drive.sessions.open.lock().await.insert(
            id.clone(),
            MockSession {
                target,
                total,
                received: Vec::new(),
            },
        );
        (
            StatusCode::OK,
            [(
                header::LOCATION,
                format!("{origin}/upload/drive/v3/files?uploadType=resumable&upload_id={id}"),
            )],
        )
            .into_response()
    }

    /// `Content-Range: bytes first-last/total`, with `*` allowed in place of the first byte
    /// and of the total.
    fn parse_content_range(value: &str) -> Option<(Option<u64>, u64, Option<u64>)> {
        let (bytes, total) = value.split_once('/')?;
        let (first, last) = bytes.strip_prefix("bytes ")?.split_once('-')?;
        let first = if first == "*" {
            None
        } else {
            Some(first.parse().ok()?)
        };
        let total = if total == "*" {
            None
        } else {
            Some(total.parse().ok()?)
        };
        Some((first, last.parse().ok()?, total))
    }

    /// `PUT <session URI>`: one piece of a resumable upload. Every piece but the last is
    /// answered with `308` and the bytes Drive holds so far.
    async fn put_piece(
        State(drive): State<MockDrive>,
        Query(q): Query<HashMap<String, String>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
        let Some(id) = q.get("upload_id") else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let Some(range) = headers
            .get(header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range)
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        drive.sessions.chunks.lock().await.push(range);
        if drive.fail_next_piece.swap(false, Ordering::SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let mut sessions = drive.sessions.open.lock().await;
        let Some(session) = sessions.get_mut(id) else {
            return StatusCode::GONE.into_response();
        };
        // Pieces arrive in order and whole.
        if range.0 != Some(session.received.len() as u64) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        session.received.extend_from_slice(&body);
        let held = session.received.len() as u64;
        drive
            .sessions
            .received
            .fetch_add(body.len(), Ordering::SeqCst);
        drive.sessions.arrived.notify_one();
        if range.1 + 1 != held {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let total = session.total.or(range.2);
        if Some(held) != total {
            return (
                StatusCode::PERMANENT_REDIRECT,
                [(header::RANGE, format!("bytes=0-{}", held - 1))],
            )
                .into_response();
        }
        // The piece completed the announced length: the file comes to be.
        let MockSession {
            target, received, ..
        } = sessions.remove(id).expect("held above");
        drop(sessions);
        let mut state = drive.state.lock().await;
        let stored = match target {
            SessionTarget::Create { parent, name } => state.insert(MockNode::file(
                &name,
                &parent,
                &received,
                Some(UPLOAD_MTIME),
            )),
            SessionTarget::Rewrite(id) => {
                let node = state.nodes.get_mut(&id).expect("checked when opened");
                node.content = Some(received);
                node.bulk = 0;
                node.modified = Some(UPLOAD_MTIME.to_string());
                id
            }
        };
        let file = file_json_of(&state, &stored).expect("just stored");
        (StatusCode::OK, Json(file)).into_response()
    }

    /// `DELETE <session URI>`: gives up on an upload; Drive forgets what it held.
    async fn cancel_session(
        State(drive): State<MockDrive>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        match q.get("upload_id") {
            Some(id) => drive.sessions.open.lock().await.remove(id).map(|_| ()),
            None => None,
        }
        .map_or_else(
            || StatusCode::GONE.into_response(),
            |()| StatusCode::NO_CONTENT.into_response(),
        )
    }

    fn mock_drive_router() -> Router<MockDrive> {
        Router::new()
            .route(
                "/token",
                post(|| async {
                    Json(serde_json::json!({ "access_token": "g-tok", "expires_in": 3600 }))
                }),
            )
            .route("/drive/v3/files/{id}", get(get_file).patch(trash_file))
            .route("/drive/v3/files/{id}/copy", post(copy_file))
            .route("/drive/v3/files", get(list_files).post(create_folder))
            .route(
                "/upload/drive/v3/files",
                post(upload_multipart).put(put_piece).delete(cancel_session),
            )
            .route("/upload/drive/v3/files/{id}", patch(upload_media))
            // A piece of a resumable upload is a whole `RESUMABLE_CHUNK`.
            .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
    }

    async fn mock_gdrive_driver() -> (GDriveDriver, MockDrive) {
        let mut nodes = HashMap::new();
        for (id, node) in [
            ("id-a", MockNode::folder("a", "root")),
            ("id-b", MockNode::folder("b", "id-a")),
            ("id-c", MockNode::folder("c", "id-b")),
            ("id-big", MockNode::folder("big", "id-b")),
            (
                "id-c1",
                MockNode::file(
                    "c1.txt",
                    "id-c",
                    b"0123456789",
                    Some("2023-11-14T22:10:00.000Z"),
                ),
            ),
            (
                "id-quote",
                MockNode::file("it's.txt", "id-c", b"quoted", None),
            ),
            ("id-empty", MockNode::file("empty.bin", "id-c", b"", None)),
        ] {
            nodes.insert(id.to_string(), node);
        }
        for index in 0..5 {
            nodes.insert(
                format!("id-f{index}"),
                MockNode::file(&format!("f{index}.txt"), "id-big", b"data", None),
            );
        }
        mock_gdrive_driver_with(nodes).await
    }

    /// Serves a Drive account that holds `nodes` below the root folder `root`.
    async fn mock_gdrive_driver_with(
        mut nodes: HashMap<String, MockNode>,
    ) -> (GDriveDriver, MockDrive) {
        nodes
            .entry("root".to_string())
            .or_insert_with(|| MockNode::folder("root", ""));
        let drive = MockDrive {
            state: Arc::new(Mutex::new(MockState { nodes, next_id: 0 })),
            ..MockDrive::default()
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock google");
        let addr = listener.local_addr().unwrap();
        *drive.origin.lock().await = format!("http://{addr}");
        let app =
            mock_drive_router()
                .with_state(drive.clone())
                .layer(middleware::from_fn_with_state(
                    drive.clone(),
                    record_request,
                ));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = GDriveDriverConfig {
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csecret"),
            refresh_token: SecretString::new("rtoken"),
            root_folder_id: None,
        };
        let http = reqwest::Client::new();
        let driver = GDriveDriver::with_components(
            "gdrive-test",
            &cfg,
            format!("http://{addr}/token"),
            format!("http://{addr}/drive/v3"),
            http.clone(),
            HttpClient::with(MockGoogleFetcher {
                inner: http,
                base: format!("http://{addr}"),
            }),
        )
        .unwrap();
        (driver, drive)
    }

    #[tokio::test]
    async fn gdrive_driver_passes_vfs_conformance() {
        let (driver, drive) = mock_gdrive_driver_with(HashMap::new()).await;
        run_conformance_suite(&driver).await;

        // Changes made outside this driver surface once the caches are dropped.
        let id = drive
            .state
            .lock()
            .await
            .insert(MockNode::folder("external", "root"));
        driver.invalidate_cache().await;
        let err = driver
            .mkdir(&VfsPath::parse("/external").unwrap())
            .await
            .expect_err("an externally created folder must conflict");
        assert!(matches!(err, VfsError::AlreadyExists(_)), "{err:?}");

        drive.trash_externally(&id).await;
        driver.invalidate_cache().await;
        let err = driver
            .stat(&VfsPath::parse("/external").unwrap())
            .await
            .expect_err("an externally trashed folder is gone");
        assert!(matches!(err, VfsError::NotFound(_)), "{err:?}");
    }

    fn names(entries: &[EntryMeta]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[tokio::test]
    async fn gdrive_native_listing_costs_one_request_per_page() {
        let (driver, drive) = mock_gdrive_driver().await;
        let deep = VfsPath::parse("/a/b/c").unwrap();
        let file = VfsPath::parse("/a/b/c/c1.txt").unwrap();

        // Cold deep link: one name lookup per uncached path segment plus one children page.
        let entries = driver.list(&deep).await.unwrap();
        assert_eq!(names(&entries), vec!["c1.txt", "empty.bin", "it's.txt"]);
        assert_eq!(drive.counts(), (3, 0, 1, 0));
        assert_eq!(entries[0].size, 10);
        assert_eq!(
            entries[0].mime_type.as_deref(),
            Some("application/octet-stream")
        );
        assert_eq!(entries[0].modified_at_ms, Some(1_699_999_800_000));

        // Revisit: the folder id is cached, so only the children page is requested.
        drive.reset();
        driver.list(&deep).await.unwrap();
        assert_eq!(drive.counts(), (0, 0, 1, 0));

        // A directory with more children than one page is listed completely.
        drive.reset();
        let big = driver
            .list(&VfsPath::parse("/a/b/big").unwrap())
            .await
            .unwrap();
        assert_eq!(
            names(&big),
            vec!["f0.txt", "f1.txt", "f2.txt", "f3.txt", "f4.txt"]
        );
        // `big` was not on the walked path, so it costs one lookup; its five children then
        // fit two capped pages.
        assert_eq!(drive.counts(), (1, 0, 2, 0));

        // Children learned from a listing make `stat` free and each read a single request.
        drive.reset();
        assert_eq!(driver.stat(&file).await.unwrap().size, 10);
        assert_eq!(drive.counts(), (0, 0, 0, 0));

        drive.reset();
        let slice = driver
            .read_range(&file, ReadRange::slice(2, 5))
            .await
            .unwrap();
        assert_eq!(&slice[..], &b"23456"[..]);
        assert_eq!(drive.counts(), (0, 0, 0, 1));

        drive.reset();
        let tail = driver
            .read_range(
                &file,
                ReadRange {
                    offset: 8,
                    length: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(&tail[..], b"89");
        let full = driver.read_range(&file, ReadRange::full()).await.unwrap();
        assert_eq!(&full[..], &b"0123456789"[..]);
        let empty = driver
            .read_range(
                &VfsPath::parse("/a/b/c/empty.bin").unwrap(),
                ReadRange::full(),
            )
            .await
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!(drive.counts(), (0, 0, 0, 3));

        // Out-of-range reads are classified with one extra metadata request.
        drive.reset();
        let error = driver
            .read_range(&file, ReadRange::slice(10, 4))
            .await
            .expect_err("a bounded read starting at EOF is out of range");
        assert!(matches!(
            error,
            VfsError::InvalidRange {
                offset: 10,
                size: 10
            }
        ));
        let at_eof = driver
            .read_range(
                &file,
                ReadRange {
                    offset: 10,
                    length: None,
                },
            )
            .await
            .unwrap();
        assert!(
            at_eof.is_empty(),
            "an unbounded read from EOF yields no bytes"
        );
        assert_eq!(drive.counts(), (0, 2, 0, 2));

        // Protocol errors are final: they never trigger the OpenDAL fallback.
        drive.reset();
        let error = driver
            .stat(&VfsPath::parse("/a/missing.txt").unwrap())
            .await
            .expect_err("missing path");
        assert!(matches!(error, VfsError::NotFound(_)));
        // `/a` is already cached from the earlier walk; only the missing leaf is looked up.
        assert_eq!(drive.counts(), (1, 0, 0, 0));
        let error = driver.list(&file).await.expect_err("listing a file");
        assert!(matches!(error, VfsError::NotADirectory(_)));
        assert_eq!(
            drive.counts(),
            (1, 0, 0, 0),
            "listing a cached file path needs no request"
        );

        // Forced cache invalidation drops the native cache: the next listing walks the path again.
        driver.invalidate_cache().await;
        drive.reset();
        driver.list(&deep).await.unwrap();
        assert_eq!(drive.counts(), (3, 0, 1, 0));
    }

    #[tokio::test]
    async fn gdrive_quotes_in_names_round_trip_through_query_literals() {
        let (driver, drive) = mock_gdrive_driver().await;
        drive.reset();
        let meta = driver
            .stat(&VfsPath::parse("/a/b/c/it's.txt").unwrap())
            .await
            .unwrap();
        assert_eq!(meta.size, 6);
        assert_eq!(drive.counts(), (4, 0, 0, 0), "one lookup per path segment");
    }

    #[tokio::test]
    async fn gdrive_falls_back_to_opendal_when_native_requests_fail() {
        let (driver, drive) = mock_gdrive_driver().await;
        drive.fail_native.store(true, Ordering::SeqCst);

        let entries = driver
            .list(&VfsPath::parse("/a/b/c").unwrap())
            .await
            .unwrap();
        assert_eq!(names(&entries), vec!["c1.txt", "empty.bin", "it's.txt"]);
        // OpenDAL's gdrive lister omits sizes, so every listed file costs one metadata get.
        let sizes: Vec<(String, u64)> = entries
            .iter()
            .map(|entry| (entry.name.clone(), entry.size))
            .collect();
        assert_eq!(
            sizes,
            vec![
                ("c1.txt".to_string(), 10),
                ("empty.bin".to_string(), 0),
                ("it's.txt".to_string(), 6),
            ]
        );
        // The fallback path issues its own path walk, listing and per-child registrations.
        assert_eq!(drive.counts(), (6, 3, 1, 0));
    }

    #[tokio::test]
    async fn gdrive_opendal_fallback_path_reuses_the_operator_cache() {
        let (driver, drive) = mock_gdrive_driver().await;
        let deep = VfsPath::parse("/a/b/c").unwrap();
        let via_opendal = |p: &VfsPath| {
            let p = p.clone();
            driver.with_refresh(move |d| {
                let p = p.clone();
                async move { d.list(&p).await }
            })
        };

        // OpenDAL's gdrive lister walks the path and registers every child one by one.
        via_opendal(&deep).await.unwrap();
        assert_eq!(drive.counts3(), (6, 3, 1));

        drive.reset();
        via_opendal(&deep).await.unwrap();
        assert_eq!(drive.counts3(), (0, 3, 1));

        drive.reset();
        driver
            .with_refresh(
                |d| async move { d.stat(&VfsPath::parse("/a/b/c/c1.txt").unwrap()).await },
            )
            .await
            .unwrap();
        assert_eq!(drive.counts3(), (0, 1, 0));
    }

    #[tokio::test]
    async fn gdrive_mutations_cost_one_request_once_the_directory_is_listed() {
        let (driver, drive) = mock_gdrive_driver().await;
        driver
            .list(&VfsPath::parse("/a/b/c").unwrap())
            .await
            .unwrap();
        let at = |path: &str| VfsPath::parse(path).unwrap();

        // A new file is created in place: the listing already proved that the name is free.
        let mark = drive.requests().await.len();
        let uploaded = driver
            .write(&at("/a/b/c/new.bin"), Bytes::from_static(b"payload"))
            .await
            .unwrap();
        assert_eq!((uploaded.kind, uploaded.size), (EntryKind::File, 7));
        assert_eq!(
            drive.calls_since(mark).await,
            ["POST /upload/drive/v3/files"]
        );
        let (_, stored) = drive.child("id-c", "new.bin").await.unwrap();
        assert_eq!(stored.content.as_deref(), Some(&b"payload"[..]));

        // Rewriting a listed file is one request; the new size and mtime come from its answer.
        let mark = drive.requests().await.len();
        let rewritten = driver
            .write(&at("/a/b/c/c1.txt"), Bytes::from_static(b"rewritten!"))
            .await
            .unwrap();
        assert_eq!(rewritten.size, 10);
        assert!(rewritten.modified_at_ms.is_some());
        assert_eq!(
            drive.calls_since(mark).await,
            ["PATCH /upload/drive/v3/files/id-c1"]
        );

        // Creating a folder is one request; a second one under a taken name costs none.
        let mark = drive.requests().await.len();
        let folder = driver.mkdir(&at("/a/b/c/docs")).await.unwrap();
        assert_eq!(folder.kind, EntryKind::Directory);
        assert_eq!(drive.calls_since(mark).await, ["POST /drive/v3/files"]);

        let mark = drive.requests().await.len();
        let error = driver
            .mkdir(&at("/a/b/c/docs"))
            .await
            .expect_err("the folder exists");
        assert!(matches!(error, VfsError::AlreadyExists(_)));
        let error = driver
            .mkdir(&at("/a/b/c/new.bin"))
            .await
            .expect_err("a file sits at the path");
        assert!(matches!(error, VfsError::AlreadyExists(_)));
        assert!(
            drive.calls_since(mark).await.is_empty(),
            "conflicts are answered from the listing"
        );

        // Deleting is one request, and the name is gone right afterwards.
        let mark = drive.requests().await.len();
        driver.delete(&at("/a/b/c/c1.txt")).await.unwrap();
        assert_eq!(
            drive.calls_since(mark).await,
            ["PATCH /drive/v3/files/id-c1"]
        );
        let error = driver
            .delete(&at("/a/b/c/c1.txt"))
            .await
            .expect_err("already removed");
        assert!(matches!(error, VfsError::NotFound(_)));
        assert!(drive.calls_since(mark).await.len() == 1);

        // Everything stored natively is served from the cache afterwards.
        drive.reset();
        let meta = driver.stat(&at("/a/b/c/new.bin")).await.unwrap();
        assert_eq!(meta.size, 7);
        let content = driver
            .read_range(&at("/a/b/c/new.bin"), ReadRange::full())
            .await
            .unwrap();
        assert_eq!(&content[..], b"payload");
        assert_eq!(drive.counts(), (0, 0, 0, 1));

        // Removing a folder takes the whole subtree with it, again in a single request.
        let mark = drive.requests().await.len();
        driver.delete(&at("/a")).await.unwrap();
        assert_eq!(
            drive.calls_since(mark).await,
            ["PATCH /drive/v3/files/id-a"]
        );
        let root = driver.list(&VfsPath::root()).await.unwrap();
        assert!(names(&root).is_empty());
        assert!(drive.child("id-c", "new.bin").await.is_none());
    }

    #[tokio::test]
    async fn gdrive_mutations_on_an_unlisted_directory_resolve_each_segment_once() {
        let (driver, drive) = mock_gdrive_driver().await;
        let at = |path: &str| VfsPath::parse(path).unwrap();

        // `a`, `b`, `c` and the free name are looked up once each, then the folder is created.
        driver.mkdir(&at("/a/b/c/docs")).await.unwrap();
        assert_eq!(drive.counts(), (4, 0, 0, 0));
        let mut expected = vec!["GET /drive/v3/files"; 4];
        expected.push("POST /drive/v3/files");
        assert_eq!(drive.calls_since(0).await, expected);

        // The walk is remembered: only the new file name is looked up before it is uploaded.
        drive.reset();
        driver
            .write(&at("/a/b/c/docs/plan.txt"), Bytes::from_static(b"plan"))
            .await
            .unwrap();
        assert_eq!(drive.counts(), (1, 0, 0, 0));
        assert_eq!(
            drive.calls_since(expected.len()).await,
            ["GET /drive/v3/files", "POST /upload/drive/v3/files"]
        );
    }

    #[tokio::test]
    async fn gdrive_mutations_keep_the_vfs_error_contract() {
        let (driver, _drive) = mock_gdrive_driver().await;
        let root = VfsPath::root();

        assert!(matches!(
            driver.write(&root, Bytes::new()).await,
            Err(VfsError::IsADirectory(_))
        ));
        assert!(matches!(
            driver.mkdir(&root).await,
            Err(VfsError::AlreadyExists(_))
        ));
        assert!(matches!(
            driver.delete(&root).await,
            Err(VfsError::PermissionDenied(_))
        ));

        let error = driver
            .write(
                &VfsPath::parse("/missing/new.txt").unwrap(),
                Bytes::from_static(b"x"),
            )
            .await
            .expect_err("the parent directory is missing");
        assert!(matches!(error, VfsError::NotFound(path) if path == "/missing"));
        let error = driver
            .mkdir(&VfsPath::parse("/a/b/c/c1.txt/inner").unwrap())
            .await
            .expect_err("the parent is a file");
        assert!(matches!(error, VfsError::NotADirectory(_)), "{error:?}");
        let error = driver
            .write(&VfsPath::parse("/a/b/c").unwrap(), Bytes::from_static(b"x"))
            .await
            .expect_err("the path is a folder");
        assert!(matches!(error, VfsError::IsADirectory(_)));
    }

    #[tokio::test]
    async fn gdrive_uploads_keep_binary_media_intact_and_survive_a_token_rejection() {
        let (driver, drive) = mock_gdrive_driver().await;
        driver
            .list(&VfsPath::parse("/a/b/c").unwrap())
            .await
            .unwrap();

        // CR/LF, dashes and NUL bytes must pass through the multipart framing byte for byte.
        let mut media = b"\r\n--\0".to_vec();
        media.extend(vec![0xff; 300_000]);
        let meta = driver
            .write(
                &VfsPath::parse("/a/b/c/binary.bin").unwrap(),
                Bytes::from(media.clone()),
            )
            .await
            .unwrap();
        assert_eq!(meta.size as usize, media.len());
        let (_, stored) = drive.child("id-c", "binary.bin").await.unwrap();
        assert_eq!(stored.content.as_deref(), Some(media.as_slice()));

        // An expired token rejects the first attempt; the retry carries the media again.
        drive.reject_next_upload.store(true, Ordering::SeqCst);
        driver
            .write(
                &VfsPath::parse("/a/b/c/retried.bin").unwrap(),
                Bytes::from_static(b"second try"),
            )
            .await
            .unwrap();
        let (_, stored) = drive.child("id-c", "retried.bin").await.unwrap();
        assert_eq!(stored.content.as_deref(), Some(&b"second try"[..]));
    }

    #[tokio::test]
    async fn gdrive_rewrite_of_a_file_removed_elsewhere_recreates_it() {
        let (driver, drive) = mock_gdrive_driver().await;
        let path = VfsPath::parse("/a/b/c/c1.txt").unwrap();
        driver
            .list(&VfsPath::parse("/a/b/c").unwrap())
            .await
            .unwrap();

        // Another client trashed the file after it was listed and cached here.
        drive.trash_externally("id-c1").await;
        let mark = drive.requests().await.len();
        let meta = driver
            .write(&path, Bytes::from_static(b"again"))
            .await
            .unwrap();
        assert_eq!(meta.size, 5);
        assert_eq!(
            drive.calls_since(mark).await,
            [
                "PATCH /upload/drive/v3/files/id-c1",
                "POST /upload/drive/v3/files",
            ]
        );
        let (id, _) = drive.child("id-c", "c1.txt").await.unwrap();
        assert_ne!(id, "id-c1");
    }

    /// Minimal HTTP proxy: records every request line (and whether it carried credentials),
    /// answers the OAuth token endpoint itself and rejects CONNECT tunnels, which is enough to
    /// prove which traffic is routed through it.
    async fn spawn_mock_proxy() -> (u16, Arc<Mutex<Vec<(String, bool)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock proxy");
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));

        let recorder = Arc::clone(&log);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorder = Arc::clone(&recorder);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let Ok(read) = socket.read(&mut chunk).await else {
                            return;
                        };
                        if read == 0 {
                            return;
                        }
                        head.extend_from_slice(&chunk[..read]);
                        if head.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let request_line = head.lines().next().unwrap_or_default().to_string();
                    let has_credentials =
                        head.to_ascii_lowercase().contains("proxy-authorization:");
                    recorder
                        .lock()
                        .await
                        .push((request_line.clone(), has_credentials));

                    let response = if request_line.starts_with("CONNECT ") {
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 40\r\nConnection: close\r\n\r\n{\"access_token\":\"g-tok\",\"expires_in\":3600}"
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (port, log)
    }

    #[tokio::test]
    async fn gdrive_routes_oauth_and_drive_api_traffic_through_the_bound_proxy() {
        let (proxy_port, proxy_log) = spawn_mock_proxy().await;
        let profile = ProxyProfile {
            id: "gdrive-egress".to_string(),
            name: "GDrive egress".to_string(),
            protocol: x_disk_spec::ProxyProtocol::Http,
            host: "127.0.0.1".to_string(),
            port: proxy_port,
            username: Some("alice".to_string()),
            password: Some(SecretString::new("proxy-pw")),
            no_proxy: None,
            description: None,
            updated_at_ms: 0,
        };
        let cfg = GDriveDriverConfig {
            client_id: "cid".to_string(),
            client_secret: SecretString::new("csecret"),
            refresh_token: SecretString::new("rtoken"),
            root_folder_id: None,
        };
        let driver =
            GDriveDriver::new_with_proxy("gdrive-proxy-test", &cfg, Some(&profile)).unwrap();

        // 1) The OAuth token fetch (hard-coded Google endpoint) is tunnelled through the proxy.
        let error = driver
            .list(&VfsPath::root())
            .await
            .expect_err("the mock proxy rejects CONNECT tunnels");
        assert!(matches!(error, VfsError::Backend(_)), "{error:?}");
        assert_eq!(
            *proxy_log.lock().await,
            vec![(
                "CONNECT oauth2.googleapis.com:443 HTTP/1.1".to_string(),
                true
            )]
        );

        // 2) Drive API traffic issued by the OpenDAL operator uses the very same proxy.
        proxy_log.lock().await.clear();
        *driver.token_manager.cached.write().await = Some(CachedToken {
            access_token: "g-tok".to_string(),
            expires_at: Instant::now() + Duration::from_secs(3600),
        });
        let error = driver
            .list(&VfsPath::root())
            .await
            .expect_err("the mock proxy rejects CONNECT tunnels");
        assert!(matches!(error, VfsError::Backend(_)), "{error:?}");
        // Every request (including the OpenDAL fallback attempt) is tunnelled with credentials.
        let entries = proxy_log.lock().await;
        assert!(!entries.is_empty());
        assert!(
            entries.iter().all(|(line, has_credentials)| line
                == "CONNECT www.googleapis.com:443 HTTP/1.1"
                && *has_credentials),
            "{entries:?}"
        );
    }

    /// `RESUMABLE_CHUNK` as the driver cuts it.
    const CHUNK: usize = 8 * 1024 * 1024;
    const MIB: usize = 1024 * 1024;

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

    /// A body made of `head` at once and of `tail` once `counter` has reached `threshold`:
    /// still unfinished while its first bytes are under way. `arrived` is raised when it moves.
    fn gated(
        head: Bytes,
        tail: Bytes,
        counter: Arc<AtomicUsize>,
        threshold: usize,
        arrived: Arc<Notify>,
    ) -> ByteStream {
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

    async fn session_pieces(drive: &MockDrive) -> Vec<SessionPiece> {
        drive.sessions.chunks.lock().await.clone()
    }

    async fn open_sessions(drive: &MockDrive) -> usize {
        drive.sessions.open.lock().await.len()
    }

    #[tokio::test]
    async fn gdrive_driver_streams_uploads_in_resumable_pieces() {
        let (driver, drive) = mock_gdrive_driver_with(HashMap::new()).await;
        let staged = staging_files();
        run_streaming_conformance(&driver).await;
        assert_eq!(
            open_sessions(&drive).await,
            0,
            "the upload that failed half way was cancelled"
        );

        // A sized body travels piece by piece: Drive holds the first piece while the rest of
        // the body is still held back.
        let size = 2 * CHUNK + 5;
        let payload = pattern(size, 0);
        let piece_at = drive.sessions.received.load(Ordering::SeqCst) + CHUNK;
        let body = gated(
            payload.slice(..CHUNK + 1),
            payload.slice(CHUNK + 1..),
            Arc::clone(&drive.sessions.received),
            piece_at,
            Arc::clone(&drive.sessions.arrived),
        );
        let file = at("/resumable.bin");
        let stored = tokio::time::timeout(
            Duration::from_secs(10),
            driver.write_stream(&file, body, Some(size as u64)),
        )
        .await
        .expect("the first piece must reach Drive before the body ends")
        .unwrap();
        assert_eq!(stored.size, size as u64);
        let received = session_pieces(&drive).await;
        assert!(
            received.ends_with(&[
                (Some(0), CHUNK as u64 - 1, Some(size as u64)),
                (Some(CHUNK as u64), size as u64 - 1, Some(size as u64)),
            ]),
            "{received:?}"
        );
        assert_eq!(
            open_sessions(&drive).await,
            0,
            "a finished upload closes its session"
        );
        assert_eq!(
            driver
                .read_range(&file, ReadRange::slice(CHUNK as u64, 4096))
                .await
                .unwrap(),
            pattern(4096, CHUNK)
        );

        // Rewriting an existing file opens a session of its own and replaces the content.
        let smaller = pattern(MIB + 3, 11);
        driver
            .write_stream(
                &file,
                stream::iter(pieces(&smaller, 256 * 1024)).boxed(),
                Some(smaller.len() as u64),
            )
            .await
            .unwrap();
        assert_eq!(
            session_pieces(&drive).await.last(),
            Some(&(
                Some(0),
                smaller.len() as u64 - 1,
                Some(smaller.len() as u64)
            ))
        );
        assert_eq!(
            driver.read_range(&file, ReadRange::full()).await.unwrap(),
            smaller
        );

        // Without a length the body is parked on disk and streamed back from there.
        driver
            .write_stream(
                &file,
                stream::iter(pieces(&smaller, 64 * 1024)).boxed(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            driver.read_range(&file, ReadRange::full()).await.unwrap(),
            smaller
        );

        // A piece Drive turns away is sent again.
        drive.fail_next_piece.store(true, Ordering::SeqCst);
        let before = session_pieces(&drive).await.len();
        driver
            .write_stream(
                &file,
                stream::iter(pieces(&smaller, 64 * 1024)).boxed(),
                Some(smaller.len() as u64),
            )
            .await
            .unwrap();
        let attempts = session_pieces(&drive).await[before..]
            .iter()
            .filter(|piece| piece.0 == Some(0))
            .count();
        assert!(attempts >= 2, "the piece went out {attempts} times");

        // A body longer than announced is refused and changes nothing.
        let longer = stream::iter(pieces(&smaller, 64 * 1024)).boxed();
        assert!(driver
            .write_stream(&file, longer, Some(MIB as u64))
            .await
            .is_err());
        assert_eq!(
            driver.read_range(&file, ReadRange::full()).await.unwrap(),
            smaller,
            "nothing of the refused body was stored"
        );
        assert_eq!(
            open_sessions(&drive).await,
            0,
            "the refused upload was cancelled"
        );
        assert_staging_removed(staged).await;
    }

    #[tokio::test]
    async fn gdrive_driver_copies_and_moves_inside_drive() {
        // One file stands in for a large one: its first megabyte are real bytes, the rest is
        // a size the mock holds without allocating it.
        let huge = 1 << 30;
        let mut nodes = HashMap::new();
        nodes.insert(
            "id-huge".to_string(),
            MockNode {
                name: "huge.bin".to_string(),
                parent: "root".to_string(),
                content: Some(pattern(MIB, 0).to_vec()),
                modified: None,
                trashed: false,
                bulk: huge - MIB as u64,
            },
        );
        let (driver, drive) = mock_gdrive_driver_with(nodes).await;
        run_copy_move_conformance(&driver).await;

        // A copy is one `files.copy` request and a move one `files.update`: a gigabyte changes
        // place without a single download.
        let (downloads, copies) = (
            drive.media.load(Ordering::SeqCst),
            drive.copies.load(Ordering::SeqCst),
        );
        let copied = driver
            .copy(&at("/huge.bin"), &at("/copy.bin"))
            .await
            .unwrap();
        assert_eq!(copied.size, huge);
        let moved = driver
            .rename(&at("/copy.bin"), &at("/moved.bin"))
            .await
            .unwrap();
        assert_eq!(moved.size, huge);
        assert_eq!(drive.media.load(Ordering::SeqCst), downloads);
        assert_eq!(drive.copies.load(Ordering::SeqCst), copies + 1);
        assert!(matches!(
            driver.stat(&at("/copy.bin")).await,
            Err(VfsError::NotFound(_))
        ));

        assert_eq!(driver.stat(&at("/huge.bin")).await.unwrap().size, huge);
        assert_eq!(
            drive.media.load(Ordering::SeqCst),
            downloads,
            "copying and moving must not read the bytes"
        );
        assert_eq!(
            driver
                .read_range(&at("/moved.bin"), ReadRange::slice(MIB as u64, 4096))
                .await
                .unwrap(),
            Bytes::from(vec![0u8; 4096]),
            "the bulk region moved along as zeros"
        );
        let downloads = drive.media.load(Ordering::SeqCst);
        // Moving a folder takes its children along in the same request.
        driver.mkdir(&at("/from")).await.unwrap();
        driver
            .write(&at("/from/leaf.txt"), Bytes::from_static(b"leaf"))
            .await
            .unwrap();
        driver.mkdir(&at("/to")).await.unwrap();
        driver
            .rename(&at("/from"), &at("/to/renamed"))
            .await
            .unwrap();
        assert_eq!(
            drive.media.load(Ordering::SeqCst),
            downloads,
            "copying and moving must not read the bytes"
        );
        assert_eq!(
            driver
                .read_range(&at("/to/renamed/leaf.txt"), ReadRange::full())
                .await
                .unwrap(),
            Bytes::from_static(b"leaf")
        );
    }

    #[tokio::test]
    async fn gdrive_failures_never_carry_credentials() {
        use crate::test_support::{refused_address, serve};

        const SECRET: &str = "SENTINEL-7f3a";

        // The token endpoint answers; every other call is hung up on.
        let base = serve(Arc::new(|request: &str| {
            if !request.starts_with("POST /token") {
                return None;
            }
            Some(
                serde_json::json!({
                    "access_token": format!("{SECRET}-ACCESS"),
                    "expires_in": 3600
                })
                .to_string(),
            )
        }))
        .await;

        // Every credential is a sentinel, so that one is recognized wherever it shows up.
        let cfg = GDriveDriverConfig {
            client_id: format!("{SECRET}-CLIENT"),
            client_secret: SecretString::new(format!("{SECRET}-SECRET")),
            refresh_token: SecretString::new(format!("{SECRET}-REFRESH")),
            root_folder_id: None,
        };
        let offline = OAuthTokenManager::with_endpoint(&cfg, refused_address().await);
        let mut failures = vec![offline.access_token().await.map(|_| ())];

        let dead = refused_address().await;
        let http = reqwest::Client::new();
        let half_online = GDriveDriver::with_components(
            "gdrive-half-online",
            &cfg,
            format!("{base}/token"),
            dead,
            http.clone(),
            HttpClient::with(MockGoogleFetcher {
                inner: http,
                base: base.clone(),
            }),
        )
        .unwrap();
        let root = VfsPath::parse("/").unwrap();
        let file = VfsPath::parse("/clip.bin").unwrap();
        let mut more = vec![
            half_online.list(&root).await.map(|_| ()),
            half_online.stat(&file).await.map(|_| ()),
            half_online
                .read_range(
                    &file,
                    ReadRange {
                        offset: 0,
                        length: Some(10),
                    },
                )
                .await
                .map(|_| ()),
            half_online
                .write(&file, Bytes::from_static(b"0123456789"))
                .await
                .map(|_| ()),
            half_online
                .mkdir(&VfsPath::parse("/dir").unwrap())
                .await
                .map(|_| ()),
        ];
        failures.append(&mut more);

        let mut texts = Vec::new();
        for failure in failures {
            let error = failure.expect_err("a call against this Drive must fail");
            let text = error.to_string();
            eprintln!("{text}");
            assert!(!text.contains(SECRET), "{text}");
            // OpenDAL describes its own failures itself; the native calls do not name addresses.
            if text.contains("google drive request failed") {
                assert!(!text.contains("127.0.0.1"), "{text}");
            }
            texts.push(text);
        }
        for expected in ["oauth token request failed", "google drive request failed"] {
            assert!(
                texts.iter().any(|text| text.contains(expected)),
                "no failure from {expected}"
            );
        }
    }
}
