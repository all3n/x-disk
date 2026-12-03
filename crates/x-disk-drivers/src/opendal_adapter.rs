use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use opendal::{EntryMode, ErrorKind, Metadata, Operator};
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsError, VfsResult,
};

const DEFAULT_PRESIGN_TTL: Duration = Duration::from_secs(900);

/// Generic adapter bridging Apache OpenDAL [`Operator`] instances into `x-disk`'s [`StorageDriver`].
pub struct OpenDalDriver {
    id: String,
    kind: DriverKind,
    op: Operator,
    capabilities: DriverCapabilities,
    presign_ttl: Duration,
}

impl OpenDalDriver {
    /// Wraps an existing OpenDAL [`Operator`] with explicit driver identity and capabilities.
    pub fn new(
        id: impl Into<String>,
        kind: DriverKind,
        op: Operator,
        capabilities: DriverCapabilities,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            op,
            capabilities,
            presign_ttl: DEFAULT_PRESIGN_TTL,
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
        let target_meta = self.stat_raw(path).await?;
        if target_meta.kind != EntryKind::Directory {
            return Err(VfsError::NotADirectory(path.to_string()));
        }

        let rel_dir = to_rel_dir(path);
        let raw_entries = self.op.list(&rel_dir).await.map_err(map_opendal_err)?;
        let mut entries = Vec::new();
        for entry in raw_entries {
            let trimmed = entry.path().trim_matches('/');
            let normalized = if trimmed.is_empty() {
                VfsPath::root()
            } else {
                VfsPath::parse(&format!("/{trimmed}"))?
            };
            // OpenDAL may return the queried directory itself as an entry.
            if normalized == *path {
                continue;
            }
            entries.push(metadata_to_entry(&normalized, entry.metadata()));
        }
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

        let rel = to_rel_file(path);
        self.op.write(&rel, data).await.map_err(map_opendal_err)?;
        self.stat_raw(path).await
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
        Ok(())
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
