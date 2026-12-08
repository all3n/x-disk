//! A block read-ahead cache in front of any [`StorageDriver`] (`vfs-semantics.md`, section 10).
//!
//! [`ReadAheadCache`] is a driver itself: it answers `read_range` from blocks parked on the
//! local disk, and asks the wrapped driver only for what it does not hold — more than was
//! asked for when the read looks sequential. Every other operation goes straight through;
//! those that change what the backend holds also drop what the cache knows about the paths
//! they touched.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::future::join_all;
use moka::future::Cache;
use tokio::sync::OnceCell;
use x_disk_core::{
    BlockCacheObserver, ByteStream, CredentialSink, DriverFactory, StorageDriver, VfsPath,
};
use x_disk_spec::{
    BlockCacheStats, CredentialStatus, DriverCapabilities, DriverConfig, DriverKind, EntryKind,
    EntryMeta, ProxyProfile, ReadRange, VfsError, VfsResult,
};

use crate::store::{block_key, file_id_of, BlockKey, BlockStore, FileId};

/// `--cache-size`: the room the stored blocks share by default.
pub const DEFAULT_CAPACITY_BYTES: u64 = 1024 * 1024 * 1024;
/// `--cache-block-size`: bytes per block by default.
pub const DEFAULT_BLOCK_SIZE: u64 = 4 * 1024 * 1024;
/// `--cache-read-ahead`: blocks a sequential read pulls in beyond the one asked for.
pub const DEFAULT_READ_AHEAD: u32 = 3;
/// `--cache-ttl`: how long what the cache knows about a file may be used before the driver
/// is asked about it again.
pub const DEFAULT_IDENTITY_TTL: Duration = Duration::from_secs(30);

/// Files the cache keeps what it knows about, at the very most.
const FILE_STATES: u64 = 100_000;
/// Fetches under way the registry keeps before it drops the ones nobody waits for any more.
const FLIGHTS_BEFORE_SWEEP: usize = 1024;

/// What the cache needs to be told to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheConfig {
    /// Where the blocks and their index live.
    pub dir: PathBuf,
    /// The most the stored blocks may add up to.
    pub capacity_bytes: u64,
    /// Bytes per block.
    pub block_size: u64,
    /// Blocks a sequential read pulls in beyond the one asked for.
    pub read_ahead: u32,
    /// How long what the cache knows about a file may be used before the driver is asked
    /// again, which bounds how late a change made behind the gateway's back is seen.
    pub identity_ttl: Duration,
}

impl CacheConfig {
    /// The defaults of `vfs-semantics.md` section 10, below `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            capacity_bytes: DEFAULT_CAPACITY_BYTES,
            block_size: DEFAULT_BLOCK_SIZE,
            read_ahead: DEFAULT_READ_AHEAD,
            identity_ttl: DEFAULT_IDENTITY_TTL,
        }
    }
}

/// One cache directory shared by every driver the cache is put in front of: the store, the
/// settings and the counters.
pub struct BlockCache {
    store: Option<Arc<BlockStore>>,
    config: CacheConfig,
    hits: AtomicU64,
    misses: AtomicU64,
    bytes_served: AtomicU64,
    bytes_read_from_driver: AtomicU64,
    bytes_read_ahead: AtomicU64,
    evicted_blocks: AtomicU64,
    errors: AtomicU64,
}

impl BlockCache {
    /// Opens the store below `config.dir`. One that cannot be opened is not an error: reads
    /// then go straight to the drivers until the process restarts, and the metrics say so.
    pub async fn open(config: CacheConfig) -> Arc<Self> {
        let opened = BlockStore::open(&config.dir, config.capacity_bytes).await;
        let mut cache = Self::with_store(None, config);
        match opened {
            Ok(store) => cache.store = Some(Arc::new(store)),
            Err(err) => {
                tracing::error!(
                    %err,
                    dir = %cache.config.dir.display(),
                    "block cache could not be opened; reads go straight to the drivers"
                );
                cache.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        Arc::new(cache)
    }

    fn with_store(store: Option<Arc<BlockStore>>, config: CacheConfig) -> Self {
        Self {
            store,
            config,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            bytes_served: AtomicU64::new(0),
            bytes_read_from_driver: AtomicU64::new(0),
            bytes_read_ahead: AtomicU64::new(0),
            evicted_blocks: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        }
    }

    /// The settings the cache runs with.
    pub fn config(&self) -> &CacheConfig {
        &self.config
    }

    /// The counters of the cache, for the metrics stream.
    pub fn stats(&self) -> BlockCacheStats {
        let (stored_bytes, stored_blocks) =
            self.store.as_ref().map_or((0, 0), |store| store.usage());
        let store_errors = self.store.as_ref().map_or(0, |store| store.errors());
        BlockCacheStats {
            enabled: self.is_usable(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            bytes_served: self.bytes_served.load(Ordering::Relaxed),
            bytes_read_from_driver: self.bytes_read_from_driver.load(Ordering::Relaxed),
            bytes_read_ahead: self.bytes_read_ahead.load(Ordering::Relaxed),
            evicted_blocks: self.evicted_blocks.load(Ordering::Relaxed),
            stored_blocks,
            stored_bytes,
            capacity_bytes: self.config.capacity_bytes,
            block_size: self.config.block_size,
            read_ahead_blocks: self.config.read_ahead,
            errors: self.errors.load(Ordering::Relaxed) + store_errors,
        }
    }

    /// Whether reads are going through the cache.
    fn is_usable(&self) -> bool {
        self.store.as_ref().is_some_and(|store| !store.is_broken())
    }

    /// Puts the cache in front of `driver`, whatever kind it is.
    pub fn wrap(self: &Arc<Self>, driver: Arc<dyn StorageDriver>) -> Arc<dyn StorageDriver> {
        Arc::new(ReadAheadCache::new(Arc::clone(self), driver))
    }

    /// Puts the cache in front of `driver`, unless it reads a local directory or memory,
    /// which have nothing to gain from it.
    fn wrap_if_remote(self: &Arc<Self>, driver: Arc<dyn StorageDriver>) -> Arc<dyn StorageDriver> {
        match driver.driver_kind() {
            DriverKind::Local | DriverKind::Memory => driver,
            _ => self.wrap(driver),
        }
    }
}

impl BlockCacheObserver for BlockCache {
    fn block_cache_stats(&self) -> BlockCacheStats {
        self.stats()
    }
}

/// Builds drivers as `inner` does and puts the cache in front of the ones that read over a
/// network.
pub struct CachedDriverFactory {
    inner: Arc<dyn DriverFactory>,
    cache: Arc<BlockCache>,
}

impl CachedDriverFactory {
    pub fn new(inner: Arc<dyn DriverFactory>, cache: Arc<BlockCache>) -> Self {
        Self { inner, cache }
    }
}

impl DriverFactory for CachedDriverFactory {
    fn build(&self, driver_id: &str, config: &DriverConfig) -> VfsResult<Arc<dyn StorageDriver>> {
        let driver = self.inner.build(driver_id, config)?;
        Ok(self.cache.wrap_if_remote(driver))
    }

    fn build_with_proxy(
        &self,
        driver_id: &str,
        config: &DriverConfig,
        proxy: Option<&ProxyProfile>,
    ) -> VfsResult<Arc<dyn StorageDriver>> {
        let driver = self.inner.build_with_proxy(driver_id, config, proxy)?;
        Ok(self.cache.wrap_if_remote(driver))
    }
}

/// What the driver answered to a miss: whole blocks from the first one asked for, however
/// far the read-ahead reached.
#[derive(Clone, Debug)]
struct Window {
    /// The block the answer starts at.
    start: u64,
    data: Bytes,
}

impl Window {
    /// Block `index` of the file, when the answer reaches it.
    fn block(&self, index: u64, block_size: u64) -> Option<Bytes> {
        let offset = index.checked_sub(self.start)? * block_size;
        if offset >= self.data.len() as u64 {
            return None;
        }
        let end = (offset + block_size).min(self.data.len() as u64);
        Some(self.data.slice(offset as usize..end as usize))
    }
}

/// Why a block the cache did not hold could not be read into it.
#[derive(Clone, Debug)]
enum Unfilled {
    /// The driver's answer did not match what it had said about the file a moment before.
    Changed,
    /// The driver refused.
    Driver(VfsError),
}

impl From<VfsError> for Unfilled {
    fn from(err: VfsError) -> Self {
        Self::Driver(err)
    }
}

type Flight = Result<Window, Unfilled>;

/// No block of the file has been read yet.
const NEVER: u64 = u64::MAX;

/// Everything the cache keys a file's blocks by, for as long as the driver keeps saying so.
struct FileState {
    identity: String,
    file_id: FileId,
    size: u64,
    /// The block the file was last read at.
    cursor: AtomicU64,
    /// When the driver was last asked about the file.
    checked_at: StdMutex<Instant>,
}

impl FileState {
    fn new(driver_id: &str, path: &str, meta: &EntryMeta) -> Self {
        let identity = identity_of(meta);
        let file_id = file_id_of(driver_id, path, &identity);
        Self {
            identity,
            file_id,
            size: meta.size,
            cursor: AtomicU64::new(NEVER),
            checked_at: StdMutex::new(Instant::now()),
        }
    }

    /// Whether what the driver said about the file may still go without asking again.
    fn fresh_for(&self, ttl: Duration) -> bool {
        self.checked_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .elapsed()
            < ttl
    }

    fn refreshed(&self) {
        *self
            .checked_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    }

    /// Notes that `block` is being read from the driver, and tells whether that continues
    /// the file's last read, or starts it: the sign of a sequential read.
    fn touch(&self, block: u64) -> bool {
        let previous = self.cursor.swap(block, Ordering::Relaxed);
        previous == NEVER || previous.wrapping_add(1) == block
    }

    /// Notes that `block` was served without a read of its own, so that `touch` sees where
    /// the file's reading has got to.
    fn arrive(&self, block: u64) {
        self.cursor.store(block, Ordering::Relaxed);
    }
}

/// The cache in front of one driver.
pub struct ReadAheadCache {
    inner: Arc<dyn StorageDriver>,
    cache: Arc<BlockCache>,
    /// Path -> what the driver last said about the file.
    files: Cache<String, Arc<FileState>>,
    /// The block fetches under way, by block: a later reader of the same block joins the first.
    flights: StdMutex<HashMap<BlockKey, Weak<OnceCell<Flight>>>>,
}

impl ReadAheadCache {
    fn new(cache: Arc<BlockCache>, inner: Arc<dyn StorageDriver>) -> Self {
        Self {
            inner,
            cache,
            files: Cache::builder().max_capacity(FILE_STATES).build(),
            flights: StdMutex::new(HashMap::new()),
        }
    }

    /// Answers a read from the cache, with the driver's own answer wherever the cache has
    /// no say: directories, missing paths, reads out of the file, a store that cannot be used.
    async fn read_through(
        &self,
        store: &BlockStore,
        path: &VfsPath,
        range: ReadRange,
    ) -> VfsResult<Bytes> {
        let Some(state) = self.file(path).await else {
            return self.inner.read_range(path, range).await;
        };
        let size = state.size;
        let end = range
            .length
            .map_or(size, |length| range.offset.saturating_add(length));
        let out_of_file = range.offset > size
            || (size > 0 && range.offset >= size && range.length.is_some_and(|length| length > 0));
        if out_of_file {
            return self.inner.read_range(path, range).await;
        }
        let end = end.min(size);
        if end <= range.offset {
            return Ok(Bytes::new());
        }

        match self.assemble(store, &state, path, range, end).await {
            Ok(data) => {
                self.cache
                    .bytes_served
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                Ok(data)
            }
            // The file is not what the driver said it was: its own answer, uncut, is the answer.
            Err(Unfilled::Changed) => {
                self.files.invalidate(path.as_str()).await;
                self.inner.read_range(path, range).await
            }
            Err(Unfilled::Driver(err)) => Err(err),
        }
    }

    /// Puts the bytes of `[range.offset, end)` together, block by block.
    async fn assemble(
        &self,
        store: &BlockStore,
        state: &Arc<FileState>,
        path: &VfsPath,
        range: ReadRange,
        end: u64,
    ) -> Result<Bytes, Unfilled> {
        let block_size = self.cache.config.block_size;
        let mut out = BytesMut::with_capacity((end - range.offset) as usize);
        let mut window: Option<Window> = None;
        let mut block = range.offset / block_size;
        while block * block_size < end {
            let start = block * block_size;
            let data = self.block(store, state, path, block, &mut window).await?;
            let from = range.offset.saturating_sub(start);
            let to = (end - start).min(data.len() as u64);
            out.extend_from_slice(&data[from as usize..to as usize]);
            block += 1;
        }
        Ok(out.freeze())
    }

    /// One whole block of the file: from the driver's last answer, from the store, or read
    /// from the driver because neither had it.
    async fn block(
        &self,
        store: &BlockStore,
        state: &Arc<FileState>,
        path: &VfsPath,
        block: u64,
        window: &mut Option<Window>,
    ) -> Result<Bytes, Unfilled> {
        let block_size = self.cache.config.block_size;
        let length = block_size.min(state.size - block * block_size);
        // Still in the driver's last answer, read ahead of the ask.
        if let Some(data) = window
            .as_ref()
            .and_then(|window| window.block(block, block_size))
        {
            self.cache.hits.fetch_add(1, Ordering::Relaxed);
            state.arrive(block);
            return Ok(data);
        }
        let key = block_key(state.file_id, block);
        if let Some(data) = store
            .get(key)
            .await
            .filter(|data| data.len() as u64 == length)
        {
            self.cache.hits.fetch_add(1, Ordering::Relaxed);
            state.arrive(block);
            return Ok(data);
        }
        let fetched = self.fetch(store, state, path, block, length).await?;
        let data = fetched.block(block, block_size).ok_or(Unfilled::Changed)?;
        *window = Some(fetched);
        Ok(data)
    }

    /// Reads the block from the driver, joining a read of it that is already under way.
    async fn fetch(
        &self,
        store: &BlockStore,
        state: &Arc<FileState>,
        path: &VfsPath,
        block: u64,
        length: u64,
    ) -> Result<Window, Unfilled> {
        let key = block_key(state.file_id, block);
        let cell = self.join_or_start(key);
        let led = AtomicBool::new(false);
        // Whatever came of the read is kept for those who joined it, a refusal included: they
        // must not each ask the driver again.
        let outcome: Result<Flight, Infallible> = cell
            .get_or_try_init(|| async {
                led.store(true, Ordering::Relaxed);
                Ok(self.read_window(store, state, path, block, length).await)
            })
            .await
            .cloned();
        self.leave(&key, &cell);
        let flight = match outcome {
            Ok(flight) => flight,
            Err(never) => match never {},
        };
        // Reading the block from the driver is the miss; being served by that read is a hit.
        if flight.is_ok() {
            let counter = if led.load(Ordering::Relaxed) {
                &self.cache.misses
            } else {
                &self.cache.hits
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        flight
    }

    /// Asks the driver for the block, and for the ones behind it when the read is sequential,
    /// and parks everything that came back in the store.
    async fn read_window(
        &self,
        store: &BlockStore,
        state: &Arc<FileState>,
        path: &VfsPath,
        block: u64,
        length: u64,
    ) -> Flight {
        let block_size = self.cache.config.block_size;
        let start = block * block_size;
        let blocks = if state.touch(block) {
            1 + u64::from(self.cache.config.read_ahead)
        } else {
            1
        };
        let wanted = (blocks * block_size).min(state.size - start);
        let data = self
            .inner
            .read_range(path, ReadRange::slice(start, wanted))
            .await?;
        if data.len() as u64 != wanted {
            return Err(Unfilled::Changed);
        }
        let read = data.len() as u64;
        self.cache
            .bytes_read_from_driver
            .fetch_add(read, Ordering::Relaxed);
        self.cache
            .bytes_read_ahead
            .fetch_add(read - length, Ordering::Relaxed);

        let mut storing = Vec::new();
        let mut offset = 0usize;
        while offset < data.len() {
            let to = (offset + block_size as usize).min(data.len());
            let at = start + offset as u64;
            storing.push(store.put(
                block_key(state.file_id, at / block_size),
                data.slice(offset..to),
            ));
            offset = to;
        }
        // A block the store cannot take is counted and logged by the store itself; the
        // read goes on either way.
        for removed in join_all(storing).await.into_iter().flatten() {
            self.cache
                .evicted_blocks
                .fetch_add(removed.blocks, Ordering::Relaxed);
        }
        // The gateway may have changed the file while the driver was reading: what came
        // back is of what it held before, and must not stay parked under its name.
        if !self.is_current(path, state).await {
            self.drop_blocks(state.file_id).await;
        }
        Ok(Window { start: block, data })
    }

    /// Whether `state` is still what the cache goes by for `path`, as it was when the read
    /// began: a change made through the gateway in the meantime takes it out.
    async fn is_current(&self, path: &VfsPath, state: &Arc<FileState>) -> bool {
        self.files
            .get(path.as_str())
            .await
            .is_some_and(|current| Arc::ptr_eq(&current, state))
    }

    /// The fetch of `key` under way, which the caller joins, or the one it starts.
    fn join_or_start(&self, key: BlockKey) -> Arc<OnceCell<Flight>> {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cell) = flights.get(&key).and_then(Weak::upgrade) {
            return cell;
        }
        if flights.len() >= FLIGHTS_BEFORE_SWEEP {
            flights.retain(|_, cell| cell.strong_count() > 0);
        }
        let cell = Arc::new(OnceCell::new());
        flights.insert(key, Arc::downgrade(&cell));
        cell
    }

    /// Takes the fetch of `key` out of the registry when the one registered is this one's.
    fn leave(&self, key: &BlockKey, cell: &Arc<OnceCell<Flight>>) {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if flights
            .get(key)
            .is_some_and(|waiting| Weak::as_ptr(waiting) == Arc::as_ptr(cell))
        {
            flights.remove(key);
        }
    }

    /// What the driver last said about the file, asked again at most once every
    /// `identity_ttl`. `None` when the path is not a regular file the cache can key blocks by.
    async fn file(&self, path: &VfsPath) -> Option<Arc<FileState>> {
        let known = self.files.get(path.as_str()).await;
        let ttl = self.cache.config.identity_ttl;
        if let Some(state) = known.as_ref().filter(|state| state.fresh_for(ttl)) {
            return Some(Arc::clone(state));
        }
        let meta = self.inner.stat(path).await.ok()?;
        if meta.kind != EntryKind::File {
            self.files.invalidate(path.as_str()).await;
            return None;
        }
        let identity = identity_of(&meta);
        if let Some(state) = known.as_ref().filter(|state| state.identity == identity) {
            // The same file as far as the driver can tell: the blocks stay, only the asking
            // is due again from now.
            state.refreshed();
            return Some(Arc::clone(state));
        }
        if let Some(old) = known {
            self.drop_blocks(old.file_id).await;
        }
        let state = Arc::new(FileState::new(self.inner.driver_id(), path.as_str(), &meta));
        self.files
            .insert(path.as_str().to_owned(), Arc::clone(&state))
            .await;
        Some(state)
    }

    /// Forgets `path` and everything below it, as the gateway changed what the backend
    /// holds there.
    async fn changed(&self, path: &VfsPath) {
        let below = if path.is_root() {
            "/".to_owned()
        } else {
            format!("{}/", path.as_str())
        };
        let doomed: Vec<(String, FileId)> = self
            .files
            .iter()
            .filter(|(key, _)| key.as_str() == path.as_str() || key.starts_with(&below))
            .map(|(key, state)| (key.to_string(), state.file_id))
            .collect();
        for (key, file_id) in doomed {
            self.files.invalidate(&key).await;
            self.drop_blocks(file_id).await;
        }
    }

    async fn drop_blocks(&self, file_id: FileId) {
        // When the store cannot drop them it says so itself; the blocks are then only
        // unreachable, not harmful.
        if let Some(store) = self.cache.store.as_ref() {
            drop(store.remove_file(file_id).await);
        }
    }
}

/// `size|modified_at_ms|etag`: what changes, as far as the driver reports it, when the
/// content of a file does.
fn identity_of(meta: &EntryMeta) -> String {
    let modified = meta
        .modified_at_ms
        .map_or_else(|| "-".to_owned(), |ms| ms.to_string());
    let etag = meta.etag.as_deref().unwrap_or("-");
    format!("{}|{modified}|{etag}", meta.size)
}

#[async_trait]
impl StorageDriver for ReadAheadCache {
    fn driver_id(&self) -> &str {
        self.inner.driver_id()
    }

    fn driver_kind(&self) -> DriverKind {
        self.inner.driver_kind()
    }

    fn capabilities(&self) -> DriverCapabilities {
        self.inner.capabilities()
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.inner.stat(path).await
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        self.inner.list(path).await
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        match self.cache.store.as_ref().filter(|_| self.cache.is_usable()) {
            Some(store) => self.read_through(store, path, range).await,
            None => self.inner.read_range(path, range).await,
        }
    }

    async fn direct_link(&self, path: &VfsPath) -> VfsResult<Option<String>> {
        self.inner.direct_link(path).await
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        // Forgotten whether or not the write succeeded: a driver that left half of it behind
        // must not have the old blocks served as what it holds.
        let written = self.inner.write(path, data).await;
        self.changed(path).await;
        written
    }

    async fn write_stream(
        &self,
        path: &VfsPath,
        body: ByteStream,
        size_hint: Option<u64>,
    ) -> VfsResult<EntryMeta> {
        let written = self.inner.write_stream(path, body, size_hint).await;
        self.changed(path).await;
        written
    }

    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let copied = self.inner.copy(from, to).await;
        self.changed(to).await;
        copied
    }

    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        let moved = self.inner.rename(from, to).await;
        self.changed(from).await;
        self.changed(to).await;
        moved
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.inner.mkdir(path).await
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        let deleted = self.inner.delete(path).await;
        self.changed(path).await;
        deleted
    }

    async fn invalidate_cache(&self) {
        self.files.invalidate_all();
        self.inner.invalidate_cache().await;
    }

    // What is asked of the mounted driver about its credentials reaches the drive's driver.
    fn start(&self) {
        self.inner.start();
    }

    fn set_credential_sink(&self, sink: Arc<dyn CredentialSink>) {
        self.inner.set_credential_sink(sink);
    }

    fn credentials(&self) -> Option<CredentialStatus> {
        self.inner.credentials()
    }

    async fn check_credentials(&self) -> VfsResult<()> {
        self.inner.check_credentials().await
    }

    async fn set_mtime(&self, path: &VfsPath, modified_at_ms: i64) -> VfsResult<()> {
        self.inner.set_mtime(path, modified_at_ms).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize};
    use std::sync::MutexGuard;

    use tempfile::TempDir;
    use tokio::sync::Notify;
    use x_disk_core::conformance::{
        run_conformance_suite, run_copy_move_conformance, run_streaming_conformance,
    };
    use x_disk_core::VfsService;

    use super::*;

    /// One entry of [`Stub`].
    #[derive(Clone)]
    struct StubEntry {
        kind: EntryKind,
        data: Bytes,
        modified_at_ms: i64,
    }

    /// An in-memory driver that keeps to the contract and writes down what it is asked, so
    /// that the cache in front of it can be checked against it.
    struct Stub {
        kind: DriverKind,
        entries: StdMutex<BTreeMap<String, StubEntry>>,
        /// Every read, with the range it asked for.
        reads: StdMutex<Vec<(String, ReadRange)>>,
        stats: AtomicU64,
        /// Modification times handed out, one apart.
        clock: AtomicI64,
        /// Set to keep a rewritten file's modification time where it was, so that the driver
        /// reports the rewrite as the very same file.
        frozen_clock: AtomicBool,
        /// The next read answers with this.
        fail_next_read: StdMutex<Option<VfsError>>,
        /// The next read ends this many bytes early.
        short_next_read: AtomicU64,
        /// While set, a read parks until released.
        holding: AtomicBool,
        read_started: Notify,
        release: Notify,
    }

    impl Stub {
        fn new() -> Arc<Self> {
            Self::of_kind(DriverKind::S3)
        }

        fn of_kind(kind: DriverKind) -> Arc<Self> {
            Arc::new(Self {
                kind,
                entries: StdMutex::new(BTreeMap::new()),
                reads: StdMutex::new(Vec::new()),
                stats: AtomicU64::new(0),
                clock: AtomicI64::new(1_700_000_000_000),
                frozen_clock: AtomicBool::new(false),
                fail_next_read: StdMutex::new(None),
                short_next_read: AtomicU64::new(0),
                holding: AtomicBool::new(false),
                read_started: Notify::new(),
                release: Notify::new(),
            })
        }

        fn entries(&self) -> MutexGuard<'_, BTreeMap<String, StubEntry>> {
            self.entries.lock().unwrap()
        }

        fn reads(&self) -> Vec<(String, ReadRange)> {
            self.reads.lock().unwrap().clone()
        }

        /// What stands at `path` right now.
        fn at(&self, path: &VfsPath) -> Option<StubEntry> {
            if path.is_root() {
                return Some(StubEntry {
                    kind: EntryKind::Directory,
                    data: Bytes::new(),
                    modified_at_ms: 0,
                });
            }
            self.entries().get(path.as_str()).cloned()
        }

        fn meta_of(path: &VfsPath, entry: &StubEntry) -> EntryMeta {
            EntryMeta {
                path: path.as_str().to_owned(),
                name: path.file_name().unwrap_or("/").to_owned(),
                kind: entry.kind,
                size: match entry.kind {
                    EntryKind::File => entry.data.len() as u64,
                    EntryKind::Directory => 0,
                },
                etag: None,
                mime_type: None,
                modified_at_ms: Some(entry.modified_at_ms),
            }
        }

        /// That `path` is a place a file or a directory can go: below an existing directory.
        fn check_parent(&self, path: &VfsPath) -> VfsResult<()> {
            let Some(parent) = path.parent() else {
                return Ok(());
            };
            match self.at(&parent) {
                None => Err(VfsError::NotFound(parent.to_string())),
                Some(entry) if entry.kind == EntryKind::File => {
                    Err(VfsError::NotADirectory(parent.to_string()))
                }
                Some(_) => Ok(()),
            }
        }

        /// The modification time a new entry at `path` gets: the next one, or the one it
        /// replaces while the clock is frozen.
        fn stamped(&self, previous: Option<&StubEntry>) -> i64 {
            if self.frozen_clock.load(Ordering::SeqCst) {
                previous.map_or_else(
                    || self.clock.load(Ordering::SeqCst),
                    |entry| entry.modified_at_ms,
                )
            } else {
                self.clock.fetch_add(1, Ordering::SeqCst)
            }
        }

        fn place(&self, path: &VfsPath, kind: EntryKind, data: Bytes) -> VfsResult<EntryMeta> {
            if path.is_root() {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
            self.check_parent(path)?;
            let mut entries = self.entries();
            let previous = entries.get(path.as_str()).cloned();
            if previous
                .as_ref()
                .is_some_and(|entry| entry.kind == EntryKind::Directory)
            {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
            let modified_at_ms = self.stamped(previous.as_ref());
            let entry = StubEntry {
                kind,
                data,
                modified_at_ms,
            };
            entries.insert(path.as_str().to_owned(), entry.clone());
            Ok(Self::meta_of(path, &entry))
        }
    }

    /// A driver that notes what is asked of it about its credentials, and nothing else.
    struct Noted {
        starts: AtomicUsize,
        asks: AtomicUsize,
        sink: StdMutex<Option<Arc<dyn CredentialSink>>>,
    }

    #[async_trait]
    impl StorageDriver for Noted {
        fn driver_id(&self) -> &str {
            "noted"
        }

        fn driver_kind(&self) -> DriverKind {
            DriverKind::Memory
        }

        fn capabilities(&self) -> DriverCapabilities {
            DriverCapabilities::default()
        }

        async fn stat(&self, _path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::NotFound("nothing here".to_string()))
        }

        async fn list(&self, _path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            Ok(vec![])
        }

        async fn read_range(&self, _path: &VfsPath, _range: ReadRange) -> VfsResult<Bytes> {
            Ok(Bytes::new())
        }

        async fn write(&self, path: &VfsPath, _data: Bytes) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            Err(VfsError::PermissionDenied(path.to_string()))
        }

        fn start(&self) {
            self.starts.fetch_add(1, Ordering::SeqCst);
        }

        fn set_credential_sink(&self, sink: Arc<dyn CredentialSink>) {
            *self.sink.lock().unwrap() = Some(sink);
        }

        async fn check_credentials(&self) -> VfsResult<()> {
            self.asks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Default)]
    struct Rotations(StdMutex<Vec<(String, String)>>);

    impl CredentialSink for Rotations {
        fn rotated(&self, field: &str, value: x_disk_spec::SecretString) {
            self.0
                .lock()
                .unwrap()
                .push((field.to_owned(), value.expose_secret().to_owned()));
        }
    }

    #[tokio::test]
    async fn what_is_asked_of_the_cache_about_a_driver_s_credentials_reaches_the_driver() {
        let not_a_dir = tempfile::tempdir().expect("a temp dir");
        let cache = BlockCache::open(CacheConfig::new(not_a_dir.path())).await;
        let noted = Arc::new(Noted {
            starts: AtomicUsize::new(0),
            asks: AtomicUsize::new(0),
            sink: StdMutex::new(None),
        });
        let mounted = cache.wrap(Arc::clone(&noted) as Arc<dyn StorageDriver>);

        // The VFS asks the mounted driver, which is the cache: the driver begins all the same.
        let vfs = VfsService::new();
        vfs.mount(VfsPath::parse("/drive").unwrap(), mounted.clone())
            .unwrap();
        assert_eq!(noted.starts.load(Ordering::SeqCst), 1);

        let rotations = Arc::new(Rotations::default());
        mounted.set_credential_sink(Arc::clone(&rotations) as Arc<dyn CredentialSink>);
        noted
            .sink
            .lock()
            .unwrap()
            .as_ref()
            .expect("the driver was given the sink")
            .rotated("refresh_token", x_disk_spec::SecretString::new("rt-1"));
        assert_eq!(
            *rotations.0.lock().unwrap(),
            [("refresh_token".to_string(), "rt-1".to_string())]
        );

        // So is the question whether the drive takes the driver's credentials.
        mounted.check_credentials().await.unwrap();
        assert_eq!(noted.asks.load(Ordering::SeqCst), 1);
    }

    #[async_trait]
    impl StorageDriver for Stub {
        fn driver_id(&self) -> &str {
            "stub"
        }

        fn driver_kind(&self) -> DriverKind {
            self.kind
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
            self.stats.fetch_add(1, Ordering::SeqCst);
            let entry = self
                .at(path)
                .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
            Ok(Self::meta_of(path, &entry))
        }

        async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            let entry = self
                .at(path)
                .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
            if entry.kind != EntryKind::Directory {
                return Err(VfsError::NotADirectory(path.to_string()));
            }
            let below = if path.is_root() {
                "/".to_owned()
            } else {
                format!("{}/", path.as_str())
            };
            let mut listed: Vec<EntryMeta> = self
                .entries()
                .iter()
                .filter(|(key, _)| {
                    key.as_str() != path.as_str()
                        && key.starts_with(&below)
                        && !key[below.len()..].contains('/')
                })
                .map(|(key, entry)| Self::meta_of(&p(key), entry))
                .collect();
            listed.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(listed)
        }

        async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
            self.reads
                .lock()
                .unwrap()
                .push((path.as_str().to_owned(), range));
            if self.holding.load(Ordering::SeqCst) {
                self.read_started.notify_one();
                self.release.notified().await;
            }
            if let Some(err) = self.fail_next_read.lock().unwrap().take() {
                return Err(err);
            }
            let entry = self
                .at(path)
                .ok_or_else(|| VfsError::NotFound(path.to_string()))?;
            if entry.kind == EntryKind::Directory {
                return Err(VfsError::IsADirectory(path.to_string()));
            }
            let total = entry.data.len() as u64;
            if range.offset > total
                || (total > 0 && range.offset == total && range.length.is_some())
            {
                return Err(VfsError::InvalidRange {
                    offset: range.offset,
                    size: total,
                });
            }
            let end = range
                .length
                .map_or(total, |length| range.offset.saturating_add(length))
                .min(total);
            let short = self
                .short_next_read
                .swap(0, Ordering::SeqCst)
                .min(end - range.offset);
            Ok(entry
                .data
                .slice(range.offset as usize..(end - short) as usize))
        }

        async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
            self.place(path, EntryKind::File, data)
        }

        async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
            self.check_parent(path)?;
            let mut entries = self.entries();
            if path.is_root() || entries.contains_key(path.as_str()) {
                return Err(VfsError::AlreadyExists(path.to_string()));
            }
            let entry = StubEntry {
                kind: EntryKind::Directory,
                data: Bytes::new(),
                modified_at_ms: self.clock.fetch_add(1, Ordering::SeqCst),
            };
            entries.insert(path.as_str().to_owned(), entry.clone());
            Ok(Self::meta_of(path, &entry))
        }

        async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
            if path.is_root() {
                return Err(VfsError::PermissionDenied(path.to_string()));
            }
            let mut entries = self.entries();
            if !entries.contains_key(path.as_str()) {
                return Err(VfsError::NotFound(path.to_string()));
            }
            let below = format!("{}/", path.as_str());
            entries.retain(|key, _| key != path.as_str() && !key.starts_with(&below));
            Ok(())
        }

        async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
            let source = self
                .at(from)
                .ok_or_else(|| VfsError::NotFound(from.to_string()))?;
            if source.kind != EntryKind::File {
                return Err(VfsError::Unsupported("copying directories".to_string()));
            }
            self.check_parent(to)?;
            let mut entries = self.entries();
            let previous = entries.get(to.as_str()).cloned();
            if previous
                .as_ref()
                .is_some_and(|entry| entry.kind == EntryKind::Directory)
            {
                return Err(VfsError::IsADirectory(to.to_string()));
            }
            let copied = StubEntry {
                kind: EntryKind::File,
                data: source.data.clone(),
                modified_at_ms: self.stamped(previous.as_ref()),
            };
            entries.insert(to.as_str().to_owned(), copied.clone());
            Ok(Self::meta_of(to, &copied))
        }

        async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
            if from == to {
                return self.stat(to).await;
            }
            if self.at(from).is_none() {
                return Err(VfsError::NotFound(from.to_string()));
            }
            if from.is_root() {
                return Err(VfsError::PermissionDenied(from.to_string()));
            }
            if to.as_str().starts_with(&format!("{}/", from.as_str())) {
                return Err(VfsError::InvalidPath(to.to_string()));
            }
            self.check_parent(to)?;
            let mut entries = self.entries();
            if entries
                .get(to.as_str())
                .is_some_and(|entry| entry.kind == EntryKind::Directory)
            {
                return Err(VfsError::IsADirectory(to.to_string()));
            }
            let below = format!("{}/", from.as_str());
            let moved: Vec<(String, StubEntry)> = entries
                .iter()
                .filter(|(key, _)| key.as_str() == from.as_str() || key.starts_with(&below))
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect();
            entries.retain(|key, _| key != from.as_str() && !key.starts_with(&below));
            for (key, entry) in moved {
                let target = format!("{}{}", to.as_str(), &key[from.as_str().len()..]);
                entries.insert(target, entry);
            }
            let moved = entries.get(to.as_str()).cloned();
            moved
                .map(|entry| Self::meta_of(to, &entry))
                .ok_or_else(|| VfsError::NotFound(to.to_string()))
        }

        async fn invalidate_cache(&self) {}
    }

    fn p(raw: &str) -> VfsPath {
        VfsPath::parse(raw).expect("a canonical path")
    }

    /// Deterministic pseudo-random bytes, so that no block can pass for its neighbour. A
    /// shorter sample of the same seed is the start of a longer one.
    fn sample(len: usize, seed: u64) -> Bytes {
        let mut state = seed | 1;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 33) as u8);
        }
        Bytes::from(out)
    }

    async fn cache(
        dir: &Path,
        block_size: u64,
        read_ahead: u32,
        identity_ttl: Duration,
    ) -> Arc<BlockCache> {
        let mut config = CacheConfig::new(dir);
        config.capacity_bytes = 64 * 1024 * 1024;
        config.block_size = block_size;
        config.read_ahead = read_ahead;
        config.identity_ttl = identity_ttl;
        BlockCache::open(config).await
    }

    fn wrapped(cache: &Arc<BlockCache>, stub: &Arc<Stub>) -> Arc<dyn StorageDriver> {
        cache.wrap(Arc::clone(stub) as Arc<dyn StorageDriver>)
    }

    async fn put(driver: &Arc<dyn StorageDriver>, path: &str, data: Bytes) {
        driver
            .write(&p(path), data)
            .await
            .expect("the write goes through");
    }

    /// `length` bytes of `path` from `offset`, as a reader would ask for them.
    async fn at(driver: &Arc<dyn StorageDriver>, path: &str, offset: u64, length: u64) -> Bytes {
        driver
            .read_range(&p(path), ReadRange::slice(offset, length))
            .await
            .expect("the read goes through")
    }

    fn asked(stub: &Stub, path: &str, ranges: &[(u64, u64)]) -> bool {
        let asked: Vec<(String, ReadRange)> = ranges
            .iter()
            .map(|(offset, length)| (path.to_owned(), ReadRange::slice(*offset, *length)))
            .collect();
        stub.reads() == asked
    }

    #[tokio::test]
    async fn lets_a_wrapped_driver_pass_the_conformance_suites_as_it_is() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 32 * 1024, 2, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);

        run_conformance_suite(driver.as_ref()).await;
        run_streaming_conformance(driver.as_ref()).await;
        run_copy_move_conformance(driver.as_ref()).await;

        let stats = cache.stats();
        assert!(stats.enabled);
        assert!(
            stats.hits > 0,
            "the suites read enough for the cache to serve some of it"
        );
        assert_eq!(stats.errors, 0);
    }

    #[tokio::test]
    async fn reads_ahead_when_a_read_follows_the_last_one() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 3, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);
        let content = sample(10_000, 1);
        put(&driver, "/film", content.clone()).await;

        // The first read of a file reads as sequential, wherever it starts.
        assert_eq!(at(&driver, "/film", 0, 1).await, content.slice(0..1));
        // The blocks read ahead are there for the read that follows.
        assert_eq!(
            at(&driver, "/film", 1000, 1).await,
            content.slice(1000..1001)
        );
        assert!(asked(&stub, "/film", &[(0, 4000)]), "{:?}", stub.reads());

        // A jump asks for the one block it needs; reading on from there reads ahead again.
        at(&driver, "/film", 4000, 1).await;
        at(&driver, "/film", 5000, 1).await;
        assert!(
            asked(&stub, "/film", &[(0, 4000), (4000, 1000), (5000, 4000)]),
            "{:?}",
            stub.reads()
        );
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses), (1, 3));
        assert_eq!(stats.bytes_read_from_driver, 9000);
        assert_eq!(stats.bytes_read_ahead, 6000);
    }

    #[tokio::test]
    async fn reads_one_block_for_a_read_out_of_turn() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 3, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);
        let content = sample(10_000, 2);
        put(&driver, "/film", content.clone()).await;

        at(&driver, "/film", 2000, 1).await;
        at(&driver, "/film", 7000, 1).await;
        // Near the end, the window stops at the end of the file.
        assert_eq!(
            at(&driver, "/film", 9500, 1).await,
            content.slice(9500..9501)
        );
        assert!(
            asked(&stub, "/film", &[(2000, 4000), (7000, 1000), (9000, 1000)]),
            "{:?}",
            stub.reads()
        );
    }

    #[tokio::test]
    async fn reads_a_whole_file_in_windows_then_serves_it_without_the_driver() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 3, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);
        let content = sample(10_000, 3);
        put(&driver, "/film", content.clone()).await;

        assert_eq!(
            driver
                .read_range(&p("/film"), ReadRange::full())
                .await
                .unwrap(),
            content
        );
        // One window at a time, whatever the size of the file.
        assert!(
            asked(&stub, "/film", &[(0, 4000), (4000, 4000), (8000, 2000)]),
            "{:?}",
            stub.reads()
        );

        // Read again: the whole file comes from the cache, on the strength of one stat.
        assert_eq!(
            driver
                .read_range(&p("/film"), ReadRange::full())
                .await
                .unwrap(),
            content
        );
        assert_eq!(stub.reads().len(), 3);
        assert_eq!(stub.stats.load(Ordering::SeqCst), 1);
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses), (17, 3));
        assert_eq!(stats.bytes_served, 20_000);
        assert_eq!((stats.stored_blocks, stats.stored_bytes), (10, 10_000));
    }

    #[tokio::test]
    async fn finds_the_blocks_a_run_before_stored() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let content = sample(5000, 4);
        {
            let cache = cache(dir.path(), 1000, 1, Duration::from_secs(600)).await;
            let driver = wrapped(&cache, &stub);
            put(&driver, "/film", content.clone()).await;
            at(&driver, "/film", 0, content.len() as u64).await;
        }
        // The run ends with its cache; the next one opens the same directory.
        let cache = cache(dir.path(), 1000, 1, Duration::from_secs(600)).await;
        let driver = wrapped(&cache, &stub);
        assert_eq!(at(&driver, "/film", 0, content.len() as u64).await, content);
        assert_eq!(
            stub.reads().len(),
            3,
            "only the first run asked for the file"
        );
        assert_eq!(cache.stats().hits, 5);
    }

    #[tokio::test]
    async fn joins_concurrent_reads_of_a_block_into_one_driver_read() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 0, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);
        let content = sample(1000, 5);
        put(&driver, "/film", content.clone()).await;

        stub.holding.store(true, Ordering::SeqCst);
        let mut readers = Vec::new();
        for _ in 0..8 {
            let driver = Arc::clone(&driver);
            let file = p("/film");
            readers.push(tokio::spawn(async move {
                driver
                    .read_range(&file, ReadRange::slice(0, 1))
                    .await
                    .unwrap()
            }));
        }
        // The first reader reaches the driver; the others line up behind it.
        stub.read_started.notified().await;
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
        stub.holding.store(false, Ordering::SeqCst);
        stub.release.notify_waiters();
        for reader in readers {
            assert_eq!(reader.await.unwrap(), content.slice(0..1));
        }
        assert!(asked(&stub, "/film", &[(0, 1000)]), "{:?}", stub.reads());
        let stats = cache.stats();
        assert_eq!(
            (stats.hits, stats.misses),
            (7, 1),
            "one reader missed the cache, the others were served by its read"
        );
    }

    #[tokio::test]
    async fn never_serves_what_a_path_held_before_the_gateway_changed_it() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 1, Duration::from_secs(3600)).await;
        let driver = wrapped(&cache, &stub);
        let old = sample(3000, 6);
        let new = sample(3000, 7);
        // The driver cannot tell the two apart: same size, and a clock that does not move.
        stub.frozen_clock.store(true, Ordering::SeqCst);

        put(&driver, "/film", old.clone()).await;
        assert_eq!(at(&driver, "/film", 0, 3000).await, old);
        assert_eq!(cache.stats().stored_blocks, 3);
        put(&driver, "/film", new.clone()).await;
        assert_eq!(
            driver
                .read_range(&p("/film"), ReadRange::full())
                .await
                .unwrap(),
            new,
            "a rewrite the driver reports as the same file must not bring back the old bytes"
        );

        // A copy onto a path replaces what was cached under it, the same way.
        put(&driver, "/copy", sample(3000, 8)).await;
        at(&driver, "/copy", 0, 3000).await;
        driver.copy(&p("/film"), &p("/copy")).await.unwrap();
        assert_eq!(
            driver
                .read_range(&p("/copy"), ReadRange::full())
                .await
                .unwrap(),
            new
        );

        // Moving a directory takes what was cached under it along.
        driver.mkdir(&p("/from")).await.unwrap();
        put(&driver, "/from/a", sample(2000, 9)).await;
        at(&driver, "/from/a", 0, 2000).await;
        driver.rename(&p("/from"), &p("/to")).await.unwrap();
        assert!(matches!(
            driver.read_range(&p("/from/a"), ReadRange::full()).await,
            Err(VfsError::NotFound(_))
        ));
        assert_eq!(
            driver
                .read_range(&p("/to/a"), ReadRange::full())
                .await
                .unwrap(),
            sample(2000, 9)
        );

        // Deleting a directory drops the blocks of the files that were below it.
        at(&driver, "/to/a", 0, 2000).await;
        assert_eq!(cache.stats().stored_blocks, 8);
        driver.delete(&p("/to")).await.unwrap();
        assert_eq!(cache.stats().stored_blocks, 6);
    }

    #[tokio::test]
    async fn asks_the_driver_about_a_file_at_most_once_per_ttl() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 1, Duration::from_secs(3600)).await;
        let driver = wrapped(&cache, &stub);
        let old = sample(3000, 10);
        put(&driver, "/film", old.clone()).await;
        at(&driver, "/film", 0, 3000).await;
        at(&driver, "/film", 1000, 10).await;
        assert_eq!(stub.stats.load(Ordering::SeqCst), 1);

        // Changed behind the gateway's back: not seen before the TTL runs out.
        stub.entries().insert(
            "/film".to_owned(),
            StubEntry {
                kind: EntryKind::File,
                data: sample(3000, 11),
                modified_at_ms: 1_800_000_000_000,
            },
        );
        assert_eq!(at(&driver, "/film", 0, 3000).await, old);
    }

    #[tokio::test]
    async fn sees_a_file_changed_behind_its_back_once_the_ttl_ran_out() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 1, Duration::ZERO).await;
        let driver = wrapped(&cache, &stub);
        put(&driver, "/film", sample(3000, 12)).await;
        at(&driver, "/film", 0, 3000).await;

        let fresh = sample(3000, 13);
        stub.entries().insert(
            "/film".to_owned(),
            StubEntry {
                kind: EntryKind::File,
                data: fresh.clone(),
                modified_at_ms: 1_800_000_000_000,
            },
        );
        assert_eq!(at(&driver, "/film", 0, 3000).await, fresh);
        assert_eq!(
            cache.stats().stored_blocks,
            3,
            "the old file's blocks are dropped"
        );
    }

    #[tokio::test]
    async fn takes_the_drivers_own_answer_when_the_file_is_not_what_it_said() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 3, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);
        let content = sample(10_000, 14);
        put(&driver, "/film", content.clone()).await;

        // The driver answers the window with fewer bytes than the size it gave for the file.
        stub.short_next_read.store(100, Ordering::SeqCst);
        assert_eq!(at(&driver, "/film", 0, 1).await, content.slice(0..1));
        assert!(
            asked(&stub, "/film", &[(0, 4000), (0, 1)]),
            "the read is taken to the driver as it was asked: {:?}",
            stub.reads()
        );
        assert_eq!(
            cache.stats().stored_blocks,
            0,
            "a window that fell short is not kept"
        );
    }

    #[tokio::test]
    async fn reads_straight_through_when_the_cache_could_not_be_opened() {
        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        // A file where the cache directory should be.
        let not_a_dir = dir.path().join("cache");
        std::fs::write(&not_a_dir, b"not a directory").unwrap();
        let cache = BlockCache::open(CacheConfig::new(&not_a_dir)).await;
        assert!(!cache.stats().enabled);
        assert_eq!(cache.stats().errors, 1);

        let driver = wrapped(&cache, &stub);
        let content = sample(3000, 15);
        put(&driver, "/film", content.clone()).await;
        assert_eq!(at(&driver, "/film", 0, 3000).await, content);
        assert!(asked(&stub, "/film", &[(0, 3000)]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keeps_reading_when_the_store_cannot_take_blocks() {
        use std::os::unix::fs::PermissionsExt;

        fn walk(dir: &Path, mode: u32) {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
            for child in std::fs::read_dir(dir).unwrap().flatten() {
                if child.path().is_dir() {
                    walk(&child.path(), mode);
                }
            }
        }

        let dir = TempDir::new().unwrap();
        let stub = Stub::new();
        let cache = cache(dir.path(), 1000, 1, Duration::from_secs(60)).await;
        let driver = wrapped(&cache, &stub);
        put(&driver, "/film", sample(3000, 16)).await;
        at(&driver, "/film", 0, 3000).await;

        // Nothing can be written below the store any more.
        let blocks = dir.path().join("blocks");
        walk(&blocks, 0o555);
        put(&driver, "/other", sample(3000, 17)).await;
        assert_eq!(at(&driver, "/other", 0, 3000).await, sample(3000, 17));
        assert!(cache.stats().errors > 0);

        // After enough failures in a row the cache steps aside altogether.
        for seed in 0..40u64 {
            put(&driver, &format!("/broken-{seed}"), sample(3000, seed)).await;
            assert_eq!(
                at(&driver, &format!("/broken-{seed}"), 0, 3000).await,
                sample(3000, seed)
            );
        }
        assert!(!cache.is_usable());
        assert!(!cache.stats().enabled);
        walk(&blocks, 0o755);
    }

    #[tokio::test]
    async fn the_factory_wraps_remote_drivers_and_leaves_local_ones_alone() {
        struct Factory;

        impl DriverFactory for Factory {
            fn build(
                &self,
                driver_id: &str,
                _config: &DriverConfig,
            ) -> VfsResult<Arc<dyn StorageDriver>> {
                let kind = match driver_id {
                    "memory" => DriverKind::Memory,
                    _ => DriverKind::S3,
                };
                Ok(Stub::of_kind(kind) as Arc<dyn StorageDriver>)
            }
        }

        let dir = TempDir::new().unwrap();
        let cache = cache(dir.path(), 1000, 1, Duration::from_secs(60)).await;
        let factory = CachedDriverFactory::new(Arc::new(Factory), Arc::clone(&cache));
        let memory = factory
            .build("memory", &DriverConfig::Memory(Default::default()))
            .unwrap();
        let remote = factory
            .build("remote", &DriverConfig::Memory(Default::default()))
            .unwrap();
        for driver in [&memory, &remote] {
            put(driver, "/film", sample(3000, 18)).await;
            at(driver, "/film", 0, 3000).await;
        }
        assert_eq!(
            cache.stats().misses,
            2,
            "only the driver that reads over a network goes through the cache"
        );
    }
}
