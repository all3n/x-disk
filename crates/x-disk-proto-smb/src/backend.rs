//! The namespace of a [`VfsService`] as an SMB share shows it: `smb-server`'s [`ShareBackend`]
//! and the handles it hands out (`vfs-semantics.md`, section 13).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use async_trait::async_trait;
use bytes::Bytes;
use smb_server::{
    BackendCapabilities, DirEntry, FileInfo, FileTimes, Handle, OpenAction, OpenIntent,
    OpenOptions, ShareBackend, SmbError, SmbPath, SmbResult,
};
use tokio::sync::Mutex as Locked;
use tracing::warn;
use x_disk_cache::{Staged, Staging, NO_ROOM};
use x_disk_core::{VfsPath, VfsService};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, VfsError};

#[cfg(test)]
#[path = "backend_tests.rs"]
mod tests;

/// The namespace of a `VfsService` as one SMB share: the share root is the VFS root, and every
/// mount is a directory in it.
pub struct VfsShare(Arc<Namespace>);

/// What the share and its handles share.
struct Namespace {
    vfs: Arc<VfsService>,
    /// Where the files the clients write are staged, shared with every gateway of the process.
    staging: Arc<Staging>,
    /// The name the clients see the share root under.
    root_name: String,
    read_only: bool,
    /// What the clients hold open, for it to follow a rename.
    opened: Mutex<Vec<Weak<Opened>>>,
}

/// What a handle keeps about its file, shared with the share so that a rename moves it.
struct Opened {
    /// Where the file lives now; it follows a rename.
    path: Mutex<VfsPath>,
    /// The staged copy of the file, taken at the first write.
    staged: Locked<Option<Arc<Staged>>>,
}

/// A file the clients hold open.
struct File {
    share: Arc<Namespace>,
    opened: Arc<Opened>,
    /// The file is to go when its last open ends: what is staged for it is not worth uploading.
    delete_on_close: bool,
}

/// A directory the clients hold open.
struct Directory {
    share: Arc<Namespace>,
    opened: Arc<Opened>,
}

/// The file macOS Finder keeps a file's metadata in (`.DS_Store`, `._*`). It is answered here
/// and never reaches the VFS (`vfs-semantics.md`, sections 4 and 13).
struct Noise {
    name: String,
}

impl VfsShare {
    /// The share over `vfs`, staging what the clients write in `staging`; its root is named
    /// `root_name`, and it lets nobody change anything when `read_only` is set.
    pub fn new(
        vfs: Arc<VfsService>,
        staging: Arc<Staging>,
        root_name: &str,
        read_only: bool,
    ) -> Self {
        Self(Arc::new(Namespace {
            vfs,
            staging,
            root_name: root_name.to_owned(),
            read_only,
            opened: Mutex::new(Vec::new()),
        }))
    }
}

impl Namespace {
    /// The VFS path a client's path names: the share root is the VFS root.
    fn vfs_path(path: &SmbPath) -> SmbResult<VfsPath> {
        let mut target = VfsPath::root();
        for component in path.components() {
            target = target.join(component).map_err(|_| SmbError::NameInvalid)?;
        }
        Ok(target)
    }

    /// What is at `path`: `None` when only its last name is missing.
    ///
    /// # Errors
    ///
    /// `NotADirectory` when something on the way is a file, and `PathNotFound` when a directory
    /// is missing, which clients tell from a missing last name.
    async fn at(&self, path: &VfsPath) -> SmbResult<Option<EntryMeta>> {
        let missing = match self.vfs.stat(path).await {
            Ok(meta) => return Ok(Some(meta)),
            Err(err) => err,
        };
        // Nothing is there. Whether only the last name is missing is a question for what
        // should hold it.
        let parent = path.parent().ok_or(SmbError::PathNotFound)?;
        match self.vfs.stat(&parent).await {
            // The drive may answer a path under a file with its own words for it.
            Ok(meta) if meta.kind != EntryKind::Directory => Err(SmbError::NotADirectory),
            Ok(_) if matches!(missing, VfsError::NotFound(_)) => Ok(None),
            Ok(_) => Err(failed(path, missing)),
            Err(VfsError::NotFound(_)) => Err(SmbError::PathNotFound),
            Err(err) => Err(failed(path, err)),
        }
    }

    /// Notes a handle open at `path`, for it to follow a rename of the file.
    fn opening(&self, path: VfsPath) -> Arc<Opened> {
        let opened = Arc::new(Opened {
            path: Mutex::new(path),
            staged: Locked::new(None),
        });
        let mut list = lock(&self.opened);
        if list.len() >= 256 {
            list.retain(|held| held.strong_count() > 0);
        }
        list.push(Arc::downgrade(&opened));
        opened
    }

    /// Everything held open below `from` is below `to` now.
    fn followed(&self, from: &VfsPath, to: &VfsPath) {
        let mut opened = lock(&self.opened);
        opened.retain(|held| held.strong_count() > 0);
        for held in opened.iter().filter_map(Weak::upgrade) {
            let rest = held.path().strip_prefix(from);
            if let Some(Ok(moved)) = rest.map(|rest| to.join(rest.as_str())) {
                *lock(&held.path) = moved;
            }
        }
    }

    /// The entries of `dir` that answer to `pattern`, each as SMB tells it.
    async fn entries_under(
        &self,
        dir: &VfsPath,
        pattern: Option<&str>,
    ) -> SmbResult<Vec<DirEntry>> {
        let listed = self.vfs.list(dir).await.map_err(|err| failed(dir, err))?;
        let mut entries = Vec::new();
        for meta in listed
            .iter()
            .filter(|meta| !is_noise(&meta.name) && matches(pattern, &meta.name))
        {
            let path = dir.join(&meta.name).map_err(|_| SmbError::NameInvalid)?;
            entries.push(DirEntry {
                info: info_of(&self.root_name, &path, Ok(meta.clone()))?,
            });
        }
        Ok(entries)
    }

    async fn open(
        self: &Arc<Self>,
        path: &SmbPath,
        opts: OpenOptions,
    ) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        let target = Self::vfs_path(path)?;
        if target.is_os_metadata_noise() {
            if opts.directory {
                return Err(SmbError::NotFound);
            }
            let name = target.file_name().unwrap_or_default().to_owned();
            return Ok((
                Box::new(Noise { name }),
                match opts.intent {
                    OpenIntent::Create => OpenAction::Created,
                    OpenIntent::Truncate | OpenIntent::OverwriteOrCreate => OpenAction::Overwritten,
                    _ => OpenAction::Opened,
                },
            ));
        }
        let existing = self.at(&target).await?;
        if opts.directory {
            let action = match existing {
                Some(meta) => {
                    if meta.kind != EntryKind::Directory {
                        return Err(SmbError::NotADirectory);
                    }
                    // A directory that is there is not made again, and never emptied.
                    if opts.intent == OpenIntent::Create {
                        return Err(SmbError::Exists);
                    }
                    if opts.intent == OpenIntent::Truncate {
                        return Err(SmbError::AccessDenied);
                    }
                    OpenAction::Opened
                }
                None => match opts.intent {
                    OpenIntent::Open | OpenIntent::Truncate => return Err(SmbError::NotFound),
                    _ => {
                        self.vfs
                            .mkdir(&target)
                            .await
                            .map_err(|err| failed(&target, err))?;
                        OpenAction::Created
                    }
                },
            };
            let opened = self.opening(target);
            return Ok((
                Box::new(Directory {
                    share: Arc::clone(self),
                    opened,
                }),
                action,
            ));
        }
        // A directory does not open as a file, whichever disposition asks.
        if existing
            .as_ref()
            .is_some_and(|meta| meta.kind == EntryKind::Directory)
        {
            return Err(SmbError::IsDirectory);
        }
        let absent = existing.is_none();
        let action = match opts.intent {
            OpenIntent::Open if absent => return Err(SmbError::NotFound),
            OpenIntent::Create if !absent => return Err(SmbError::Exists),
            OpenIntent::Truncate if absent => return Err(SmbError::NotFound),
            OpenIntent::Open => OpenAction::Opened,
            OpenIntent::Create => OpenAction::Created,
            OpenIntent::Truncate => OpenAction::Overwritten,
            OpenIntent::OpenOrCreate if absent => OpenAction::Created,
            OpenIntent::OpenOrCreate => OpenAction::Opened,
            OpenIntent::OverwriteOrCreate if absent => OpenAction::Created,
            OpenIntent::OverwriteOrCreate => OpenAction::Overwritten,
            // The enum may grow: an intent this gateway does not know is refused.
            _ => return Err(SmbError::NotSupported),
        };
        // A file that is made or overwritten exists on the drive at once, as it would on a disk.
        let emptied = action != OpenAction::Opened;
        if emptied || opts.write {
            // A drive that cannot be changed at all says so here, before a client has written
            // a file it could never save.
            match self.vfs.accepts_writes(&target) {
                Ok(true) => {}
                Ok(false) => return Err(SmbError::AccessDenied),
                Err(err) => return Err(failed(&target, err)),
            }
        }
        if emptied {
            // A staged copy the file has is cut to zero with it, so that whoever writes through
            // another handle goes on writing the emptied file, as on a disk.
            if self.staging.staged_size(&target).is_some() {
                let staged = self
                    .staging
                    .open_write(&target, true)
                    .await
                    .map_err(|err| failed(&target, err))?;
                staged
                    .upload(&self.vfs)
                    .await
                    .map_err(|err| failed(&target, err))?;
            } else {
                self.vfs
                    .write(&target, Bytes::new())
                    .await
                    .map_err(|err| failed(&target, err))?;
            }
        }
        let opened = self.opening(target);
        Ok((
            Box::new(File {
                share: Arc::clone(self),
                opened,
                delete_on_close: opts.delete_on_close,
            }),
            action,
        ))
    }

    async fn unlink(&self, path: &SmbPath) -> SmbResult<()> {
        let target = Self::vfs_path(path)?;
        if target.is_os_metadata_noise() {
            return Ok(());
        }
        if target.is_root() {
            return Err(SmbError::AccessDenied);
        }
        match self.vfs.stat(&target).await {
            // A directory goes only when it holds nothing; a file staged in it that is not on
            // the drive yet counts.
            Ok(meta) if meta.kind == EntryKind::Directory => {
                let children = self
                    .vfs
                    .list(&target)
                    .await
                    .map_err(|err| failed(&target, err))?;
                if children.iter().any(|child| !is_noise(&child.name)) {
                    return Err(SmbError::NotEmpty);
                }
            }
            Ok(_) => {}
            // One the drive never had is on the VFS all the same, as what a gateway staged.
            Err(VfsError::NotFound(_)) => {}
            Err(err) => return Err(failed(&target, err)),
        }
        // The VFS stops what is staged for the file and waits for the uploads in flight, so
        // that nothing brings it back (section 12).
        self.vfs
            .delete(&target)
            .await
            .map_err(|err| failed(&target, err))
    }

    async fn renamed(
        &self,
        from: &SmbPath,
        to: &SmbPath,
        replace_if_exists: bool,
    ) -> SmbResult<()> {
        let (source, target) = (Self::vfs_path(from)?, Self::vfs_path(to)?);
        if source.is_os_metadata_noise() || target.is_os_metadata_noise() {
            return Ok(());
        }
        if source.is_root() || target.is_root() {
            return Err(SmbError::AccessDenied);
        }
        if source == target {
            return Ok(());
        }
        if let Some(meta) = self.at(&target).await? {
            if !replace_if_exists {
                return Err(SmbError::Exists);
            }
            // A directory is never replaced (MS-FSA 2.1.5.15.12).
            if meta.kind == EntryKind::Directory {
                return Err(SmbError::AccessDenied);
            }
        }
        // The VFS uploads what is staged at the source first, stops what is staged at the
        // target, and lets what is staged follow the file (section 12).
        self.vfs
            .rename(&source, &target)
            .await
            .map(|_| ())
            .map_err(|err| failed(&source, err))?;
        self.followed(&source, &target);
        Ok(())
    }

    fn capabilities(&self) -> BackendCapabilities {
        let mut capabilities = BackendCapabilities::default();
        capabilities.is_read_only = self.read_only;
        // The share spans every mount, so it tells names apart as the pickiest of them does;
        // each drive resolves the names it gets its own way (section 4).
        let mounts = self.vfs.mounts();
        capabilities.case_sensitive = mounts.is_empty()
            || mounts
                .iter()
                .any(|mount| !mount.capabilities.case_insensitive);
        capabilities
    }
}

#[async_trait]
impl ShareBackend for VfsShare {
    async fn open(
        &self,
        path: &SmbPath,
        opts: OpenOptions,
    ) -> SmbResult<(Box<dyn Handle>, OpenAction)> {
        self.0.open(path, opts).await
    }

    async fn unlink(&self, path: &SmbPath) -> SmbResult<()> {
        self.0.unlink(path).await
    }

    async fn rename(&self, from: &SmbPath, to: &SmbPath, replace_if_exists: bool) -> SmbResult<()> {
        self.0.renamed(from, to, replace_if_exists).await
    }

    fn capabilities(&self) -> BackendCapabilities {
        self.0.capabilities()
    }
}

impl Opened {
    /// Where the file lives now.
    fn path(&self) -> VfsPath {
        lock(&self.path).clone()
    }
}

impl File {
    /// The staged copy of the file, taken from the staging table at the first write: whoever
    /// else writes the file holds the same one.
    async fn staged(&self) -> SmbResult<Arc<Staged>> {
        let mut held = self.opened.staged.lock().await;
        if let Some(staged) = held.as_ref() {
            return Ok(Arc::clone(staged));
        }
        let path = self.opened.path();
        let taken = self
            .share
            .staging
            .open_write(&path, false)
            .await
            .map_err(|err| failed(&path, err))?;
        *held = Some(Arc::clone(&taken));
        Ok(taken)
    }
}

#[async_trait]
impl Handle for File {
    async fn read(&self, offset: u64, len: u32) -> SmbResult<Bytes> {
        let path = self.opened.path();
        // What is staged for the file counts: the VFS answers with it (section 12).
        let size = self
            .share
            .vfs
            .stat(&path)
            .await
            .map_err(|err| failed(&path, err))?
            .size;
        let available = size.saturating_sub(offset);
        if available == 0 {
            return Ok(Bytes::new());
        }
        let want = u64::from(len).min(available);
        match self
            .share
            .vfs
            .read_range(&path, ReadRange::slice(offset, want))
            .await
        {
            Ok(data) => Ok(data),
            // The file got shorter since it was asked how long it is: nothing is left to read.
            Err(VfsError::InvalidRange { .. }) => Ok(Bytes::new()),
            Err(err) => Err(failed(&path, err)),
        }
    }

    async fn write(&self, offset: u64, data: &[u8]) -> SmbResult<u32> {
        let staged = self.staged().await?;
        staged
            .write_at(offset, data)
            .await
            .map_err(|err| failed(&self.opened.path(), err))?;
        Ok(written(data))
    }

    async fn flush(&self) -> SmbResult<()> {
        let path = self.opened.path();
        // Whoever staged the file, what is staged for it goes up now.
        self.share
            .staging
            .settle(&path)
            .await
            .map_err(|err| failed(&path, err))
    }

    async fn stat(&self) -> SmbResult<FileInfo> {
        let path = self.opened.path();
        let found = self.share.vfs.stat(&path).await;
        info_of(&self.share.root_name, &path, found)
    }

    async fn set_times(&self, times: FileTimes) -> SmbResult<()> {
        let path = self.opened.path();
        // The last write time is what rsync and the sorts of files compare; it reaches the
        // drive when it keeps one (section 4), and is accepted and dropped when it does not.
        // SMB says when in FILETIME: 100 ns ticks since 1601.
        if let Some(ticks) = times.last_write_time {
            if ticks != 0 && ticks < u64::MAX - 1 {
                let ms = (ticks / 10_000) as i64 - 11_644_473_600_000;
                if !self.share.staging.note_mtime(&path, ms).await {
                    let _ = self.share.vfs.set_mtime(&path, ms).await;
                }
            }
        }
        Ok(())
    }

    async fn set_attributes(&self, _attributes: u32) -> SmbResult<()> {
        Ok(())
    }

    async fn truncate(&self, len: u64) -> SmbResult<()> {
        let path = self.opened.path();
        // Cutting to nothing needs nothing fetched, as long as nobody holds a staged copy of the
        // file.
        if len == 0
            && self.opened.staged.lock().await.is_none()
            && self.share.staging.staged_size(&path).is_none()
        {
            return self
                .share
                .vfs
                .write(&path, Bytes::new())
                .await
                .map(|_| ())
                .map_err(|err| failed(&path, err));
        }
        // Cutting keeps the head of the file; extending needs all of it before the zeros.
        let staged = self.staged().await?;
        staged.resize(len).await.map_err(|err| failed(&path, err))
    }

    async fn list_dir(&self, _pattern: Option<&str>) -> SmbResult<Vec<DirEntry>> {
        Err(SmbError::NotADirectory)
    }

    async fn close(self: Box<Self>) -> SmbResult<()> {
        let staged = self.opened.staged.lock().await.take();
        let Some(staged) = staged else {
            return Ok(());
        };
        if self.delete_on_close {
            // Skip uploading on close; `VfsShare::unlink` discards staged content once the last
            // handle closes, so other open handles on the same path keep their staged writes.
            return Ok(());
        }
        let path = self.opened.path();
        self.share
            .staging
            .close(staged)
            .await
            .map_err(|err| failed(&path, err))
    }
}

#[async_trait]
impl Handle for Directory {
    async fn read(&self, _offset: u64, _len: u32) -> SmbResult<Bytes> {
        Err(SmbError::IsDirectory)
    }

    async fn write(&self, _offset: u64, _data: &[u8]) -> SmbResult<u32> {
        Err(SmbError::IsDirectory)
    }

    async fn flush(&self) -> SmbResult<()> {
        Ok(())
    }

    async fn stat(&self) -> SmbResult<FileInfo> {
        let path = self.opened.path();
        let found = self.share.vfs.stat(&path).await;
        info_of(&self.share.root_name, &path, found)
    }

    async fn set_times(&self, times: FileTimes) -> SmbResult<()> {
        let path = self.opened.path();
        if let Some(ticks) = times.last_write_time {
            if ticks != 0 && ticks < u64::MAX - 1 {
                let ms = (ticks / 10_000) as i64 - 11_644_473_600_000;
                let _ = self.share.vfs.set_mtime(&path, ms).await;
            }
        }
        Ok(())
    }

    async fn set_attributes(&self, _attributes: u32) -> SmbResult<()> {
        Ok(())
    }

    async fn truncate(&self, _len: u64) -> SmbResult<()> {
        Err(SmbError::IsDirectory)
    }

    async fn list_dir(&self, pattern: Option<&str>) -> SmbResult<Vec<DirEntry>> {
        self.share.entries_under(&self.opened.path(), pattern).await
    }

    async fn close(self: Box<Self>) -> SmbResult<()> {
        Ok(())
    }
}

#[async_trait]
impl Handle for Noise {
    async fn read(&self, _offset: u64, _len: u32) -> SmbResult<Bytes> {
        Ok(Bytes::new())
    }

    async fn write(&self, _offset: u64, data: &[u8]) -> SmbResult<u32> {
        Ok(written(data))
    }

    async fn flush(&self) -> SmbResult<()> {
        Ok(())
    }

    async fn stat(&self) -> SmbResult<FileInfo> {
        Ok(FileInfo::new(self.name.clone()))
    }

    async fn set_times(&self, _times: FileTimes) -> SmbResult<()> {
        Ok(())
    }

    async fn set_attributes(&self, _attributes: u32) -> SmbResult<()> {
        Ok(())
    }

    async fn truncate(&self, _len: u64) -> SmbResult<()> {
        Ok(())
    }

    async fn list_dir(&self, _pattern: Option<&str>) -> SmbResult<Vec<DirEntry>> {
        Err(SmbError::NotADirectory)
    }

    async fn close(self: Box<Self>) -> SmbResult<()> {
        Ok(())
    }
}

/// The SMB error a client sees for what the VFS refused. The ones that say no more than
/// "unexpected" have their cause written to the log.
fn failed(path: &VfsPath, err: VfsError) -> SmbError {
    match err {
        VfsError::NotFound(_) => SmbError::NotFound,
        VfsError::AlreadyExists(_) => SmbError::Exists,
        VfsError::IsADirectory(_) => SmbError::IsDirectory,
        VfsError::NotADirectory(_) => SmbError::NotADirectory,
        VfsError::PermissionDenied(_) => SmbError::AccessDenied,
        VfsError::InvalidPath(_) => SmbError::NameInvalid,
        VfsError::Unsupported(_) => SmbError::NotSupported,
        // The staging area of the process is full: the client is told its disk is.
        VfsError::Backend(text) if text == NO_ROOM => SmbError::DiskFull,
        other => {
            warn!(
                path = %path,
                error = %other,
                "the drives refused what an SMB client asked for"
            );
            SmbError::Io(std::io::Error::other(other.to_string()))
        }
    }
}

/// What the drive knows about `path`, the way SMB tells it.
fn info_of(
    root_name: &str,
    path: &VfsPath,
    found: Result<EntryMeta, VfsError>,
) -> SmbResult<FileInfo> {
    let mut info = FileInfo::new(path.file_name().unwrap_or(root_name));
    match found {
        Ok(meta) => {
            info.is_directory = meta.kind == EntryKind::Directory;
            info.end_of_file = meta.size;
            info.allocation_size = meta.size;
            // A drive knows when a file was last changed; the rest is told the same.
            if let Some(time) = filetime(meta.modified_at_ms) {
                info.creation_time = time;
                info.last_access_time = time;
                info.last_write_time = time;
                info.change_time = time;
            }
        }
        Err(VfsError::NotFound(_)) => {}
        Err(err) => return Err(failed(path, err)),
    }
    info.file_index = file_index(path);
    Ok(info)
}

/// Milliseconds since the epoch as FILETIME, the 100 ns ticks since 1601 SMB tells time in.
/// A time before the epoch, or none, is told as none.
fn filetime(ms: Option<i64>) -> Option<u64> {
    let ms = u64::try_from(ms?).ok()?;
    Some((ms / 1000 + 11_644_473_600) * 10_000_000 + (ms % 1000) * 10_000)
}

/// A stable id for a path, as SMB file ids want one. It is not 0, which says "none".
fn file_index(path: &VfsPath) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in path.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash | 1
}

/// Whether `name` is one of the files macOS Finder keeps its metadata in.
fn is_noise(name: &str) -> bool {
    name == ".DS_Store" || name.starts_with("._")
}

/// Whether `name` answers to an SMB search pattern: `*` and `?`, with the DOS forms `<`, `>`
/// and `"`, compared without regard to ASCII case (MS-FSA 2.1.4.4).
fn matches(pattern: Option<&str>, name: &str) -> bool {
    let Some(pattern) = pattern else {
        return true;
    };
    let p_chars: Vec<char> = pattern.chars().collect();
    let n_chars: Vec<char> = name.chars().collect();
    let n = n_chars.len();

    // Precompute whether a '.' exists strictly after index `j` in `name` (for DOS_STAR `<`).
    let mut has_later_dot = vec![false; n + 1];
    let mut seen_dot = false;
    for j in (0..n).rev() {
        has_later_dot[j] = seen_dot;
        if n_chars[j] == '.' {
            seen_dot = true;
        }
    }

    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for &p in &p_chars {
        let mut next = vec![false; n + 1];
        match p {
            '*' => {
                let mut matched = false;
                for j in 0..=n {
                    if dp[j] {
                        matched = true;
                    }
                    next[j] = matched;
                }
            }
            '<' => {
                // DOS_STAR: zero or more characters, stopping before the final '.' when present.
                for j in 0..=n {
                    if dp[j] {
                        next[j] = true;
                    }
                    if next[j] && j < n && (n_chars[j] != '.' || has_later_dot[j]) {
                        next[j + 1] = true;
                    }
                }
            }
            '?' => {
                for j in 0..n {
                    if dp[j] {
                        next[j + 1] = true;
                    }
                }
            }
            '>' => {
                // DOS_QM: single char other than '.', or zero chars before '.' / end-of-name.
                for j in 0..=n {
                    if dp[j] {
                        if j == n || n_chars[j] == '.' {
                            next[j] = true;
                        }
                        if j < n && n_chars[j] != '.' {
                            next[j + 1] = true;
                        }
                    }
                }
            }
            '"' => {
                // DOS_DOT: matches '.' or end-of-name.
                for j in 0..=n {
                    if dp[j] {
                        if j == n {
                            next[j] = true;
                        } else if n_chars[j] == '.' {
                            next[j + 1] = true;
                        }
                    }
                }
            }
            lit => {
                let lit_lower = lit.to_ascii_lowercase();
                for j in 0..n {
                    if dp[j] && lit_lower == n_chars[j].to_ascii_lowercase() {
                        next[j + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }
    dp[n]
}

/// How many bytes a write took, as SMB counts them.
fn written(data: &[u8]) -> u32 {
    u32::try_from(data.len()).unwrap_or(u32::MAX)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // What is behind the lock stays consistent whatever happened to other threads.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
