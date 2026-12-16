//! Write staging: the local copies of the files a gateway is writing, uploaded as a whole.
//!
//! An object store replaces whole objects, so a file is not written through to the drive as it
//! is edited. Its content is kept in a local file while a gateway writes it, and the result is
//! uploaded as a whole. [`StagingFile`] is that local file. [`Staging`] keeps the ones a process
//! has in hand by the path each belongs to, for the gateways that write by path: whoever holds
//! a file shares one copy of it, a file nobody writes to for a while is uploaded without being
//! asked, and what is staged for a file about to be deleted or replaced is kept from coming
//! back (`vfs-semantics.md`, section 12).

mod file;

pub use file::StagingFile;

use std::{
    collections::HashMap,
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::Mutex as Locked,
    task::JoinHandle,
};
use tracing::{debug, warn};
use x_disk_core::{CacheMode, Sealed, StagedView, VfsPath, VfsService};
use x_disk_spec::{EntryKind, VfsError, VfsResult};

/// How often the staged files are looked at for one that has been left alone long enough.
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// What the error says when the staging files of the process take all the room they may take.
/// A gateway that has an answer of its own for a full disk gives it for this one.
pub const NO_ROOM: &str = "the local staging area is full";

/// How the staging of a process is run.
#[derive(Debug, Clone)]
pub struct StagingConfig {
    /// A file nobody has written to for this long is uploaded without being asked.
    pub idle_after: Duration,
    /// The most the staging files of this process may hold at once.
    pub capacity: u64,
}

impl Default for StagingConfig {
    fn default() -> Self {
        Self {
            idle_after: Duration::from_secs(2),
            capacity: 8 * 1024 * 1024 * 1024,
        }
    }
}

/// The staged writes of a process, by the path each belongs to.
pub struct Staging {
    vfs: Arc<VfsService>,
    dir: PathBuf,
    config: StagingConfig,
    files: Mutex<HashMap<VfsPath, Arc<Staged>>>,
    room: Arc<Room>,
    uploader: Mutex<Option<JoinHandle<()>>>,
}

impl Staging {
    /// Opens the staging under `dir` for the drives of `vfs`, which shows what it stages to
    /// every gateway for as long as the table lives: what processes that are gone left behind
    /// there is swept, and the uploader of files left alone starts.
    pub async fn open(
        vfs: Arc<VfsService>,
        dir: impl Into<PathBuf>,
        config: StagingConfig,
    ) -> Result<Arc<Self>, VfsError> {
        let dir = dir.into();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|err| cannot_stage("open the staging directory", &err))?;
        sweep_leftovers(&dir).await;
        let room = Arc::new(Room::new(config.capacity));
        let staging = Arc::new(Self {
            vfs: Arc::clone(&vfs),
            dir,
            config,
            files: Mutex::new(HashMap::new()),
            room: Arc::clone(&room),
            uploader: Mutex::new(None),
        });
        // What the table stages is what every gateway sees (`vfs-semantics.md`, section 12).
        vfs.show_staging_of(&staging);
        staging.start_uploader();
        Ok(staging)
    }

    /// The staged copy of `path` for writing, shared by whoever holds one. `create` leaves it
    /// empty, as a file that is new starts; otherwise it holds what the drive has there.
    pub async fn open_write(
        self: &Arc<Self>,
        path: &VfsPath,
        create: bool,
    ) -> VfsResult<Arc<Staged>> {
        if let Some(staged) = self.live_at(path) {
            if create {
                staged.resize(0).await?;
            }
            return Ok(staged);
        }
        let made = Arc::new(if create {
            Staged::empty(path, &self.dir, Arc::clone(&self.room)).await?
        } else {
            Staged::fetched(&self.vfs, path, &self.dir, Arc::clone(&self.room)).await?
        });
        let (chosen, displaced) = {
            let mut files = lock(&self.files);
            match files.get(path).filter(|held| !held.is_hidden()) {
                // Whoever staged the path in the meantime keeps the one copy of it.
                Some(held) => (Arc::clone(held), Some(made)),
                // A sealed or orphaned copy on its way out is replaced; if it was temporarily
                // sealed and later un-sealed, it is displaced and must not resurface.
                None => {
                    let old = files.insert(path.clone(), Arc::clone(&made));
                    if let Some(ref old) = old {
                        old.orphaned.store(true, Ordering::SeqCst);
                    }
                    (made, old)
                }
            }
        };
        drop(displaced);
        if create && chosen.size() > 0 {
            chosen.resize(0).await?;
        }
        Ok(chosen)
    }

    /// Uploads what is staged at `path` and below it, each upload waiting for one in flight,
    /// then forgets any unheld clean entries.
    pub async fn settle(&self, path: &VfsPath) -> VfsResult<()> {
        for staged in self.within(path) {
            staged.upload(&self.vfs).await?;
        }
        let mut evicted = Vec::new();
        {
            let mut files = lock(&self.files);
            files.retain(|_, staged| {
                let keep = if staged.is_sealed() {
                    true
                } else if staged.is_orphaned() {
                    Arc::strong_count(staged) > 1
                } else {
                    staged.is_dirty() || Arc::strong_count(staged) > 1
                };
                if !keep {
                    evicted.push(Arc::clone(staged));
                }
                keep
            });
        }
        drop(evicted);
        Ok(())
    }

    /// Lets go of the staged copy `staged` is: what is still staged goes up, and the copy is
    /// dropped when the reference handed in was the last one besides the table's. One that
    /// other references keep alive is dropped by the uploader once nobody holds it and the
    /// drive has its content.
    pub async fn close(&self, staged: Arc<Staged>) -> VfsResult<()> {
        staged.upload(&self.vfs).await?;
        let removed = {
            let mut files = lock(&self.files);
            let listed = files.values().any(|held| Arc::ptr_eq(held, &staged));
            // The table holds one reference, the caller the other; never drop a newly dirtied
            // copy before it has reached the drive.
            if listed
                && Arc::strong_count(&staged) == 2
                && (staged.is_orphaned() || !staged.is_dirty())
            {
                let mut dropped = Vec::new();
                files.retain(|_, held| {
                    if Arc::ptr_eq(held, &staged) {
                        dropped.push(Arc::clone(held));
                        false
                    } else {
                        true
                    }
                });
                dropped
            } else {
                Vec::new()
            }
        };
        drop(removed);
        Ok(())
    }

    /// Stops the staged content at `path` and below it from being uploaded, and waits for the
    /// uploads one of them had in progress. What happens next is up to the caller: the
    /// [`Departing`] gives the files back when it is dropped, and drops them for good when
    /// [`keep_them_out`](Departing::keep_them_out) is called first.
    pub async fn seal(&self, path: &VfsPath) -> Departing {
        let sealed: Vec<Arc<Staged>> = self
            .within(path)
            .into_iter()
            .filter(|staged| !staged.is_orphaned())
            .inspect(|staged| {
                staged.seal_count.fetch_add(1, Ordering::SeqCst);
            })
            .collect();
        let departing = Departing { sealed };
        // Made before anything is waited for, so that a caller cancelled meanwhile gives the
        // files back. The content stays locked for as long as an upload of it runs.
        for staged in &departing.sealed {
            let _content = staged.content.lock().await;
        }
        departing
    }

    /// Moves what is staged at `from` and below it to `to`, so that whatever is uploaded from
    /// there lands under the new name.
    pub async fn relocate(&self, from: &VfsPath, to: &VfsPath) {
        for staged in self.within(from) {
            if staged.is_orphaned() {
                continue;
            }
            // Held while the name changes and the table is updated: no upload is in flight, and
            // no concurrent `open_write` at `moved` can race with the table swap.
            let content = staged.content.lock().await;
            let Some(rest) = staged.path().strip_prefix(from) else {
                continue;
            };
            let moved = match to.join(rest.as_str()) {
                Ok(moved) => moved,
                Err(err) => {
                    warn!(
                        path = %staged.path(),
                        target = %to,
                        error = %err,
                        "a staged file could not be given its new name"
                    );
                    continue;
                }
            };
            let displaced = {
                let mut files = lock(&self.files);
                let before = std::mem::replace(&mut *lock(&staged.path), moved.clone());
                // It leaves its old name only while it is still what answers to it.
                if files
                    .get(&before)
                    .is_some_and(|held| Arc::ptr_eq(held, &staged))
                {
                    files.remove(&before);
                }
                let old = files.insert(moved, Arc::clone(&staged));
                if let Some(ref old) = old {
                    if !Arc::ptr_eq(old, &staged) {
                        old.orphaned.store(true, Ordering::SeqCst);
                    }
                }
                old
            };
            drop(content);
            drop(displaced);
        }
    }

    /// How long the staged content of `path` is, when the drive is behind what is staged there.
    pub fn staged_size(&self, path: &VfsPath) -> Option<u64> {
        self.live_at(path).map(|staged| staged.size())
    }

    /// The files staged directly inside `dir`, by name and length.
    pub fn staged_children(&self, dir: &VfsPath) -> Vec<(String, u64)> {
        lock(&self.files)
            .iter()
            .filter(|(path, staged)| {
                path.parent().is_some_and(|parent| parent == *dir) && !staged.is_hidden()
            })
            .map(|(path, staged)| {
                (
                    path.file_name().unwrap_or_default().to_owned(),
                    staged.size(),
                )
            })
            .collect()
    }

    /// Reads the staged content of `path` without waiting for whoever writes it. `None` when
    /// nothing is staged there; the staged content may be shorter than the reader hoped, and
    /// then it simply ends.
    pub async fn read_staged(
        &self,
        path: &VfsPath,
        offset: u64,
        size: u64,
    ) -> Option<Result<Bytes, VfsError>> {
        let staged = self.live_at(path)?;
        let want = staged.size().saturating_sub(offset).min(size);
        if want == 0 {
            return Some(Ok(Bytes::new()));
        }
        Some(staged.read_on_disk(offset, want).await)
    }

    /// Records `modified_at_ms` to be applied right after the next staged upload of `path`
    /// completes. Returns `true` if `path` has dirty staged content waiting for upload; `false`
    /// if the caller should apply the mtime directly via the VFS.
    pub async fn note_mtime(&self, path: &VfsPath, modified_at_ms: i64) -> bool {
        let Some(staged) = self.live_at(path) else {
            return false;
        };
        let mut content = staged.content.lock().await;
        if staged.is_hidden() || !content.dirty {
            return false;
        }
        content.pending_mtime = Some(modified_at_ms);
        true
    }

    /// Discards staged entries under `prefix` when a mount is unmounted.
    pub fn discard(&self, prefix: &VfsPath) {
        let mut evicted = Vec::new();
        {
            let mut files = lock(&self.files);
            files.retain(|held_path, staged| {
                if held_path == prefix || held_path.strip_prefix(prefix).is_some() {
                    staged.orphaned.store(true, Ordering::SeqCst);
                    evicted.push(Arc::clone(staged));
                    false
                } else {
                    true
                }
            });
        }
        drop(evicted);
    }

    /// The staged copy of `path`, when there is one that is still part of the namespace.
    fn live_at(&self, path: &VfsPath) -> Option<Arc<Staged>> {
        lock(&self.files)
            .get(path)
            .filter(|staged| !staged.is_hidden())
            .cloned()
    }

    /// The staged copies of `path` and of everything below it.
    fn within(&self, path: &VfsPath) -> Vec<Arc<Staged>> {
        lock(&self.files)
            .iter()
            .filter(|(held, _)| held == &path || held.strip_prefix(path).is_some())
            .map(|(_, staged)| Arc::clone(staged))
            .collect()
    }

    /// Uploads every staged file that was not written to for [`StagingConfig::idle_after`],
    /// then drops the ones nobody holds once the drive holds their content.
    async fn upload_the_idle(&self) {
        let idle: Vec<Arc<Staged>> = lock(&self.files).values().cloned().collect();
        for staged in idle {
            if staged.is_hidden() {
                continue;
            }
            let Ok(mut content) = staged.content.try_lock() else {
                continue;
            };
            if staged.is_hidden()
                || !content.dirty
                || content.last_write.elapsed() < self.config.idle_after
            {
                continue;
            }
            let path = staged.path();
            if let Err(err) = content.upload(&self.vfs, &path).await {
                warn!(
                    path = %path,
                    error = %err,
                    "a file left alone could not be uploaded; it is tried again later"
                );
            }
        }
        // Temporarily sealed entries stay in the table until their namespace operation finishes;
        // permanently orphaned entries are forgotten once nobody holds them.
        let mut evicted = Vec::new();
        {
            let mut files = lock(&self.files);
            files.retain(|_, staged| {
                let keep = if staged.is_sealed() {
                    true
                } else if staged.is_orphaned() {
                    Arc::strong_count(staged) > 1
                } else {
                    staged.is_dirty() || Arc::strong_count(staged) > 1
                };
                if !keep {
                    evicted.push(Arc::clone(staged));
                }
                keep
            });
        }
        drop(evicted);
    }

    fn start_uploader(self: &Arc<Self>) {
        let staging = Arc::downgrade(self);
        *lock(&self.uploader) = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(LOOK_EVERY).await;
                let Some(staging) = staging.upgrade() else {
                    break;
                };
                staging.upload_the_idle().await;
            }
        }));
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(uploader) = lock(&self.uploader).take() {
            uploader.abort();
        }
    }
}

/// The staged files of a path about to leave the namespace or to be replaced.
///
/// While it exists they upload nothing, and an upload one of them had in progress has run out
/// before the namespace changes. Dropped as it is, it gives the files back what they were, so a
/// change that was refused costs them nothing.
pub struct Departing {
    sealed: Vec<Arc<Staged>>,
}

impl Departing {
    /// How many staged files were stopped.
    pub fn len(&self) -> usize {
        self.sealed.len()
    }

    /// Whether no staged file was stopped.
    pub fn is_empty(&self) -> bool {
        self.sealed.is_empty()
    }

    /// The files are gone for good: what was stopped stays orphaned, never uploaded, and is
    /// forgotten by the table once nobody holds it.
    pub fn keep_them_out(mut self) {
        for staged in self.sealed.drain(..) {
            staged.orphaned.store(true, Ordering::SeqCst);
            staged.seal_count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Sealed for Departing {
    fn count(&self) -> usize {
        self.len()
    }

    fn keep_out(self: Box<Self>) {
        (*self).keep_them_out();
    }
}

/// What the table stages is what every gateway sees through the `VfsService` it was opened for.
#[async_trait]
impl StagedView for Staging {
    fn staged_size(&self, path: &VfsPath) -> Option<u64> {
        Staging::staged_size(self, path)
    }

    fn staged_children(&self, dir: &VfsPath) -> Vec<(String, u64)> {
        Staging::staged_children(self, dir)
    }

    async fn read_staged(
        &self,
        path: &VfsPath,
        offset: u64,
        size: u64,
    ) -> Option<VfsResult<Bytes>> {
        Staging::read_staged(self, path, offset, size).await
    }

    async fn settle(&self, path: &VfsPath) -> VfsResult<()> {
        Staging::settle(self, path).await
    }

    async fn seal(&self, path: &VfsPath) -> Box<dyn Sealed> {
        Box::new(Staging::seal(self, path).await)
    }

    async fn relocate(&self, from: &VfsPath, to: &VfsPath) {
        Staging::relocate(self, from, to).await;
    }

    fn discard(&self, prefix: &VfsPath) {
        Staging::discard(self, prefix);
    }
}

impl Drop for Departing {
    fn drop(&mut self) {
        for staged in &self.sealed {
            staged.seal_count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// One file staged for writing, shared by every handle the gateways hold on it.
pub struct Staged {
    /// Where the staged content is, for whoever reads without waiting for a writer.
    on_disk: PathBuf,
    /// Where the file lives now; it follows a rename.
    path: Mutex<VfsPath>,
    /// The length of the staged content, as last told by whoever changed it.
    len: AtomicU64,
    /// Active temporary seals pausing uploads during namespace changes.
    seal_count: AtomicUsize,
    /// The file permanently left the namespace: nothing is uploaded from here.
    orphaned: AtomicBool,
    content: Locked<Content>,
    room: Arc<Room>,
}

/// The staged content of a file and what is known about it, changed under the lock of [`Staged`].
struct Content {
    file: StagingFile,
    /// Staged content the drive does not hold yet.
    dirty: bool,
    /// Modified time requested while edits were staged, applied once the upload finishes.
    pending_mtime: Option<i64>,
    /// When the staged content was last changed, or when an upload of it last failed.
    last_write: Instant,
}

impl Content {
    /// Uploads the staged content. Says whether it went up.
    async fn upload(&mut self, vfs: &VfsService, path: &VfsPath) -> Result<bool, VfsError> {
        if !self.dirty {
            return Ok(false);
        }
        match self.file.upload(vfs, path).await {
            Ok(meta) => {
                self.dirty = false;
                if let Some(ms) = self.pending_mtime.take() {
                    if let Err(err) = vfs.set_mtime(path, ms).await {
                        warn!(
                            path = %path,
                            error = %err,
                            "could not apply staged modified time after upload"
                        );
                    }
                }
                debug!(
                    path = %path,
                    size = meta.size,
                    "uploaded the staged content of a file"
                );
                Ok(true)
            }
            Err(err) => {
                // A failed upload waits as long as a fresh one before it is tried again.
                self.last_write = Instant::now();
                Err(err)
            }
        }
    }
}

impl Staged {
    /// An empty staged copy of a file that is new at `path`.
    async fn empty(path: &VfsPath, dir: &Path, room: Arc<Room>) -> Result<Self, VfsError> {
        let file = StagingFile::create(dir)
            .await
            .map_err(|err| cannot_stage("create a staging file", &err))?;
        Ok(Self {
            on_disk: file.on_disk().to_path_buf(),
            path: Mutex::new(path.clone()),
            len: AtomicU64::new(0),
            seal_count: AtomicUsize::new(0),
            orphaned: AtomicBool::new(false),
            content: Locked::new(Content {
                file,
                dirty: true,
                pending_mtime: None,
                last_write: Instant::now(),
            }),
            room,
        })
    }

    /// The content the drive holds at `path`, staged for writing.
    async fn fetched(
        vfs: &VfsService,
        path: &VfsPath,
        dir: &Path,
        room: Arc<Room>,
    ) -> Result<Self, VfsError> {
        // The size comes from the drive itself: a stale cached one would take the wrong room.
        let meta = vfs.stat_with(path, CacheMode::Bypass).await?;
        if meta.kind != EntryKind::File {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        let size = meta.size;
        let reservation = Reservation::take(&room, size)?;
        let mut file = StagingFile::create(dir)
            .await
            .map_err(|err| cannot_stage("create a staging file", &err))?;
        file.fetch_sized(vfs, path, size, None).await?;
        reservation.commit();
        Ok(Self {
            on_disk: file.on_disk().to_path_buf(),
            path: Mutex::new(path.clone()),
            len: AtomicU64::new(size),
            seal_count: AtomicUsize::new(0),
            orphaned: AtomicBool::new(false),
            content: Locked::new(Content {
                file,
                dirty: false,
                pending_mtime: None,
                last_write: Instant::now(),
            }),
            room,
        })
    }

    /// Where the file lives now; it follows a rename.
    pub fn path(&self) -> VfsPath {
        lock(&self.path).clone()
    }

    /// How long the staged content is, as far as whoever changed it last has told.
    pub fn size(&self) -> u64 {
        self.len.load(Ordering::SeqCst)
    }

    /// Whether the file permanently left the namespace, so that nothing staged here is uploaded.
    pub fn is_orphaned(&self) -> bool {
        self.orphaned.load(Ordering::SeqCst)
    }

    /// Whether a namespace mutation currently holds this entry sealed.
    fn is_sealed(&self) -> bool {
        self.seal_count.load(Ordering::SeqCst) > 0
    }

    /// Whether this staged entry is hidden from readers and idle uploads.
    fn is_hidden(&self) -> bool {
        self.is_orphaned() || self.is_sealed()
    }

    /// The bytes at `offset`, at most `size` of them, cut at the end of the staged content.
    pub async fn read_at(&self, offset: u64, size: usize) -> Result<Vec<u8>, VfsError> {
        self.content.lock().await.file.read_at(offset, size).await
    }

    /// Writes at `offset`; a gap left between the end of the content and `offset` reads back
    /// as zeros.
    pub async fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), VfsError> {
        if data.is_empty() {
            return Ok(());
        }
        let mut content = self.content.lock().await;
        let before = content.file.size();
        let after = offset.saturating_add(data.len() as u64).max(before);
        let more = after - before;
        let reservation = Reservation::take(&self.room, more)?;
        content.file.write_at(offset, data).await?;
        reservation.commit();
        self.edited(&mut content);
        Ok(())
    }

    /// Grows (with zeros) or cuts the staged content to `len` bytes.
    pub async fn resize(&self, len: u64) -> Result<(), VfsError> {
        let mut content = self.content.lock().await;
        let before = content.file.size();
        let more = len.saturating_sub(before);
        let reservation = Reservation::take(&self.room, more)?;
        content.file.resize(len).await?;
        reservation.commit();
        self.room.give_back(before.saturating_sub(len));
        self.edited(&mut content);
        Ok(())
    }

    /// Uploads the staged content, unless the drive holds it or the file is gone for good.
    /// Says whether it went up.
    pub async fn upload(&self, vfs: &VfsService) -> VfsResult<bool> {
        let mut content = self.content.lock().await;
        // Judged under the lock: the file may have left the namespace while this waited.
        if self.is_hidden() {
            return Ok(false);
        }
        content.upload(vfs, &self.path()).await
    }

    /// Whether staged content is waiting to reach the drive.
    fn is_dirty(&self) -> bool {
        self.content
            .try_lock()
            .map_or(true, |content| content.dirty)
    }

    /// Notes that the staged content changed.
    fn edited(&self, content: &mut Content) {
        content.dirty = true;
        content.pending_mtime = None;
        content.last_write = Instant::now();
        self.len.store(content.file.size(), Ordering::SeqCst);
    }

    /// [`read_at`](Self::read_at) straight from the staging file, for whoever must not wait
    /// for a writer: up to `want` bytes from `offset`, ending early if truncated concurrently.
    async fn read_on_disk(&self, offset: u64, want: u64) -> Result<Bytes, VfsError> {
        let take =
            usize::try_from(want).map_err(|_| VfsError::InvalidRange { offset, size: want })?;
        let mut file = tokio::fs::File::open(&self.on_disk)
            .await
            .map_err(|err| cannot_stage("open a staged file for reading", &err))?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|err| cannot_stage("seek in a staged file", &err))?;
        let mut data = Vec::with_capacity(take.min(64 * 1024));
        file.take(want)
            .read_to_end(&mut data)
            .await
            .map_err(|err| cannot_stage("read a staged file", &err))?;
        Ok(Bytes::from(data))
    }
}

/// RAII guard for [`Room`] bytes reserved across an async I/O step; returns the reservation if
/// dropped early (error or task cancellation) before `commit`.
struct Reservation {
    room: Arc<Room>,
    bytes: u64,
}

impl Reservation {
    fn take(room: &Arc<Room>, bytes: u64) -> Result<Self, VfsError> {
        if !room.take(bytes) {
            return Err(VfsError::Backend(NO_ROOM.to_string()));
        }
        Ok(Self {
            room: Arc::clone(room),
            bytes,
        })
    }

    fn commit(mut self) {
        self.bytes = 0;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.room.give_back(self.bytes);
        }
    }
}

impl fmt::Debug for Staged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Staged")
            .field("path", &self.path())
            .field("size", &self.size())
            .field("orphaned", &self.is_orphaned())
            .finish()
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        self.room.give_back(self.len.load(Ordering::SeqCst));
    }
}

/// What the staging files of the process take on the local disk, and how much they may take.
struct Room {
    taken: AtomicU64,
    capacity: u64,
}

impl Room {
    fn new(capacity: u64) -> Self {
        Self {
            taken: AtomicU64::new(0),
            capacity,
        }
    }

    /// Takes `bytes` of room, when that much is left.
    fn take(&self, bytes: u64) -> bool {
        self.taken
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |taken| {
                taken
                    .checked_add(bytes)
                    .filter(|want| *want <= self.capacity)
            })
            .is_ok()
    }

    fn give_back(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut underflowed = false;
        let _ = self
            .taken
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |taken| {
                underflowed = taken < bytes;
                Some(taken.saturating_sub(bytes))
            });
        if underflowed {
            warn!(
                bytes,
                "staging room accounting tried to return more bytes than taken"
            );
        }
    }
}

/// Removes the staging files that processes which are gone left behind in `dir`.
///
/// Whoever opens a staging directory calls this: what a gateway that was killed or crashed had
/// staged belongs to nobody any more, and the files keep the space they take.
pub async fn sweep_leftovers(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Some(pid) = owner_of(&entry.file_name()) else {
            continue;
        };
        if process_is_alive(pid) {
            continue;
        }
        match tokio::fs::remove_file(entry.path()).await {
            Ok(()) => debug!(
                file = %entry.path().display(),
                "removed a staging file a process that is gone left behind"
            ),
            Err(err) => warn!(
                file = %entry.path().display(),
                error = %err,
                "a staging file a process that is gone left behind could not be removed"
            ),
        }
    }
}

/// The process a staging file was made for, when the name is one of ours.
fn owner_of(name: &OsStr) -> Option<u32> {
    let name = name.to_str()?;
    let (pid, rest) = name.split_once('-')?;
    if !rest
        .strip_suffix(".part")?
        .bytes()
        .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    // A process id is what `kill` takes: positive, and no wider than a `pid_t`.
    pid.parse()
        .ok()
        .filter(|pid| (1..=i32::MAX as u32).contains(pid))
}

/// Whether a process with that id is running. A process that is there but is not ours to
/// signal counts as running.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    // Safety: signal 0 only asks whether the process is there.
    let asked = unsafe { libc::kill(pid as libc::pid_t, 0) };
    asked == 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

/// Where there is no way to ask, nothing is assumed to be gone.
#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

fn cannot_stage(what: &str, err: &std::io::Error) -> VfsError {
    VfsError::Internal(format!("cannot {what}: {err}"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The maps behind these locks stay consistent whatever happened to other threads.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use x_disk_core::{ByteStream, StorageDriver};
    use x_disk_spec::{DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsResult};

    use super::*;

    /// A drive that holds what it was last given, on its own time.
    struct Drive {
        /// The files by path, and an empty entry ending in `/` for each directory made.
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        /// Lets a test hold an upload for as long as it wants.
        gate: Mutex<Option<Arc<UploadGate>>>,
        refuses: AtomicBool,
        refuses_deletes: AtomicBool,
        writes: AtomicUsize,
    }

    /// Holds uploads until the test lets them go.
    struct UploadGate {
        entered: AtomicUsize,
        open: AtomicBool,
    }

    impl UploadGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entered: AtomicUsize::new(0),
                open: AtomicBool::new(false),
            })
        }

        async fn pass(&self) {
            self.entered.fetch_add(1, Ordering::SeqCst);
            while !self.open.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        /// Waits until an upload is held.
        async fn entered(&self) {
            while self.entered.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }

        fn open(&self) {
            self.open.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for UploadGate {
        fn drop(&mut self) {
            self.open();
        }
    }

    #[async_trait]
    impl StorageDriver for Drive {
        fn driver_id(&self) -> &str {
            "staging-test"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Memory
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
            let files = lock(&self.files);
            let raw = path.as_str();
            let under = raw.trim_end_matches('/');
            let held = files.contains_key(raw);
            let dir = files.keys().any(|key| {
                key.strip_prefix(under)
                    .is_some_and(|rest| rest.starts_with('/'))
            });
            if !held && !dir {
                return Err(VfsError::NotFound(raw.to_string()));
            }
            Ok(EntryMeta {
                path: raw.to_owned(),
                name: path.file_name().unwrap_or("/").to_owned(),
                kind: if held {
                    EntryKind::File
                } else {
                    EntryKind::Directory
                },
                size: if held { files[raw].len() as u64 } else { 0 },
                etag: None,
                mime_type: None,
                modified_at_ms: None,
            })
        }

        async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            let inside = format!("{}/", path.as_str().trim_end_matches('/'));
            let mut children: Vec<String> = lock(&self.files)
                .keys()
                .filter_map(|key| key.strip_prefix(&inside))
                .filter_map(|rest| rest.split('/').next())
                .filter(|name| !name.is_empty())
                .map(|name| format!("{inside}{name}"))
                .collect();
            children.sort();
            children.dedup();
            let mut out = Vec::new();
            for child in children {
                out.push(self.stat(&VfsPath::parse(&child)?).await?);
            }
            Ok(out)
        }

        async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
            let files = lock(&self.files);
            let content = files
                .get(path.as_str())
                .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
            let start = range.offset.min(content.len() as u64) as usize;
            let end = match range.length {
                Some(len) => start.saturating_add(len as usize),
                None => content.len(),
            }
            .min(content.len());
            Ok(Bytes::copy_from_slice(&content[start..end]))
        }

        async fn write_stream(
            &self,
            path: &VfsPath,
            mut body: ByteStream,
            _size_hint: Option<u64>,
        ) -> VfsResult<EntryMeta> {
            use futures::StreamExt;

            self.writes.fetch_add(1, Ordering::SeqCst);
            if self.refuses.load(Ordering::SeqCst) {
                return Err(VfsError::Backend("the drive refuses writes".to_string()));
            }
            let gate = lock(&self.gate).clone();
            if let Some(gate) = gate {
                gate.pass().await;
            }
            let mut data = Vec::new();
            while let Some(chunk) = body.next().await {
                data.extend_from_slice(&chunk?);
            }
            lock(&self.files).insert(path.as_str().to_owned(), data);
            self.stat(path).await
        }

        async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
            self.write_stream(
                path,
                Box::pin(futures::stream::once(async move { Ok(data) })),
                None,
            )
            .await
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            lock(&self.files)
                .entry(format!("{}/", path.as_str()))
                .or_default();
            self.stat(path).await
        }

        async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
            let inside = format!("{}/", from.as_str());
            let moved: Vec<String> = lock(&self.files)
                .keys()
                .filter(|held| held.as_str() == from.as_str() || held.starts_with(&inside))
                .cloned()
                .collect();
            if moved.is_empty() {
                return Err(VfsError::NotFound(from.to_string()));
            }
            // The lock is let go of at the end of the block, before anything is awaited.
            {
                let mut renamed = lock(&self.files);
                for before in &moved {
                    let after = format!(
                        "{}{}",
                        to.as_str(),
                        before.strip_prefix(from.as_str()).unwrap_or_default()
                    );
                    let content = renamed.remove(before).unwrap_or_default();
                    renamed.insert(after, content);
                }
            }
            self.stat(to).await
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            if self.refuses_deletes.load(Ordering::SeqCst) {
                return Err(VfsError::Backend("the drive refuses deletes".to_string()));
            }
            let mut files = lock(&self.files);
            let raw = path.as_str();
            if files.remove(raw).is_some() {
                return Ok(());
            }
            let inside = format!("{raw}/");
            let below: Vec<String> = files
                .keys()
                .filter(|held| held.starts_with(&inside))
                .cloned()
                .collect();
            if below.is_empty() {
                return Err(VfsError::NotFound(raw.to_string()));
            }
            for held in below {
                files.remove(&held);
            }
            Ok(())
        }
    }

    fn drive() -> (Arc<VfsService>, Arc<Drive>) {
        let drive = Arc::new(Drive {
            files: Mutex::new(BTreeMap::from([("/dir/".to_string(), Vec::new())])),
            gate: Mutex::new(None),
            refuses: AtomicBool::new(false),
            refuses_deletes: AtomicBool::new(false),
            writes: AtomicUsize::new(0),
        });
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/drive").unwrap(), drive.clone())
            .unwrap();
        (vfs, drive)
    }

    /// A staging table, whose content the `VfsService` shows to every gateway.
    async fn shown_staging(
        vfs: &Arc<VfsService>,
        dir: &Path,
        config: StagingConfig,
    ) -> Arc<Staging> {
        staging(vfs, dir, config).await
    }

    /// Settings under which nothing is uploaded unless a test asks for it.
    fn patient() -> StagingConfig {
        StagingConfig {
            idle_after: Duration::from_secs(3600),
            ..StagingConfig::default()
        }
    }

    async fn staging(vfs: &Arc<VfsService>, dir: &Path, config: StagingConfig) -> Arc<Staging> {
        Staging::open(Arc::clone(vfs), dir, config).await.unwrap()
    }

    fn path(raw: &str) -> VfsPath {
        VfsPath::parse(raw).unwrap()
    }

    /// What the drive holds at `raw`, which is the drive's own path, without the mount.
    fn held(drive: &Drive, raw: &str) -> Vec<u8> {
        lock(&drive.files).get(raw).cloned().unwrap_or_default()
    }

    /// Waits up to `within` for `what` to hold.
    async fn until(within: Duration, what: impl Fn() -> bool) {
        for _ in 0..within.as_millis() as usize / 5 + 200 {
            if what() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn staged_files(dir: &tempfile::TempDir) -> usize {
        std::fs::read_dir(dir.path()).unwrap().count()
    }

    #[tokio::test]
    async fn a_file_staged_for_writing_is_one_copy_for_everyone_and_goes_up_when_let_go() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(&vfs, dir.path(), patient()).await;
        drive
            .write(&path("/dir/a"), Bytes::from_static(b"old"))
            .await
            .unwrap();
        let a = path("/drive/dir/a");

        // A file that is there comes as the drive holds it; one that is new starts empty.
        let first = staging.open_write(&a, false).await.unwrap();
        let again = staging.open_write(&a, false).await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "two copies of one file were staged"
        );
        assert_eq!(first.read_at(0, 100).await.unwrap(), b"old");
        let b = path("/drive/dir/b");
        let second = staging.open_write(&b, true).await.unwrap();
        assert_eq!(second.read_at(0, 100).await.unwrap(), b"");
        assert_eq!(staging.staged_children(&path("/drive/dir")).len(), 2);

        first.write_at(1, b"NEW").await.unwrap();
        // Whoever else holds the file reads the same content.
        assert_eq!(again.read_at(0, 100).await.unwrap(), b"oNEW");
        // The drive is behind what is staged, and a reader is told as much without waiting.
        assert_eq!(staging.staged_size(&a), Some(4));
        assert_eq!(held(&drive, "/dir/a"), b"old");
        // Whoever reads through the VFS gets what is staged, not what the drive holds.
        assert_eq!(
            vfs.read_range(&a, ReadRange::full()).await.unwrap(),
            &b"oNEW"[..]
        );
        assert_eq!(
            staging.read_staged(&a, 1, 3).await.unwrap().unwrap(),
            &b"NEW"[..]
        );

        // Letting go uploads what is staged; the copy stays while another holder has it.
        staging.close(Arc::clone(&first)).await.unwrap();
        assert_eq!(held(&drive, "/dir/a"), b"oNEW");
        assert!(
            staging.staged_size(&a).is_some(),
            "another holder still has it"
        );
        drop(first);
        // The last one to let go hands in its reference, and the copy goes with it.
        staging.close(again).await.unwrap();
        assert_eq!(staging.staged_size(&a), None);
        // A new file that is let go goes up empty, as the gateway that created it promised it.
        staging.close(second).await.unwrap();
        assert!(lock(&staging.files).is_empty());
        assert_eq!(held(&drive, "/dir/b"), b"");
    }

    #[tokio::test]
    async fn a_file_nobody_writes_to_is_uploaded_on_its_own() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let idle_after = Duration::from_millis(150);
        let staging = staging(
            &vfs,
            dir.path(),
            StagingConfig {
                idle_after,
                ..StagingConfig::default()
            },
        )
        .await;
        let file = path("/drive/dir/idle");
        let staged = staging.open_write(&file, true).await.unwrap();

        // Written to now and then: nothing goes up while the writes keep coming.
        for _ in 0..4 {
            staged.write_at(0, b"busy").await.unwrap();
            tokio::time::sleep(idle_after / 2).await;
        }
        assert!(held(&drive, "/dir/idle").is_empty());

        // Left alone: it goes up by itself, once.
        staged.resize(0).await.unwrap();
        staged.write_at(0, b"done").await.unwrap();
        until(idle_after * 4, || {
            lock(&drive.files).contains_key("/dir/idle")
        })
        .await;
        assert_eq!(held(&drive, "/dir/idle"), b"done");
        let writes = drive.writes.load(Ordering::SeqCst);
        tokio::time::sleep(LOOK_EVERY * 3).await;
        assert_eq!(
            drive.writes.load(Ordering::SeqCst),
            writes,
            "uploaded again"
        );

        // A failed upload is not given up: the file stays staged and is tried again until it
        // goes.
        drive.refuses.store(true, Ordering::SeqCst);
        staged.write_at(4, b"!").await.unwrap();
        let before = drive.writes.load(Ordering::SeqCst);
        until(idle_after * 8, || {
            drive.writes.load(Ordering::SeqCst) > before
        })
        .await;
        assert_eq!(held(&drive, "/dir/idle"), b"done");
        assert_eq!(staging.staged_size(&file), Some(5));
        drive.refuses.store(false, Ordering::SeqCst);
        until(Duration::from_secs(2), || {
            lock(&drive.files)
                .get("/dir/idle")
                .is_some_and(|held| held == b"done!")
        })
        .await;

        // Nobody holds the file any longer and the drive has its content: the copy is dropped.
        drop(staged);
        until(idle_after * 8, || staging.staged_size(&file).is_none()).await;
        assert!(lock(&staging.files).is_empty());
    }

    #[tokio::test]
    async fn deleting_waits_for_an_upload_in_flight_and_keeps_the_file_from_coming_back() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(&vfs, dir.path(), patient()).await;
        let gate = UploadGate::new();
        *lock(&drive.gate) = Some(Arc::clone(&gate));
        let file = path("/drive/dir/a");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"half").await.unwrap();

        // An upload is held inside the drive while the file is sealed: the seal waits for it.
        let (held_vfs, held_file) = (Arc::clone(&vfs), Arc::clone(&staged));
        let upload = tokio::spawn(async move { held_file.upload(&held_vfs).await });
        gate.entered().await;
        // A reader is answered from the staging file all the same, without waiting.
        assert_eq!(
            staging.read_staged(&file, 1, 3).await.unwrap().unwrap(),
            &b"alf"[..]
        );
        let (sealing, sealed_path) = (Arc::clone(&staging), file.clone());
        let sealer = tokio::spawn(async move { sealing.seal(&sealed_path).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !sealer.is_finished(),
            "sealed while an upload was in flight"
        );
        gate.open();
        let departing = sealer.await.unwrap();
        assert!(
            upload.await.unwrap().unwrap(),
            "the upload in flight was cut short"
        );
        assert_eq!(held(&drive, "/dir/a"), b"half");
        assert_eq!(departing.len(), 1);
        assert_eq!(staging.staged_size(&file), None, "hidden on its way out");

        // Gone for good: whatever is written to the copy from here on goes up never.
        departing.keep_them_out();
        staged.write_at(4, b"!").await.unwrap();
        let writes = drive.writes.load(Ordering::SeqCst);
        assert!(!staged.upload(&vfs).await.unwrap());
        assert_eq!(drive.writes.load(Ordering::SeqCst), writes);
        // An orphan nobody holds is forgotten.
        drop(staged);
        until(LOOK_EVERY * 6, || lock(&staging.files).is_empty()).await;
    }

    #[tokio::test]
    async fn a_refused_delete_leaves_the_staged_file_as_it_was() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(&vfs, dir.path(), patient()).await;
        let file = path("/drive/dir/a");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"kept").await.unwrap();

        // Stopped, and then let go of without the file going: it uploads as before.
        let departing = staging.seal(&file).await;
        assert_eq!(departing.len(), 1);
        assert_eq!(staging.staged_size(&file), None);
        drop(departing);
        assert!(!staged.is_orphaned());
        assert_eq!(staging.staged_size(&file), Some(4));
        assert!(staged.upload(&vfs).await.unwrap());
        assert_eq!(held(&drive, "/dir/a"), b"kept");
    }

    #[tokio::test]
    async fn a_file_opened_for_writing_while_it_is_being_deleted_is_a_new_one() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(&vfs, dir.path(), patient()).await;
        let file = path("/drive/dir/a");
        let old = staging.open_write(&file, true).await.unwrap();
        old.write_at(0, b"old").await.unwrap();

        // The drive is still busy deleting the file when somebody else creates it again.
        let departing = staging.seal(&file).await;
        let new = staging.open_write(&file, true).await.unwrap();
        assert!(!Arc::ptr_eq(&new, &old));
        assert!(!new.is_orphaned(), "taken along with the file it replaces");
        assert_eq!(staging.staged_size(&file), Some(0));
        departing.keep_them_out();
        new.write_at(0, b"new").await.unwrap();
        assert!(new.upload(&vfs).await.unwrap());
        assert_eq!(held(&drive, "/dir/a"), b"new");

        // Creating a file that is staged already empties the one copy of it.
        let again = staging.open_write(&file, true).await.unwrap();
        assert!(Arc::ptr_eq(&again, &new));
        assert_eq!(new.size(), 0);
    }

    #[tokio::test]
    async fn renaming_takes_the_staged_content_along() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(&vfs, dir.path(), patient()).await;
        drive.mkdir(&path("/dir/from")).await.unwrap();
        drive.mkdir(&path("/dir/to")).await.unwrap();
        let inside = staging
            .open_write(&path("/drive/dir/from/x"), true)
            .await
            .unwrap();
        let outside = staging
            .open_write(&path("/drive/dir/y"), true)
            .await
            .unwrap();
        inside.write_at(0, b"moved").await.unwrap();
        outside.write_at(0, b"stay").await.unwrap();

        staging
            .relocate(&path("/drive/dir/from"), &path("/drive/dir/to"))
            .await;
        assert_eq!(staging.staged_size(&path("/drive/dir/from/x")), None);
        assert_eq!(staging.staged_size(&path("/drive/dir/to/x")), Some(5));
        assert_eq!(staging.staged_size(&path("/drive/dir/y")), Some(4));
        assert_eq!(inside.path(), path("/drive/dir/to/x"));

        // What goes up later lands under the new name.
        staging.close(inside).await.unwrap();
        staging.close(outside).await.unwrap();
        assert!(held(&drive, "/dir/from/x").is_empty());
        assert_eq!(held(&drive, "/dir/to/x"), b"moved");
        assert_eq!(held(&drive, "/dir/y"), b"stay");
    }

    #[tokio::test]
    async fn the_room_of_the_staging_files_is_limited() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(
            &vfs,
            dir.path(),
            StagingConfig {
                capacity: 20,
                ..patient()
            },
        )
        .await;
        drive
            .write(&path("/dir/big"), Bytes::from_static(&[7; 16]))
            .await
            .unwrap();
        drive
            .write(&path("/dir/huge"), Bytes::from_static(&[9; 21]))
            .await
            .unwrap();
        let big = path("/drive/dir/big");
        let huge = path("/drive/dir/huge");

        // A file bigger than all the room is refused before a byte of it is staged.
        let error = staging.open_write(&huge, false).await.unwrap_err();
        assert!(error.to_string().contains(NO_ROOM), "{error}");
        assert_eq!(staged_files(&dir), 0);

        // A file that does not fit next to what is staged already is refused the same way.
        let a = staging
            .open_write(&path("/drive/dir/a"), true)
            .await
            .unwrap();
        a.write_at(0, &[1; 8]).await.unwrap();
        let error = staging.open_write(&big, false).await.unwrap_err();
        assert!(error.to_string().contains(NO_ROOM), "{error}");
        assert_eq!(staging.staged_size(&big), None);

        // A write that would take the staging past its room changes nothing.
        let error = a.write_at(8, &[1; 13]).await.unwrap_err();
        assert!(error.to_string().contains(NO_ROOM), "{error}");
        assert_eq!(a.size(), 8);
        a.write_at(8, &[1; 12]).await.unwrap();
        assert_eq!(a.size(), 20);

        // Uploading and letting go gives the room back.
        staging.close(a).await.unwrap();
        let fetched = staging.open_write(&big, false).await.unwrap();
        assert_eq!(fetched.read_at(0, 100).await.unwrap(), &[7; 16][..]);
    }

    // 判断进程是否存活是清扫的前提，这只在 Unix 上可移植地成立（Windows 一律视为存活、不清扫）。
    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_gone_process_left_behind_is_swept_and_what_a_live_one_stages_stays() {
        let (vfs, _) = drive();
        let dir = tempfile::tempdir().unwrap();
        // Far past any id the system hands out, so that no process can come to life under it.
        let gone = dir.path().join(file::file_name(i32::MAX as u32 - 1, 0));
        let mine = dir.path().join(file::file_name(std::process::id(), 0));
        let other = dir.path().join("notes.txt");
        std::fs::write(&gone, b"left behind").unwrap();
        std::fs::write(&mine, b"in use").unwrap();
        std::fs::write(&other, b"not ours").unwrap();

        let staging = staging(&vfs, dir.path(), patient()).await;
        assert!(!gone.exists(), "swept: the process that made it is gone");
        assert!(mine.exists(), "kept: the process that made it is running");
        assert!(other.exists(), "kept: not a staging file");
        drop(staging);
    }

    #[tokio::test]
    async fn settling_uploads_a_whole_tree_and_waits_for_what_was_in_flight() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = staging(&vfs, dir.path(), patient()).await;
        drive.mkdir(&path("/dir/from/inner")).await.unwrap();
        for raw in ["/drive/dir/from/top", "/drive/dir/from/inner/deep"] {
            let staged = staging.open_write(&path(raw), true).await.unwrap();
            staged.write_at(0, b"staged").await.unwrap();
        }
        let elsewhere = staging
            .open_write(&path("/drive/dir/elsewhere"), true)
            .await
            .unwrap();
        elsewhere.write_at(0, b"stays").await.unwrap();

        // One upload is held inside the drive: settling waits for it and uploads the rest.
        let gate = UploadGate::new();
        *lock(&drive.gate) = Some(Arc::clone(&gate));
        let from = path("/drive/dir/from");
        let ((), settled) = tokio::join!(
            async {
                gate.entered().await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                gate.open();
            },
            staging.settle(&from),
        );
        settled.unwrap();
        assert_eq!(held(&drive, "/dir/from/top"), b"staged");
        assert_eq!(held(&drive, "/dir/from/inner/deep"), b"staged");
        // What lies outside the tree is left alone.
        assert!(held(&drive, "/dir/elsewhere").is_empty());
        assert_eq!(staging.staged_size(&path("/drive/dir/elsewhere")), Some(5));
    }

    #[tokio::test]
    async fn what_the_table_stages_is_what_the_vfs_shows_every_gateway() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = shown_staging(&vfs, dir.path(), patient()).await;
        let file = path("/drive/dir/new.txt");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"half written").await.unwrap();

        // A file the drive does not hold yet is there for every gateway, as long as what is
        // staged for it.
        let meta = vfs.stat(&file).await.unwrap();
        assert_eq!((meta.kind, meta.size), (EntryKind::File, 12));
        let names: Vec<String> = vfs
            .list(&path("/drive/dir"))
            .await
            .unwrap()
            .into_iter()
            .map(|meta| meta.name)
            .collect();
        assert_eq!(names, ["new.txt"]);
        assert_eq!(
            vfs.read_range(&file, ReadRange::slice(5, 100))
                .await
                .unwrap(),
            &b"written"[..]
        );
        assert_eq!(
            vfs.read_range(&file, ReadRange::slice(12, 1)).await,
            Err(VfsError::InvalidRange {
                offset: 12,
                size: 12
            })
        );

        // Let go of: the drive holds it, nothing is staged there any longer, and it reads the
        // same through the drive.
        staging.close(staged).await.unwrap();
        assert_eq!(held(&drive, "/dir/new.txt"), b"half written");
        assert_eq!(staging.staged_size(&file), None);
        assert_eq!(
            vfs.read_range(&file, ReadRange::full()).await.unwrap(),
            &b"half written"[..]
        );
        assert_eq!(vfs.stat(&file).await.unwrap().size, 12);
    }

    #[tokio::test]
    async fn a_write_through_the_vfs_replaces_what_is_staged_and_it_does_not_come_back() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let idle_after = Duration::from_millis(150);
        let staging = shown_staging(
            &vfs,
            dir.path(),
            StagingConfig {
                idle_after,
                ..StagingConfig::default()
            },
        )
        .await;
        let file = path("/drive/dir/a");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"stale edit").await.unwrap();

        // Another gateway writes through: what was staged there is replaced for good.
        vfs.write(&file, Bytes::from_static(b"put")).await.unwrap();
        assert!(staged.is_orphaned());
        assert_eq!(staging.staged_size(&file), None);
        assert_eq!(
            vfs.read_range(&file, ReadRange::full()).await.unwrap(),
            &b"put"[..]
        );
        // Left alone for longer than it takes anything staged to go up: nothing does.
        tokio::time::sleep(LOOK_EVERY * 4 + idle_after * 2).await;
        assert_eq!(held(&drive, "/dir/a"), b"put");
        assert_eq!(
            drive.writes.load(Ordering::SeqCst),
            1,
            "only the write through reached the drive"
        );
    }

    #[tokio::test]
    async fn deleting_through_the_vfs_stops_the_staged_copy_for_good() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = shown_staging(&vfs, dir.path(), patient()).await;
        let file = path("/drive/dir/a");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"half written").await.unwrap();

        // The drive never had the file; deleting it goes all the same.
        vfs.delete(&file).await.unwrap();
        assert!(staged.is_orphaned());
        assert_eq!(staging.staged_size(&file), None);
        assert!(matches!(vfs.stat(&file).await, Err(VfsError::NotFound(_))));
        assert!(!staged.upload(&vfs).await.unwrap());
        assert_eq!(drive.writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_delete_the_drive_refuses_leaves_the_staged_copy_able_to_upload() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = shown_staging(&vfs, dir.path(), patient()).await;
        let file = path("/drive/dir/a");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"kept").await.unwrap();

        drive.refuses_deletes.store(true, Ordering::SeqCst);
        assert!(vfs.delete(&file).await.is_err());
        assert!(!staged.is_orphaned());
        assert_eq!(staging.staged_size(&file), Some(4));
        drive.refuses_deletes.store(false, Ordering::SeqCst);
        staging.close(staged).await.unwrap();
        assert_eq!(held(&drive, "/dir/a"), b"kept");
    }

    #[tokio::test]
    async fn renaming_through_the_vfs_uploads_first_and_the_staged_copy_follows() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = shown_staging(&vfs, dir.path(), patient()).await;
        let from = path("/drive/dir/a");
        let to = path("/drive/dir/b");
        let moved = staging.open_write(&from, true).await.unwrap();
        moved.write_at(0, b"moved").await.unwrap();
        let replaced = staging.open_write(&to, true).await.unwrap();
        replaced.write_at(0, b"stale").await.unwrap();

        vfs.rename(&from, &to).await.unwrap();
        // The drive was given the edits before anything moved.
        assert_eq!(held(&drive, "/dir/b"), b"moved");
        assert!(held(&drive, "/dir/a").is_empty());
        // What was staged for the file follows it; what was staged for the file it replaced
        // is out for good.
        assert_eq!(moved.path(), to);
        assert_eq!(staging.staged_size(&to), Some(5));
        assert!(replaced.is_orphaned());

        // Writing goes on under the new name.
        moved.write_at(5, b"!").await.unwrap();
        staging.close(moved).await.unwrap();
        assert_eq!(held(&drive, "/dir/b"), b"moved!");
        assert!(held(&drive, "/dir/a").is_empty());
        assert!(!replaced.upload(&vfs).await.unwrap());
    }

    #[test]
    fn only_the_names_of_staging_files_name_a_process() {
        assert_eq!(owner_of(OsStr::new("4294967-12.part")), Some(4294967));
        assert_eq!(owner_of(OsStr::new("0-1.part")), None, "not a process");
        assert_eq!(
            owner_of(OsStr::new("4294967295-1.part")),
            None,
            "wider than a pid_t"
        );
        for not_ours in [
            "notes.txt",
            "12-part",
            "12-1.part.bak",
            "12-x.part",
            "-12-1.part",
        ] {
            assert_eq!(owner_of(OsStr::new(not_ours)), None, "{not_ours}");
        }
    }

    #[tokio::test]
    async fn slow_sealed_entry_is_not_evicted_by_idle_uploader_and_overlapping_seals_compose() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = shown_staging(&vfs, dir.path(), patient()).await;
        let file = path("/drive/dir/a");
        let staged = staging.open_write(&file, true).await.unwrap();
        staged.write_at(0, b"keep-me").await.unwrap();

        // Seal 1 starts, then background idle uploader ticks (> 250ms): sealed entry must stay.
        let seal1 = staging.seal(&file).await;
        assert!(staged.is_sealed());
        assert!(!staged.is_orphaned());
        tokio::time::sleep(LOOK_EVERY * 2).await;
        assert!(!lock(&staging.files).is_empty(), "sealed entry was evicted");

        // Overlapping seal 2 succeeds and commits keep_them_out; dropping seal 1 must NOT resurrect it.
        let seal2 = staging.seal(&file).await;
        seal2.keep_them_out();
        assert!(staged.is_orphaned());
        drop(seal1);
        assert!(
            staged.is_orphaned(),
            "dropping seal 1 resurrected an orphaned file"
        );
        assert!(!staged.upload(&vfs).await.unwrap());
        assert!(held(&drive, "/dir/a").is_empty());

        // Now test both seals dropped (both failed): entry must remain alive and uploadable.
        let file2 = path("/drive/dir/b");
        let staged2 = staging.open_write(&file2, true).await.unwrap();
        staged2.write_at(0, b"still-here").await.unwrap();
        drop(staged2);
        let s1 = staging.seal(&file2).await;
        let s2 = staging.seal(&file2).await;
        drop(s1);
        drop(s2);
        assert_eq!(staging.staged_size(&file2), Some(10));
        staging.settle(&file2).await.unwrap();
        assert_eq!(held(&drive, "/dir/b"), b"still-here");
    }

    #[tokio::test]
    async fn opening_a_directory_for_staged_write_fails_with_is_a_directory() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let staging = shown_staging(&vfs, dir.path(), patient()).await;
        drive.mkdir(&path("/dir/sub")).await.unwrap();
        let err = staging
            .open_write(&path("/drive/dir/sub"), false)
            .await
            .unwrap_err();
        assert!(matches!(err, VfsError::IsADirectory(_)), "{err}");
    }
}
