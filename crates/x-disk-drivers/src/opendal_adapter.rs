use std::future::ready;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use futures::TryStreamExt;
use opendal::{EntryMode, ErrorKind, Metadata, Operator, Scheme};
use x_disk_core::{ByteStream, StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsError, VfsResult,
};

const DEFAULT_PRESIGN_TTL: Duration = Duration::from_secs(900);
/// How many files a listing stats at once when the service omits sizes.
const SIZE_STAT_CONCURRENCY: usize = 8;
/// Size of the parts of a streamed upload. One part is buffered at a time, whatever the size
/// of the object, and a few more are in flight.
const WRITE_CHUNK: usize = 16 * 1024 * 1024;
/// How many parts of a streamed upload are sent at once.
const WRITE_CONCURRENCY: usize = 4;

/// Whether a service reports file sizes in its listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListedSizes {
    /// Listings carry the sizes, as S3's do.
    Provided,
    /// Listings only name the entries, so every file needs a `stat` for its size (Memory,
    /// Google Drive).
    Resolved,
}

/// `OpenDAL` leaves the size of a listed file at zero unless the service's lister fills it
/// in, and there is no way to tell that apart from an empty file afterwards.
fn listed_sizes_of(scheme: Scheme) -> ListedSizes {
    match scheme {
        Scheme::S3 => ListedSizes::Provided,
        _ => ListedSizes::Resolved,
    }
}

/// Generic adapter bridging Apache OpenDAL [`Operator`] instances into `x-disk`'s [`StorageDriver`].
pub struct OpenDalDriver {
    id: String,
    kind: DriverKind,
    op: Operator,
    capabilities: DriverCapabilities,
    presign_ttl: Duration,
    listed_sizes: ListedSizes,
}

impl OpenDalDriver {
    /// Wraps an existing OpenDAL [`Operator`] with explicit driver identity and capabilities.
    pub fn new(
        id: impl Into<String>,
        kind: DriverKind,
        op: Operator,
        capabilities: DriverCapabilities,
    ) -> Self {
        let listed_sizes = listed_sizes_of(op.info().scheme());
        Self {
            id: id.into(),
            kind,
            op,
            capabilities,
            presign_ttl: DEFAULT_PRESIGN_TTL,
            listed_sizes,
        }
    }

    /// Creates an OpenDAL in-memory driver instance (useful for conformance and smoke testing).
    pub fn from_memory(id: impl Into<String>) -> VfsResult<Self> {
        let op = Operator::new(opendal::services::Memory::default())
            .map_err(map_opendal_err)?
            .finish();
        Ok(Self::new(
            id,
            DriverKind::Memory,
            op,
            DriverCapabilities {
                supports_direct_link: false,
                supports_write: true,
                supports_range_read: true,
                case_insensitive: false,
                supports_set_mtime: false,
            },
        ))
    }

    async fn stat_raw(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if path.is_root() {
            return Ok(EntryMeta {
                path: "/".to_string(),
                name: "/".to_string(),
                kind: EntryKind::Directory,
                size: 0,
                etag: None,
                mime_type: None,
                modified_at_ms: None,
            });
        }

        let rel = to_rel_file(path);
        match self.op.stat(&rel).await {
            Ok(meta) => Ok(metadata_to_entry(path, &meta)),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let rel_dir = to_rel_dir(path);
                let meta = self.op.stat(&rel_dir).await.map_err(map_opendal_err)?;
                Ok(metadata_to_entry(path, &meta))
            }
            Err(err) => Err(map_opendal_err(err)),
        }
    }

    /// Checks that a write may store a file at `path`: the driver is writable, `path` is not
    /// the root, its parent is a directory and nothing folder-like sits at `path`.
    async fn ensure_writable(&self, path: &VfsPath) -> VfsResult<()> {
        if !self.capabilities.supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        self.ensure_parent_exists(path).await?;
        if let Ok(existing) = self.stat_raw(path).await {
            if existing.kind == EntryKind::Directory {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
        }
        Ok(())
    }

    /// Streams `body` through an OpenDAL writer. An upload that ends within `limit` bytes goes
    /// out as one request, like a buffered write; anything larger becomes a multipart upload
    /// the service assembles, so no more than a part is ever held.
    async fn write_streamed(
        &self,
        path: &VfsPath,
        body: &mut ByteStream,
        limit: usize,
    ) -> VfsResult<EntryMeta> {
        let mut buffered = Vec::new();
        let mut ended = false;
        while buffered.len() < limit {
            match body.next().await {
                Some(chunk) => buffered.extend_from_slice(&chunk?),
                None => {
                    ended = true;
                    break;
                }
            }
        }
        let rel = to_rel_file(path);
        if ended {
            self.op
                .write(&rel, Bytes::from(buffered))
                .await
                .map_err(map_opendal_err)?;
            return self.stat_raw(path).await;
        }

        let mut writer = self
            .op
            .writer_with(&rel)
            .chunk(limit)
            .concurrent(WRITE_CONCURRENCY)
            .await
            .map_err(map_opendal_err)?;
        let sent: VfsResult<()> = async {
            writer
                .write(Bytes::from(buffered))
                .await
                .map_err(map_opendal_err)?;
            while let Some(chunk) = body.next().await {
                writer.write(chunk?).await.map_err(map_opendal_err)?;
            }
            Ok(())
        }
        .await;
        // A multipart upload only exists once it is completed; anything else is abandoned.
        match sent {
            Ok(()) => writer.close().await.map_err(map_opendal_err),
            Err(err) => {
                let _ = writer.abort().await;
                Err(err)
            }
        }?;
        self.stat_raw(path).await
    }

    /// Replaces every listed file's metadata with what `stat` reports, for services whose
    /// listings carry no sizes. An entry removed in between is left out rather than reported
    /// with a made-up size.
    async fn stat_listed_sizes(&self, entries: Vec<EntryMeta>) -> VfsResult<Vec<EntryMeta>> {
        stream::iter(entries)
            .map(|entry| async move {
                if entry.kind == EntryKind::Directory {
                    return Ok(Some(entry));
                }
                let path = VfsPath::parse(&entry.path)?;
                match self.stat_raw(&path).await {
                    Ok(stated) => Ok(Some(stated)),
                    // Removed between the listing and the stat.
                    Err(VfsError::NotFound(_)) => Ok(None),
                    Err(err) => Err(err),
                }
            })
            .buffered(SIZE_STAT_CONCURRENCY)
            .filter_map(|outcome| ready(outcome.transpose()))
            .try_collect()
            .await
    }

    async fn ensure_parent_exists(&self, path: &VfsPath) -> VfsResult<()> {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        if parent.is_root() {
            return Ok(());
        }
        let parent_meta = self.stat_raw(&parent).await?;
        if parent_meta.kind != EntryKind::Directory {
            return Err(VfsError::NotADirectory(parent.to_string()));
        }
        Ok(())
    }
}

#[async_trait]
impl StorageDriver for OpenDalDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        self.kind
    }

    fn capabilities(&self) -> DriverCapabilities {
        self.capabilities
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.stat_raw(path).await
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let rel_dir = to_rel_dir(path);
        let raw_entries = self.op.list(&rel_dir).await.map_err(map_opendal_err)?;

        let mut entries = Vec::with_capacity(raw_entries.len());
        let mut saw_directory_itself = path.is_root();
        for entry in raw_entries {
            let trimmed = entry.path().trim_matches('/');
            let normalized = if trimmed.is_empty() {
                VfsPath::root()
            } else {
                VfsPath::parse(&format!("/{trimmed}"))?
            };
            // OpenDAL may return the queried directory itself as an entry.
            if normalized == *path {
                saw_directory_itself = true;
                continue;
            }
            entries.push(metadata_to_entry(&normalized, entry.metadata()));
        }

        // Returned children prove `path` is a directory, so the stat round trip is only
        // needed to tell an empty directory apart from a file or a missing path.
        if entries.is_empty() && !saw_directory_itself {
            let target_meta = self.stat_raw(path).await?;
            if target_meta.kind != EntryKind::Directory {
                return Err(VfsError::NotADirectory(path.to_string()));
            }
        }

        let mut entries = if self.listed_sizes == ListedSizes::Resolved {
            self.stat_listed_sizes(entries).await?
        } else {
            entries
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let meta = self.stat_raw(path).await?;
        if meta.kind == EntryKind::Directory {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        let total = meta.size;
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
        let rel = to_rel_file(path);
        let buf = self
            .op
            .read_with(&rel)
            .range(range.offset..end)
            .await
            .map_err(map_opendal_err)?;
        Ok(buf.to_bytes())
    }

    async fn direct_link(&self, path: &VfsPath) -> VfsResult<Option<String>> {
        if !self.capabilities.supports_direct_link || !self.op.info().full_capability().presign_read
        {
            return Ok(None);
        }
        let rel = to_rel_file(path);
        let req = self
            .op
            .presign_read(&rel, self.presign_ttl)
            .await
            .map_err(map_opendal_err)?;
        Ok(Some(req.uri().to_string()))
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        self.ensure_writable(path).await?;
        let rel = to_rel_file(path);
        self.op.write(&rel, data).await.map_err(map_opendal_err)?;
        self.stat_raw(path).await
    }

    async fn write_stream(
        &self,
        path: &VfsPath,
        mut body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        self.ensure_writable(path).await?;
        let limit = match size_hint {
            // An announced length no larger than a part is held back for a single request.
            Some(total) if total as usize <= WRITE_CHUNK => usize::max(total as usize, 1),
            _ => WRITE_CHUNK,
        };
        self.write_streamed(path, &mut body, limit).await
    }

    /// `CopyObject` on S3-like services: the bytes stay inside the storage.
    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let source = self.stat_raw(from).await?;
        if source.kind == EntryKind::Directory {
            // Directories are walked and copied file by file by the VFS.
            return Err(VfsError::Unsupported("copying a directory".to_string()));
        }
        self.ensure_writable(to).await?;
        if from == to {
            return Ok(source);
        }
        self.op
            .copy(&to_rel_file(from), &to_rel_file(to))
            .await
            .map_err(map_opendal_err)?;
        self.stat_raw(to).await
    }

    /// Moves one object inside the storage: a native rename where the service has one, a
    /// server-side copy followed by a delete otherwise (S3).
    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if from.is_root() {
            return Err(VfsError::PermissionDenied(from.to_string()));
        }
        let source = self.stat_raw(from).await?;
        if source.kind == EntryKind::Directory {
            // A "directory" is a prefix here: its objects move one at a time under the VFS.
            return Err(VfsError::Unsupported("moving a directory".to_string()));
        }
        self.ensure_writable(to).await?;
        if from == to {
            return Ok(source);
        }
        let (from_rel, to_rel) = (to_rel_file(from), to_rel_file(to));
        let capability = self.op.info().full_capability();
        if capability.rename {
            self.op
                .rename(&from_rel, &to_rel)
                .await
                .map_err(map_opendal_err)?;
        } else if capability.copy && capability.delete {
            // Object stores have no rename: the storage copies, then drops the source.
            self.op
                .copy(&from_rel, &to_rel)
                .await
                .map_err(map_opendal_err)?;
            self.op.delete(&from_rel).await.map_err(map_opendal_err)?;
        } else {
            return Err(VfsError::Unsupported("server-side rename".to_string()));
        }
        self.stat_raw(to).await
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if !self.capabilities.supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        if self.stat_raw(path).await.is_ok() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        self.ensure_parent_exists(path).await?;

        let rel_dir = to_rel_dir(path);
        self.op
            .create_dir(&rel_dir)
            .await
            .map_err(map_opendal_err)?;
        self.stat_raw(path).await
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        self.delete_entry(path).await.map(|_| ())
    }
}

impl OpenDalDriver {
    /// Deletes `path` and reports the kind of the removed entry so callers can drop cached
    /// descendants when a directory was removed recursively.
    pub(crate) async fn delete_entry(&self, path: &VfsPath) -> VfsResult<EntryKind> {
        if !self.capabilities.supports_write {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }

        let meta = self.stat_raw(path).await?;
        if meta.kind == EntryKind::Directory {
            let rel_dir = to_rel_dir(path);
            self.op
                .remove_all(&rel_dir)
                .await
                .map_err(map_opendal_err)?;
        } else {
            let rel = to_rel_file(path);
            self.op.delete(&rel).await.map_err(map_opendal_err)?;
        }
        Ok(meta.kind)
    }
}

fn to_rel_file(path: &VfsPath) -> String {
    path.as_str().trim_start_matches('/').to_string()
}

fn to_rel_dir(path: &VfsPath) -> String {
    if path.is_root() {
        String::new()
    } else {
        format!("{}/", path.as_str().trim_start_matches('/'))
    }
}

fn metadata_to_entry(path: &VfsPath, meta: &Metadata) -> EntryMeta {
    let kind = match meta.mode() {
        EntryMode::DIR => EntryKind::Directory,
        _ => EntryKind::File,
    };
    let size = if kind == EntryKind::Directory {
        0
    } else {
        meta.content_length()
    };
    EntryMeta {
        path: path.as_str().to_string(),
        name: path.file_name().unwrap_or("/").to_string(),
        kind,
        size,
        etag: meta.etag().map(ToString::to_string),
        mime_type: meta.content_type().map(ToString::to_string),
        modified_at_ms: meta.last_modified().map(|ts| ts.timestamp_millis()),
    }
}

pub(crate) fn map_opendal_err(err: opendal::Error) -> VfsError {
    let msg = err.to_string();
    match err.kind() {
        ErrorKind::NotFound => VfsError::NotFound(msg),
        ErrorKind::AlreadyExists => VfsError::AlreadyExists(msg),
        ErrorKind::IsADirectory => VfsError::IsADirectory(msg),
        ErrorKind::NotADirectory => VfsError::NotADirectory(msg),
        ErrorKind::PermissionDenied => VfsError::PermissionDenied(msg),
        ErrorKind::RateLimited => VfsError::RateLimited {
            retry_after_secs: None,
        },
        ErrorKind::Unsupported => VfsError::Unsupported(msg),
        ErrorKind::ConfigInvalid => VfsError::InvalidPath(msg),
        _ => VfsError::Backend(msg),
    }
}

#[cfg(all(test, feature = "s3"))]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::extract::{Query, Request, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::{any, get};
    use axum::Router;
    use http::{header, HeaderValue, Response};
    use opendal::raw::HttpClient;
    use opendal::services::S3;
    use opendal::Operator;

    use super::*;

    /// Forwards every request untouched while recording `METHOD path?query`.
    #[derive(Clone)]
    struct RecordingFetcher {
        inner: reqwest::Client,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl opendal::raw::HttpFetch for RecordingFetcher {
        async fn fetch(
            &self,
            req: http::Request<opendal::Buffer>,
        ) -> opendal::Result<http::Response<opendal::raw::HttpBody>> {
            let method = req.method().clone();
            let target = req
                .uri()
                .path_and_query()
                .map(|value| value.as_str().to_string())
                .unwrap_or_default();
            self.log.lock().unwrap().push(format!("{method} {target}"));
            self.inner.fetch(req).await
        }
    }

    #[derive(Default, Clone)]
    struct MockBucket {
        keys: Arc<Mutex<Vec<(String, u64)>>>,
    }

    async fn list_objects(
        State(bucket): State<MockBucket>,
        Query(q): Query<HashMap<String, String>>,
    ) -> impl IntoResponse {
        let prefix = q.get("prefix").cloned().unwrap_or_default();
        let delimiter = q.contains_key("delimiter");
        let keys = bucket.keys.lock().unwrap().clone();

        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><Name>bucket</Name><IsTruncated>false</IsTruncated>"#,
        );
        let mut prefixes: Vec<String> = Vec::new();
        for (key, size) in keys {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            if delimiter && rest.contains('/') {
                let head = format!("{prefix}{}/", rest.split('/').next().unwrap_or_default());
                if !prefixes.contains(&head) {
                    prefixes.push(head);
                }
                continue;
            }
            xml.push_str(&format!(
                "<Contents><Key>{key}</Key><Size>{size}</Size><ETag>&quot;etag&quot;</ETag>\
                 <LastModified>2023-11-14T22:10:00.000Z</LastModified></Contents>"
            ));
        }
        for item in prefixes {
            xml.push_str(&format!(
                "<CommonPrefixes><Prefix>{item}</Prefix></CommonPrefixes>"
            ));
        }
        xml.push_str("</ListBucketResult>");
        ([(header::CONTENT_TYPE, "application/xml")], xml)
    }

    async fn head_object(State(bucket): State<MockBucket>, request: Request) -> impl IntoResponse {
        let key = request.uri().path().trim_start_matches("/bucket/");
        let found = bucket
            .keys
            .lock()
            .unwrap()
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, size)| *size);
        match found {
            Some(size) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, size)
                .header(header::ETAG, HeaderValue::from_static("\"etag\""))
                .header(
                    header::LAST_MODIFIED,
                    HeaderValue::from_static("Tue, 14 Nov 2023 22:10:00 GMT"),
                )
                .body(Body::empty())
                .unwrap(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn mock_s3_driver(keys: &[(&str, u64)]) -> (OpenDalDriver, Arc<Mutex<Vec<String>>>) {
        let bucket = MockBucket {
            keys: Arc::new(Mutex::new(
                keys.iter().map(|(k, s)| ((*k).to_string(), *s)).collect(),
            )),
        };
        let app = Router::new()
            .route("/bucket", get(list_objects))
            .route("/bucket/{*key}", any(head_object))
            .with_state(bucket);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let log = Arc::new(Mutex::new(Vec::new()));
        let endpoint = format!("http://{addr}");
        let builder = S3::default()
            .endpoint(&endpoint)
            .bucket("bucket")
            .region("auto")
            .access_key_id("test-ak")
            .secret_access_key("test-sk");
        let op = Operator::new(builder)
            .map_err(map_opendal_err)
            .unwrap()
            .finish();
        op.update_http_client(|_| {
            HttpClient::with(RecordingFetcher {
                inner: reqwest::Client::new(),
                log: Arc::clone(&log),
            })
        });
        (
            OpenDalDriver::new(
                "s3-test",
                DriverKind::S3,
                op,
                DriverCapabilities {
                    supports_direct_link: false,
                    supports_write: true,
                    supports_range_read: true,
                    case_insensitive: false,
                    supports_set_mtime: false,
                },
            ),
            log,
        )
    }

    fn names(entries: &[EntryMeta]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    #[tokio::test]
    async fn s3_directory_listing_costs_a_single_list_request() {
        let (driver, log) = mock_s3_driver(&[
            ("docs/a.txt", 11),
            ("docs/b/c.txt", 22),
            ("photos/p.jpg", 33),
        ])
        .await;

        // Marker-less prefixes are directories: one LIST, no HEAD probes.
        let docs = VfsPath::parse("/docs").unwrap();
        let entries = driver.list(&docs).await.unwrap();
        assert_eq!(names(&entries), vec!["a.txt", "b"]);
        assert_eq!(
            log.lock().unwrap().len(),
            1,
            "no HEAD probes for a non-empty prefix"
        );
        assert!(log.lock().unwrap()[0].starts_with("GET /bucket?"));

        log.lock().unwrap().clear();
        let nested = driver
            .list(&VfsPath::parse("/docs/b").unwrap())
            .await
            .unwrap();
        assert_eq!(names(&nested), vec!["c.txt"]);
        assert_eq!(log.lock().unwrap().len(), 1);

        log.lock().unwrap().clear();
        let root = driver.list(&VfsPath::root()).await.unwrap();
        assert_eq!(names(&root), vec!["docs", "photos"]);
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn s3_listing_keeps_error_semantics_for_files_and_missing_paths() {
        let (driver, _log) = mock_s3_driver(&[("docs/a.txt", 11), ("docs/b/c.txt", 22)]).await;

        let error = driver
            .list(&VfsPath::parse("/docs/a.txt").unwrap())
            .await
            .expect_err("listing a file must fail");
        assert!(matches!(error, VfsError::NotADirectory(_)));

        let error = driver
            .list(&VfsPath::parse("/missing").unwrap())
            .await
            .expect_err("listing a missing path must fail");
        assert!(matches!(error, VfsError::NotFound(_)));
    }
}
