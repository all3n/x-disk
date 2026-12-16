use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use bytes::Bytes;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use x_disk_core::{ByteStream, StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsError, VfsResult,
};

use crate::spool::{spool_body, StagingFile};

/// Local filesystem storage driver backed by `tokio::fs` with root-jail boundary checks.
pub struct LocalDriver {
    id: String,
    root_dir: PathBuf,
    readonly: bool,
}

impl LocalDriver {
    /// Creates a `LocalDriver` rooted at `root_dir`, canonicalizing the root directory
    /// to prevent symlink traversal escapes.
    pub fn new(
        id: impl Into<String>,
        root_dir: impl AsRef<Path>,
        readonly: bool,
    ) -> VfsResult<Self> {
        let canonical = std::fs::canonicalize(root_dir.as_ref()).map_err(map_io_err)?;
        if !canonical.is_dir() {
            return Err(VfsError::NotADirectory(canonical.display().to_string()));
        }
        Ok(Self {
            id: id.into(),
            root_dir: canonical,
            readonly,
        })
    }

    async fn resolve_existing(&self, vfs_path: &VfsPath) -> VfsResult<PathBuf> {
        let candidate = self.candidate_path(vfs_path);
        let canonical = fs::canonicalize(&candidate).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                VfsError::NotFound(vfs_path.to_string())
            } else {
                map_io_err(err)
            }
        })?;
        self.ensure_within_root(&canonical, vfs_path)?;
        Ok(canonical)
    }

    async fn resolve_for_create(&self, vfs_path: &VfsPath) -> VfsResult<PathBuf> {
        let parent_vfs = vfs_path
            .parent()
            .ok_or_else(|| VfsError::InvalidPath(vfs_path.to_string()))?;
        let file_name = vfs_path
            .file_name()
            .ok_or_else(|| VfsError::InvalidPath(vfs_path.to_string()))?;
        let parent_real = self.resolve_existing(&parent_vfs).await?;
        if !parent_real.is_dir() {
            return Err(VfsError::NotADirectory(parent_vfs.to_string()));
        }
        let target = parent_real.join(file_name);
        self.ensure_within_root(&target, vfs_path)?;
        if let Ok(meta) = fs::symlink_metadata(&target).await {
            if meta.file_type().is_symlink() {
                return Err(VfsError::PermissionDenied(format!(
                    "refusing to follow symlink at {vfs_path}"
                )));
            }
        }
        Ok(target)
    }

    fn candidate_path(&self, vfs_path: &VfsPath) -> PathBuf {
        let mut path = self.root_dir.clone();
        for seg in vfs_path.segments() {
            path.push(seg);
        }
        path
    }

    fn ensure_within_root(&self, target: &Path, vfs_path: &VfsPath) -> VfsResult<()> {
        if !target.starts_with(&self.root_dir) {
            return Err(VfsError::PermissionDenied(format!(
                "path escapes root directory: {vfs_path}"
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl StorageDriver for LocalDriver {
    fn driver_id(&self) -> &str {
        &self.id
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::Local
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_direct_link: false,
            supports_write: !self.readonly,
            supports_range_read: true,
            case_insensitive: cfg!(target_os = "windows") || cfg!(target_os = "macos"),
            supports_set_mtime: true,
        }
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let real = self.resolve_existing(path).await?;
        let metadata = fs::metadata(&real).await.map_err(map_io_err)?;
        Ok(fs_meta_to_entry(path, &metadata))
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let real = self.resolve_existing(path).await?;
        let vfs_path = path.clone();
        // Walk the whole directory on a single blocking task: awaiting
        // `tokio::fs::DirEntry::metadata` per entry dispatches one blocking-pool job each,
        // which dominates the cost of large directories.
        tokio::task::spawn_blocking(move || list_directory(&real, &vfs_path))
            .await
            .map_err(|err| VfsError::Internal(format!("directory listing task failed: {err}")))?
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        let real = self.resolve_existing(path).await?;
        let metadata = fs::metadata(&real).await.map_err(map_io_err)?;
        if metadata.is_dir() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }

        let total = metadata.len();
        if range.offset > total || (total > 0 && range.offset == total && range.length.is_some()) {
            return Err(VfsError::InvalidRange {
                offset: range.offset,
                size: total,
            });
        }

        let mut file = fs::File::open(&real).await.map_err(map_io_err)?;
        file.seek(SeekFrom::Start(range.offset))
            .await
            .map_err(map_io_err)?;

        let mut buf = Vec::new();
        match range.length {
            Some(len) => {
                let to_read = len.min(total.saturating_sub(range.offset));
                buf.reserve(to_read as usize);
                file.take(to_read)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(map_io_err)?;
            }
            None => {
                file.read_to_end(&mut buf).await.map_err(map_io_err)?;
            }
        }
        Ok(Bytes::from(buf))
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        let target = self.writable_target(path).await?;
        fs::write(&target, &data).await.map_err(map_io_err)?;
        let metadata = fs::metadata(&target).await.map_err(map_io_err)?;
        Ok(fs_meta_to_entry(path, &metadata))
    }

    /// Streams the body into a staging file next to the target and swaps it in at the end, so
    /// memory stays at one chunk and an upload that fails or is cancelled leaves nothing behind.
    async fn write_stream(
        &self,
        path: &VfsPath,
        mut body: ByteStream,
        _size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        let target = self.writable_target(path).await?;
        let staging = StagingFile::beside(&target).await?;
        let mut file = staging.open().await?;
        spool_body(&mut file, &mut body).await?;
        drop(file);
        staging.move_to(&target).await?;
        let metadata = fs::metadata(&target).await.map_err(map_io_err)?;
        Ok(fs_meta_to_entry(path, &metadata))
    }

    /// Copies the file on disk: the bytes never enter this process. The copy grows beside the
    /// target and is swapped in at the end, so replacing a file is one clone and atomic.
    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let target = self.writable_target(to).await?;
        let source = self.resolve_existing(from).await?;
        if fs::metadata(&source).await.map_err(map_io_err)?.is_dir() {
            return Err(VfsError::Unsupported("copying a directory".to_string()));
        }
        let staging = StagingFile::reserved_beside(&target).await?;
        fs::copy(&source, staging.path())
            .await
            .map_err(map_io_err)?;
        staging.move_to(&target).await?;
        let metadata = fs::metadata(&target).await.map_err(map_io_err)?;
        Ok(fs_meta_to_entry(to, &metadata))
    }

    /// Renames on disk, which moves a whole directory with one call.
    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if from == to {
            return self.stat(from).await;
        }
        if from.is_root() {
            return Err(VfsError::PermissionDenied(from.to_string()));
        }
        // Refuses a file landing on a directory, which is the only kind clash left once the
        // caller kept directories from merging.
        let target = self.writable_target(to).await?;
        let source = self.resolve_existing(from).await?;
        let source_meta = fs::metadata(&source).await.map_err(map_io_err)?;
        if let Ok(existing) = fs::metadata(&target).await {
            if existing.is_dir() != source_meta.is_dir() {
                return Err(if existing.is_dir() {
                    VfsError::IsADirectory(to.to_string())
                } else {
                    VfsError::NotADirectory(to.to_string())
                });
            }
        }
        if source_meta.is_dir() && target.starts_with(&source) {
            return Err(VfsError::InvalidPath(format!("{to} is inside {from}")));
        }
        fs::rename(&source, &target).await.map_err(map_io_err)?;
        let metadata = fs::metadata(&target).await.map_err(map_io_err)?;
        Ok(fs_meta_to_entry(to, &metadata))
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }

        let target = self.resolve_for_create(path).await?;
        if fs::try_exists(&target).await.map_err(map_io_err)? {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        fs::create_dir(&target).await.map_err(map_io_err)?;
        let metadata = fs::metadata(&target).await.map_err(map_io_err)?;
        Ok(fs_meta_to_entry(path, &metadata))
    }

    async fn set_mtime(&self, path: &VfsPath, modified_at_ms: i64) -> VfsResult<()> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        let real = self.resolve_existing(path).await?;
        let metadata = fs::metadata(&real).await.map_err(map_io_err)?;
        if metadata.is_dir() {
            // A directory's times are not what carries content; nothing keeps them.
            return Err(VfsError::Unsupported(
                "the local directory keeps modified times of files only".to_string(),
            ));
        }
        let modified = if modified_at_ms >= 0 {
            UNIX_EPOCH + std::time::Duration::from_millis(modified_at_ms as u64)
        } else {
            UNIX_EPOCH
                .checked_sub(std::time::Duration::from_millis(
                    modified_at_ms.unsigned_abs(),
                ))
                .unwrap_or(UNIX_EPOCH)
        };
        let mut open = fs::OpenOptions::new();
        #[cfg(unix)]
        open.read(true);
        #[cfg(not(unix))]
        open.write(true);
        let file = open.open(&real).await.map_err(map_io_err)?;
        file.set_times(tokio::fs::FileTimes::new().set_modified(modified))
            .await
            .map_err(map_io_err)?;
        Ok(())
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }

        let real = self.resolve_existing(path).await?;
        let metadata = fs::metadata(&real).await.map_err(map_io_err)?;
        if metadata.is_dir() {
            fs::remove_dir_all(&real).await.map_err(map_io_err)?;
        } else {
            fs::remove_file(&real).await.map_err(map_io_err)?;
        }
        Ok(())
    }
}

impl LocalDriver {
    /// The path a write to `path` lands at, after the read-only, directory and parent checks.
    async fn writable_target(&self, path: &VfsPath) -> VfsResult<PathBuf> {
        if self.readonly {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        if path.is_root() {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let target = self.resolve_for_create(path).await?;
        if let Ok(existing) = fs::metadata(&target).await {
            if existing.is_dir() {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
        }
        Ok(target)
    }
}

fn list_directory(real: &Path, vfs_path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
    let metadata = std::fs::metadata(real).map_err(map_io_err)?;
    if !metadata.is_dir() {
        return Err(VfsError::NotADirectory(vfs_path.to_string()));
    }

    let mut entries = Vec::new();
    for item in std::fs::read_dir(real).map_err(map_io_err)? {
        let item = item.map_err(map_io_err)?;
        let name = item.file_name().to_string_lossy().to_string();
        let child_vfs = vfs_path.join(&name)?;
        let item_meta = item.metadata().map_err(map_io_err)?;
        entries.push(fs_meta_to_entry(&child_vfs, &item_meta));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

fn fs_meta_to_entry(path: &VfsPath, metadata: &std::fs::Metadata) -> EntryMeta {
    let kind = if metadata.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::File
    };
    let size = if metadata.is_dir() { 0 } else { metadata.len() };
    let modified_at_ms = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64);

    EntryMeta {
        path: path.as_str().to_string(),
        name: path.file_name().unwrap_or("/").to_string(),
        kind,
        size,
        etag: modified_at_ms.map(|ts| format!("{size:x}-{ts:x}")),
        mime_type: None,
        modified_at_ms,
    }
}

fn map_io_err(err: std::io::Error) -> VfsError {
    match err.kind() {
        std::io::ErrorKind::NotFound => VfsError::NotFound(err.to_string()),
        std::io::ErrorKind::AlreadyExists => VfsError::AlreadyExists(err.to_string()),
        std::io::ErrorKind::PermissionDenied => VfsError::PermissionDenied(err.to_string()),
        _ => VfsError::Backend(err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    // 本模块的用例都依赖 Unix 语义（符号链接与权限位），Windows 下没有需要父模块符号的用例。
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn local_driver_rejects_symlink_writes_and_sets_mtime_on_read_only_files() {
        use std::os::unix::fs::PermissionsExt;

        let outer = tempfile::tempdir().unwrap();
        let outside = outer.path().join("outside.txt");
        std::fs::write(&outside, b"untouched").unwrap();

        let root = outer.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();

        let driver = LocalDriver::new("local-test", &root, false).unwrap();
        let err = driver
            .write(
                &VfsPath::parse("/escape").unwrap(),
                Bytes::from_static(b"pwned"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, VfsError::PermissionDenied(_)), "{err}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");

        let ro_file = root.join("ro.txt");
        std::fs::write(&ro_file, b"readonly").unwrap();
        std::fs::set_permissions(&ro_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        let vfs_ro = VfsPath::parse("/ro.txt").unwrap();
        driver.set_mtime(&vfs_ro, 1_700_000_000_000).await.unwrap();
        assert_eq!(
            driver.stat(&vfs_ro).await.unwrap().modified_at_ms,
            Some(1_700_000_000_000)
        );
    }
}
