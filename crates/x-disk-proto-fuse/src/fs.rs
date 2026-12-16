//! Translation between the FUSE calls `unifuse` delivers and the VFS.
//!
//! Every operation lands on the [`VfsService`] except for what the mount answers on its own:
//! files being edited are staged locally and uploaded as a whole, files are created on the drive
//! only once there is content, and the metadata macOS Finder writes next to every file is
//! swallowed here. The mount tells the VFS what it stages, so every gateway sees a file as its
//! last edit left it, and the VFS stops what is staged before the namespace changes under it:
//! a file that is deleted or replaced does not come back. `specs/contracts/vfs-semantics.md`,
//! sections 11 and 12, have the details.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::Mutex as Staged;
use tracing::{debug, warn};
use unifuse::{
    DirEntry, FileAttr, FileHandle, FileType, FsError, OpenFlags, StatFs, UniFuseFilesystem,
};
use x_disk_core::{Sealed, StagedView, VfsPath, VfsService};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, VfsError, VfsResult};

use x_disk_cache::StagingFile;

/// Settings of one mount.
#[derive(Debug, Clone)]
pub struct FuseOptions {
    /// Refuse everything that would change the namespace or the content of a file.
    pub read_only: bool,
    /// Directory holding the local staging copies of the files being edited.
    pub spool_dir: PathBuf,
    /// Owner reported for every entry.
    pub uid: u32,
    /// Group reported for every entry.
    pub gid: u32,
}

impl Default for FuseOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            spool_dir: std::env::temp_dir().join("x-disk-fuse"),
            uid: 0,
            gid: 0,
        }
    }
}

impl FuseOptions {
    /// Options for a mount that belongs to whoever owns `mountpoint`, the user running x-disk.
    #[cfg(unix)]
    #[must_use]
    pub fn owner_of(mountpoint: &Path) -> Self {
        use std::os::unix::fs::MetadataExt;

        let owner = std::fs::metadata(mountpoint)
            .map(|meta| (meta.uid(), meta.gid()))
            .unwrap_or((0, 0));
        Self {
            uid: owner.0,
            gid: owner.1,
            ..Self::default()
        }
    }
}

/// A handle `create` left behind that no `open` ever picked up is dropped after this long.
const UNSWEPT_CREATE: Duration = Duration::from_secs(60);

/// Sentinel for [`Handle::staged_len`] meaning no local staging file is attached.
const UNSTAGED_LEN: u64 = u64::MAX;

/// The VFS namespace as `unifuse` presents it to the kernel.
pub struct VfsFuse {
    /// The open files. The VFS shows what they stage to every gateway.
    open: Arc<OpenFiles>,
    options: FuseOptions,
    next_handle: AtomicU64,
}

/// The open files of a mount, with the clock that tells which handle edited a file last.
///
/// The [`VfsService`] keeps a weak view of this: a file is, for every gateway of the process,
/// what the handle that edited it last staged. Before the namespace changes under a file the
/// VFS stops its handles and waits for what they had in progress (`vfs-semantics.md`,
/// section 12).
struct OpenFiles {
    vfs: Arc<VfsService>,
    /// The open files, by handle.
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    /// Counts edits, so that the handle that wrote a file last can be told from the others.
    edits: AtomicU64,
}

/// One open file.
struct Handle {
    id: u64,
    /// Where the file lives now; it follows a rename.
    path: Mutex<VfsPath>,
    /// The names the file had before it was renamed.
    former: Mutex<Vec<VfsPath>>,
    /// Opened for writing.
    writable: bool,
    /// The staged content, once this handle created, wrote or truncated the file.
    staged: Staged<Option<StagingFile>>,
    /// Atomic mirror of the staged file length (`UNSTAGED_LEN` when unstaged), readable without
    /// locking `staged` while an upload or fetch is in flight.
    staged_len: AtomicU64,
    /// Modified time requested while edits are staged, applied right after upload succeeds.
    pending_mtime: Mutex<Option<i64>>,
    /// Staged content the drive does not hold yet.
    dirty: AtomicBool,
    /// Handed out by `create` and not picked up by `open` yet.
    fresh: AtomicBool,
    /// The file left the namespace under this path: nothing is uploaded when the handle closes.
    orphaned: AtomicBool,
    /// Answers every request here and touches nothing: OS metadata noise, and directories
    /// opened for reading.
    sink: bool,
    created: Instant,
    /// The mount's clock when this handle last changed the staged content.
    edited: AtomicU64,
}

impl Handle {
    fn file(
        id: u64,
        path: VfsPath,
        writable: bool,
        spool: Option<StagingFile>,
        fresh: bool,
    ) -> Self {
        let staged_len = spool.as_ref().map_or(UNSTAGED_LEN, StagingFile::size);
        Self {
            id,
            path: Mutex::new(path),
            former: Mutex::new(Vec::new()),
            writable,
            dirty: AtomicBool::new(spool.is_some()),
            staged_len: AtomicU64::new(staged_len),
            pending_mtime: Mutex::new(None),
            staged: Staged::new(spool),
            fresh: AtomicBool::new(fresh),
            orphaned: AtomicBool::new(false),
            sink: false,
            created: Instant::now(),
            edited: AtomicU64::new(0),
        }
    }

    fn sink(id: u64, path: VfsPath, fresh: bool) -> Self {
        Self {
            id,
            path: Mutex::new(path),
            former: Mutex::new(Vec::new()),
            writable: true,
            staged: Staged::new(None),
            staged_len: AtomicU64::new(UNSTAGED_LEN),
            pending_mtime: Mutex::new(None),
            dirty: AtomicBool::new(false),
            fresh: AtomicBool::new(fresh),
            orphaned: AtomicBool::new(false),
            sink: true,
            created: Instant::now(),
            edited: AtomicU64::new(0),
        }
    }

    fn staged_size(&self) -> Option<u64> {
        let len = self.staged_len.load(Ordering::SeqCst);
        (len != UNSTAGED_LEN).then_some(len)
    }

    fn path(&self) -> VfsPath {
        lock(&self.path).clone()
    }
}

impl VfsFuse {
    /// Wraps `vfs` for a mount with the given options, and tells `vfs` what the mount stages.
    pub fn new(vfs: Arc<VfsService>, options: FuseOptions) -> Self {
        let open = Arc::new(OpenFiles {
            vfs: Arc::clone(&vfs),
            handles: Mutex::new(HashMap::new()),
            edits: AtomicU64::new(0),
        });
        // For as long as the mount lives, what it stages is what every gateway sees.
        vfs.show_staging_of(&open);
        Self {
            open,
            options,
            // Start at 1 so registered handles never collide with `mknod`'s `FileHandle(0)`.
            next_handle: AtomicU64::new(1),
        }
    }

    fn register(&self, make: impl FnOnce(u64) -> Handle) -> FileHandle {
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        let mut made = make(id);
        // A handle born with staged content edited its file.
        if made.staged.get_mut().is_some() {
            made.edited.store(self.open.tick(), Ordering::SeqCst);
        }
        lock(&self.open.handles).insert(id, Arc::new(made));
        FileHandle(id)
    }

    /// Everything that would change the drive is refused on a read-only mount.
    fn deny_changes(&self) -> Result<(), FsError> {
        if self.options.read_only {
            Err(FsError::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// A drive that cannot be changed at all says so here, before an application has written
    /// a file it could never save.
    async fn deny_changes_to(&self, path: &VfsPath) -> Result<(), FsError> {
        match self.open.vfs.accepts_writes(path) {
            Ok(true) => Ok(()),
            Ok(false) => Err(FsError::PermissionDenied),
            Err(err) => Err(translate(err, path)),
        }
    }

    async fn stage(&self) -> Result<StagingFile, FsError> {
        StagingFile::create(&self.options.spool_dir)
            .await
            .map_err(|err| FsError::Other(format!("cannot create a local staging file: {err}")))
    }

    /// Uploads what a handle staged, if anything.
    async fn sync(&self, handle: &Handle) -> Result<(), FsError> {
        self.open
            .upload(handle)
            .await
            .map(|_| ())
            .map_err(|err| translate(err, &handle.path()))
    }

    /// The children of a directory as the mount shows them, OS metadata noise left out. A
    /// file created but not flushed yet is among them: the VFS shows what is staged.
    async fn children(&self, path: &VfsPath) -> Result<Vec<EntryMeta>, FsError> {
        let listed = self
            .open
            .vfs
            .list(path)
            .await
            .map_err(|err| translate(err, path))?;
        Ok(listed
            .into_iter()
            .filter(|meta| !is_noise(&meta.name))
            .collect())
    }

    /// What the kernel is told about `path`.
    async fn attr(&self, path: &VfsPath) -> Result<FileAttr, FsError> {
        // Nothing is there under the name the kernel asked for. The platform adapters keep
        // asking for the name a file had when it was opened, so a renamed file answers to it
        // for as long as the handle lives: the names are followed to where the file is now.
        // Each name is left at most once, so the walk ends whatever the handles remember.
        let mut seen = HashSet::new();
        let mut current = path.clone();
        loop {
            // A file a handle is still editing is as long as its staged content; the VFS knows.
            match self.open.vfs.stat(&current).await {
                Ok(meta) => return Ok(self.attr_of(&meta)),
                Err(VfsError::NotFound(_)) => {}
                Err(err) => return Err(translate(err, path)),
            }
            let unseen = seen.insert(current.clone());
            match self.open.handle_formerly_at(&current) {
                Some(moved) if unseen => current = moved.path(),
                _ => break,
            }
        }
        // The same goes for a file deleted while it is open: it exists until the handle
        // closes, as an unnamed file does on a disk.
        match self.open.handles_below(&current, false).first() {
            Some(ghost) => Ok(self.file_attr(ghost.staged_size().unwrap_or(0))),
            None => Err(FsError::NotFound),
        }
    }

    fn file_attr(&self, size: u64) -> FileAttr {
        let mut attr = FileAttr::regular(size, if self.options.read_only { 0o444 } else { 0o644 });
        attr.uid = self.options.uid;
        attr.gid = self.options.gid;
        attr
    }

    fn attr_of(&self, meta: &EntryMeta) -> FileAttr {
        let mut attr = match meta.kind {
            EntryKind::File => self.file_attr(meta.size),
            EntryKind::Directory => {
                let mut attr =
                    FileAttr::directory(if self.options.read_only { 0o555 } else { 0o755 });
                attr.uid = self.options.uid;
                attr.gid = self.options.gid;
                attr
            }
        };
        if let Some(modified) = modified_at(meta.modified_at_ms) {
            attr.atime = modified;
            attr.mtime = modified;
            attr.ctime = modified;
            attr.crtime = modified;
        }
        attr
    }

    /// Cuts or extends the file at `path` to `size` bytes.
    async fn truncate(&self, path: &VfsPath, size: u64) -> Result<(), FsError> {
        let mut staged = false;
        for handle in self.open.handles_below(path, false) {
            let mut slot = handle.staged.lock().await;
            if let Some(spool) = slot.as_mut() {
                spool
                    .resize(size)
                    .await
                    .map_err(|err| translate(err, path))?;
                self.open.note_edit(&handle, size);
                staged = true;
            }
        }
        if staged {
            return Ok(());
        }
        if size == 0 {
            self.open
                .vfs
                .write(path, Bytes::new())
                .await
                .map_err(|err| translate(err, path))?;
            return Ok(());
        }
        // Cutting keeps the head of the file; extending needs all of it before the zeros.
        let mut spool = self.stage().await?;
        spool
            .fetch(&self.open.vfs, path, Some(size))
            .await
            .map_err(|err| translate(err, path))?;
        spool
            .resize(size)
            .await
            .map_err(|err| translate(err, path))?;
        spool
            .upload(&self.open.vfs, path)
            .await
            .map_err(|err| translate(err, path))?;
        Ok(())
    }
}

impl OpenFiles {
    /// One tick of the mount's edit clock.
    fn tick(&self) -> u64 {
        self.edits.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Notes that `handle` changed the staged content of its file.
    fn note_edit(&self, handle: &Handle, size: u64) {
        handle.staged_len.store(size, Ordering::SeqCst);
        handle.edited.store(self.tick(), Ordering::SeqCst);
        handle.dirty.store(true, Ordering::SeqCst);
        *lock(&handle.pending_mtime) = None;
    }

    /// The handle that staged content for `path` last, other than `except`: what such a file
    /// holds is there, not on the drive.
    fn last_editor(&self, path: &VfsPath, except: u64) -> Option<Arc<Handle>> {
        self.live_handles(path)
            .into_iter()
            .filter(|handle| !handle.sink && handle.id != except)
            .filter(|handle| handle.staged_size().is_some())
            .max_by_key(|handle| handle.edited.load(Ordering::SeqCst))
    }

    fn handle(&self, fh: FileHandle) -> Result<Arc<Handle>, FsError> {
        lock(&self.handles)
            .get(&fh.0)
            .cloned()
            .ok_or_else(|| FsError::Other(format!("file handle {} is not open", fh.0)))
    }

    /// The handles whose file is `path`, plus those below it when `below` is set.
    fn handles_below(&self, path: &VfsPath, below: bool) -> Vec<Arc<Handle>> {
        let inside = format!("{}/", path.as_str().trim_end_matches('/'));
        lock(&self.handles)
            .values()
            .filter(|handle| {
                let current = handle.path();
                current == *path || (below && current.as_str().starts_with(&inside))
            })
            .cloned()
            .collect()
    }

    /// The handles at `path` whose file is still part of the namespace.
    fn live_handles(&self, path: &VfsPath) -> Vec<Arc<Handle>> {
        self.handles_below(path, false)
            .into_iter()
            .filter(|handle| !handle.orphaned.load(Ordering::SeqCst))
            .collect()
    }

    /// The handles whose file lies directly inside the directory `path` and is still part of
    /// the namespace.
    fn live_children(&self, path: &VfsPath) -> Vec<Arc<Handle>> {
        lock(&self.handles)
            .values()
            .filter(|handle| {
                !handle.sink
                    && !handle.orphaned.load(Ordering::SeqCst)
                    && handle.path().parent().is_some_and(|parent| parent == *path)
            })
            .cloned()
            .collect()
    }

    /// The handle that was open at `path` before its file was renamed.
    fn handle_formerly_at(&self, path: &VfsPath) -> Option<Arc<Handle>> {
        lock(&self.handles)
            .values()
            // A file that was renamed away and back again is at `path`, not away from it.
            .find(|handle| {
                handle.path() != *path && lock(&handle.former).iter().any(|former| former == path)
            })
            .cloned()
    }

    /// Takes the handle `create` left for `path`, if nobody used it yet with compatible access.
    fn pick_up(&self, path: &VfsPath, writable: bool) -> Option<FileHandle> {
        lock(&self.handles)
            .values()
            .find(|handle| {
                !handle.sink
                    && handle.path() == *path
                    && handle.writable == writable
                    && handle.fresh.swap(false, Ordering::SeqCst)
            })
            .map(|handle| FileHandle(handle.id))
    }

    /// Drops the handles `create` left behind that no `open` ever picked up, once they are
    /// older than `after`.
    fn sweep(&self, after: Duration) {
        lock(&self.handles).retain(|_, handle| {
            !handle.fresh.load(Ordering::SeqCst) || handle.created.elapsed() < after
        });
    }

    /// Uploads what a handle staged, unless the drive holds it or the file is gone. Says
    /// whether it went up.
    async fn upload(&self, handle: &Handle) -> VfsResult<bool> {
        let mut staged = handle.staged.lock().await;
        // Judged under the lock: the file may have left the namespace while the handle waited.
        if !handle.dirty.load(Ordering::SeqCst) || handle.orphaned.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let Some(spool) = staged.as_mut() else {
            return Ok(false);
        };
        let path = handle.path();
        let meta = spool.upload(&self.vfs, &path).await?;
        handle.dirty.store(false, Ordering::SeqCst);
        let pending = lock(&handle.pending_mtime).take();
        if let Some(ms) = pending {
            let _ = self.vfs.set_mtime(&path, ms).await;
        }
        debug!(
            path = %path,
            size = meta.size,
            "uploaded the staged content of a file edited through the mount"
        );
        Ok(true)
    }

    /// Uploads everything staged below `path`, so that the namespace may change under it.
    async fn sync_below(&self, path: &VfsPath) -> VfsResult<()> {
        for handle in self.handles_below(path, true) {
            self.upload(&handle).await?;
        }
        Ok(())
    }

    /// The files below `from` are below `to` now: their handles follow, and each remembers
    /// the name its file had, for the platform that keeps asking under it.
    fn follow(&self, from: &VfsPath, to: &VfsPath) {
        for handle in self.handles_below(from, true) {
            let rest = handle.path().strip_prefix(from);
            if let Some(Ok(moved)) = rest.map(|rest| to.join(rest.as_str())) {
                let current = lock(&handle.path).clone();
                let mut names = lock(&handle.former);
                // A name the file is at again is not a former one.
                names.retain(|name| *name != moved);
                if current != moved {
                    names.push(current);
                }
                drop(names);
                *lock(&handle.path) = moved;
            }
        }
    }
}

/// What the mount stages is what every gateway sees of the files it is writing, and what the
/// VFS stops before the namespace changes under it.
#[async_trait]
impl StagedView for OpenFiles {
    /// A file a handle is editing is as long as what the handle that edited it last staged.
    fn staged_size(&self, path: &VfsPath) -> Option<u64> {
        self.last_editor(path, u64::MAX)?.staged_size()
    }

    fn staged_children(&self, dir: &VfsPath) -> Vec<(String, u64)> {
        self.live_children(dir)
            .into_iter()
            .filter_map(|handle| {
                let size = handle.staged_size()?;
                Some((handle.path().file_name()?.to_owned(), size))
            })
            .collect()
    }

    async fn read_staged(
        &self,
        path: &VfsPath,
        offset: u64,
        size: u64,
    ) -> Option<VfsResult<Bytes>> {
        let editor = self.last_editor(path, u64::MAX)?;
        let mut staged = editor.staged.lock().await;
        let spool = staged.as_mut()?;
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        Some(spool.read_at(offset, size).await.map(Bytes::from))
    }

    async fn settle(&self, path: &VfsPath) -> VfsResult<()> {
        self.sync_below(path).await
    }

    async fn seal(&self, path: &VfsPath) -> Box<dyn Sealed> {
        Box::new(Departing::seal(self.handles_below(path, true)).await)
    }

    async fn relocate(&self, from: &VfsPath, to: &VfsPath) {
        self.follow(from, to);
    }

    fn discard(&self, prefix: &VfsPath) {
        for handle in self.handles_below(prefix, true) {
            handle.orphaned.store(true, Ordering::SeqCst);
        }
    }
}

/// The open handles of a file that is about to leave the namespace or to be replaced.
///
/// While it exists they upload nothing, and an upload one of them had in progress has run out
/// before the namespace changes. Dropped as it is, it gives the handles back what they were: a
/// change that was refused, or a caller that was cancelled, costs them nothing.
struct Departing {
    /// Each handle with whether it was an orphan already.
    handles: Vec<(Arc<Handle>, bool)>,
}

impl Departing {
    async fn seal(handles: Vec<Arc<Handle>>) -> Self {
        // Made before anything is waited for, so that a caller cancelled meanwhile gives the
        // handles back.
        let departing = Self {
            handles: handles
                .into_iter()
                .map(|handle| {
                    let orphaned = handle.orphaned.swap(true, Ordering::SeqCst);
                    (handle, orphaned)
                })
                .collect(),
        };
        // The staged content stays locked for as long as an upload of it runs.
        for (handle, _) in &departing.handles {
            let _staged = handle.staged.lock().await;
        }
        departing
    }
}

impl Sealed for Departing {
    fn count(&self) -> usize {
        self.handles.len()
    }

    fn keep_out(self: Box<Self>) {
        // The files are gone for good: their handles stay orphans.
        let mut departing = *self;
        departing.handles.clear();
    }
}

impl Drop for Departing {
    fn drop(&mut self) {
        for (handle, orphaned) in &self.handles {
            handle.orphaned.store(*orphaned, Ordering::SeqCst);
        }
    }
}

impl UniFuseFilesystem for VfsFuse {
    async fn getattr(&self, path: &Path) -> Result<FileAttr, FsError> {
        let path = locate(path)?;
        // The metadata Finder writes is "not there" for whoever looks for it, except for the
        // platform, which asks about the file it just let an application open.
        if path.is_os_metadata_noise() && self.open.handles_below(&path, false).is_empty() {
            return Err(FsError::NotFound);
        }
        self.attr(&path).await
    }

    async fn setattr(
        &self,
        path: &Path,
        size: Option<u64>,
        _atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        _mode: Option<u32>,
    ) -> Result<FileAttr, FsError> {
        let path = locate(path)?;
        if path.is_os_metadata_noise() {
            return Ok(self.file_attr(0));
        }
        self.deny_changes()?;
        if let Some(size) = size {
            let current = self.attr(&path).await?;
            if current.kind != FileType::RegularFile {
                return Err(FsError::IsADirectory);
            }
            if current.size != size {
                self.truncate(&path, size).await?;
            }
        }
        // A modified time the caller carries reaches the drive when it keeps one (section 4);
        // what it does not keep is accepted and dropped. If dirty staged edits exist, defer
        // `set_mtime` until after upload so flushing does not overwrite the timestamp.
        if let Some(at) = mtime {
            let ms = match at.duration_since(std::time::UNIX_EPOCH) {
                Ok(passed) => i64::try_from(passed.as_millis()).unwrap_or(i64::MAX),
                Err(earlier) => {
                    -(i64::try_from(earlier.duration().as_millis()).unwrap_or(i64::MAX))
                }
            };
            let mut deferred = false;
            for handle in self.open.live_handles(&path) {
                if handle.dirty.load(Ordering::SeqCst) {
                    *lock(&handle.pending_mtime) = Some(ms);
                    deferred = true;
                }
            }
            if !deferred {
                let _ = self.open.vfs.set_mtime(&path, ms).await;
            }
        }
        self.attr(&path).await
    }

    async fn lookup(&self, parent: &Path, name: &OsStr) -> Result<FileAttr, FsError> {
        self.getattr(&parent.join(name)).await
    }

    async fn open(&self, path: &Path, flags: OpenFlags) -> Result<FileHandle, FsError> {
        let path = locate(path)?;
        self.open.sweep(UNSWEPT_CREATE);
        if path.is_os_metadata_noise() {
            return Ok(self.register(|id| Handle::sink(id, path, false)));
        }
        // The platform adapters drop the handle `create` returns and call `open` right after it
        // (carrying the same flags, including `O_TRUNC`); that handle is picked up here so its
        // staged content is neither lost nor leaked.
        if let Some(handle) = self.open.pick_up(&path, flags.write) {
            return Ok(handle);
        }
        // `attr` knows about files that are created but not on the drive yet.
        if self.attr(&path).await?.kind != FileType::RegularFile {
            if flags.write {
                return Err(FsError::IsADirectory);
            }
            // The kernel reads directories itself; should it open one for reading anyway,
            // reading from it yields nothing.
            return Ok(self.register(|id| Handle::sink(id, path, false)));
        }
        if flags.write || flags.truncate {
            self.deny_changes()?;
            self.deny_changes_to(&path).await?;
        }
        if flags.truncate {
            for other in self.open.handles_below(&path, false) {
                let mut slot = other.staged.lock().await;
                if let Some(spool) = slot.as_mut() {
                    spool.resize(0).await.map_err(|err| translate(err, &path))?;
                    self.open.note_edit(&other, 0);
                }
            }
        }
        let spool = if flags.truncate {
            Some(self.stage().await?)
        } else {
            None
        };
        Ok(self.register(|id| Handle::file(id, path, flags.write, spool, false)))
    }

    async fn create(
        &self,
        path: &Path,
        flags: OpenFlags,
        _mode: u32,
    ) -> Result<(FileHandle, FileAttr), FsError> {
        let path = locate(path)?;
        self.open.sweep(UNSWEPT_CREATE);
        if path.is_os_metadata_noise() {
            return Ok((
                self.register(|id| Handle::sink(id, path, true)),
                self.file_attr(0),
            ));
        }
        self.deny_changes()?;
        self.deny_changes_to(&path).await?;
        let existing = match self.open.vfs.stat(&path).await {
            Ok(meta) => Some(meta),
            Err(VfsError::NotFound(_)) => None,
            Err(err) => return Err(translate(err, &path)),
        };
        if let Some(meta) = &existing {
            if flags.exclusive {
                return Err(FsError::AlreadyExists);
            }
            if meta.kind != EntryKind::File {
                return Err(FsError::IsADirectory);
            }
        }
        if !flags.create {
            // `mknod` is not followed by an open of the file: an empty one is created on the
            // drive at once, and a path that is taken already is refused.
            if existing.is_some() {
                return Err(FsError::AlreadyExists);
            }
            self.open
                .vfs
                .write(&path, Bytes::new())
                .await
                .map_err(|err| translate(err, &path))?;
            return Ok((FileHandle(0), self.file_attr(0)));
        }
        // The file reaches the drive when its content is first flushed, so one that is created
        // and dropped again never becomes an object up there.
        let replaces = existing.is_none() || flags.truncate;
        if flags.truncate {
            for other in self.open.handles_below(&path, false) {
                let mut slot = other.staged.lock().await;
                if let Some(spool) = slot.as_mut() {
                    spool.resize(0).await.map_err(|err| translate(err, &path))?;
                    self.open.note_edit(&other, 0);
                }
            }
        }
        let spool = if replaces {
            Some(self.stage().await?)
        } else {
            None
        };
        let handle = self.register(|id| Handle::file(id, path, flags.write, spool, true));
        let size = match (&existing, replaces) {
            (Some(meta), false) => meta.size,
            _ => 0,
        };
        Ok((handle, self.file_attr(size)))
    }

    async fn read(
        &self,
        _path: &Path,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>, FsError> {
        let handle = self.open.handle(fh)?;
        handle.fresh.store(false, Ordering::SeqCst);
        if handle.sink {
            return Ok(Vec::new());
        }
        let mut staged = handle.staged.lock().await;
        if let Some(spool) = staged.as_mut() {
            return spool
                .read_at(offset, size as usize)
                .await
                .map_err(|err| translate(err, &handle.path()));
        }
        drop(staged);
        let path = handle.path();
        // Edits made through another handle are what the file holds now, whoever reads it.
        if let Some(editor) = self.open.last_editor(&path, handle.id) {
            let mut staged = editor.staged.lock().await;
            if let Some(spool) = staged.as_mut() {
                return spool
                    .read_at(offset, size as usize)
                    .await
                    .map_err(|err| translate(err, &path));
            }
        }
        match self
            .open
            .vfs
            .read_range(&path, ReadRange::slice(offset, u64::from(size)))
            .await
        {
            Ok(data) => Ok(data.to_vec()),
            // The kernel asked at or past the end of the file: there is nothing to give it.
            Err(VfsError::InvalidRange { .. }) => Ok(Vec::new()),
            Err(err) => Err(translate(err, &path)),
        }
    }

    async fn write(
        &self,
        _path: &Path,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<u32, FsError> {
        let handle = self.open.handle(fh)?;
        handle.fresh.store(false, Ordering::SeqCst);
        if !handle.writable {
            return Err(FsError::PermissionDenied);
        }
        if handle.sink {
            return Ok(data.len() as u32);
        }
        self.deny_changes()?;
        let path = handle.path();
        // Before the first write through this handle fetches the file, edits made through other
        // handles are uploaded: the fetch must not lose them. This handle holds nothing
        // meanwhile, so two handles that start writing at once cannot wait for each other.
        let unstaged = handle.staged.lock().await.is_none();
        if unstaged {
            for other in self.open.live_handles(&path) {
                if other.id != handle.id {
                    self.sync(&other).await?;
                }
            }
        }
        let mut slot = handle.staged.lock().await;
        let spool = match slot.as_mut() {
            Some(spool) => spool,
            None => {
                let mut fresh = self.stage().await?;
                fresh
                    .fetch(&self.open.vfs, &path, None)
                    .await
                    .map_err(|err| translate(err, &path))?;
                *slot = Some(fresh);
                handle.staged_len.store(0, Ordering::SeqCst);
                slot.as_mut()
                    .ok_or_else(|| FsError::Other("staging slot is empty".to_owned()))?
            }
        };
        spool
            .write_at(offset, data)
            .await
            .map_err(|err| translate(err, &path))?;
        self.open.note_edit(&handle, spool.size());
        Ok(data.len() as u32)
    }

    async fn flush(&self, _path: &Path, fh: FileHandle) -> Result<(), FsError> {
        let handle = self.open.handle(fh)?;
        handle.fresh.store(false, Ordering::SeqCst);
        if !handle.sink {
            self.sync(&handle).await?;
        }
        Ok(())
    }

    async fn release(&self, _path: &Path, fh: FileHandle) -> Result<(), FsError> {
        let Some(handle) = lock(&self.open.handles).get(&fh.0).cloned() else {
            return Ok(());
        };
        handle.fresh.store(false, Ordering::SeqCst);
        // Content nobody flushed belongs on the drive all the same, unless the file is gone.
        let pending = !handle.sink
            && handle.dirty.load(Ordering::SeqCst)
            && !handle.orphaned.load(Ordering::SeqCst);
        if pending {
            if let Err(err) = self.sync(&handle).await {
                warn!(
                    path = %handle.path(),
                    error = %err,
                    "edits made through the mount could not be uploaded when the file was closed"
                );
            }
        }
        // Listed until its last upload is over: a file deleted meanwhile waits for that one.
        lock(&self.open.handles).remove(&fh.0);
        Ok(())
    }

    async fn fsync(&self, _path: &Path, fh: FileHandle, _datasync: bool) -> Result<(), FsError> {
        self.flush(Path::new(""), fh).await
    }

    async fn readdir(&self, path: &Path) -> Result<Vec<DirEntry>, FsError> {
        let path = locate(path)?;
        if path.is_os_metadata_noise() {
            return Ok(Vec::new());
        }
        let mut entries: Vec<DirEntry> = self
            .children(&path)
            .await?
            .into_iter()
            // A file created through a handle reaches the drive at its first flush; until then
            // what is staged for it is what the VFS lists.
            .map(|meta| DirEntry {
                name: meta.name,
                kind: kind_of(meta.kind),
            })
            .collect();
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    async fn mkdir(&self, path: &Path, _mode: u32) -> Result<FileAttr, FsError> {
        let path = locate(path)?;
        if path.is_os_metadata_noise() {
            return Ok(self.attr_of(&virtual_dir(&path)));
        }
        self.deny_changes()?;
        let meta = self
            .open
            .vfs
            .mkdir(&path)
            .await
            .map_err(|err| translate(err, &path))?;
        Ok(self.attr_of(&meta))
    }

    async fn rmdir(&self, path: &Path) -> Result<(), FsError> {
        let path = locate(path)?;
        if path.is_os_metadata_noise() {
            return Ok(());
        }
        self.deny_changes()?;
        let meta = self
            .open
            .vfs
            .stat(&path)
            .await
            .map_err(|err| translate(err, &path))?;
        if meta.kind != EntryKind::Directory {
            return Err(FsError::NotADirectory);
        }
        // A file created inside that is not on the drive yet counts as content.
        if !self.children(&path).await?.is_empty() {
            return Err(FsError::NotEmpty);
        }
        // The VFS stops the open handles before anything goes, and waits for the uploads they
        // had in progress.
        self.open
            .vfs
            .delete(&path)
            .await
            .map_err(|err| translate(err, &path))
    }

    async fn unlink(&self, path: &Path) -> Result<(), FsError> {
        let path = locate(path)?;
        if path.is_os_metadata_noise() {
            return Ok(());
        }
        self.deny_changes()?;
        // A file created but not flushed yet exists for the applications using the mount: the
        // VFS finds it, and takes it for gone although the drive never had it. It stops the
        // open handles before anything goes and waits for the uploads they had in progress, so
        // nothing can bring the file back.
        match self.open.vfs.stat(&path).await {
            Ok(meta) if meta.kind != EntryKind::File => Err(FsError::IsADirectory),
            _ => self
                .open
                .vfs
                .delete(&path)
                .await
                .map_err(|err| translate(err, &path)),
        }
    }

    async fn rename(&self, from: &Path, to: &Path, flags: u32) -> Result<(), FsError> {
        let from = locate(from)?;
        let to = locate(to)?;
        self.open.sweep(UNSWEPT_CREATE);
        if from.is_os_metadata_noise() || to.is_os_metadata_noise() {
            // Finder renames the `._` file together with the file it belongs to. The platform
            // asks about the new name right after: a sink handle keeps the answer ready until
            // the sweep drops it.
            self.register(|id| Handle::sink(id, to, true));
            return Ok(());
        }
        self.deny_changes()?;
        if flags != 0 {
            return Err(FsError::NotSupported);
        }
        let source = self
            .open
            .vfs
            .stat(&from)
            .await
            .map_err(|err| translate(err, &from))?;
        if from == to {
            return Ok(());
        }
        if to.strip_prefix(&from).is_some() {
            return Err(FsError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{to} is inside {from}"),
            )));
        }
        let replaces_dir = source.kind == EntryKind::Directory
            && self
                .open
                .vfs
                .stat(&to)
                .await
                .is_ok_and(|meta| meta.kind == EntryKind::Directory);
        if replaces_dir {
            // POSIX replaces an empty directory; the VFS would merge into it.
            if !self.children(&to).await?.is_empty() {
                return Err(FsError::NotEmpty);
            }
            self.open
                .vfs
                .delete(&to)
                .await
                .map_err(|err| translate(err, &to))?;
        }
        // The VFS uploads what the open handles staged at the source, so that an application
        // that wrote a file and renamed it before closing loses nothing; it stops the handles
        // at `to` before what they had is replaced, and waits for the uploads in progress; and
        // the handles follow the files afterwards.
        self.open
            .vfs
            .rename(&from, &to)
            .await
            .map(|_| ())
            .map_err(|err| translate(err, &from))
    }

    async fn statfs(&self, _path: &Path) -> Result<StatFs, FsError> {
        // Object stores have no fixed size; a large free space keeps applications from holding back.
        Ok(StatFs {
            blocks: 1 << 34,
            bfree: 1 << 34,
            bavail: 1 << 34,
            files: 1 << 30,
            ffree: 1 << 30,
            bsize: 4096,
            namelen: 255,
        })
    }

    fn destroy(&mut self) {
        // Dropping the handles removes their staging files.
        lock(&self.open.handles).clear();
    }
}

/// The VFS path behind a path from the kernel.
fn locate(path: &Path) -> Result<VfsPath, FsError> {
    vfs_path(path).ok_or(FsError::NotFound)
}

/// Maps a path `unifuse` delivers onto a VFS path. Those paths are relative to the mount root
/// and keep `.` and `..` as the kernel sent them; names the VFS cannot hold give `None`.
fn vfs_path(path: &Path) -> Option<VfsPath> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => segments.push(name.to_str()?),
            Component::CurDir => {}
            // The root is its own parent.
            Component::ParentDir => {
                segments.pop();
            }
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    VfsPath::parse(&format!("/{}", segments.join("/"))).ok()
}

fn modified_at(ms: Option<i64>) -> Option<SystemTime> {
    UNIX_EPOCH.checked_add(Duration::from_millis(u64::try_from(ms?).ok()?))
}

/// Whether a name is macOS Finder metadata that never reaches the VFS.
fn is_noise(name: &str) -> bool {
    name == ".DS_Store" || name.starts_with("._")
}

fn kind_of(kind: EntryKind) -> FileType {
    match kind {
        EntryKind::File => FileType::RegularFile,
        EntryKind::Directory => FileType::Directory,
    }
}

fn virtual_dir(path: &VfsPath) -> EntryMeta {
    EntryMeta {
        path: path.as_str().to_owned(),
        name: path.file_name().unwrap_or("/").to_owned(),
        kind: EntryKind::Directory,
        size: 0,
        etag: None,
        mime_type: None,
        modified_at_ms: None,
    }
}

/// The error the kernel is given for a VFS error, with the reason logged where `EIO` alone
/// would tell the user nothing.
fn translate(err: VfsError, path: &VfsPath) -> FsError {
    match err {
        VfsError::NotFound(_) => FsError::NotFound,
        VfsError::AlreadyExists(_) => FsError::AlreadyExists,
        VfsError::IsADirectory(_) => FsError::IsADirectory,
        VfsError::NotADirectory(_) => FsError::NotADirectory,
        VfsError::PermissionDenied(_) => FsError::PermissionDenied,
        VfsError::Unsupported(_) => FsError::NotSupported,
        VfsError::InvalidPath(_) => FsError::NotFound,
        other => {
            warn!(
                path = %path,
                error = %other,
                "the drive refused a request from the mount"
            );
            FsError::Other(other.to_string())
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The maps and paths behind these locks stay consistent whatever happened to other threads.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// These tests mount a real filesystem through rfuse3, so they only exist where it does.
#[cfg(all(test, unix))]
#[path = "fs_tests.rs"]
mod tests;
