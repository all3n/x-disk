//! Blocks of files parked on the local disk, evicted least recently used first.
//!
//! The bytes of a block live in their own file below a two-level shard directory; a `redb`
//! index holds, for every block, its size, a checksum of its bytes and the time it was last
//! used, plus an order by that time for the eviction. A block file is written under a
//! temporary name and renamed into place in the same locked step that indexes it, so an
//! eviction can never remove the file of a block that was just stored again. Nothing here
//! waits for a disk flush: after a crash the index may name a block whose bytes did not make
//! it, which the checksum catches on the next read, or miss one whose file did, which the next
//! start sweeps.

use std::collections::HashSet;
use std::ops::{Add, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use crc32fast::Hasher as Crc32;
use redb::{
    Database, Durability, MultimapTableDefinition, ReadableMultimapTable, ReadableTable,
    TableDefinition,
};
use sha2::{Digest, Sha256};
use x_disk_spec::{VfsError, VfsResult};

/// Identifies one file as one driver sees it right now: a digest of the driver id, the path
/// and everything about the file that changes when its content does.
pub type FileId = [u8; 16];

/// One cached block: the file it belongs to and its index in that file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub file: FileId,
    pub block: u32,
}

/// A block key as it is stored and sorted: the file's id, then the block number, so the blocks
/// of one file sit next to each other in numerical order.
type StoredKey = [u8; 20];

/// block key -> the bytes of a [`Meta`].
const BLOCKS: TableDefinition<&StoredKey, &[u8; 24]> = TableDefinition::new("blocks");
/// last used (unix ms) -> block key: the eviction order, oldest first.
const ORDER: MultimapTableDefinition<u64, &StoredKey> = MultimapTableDefinition::new("order");

/// Tells the temporary files of blocks stored in the same millisecond apart.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// What one call took away from the store: blocks, and the bytes they were.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub blocks: u64,
    pub bytes: u64,
}

impl Add for Removed {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self {
            blocks: self.blocks + rhs.blocks,
            bytes: self.bytes + rhs.bytes,
        }
    }
}

/// What the index knows about one stored block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Meta {
    size: u32,
    /// When the block was last stored or read back.
    used: u64,
    /// CRC-32 of its bytes: a block is only served when they are still whole.
    crc: u32,
}

impl BlockKey {
    fn bytes(&self) -> StoredKey {
        let mut key = [0u8; 20];
        key[..16].copy_from_slice(&self.file);
        key[16..].copy_from_slice(&self.block.to_le_bytes());
        key
    }
}

/// A digest of what identifies a file, truncated to the width of a [`FileId`].
pub fn file_id_of(driver_id: &str, path: &str, identity: &str) -> FileId {
    let mut hasher = Sha256::new();
    for part in [driver_id, path, identity] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&digest[..16]);
    id
}

/// What one block of a file is called in the store.
pub fn block_key(file: FileId, block: u64) -> BlockKey {
    BlockKey {
        file,
        block: u32::try_from(block).unwrap_or(u32::MAX),
    }
}

/// Every block of the file `file`, in the order the store keeps them.
fn file_range(file: FileId) -> RangeInclusive<StoredKey> {
    let mut first = [0u8; 20];
    first[..16].copy_from_slice(&file);
    let mut last = first;
    last[16..].copy_from_slice(&u32::MAX.to_le_bytes());
    first..=last
}

/// Every block of every file.
fn all_range() -> RangeInclusive<StoredKey> {
    [0u8; 20]..=[0xff; 20]
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn crc_of(data: &[u8]) -> u32 {
    let mut hasher = Crc32::new();
    hasher.update(data);
    hasher.finalize()
}

impl Meta {
    fn encode(self) -> [u8; 24] {
        let mut raw = [0u8; 24];
        raw[..4].copy_from_slice(&self.size.to_le_bytes());
        raw[4..12].copy_from_slice(&self.used.to_le_bytes());
        raw[12..16].copy_from_slice(&self.crc.to_le_bytes());
        raw
    }

    fn decode(raw: &[u8; 24]) -> Self {
        Self {
            size: u32::from_le_bytes(raw[..4].try_into().expect("four bytes")),
            used: u64::from_le_bytes(raw[4..12].try_into().expect("eight bytes")),
            crc: u32::from_le_bytes(raw[12..16].try_into().expect("four bytes")),
        }
    }
}

fn store_err(what: &str, err: impl std::fmt::Display) -> VfsError {
    VfsError::Internal(format!("block cache {what}: {err}"))
}

/// `blocks/<first byte>/<second byte>/<key>.blk`: two byte shards keep the directories small.
fn block_path(root: &Path, key: &StoredKey) -> PathBuf {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(44);
    for byte in key {
        name.push(HEX[(byte >> 4) as usize] as char);
        name.push(HEX[(byte & 0x0f) as usize] as char);
    }
    root.join("blocks")
        .join(format!("{:02x}", key[0]))
        .join(format!("{:02x}", key[1]))
        .join(format!("{name}.blk"))
}

fn unhex_of(text: &str) -> Option<StoredKey> {
    if text.len() != 40 {
        return None;
    }
    let bytes = (0..20).map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16));
    let mut key = [0u8; 20];
    for (slot, byte) in key.iter_mut().zip(bytes) {
        *slot = byte.ok()?;
    }
    Some(key)
}

/// The index and the totals it adds up to. Every operation on it is short, synchronous and runs
/// on a blocking thread; the mutex is never held across an `await`.
struct Index {
    db: Database,
    /// The most the stored blocks may add up to.
    capacity: u64,
    /// Bytes the stored blocks add up to.
    used: u64,
    /// Blocks stored right now.
    entries: u64,
    /// The newest time handed out, so that two blocks touched in the same millisecond do not
    /// share a place in the order.
    last_stamp: u64,
}

impl Index {
    /// The time of "now", strictly after the last one handed out.
    fn stamp(&mut self) -> u64 {
        self.last_stamp = now_ms().max(self.last_stamp + 1);
        self.last_stamp
    }
}

/// The block store below one cache directory.
pub struct BlockStore {
    root: PathBuf,
    capacity: u64,
    index: Arc<Mutex<Index>>,
    /// Times an operation on the store failed.
    errors: AtomicU64,
    /// Failures with no success in between.
    failures_in_a_row: AtomicU64,
}

/// After this many failures in a row the store is given up on for the rest of the process.
const GIVE_UP_AFTER: u64 = 64;
/// Every failure is logged up to this count; past it, one line per doubling, so that a disk
/// that stays broken does not flood the log.
const FAILURES_ALWAYS_LOGGED: u64 = 8;

impl BlockStore {
    /// Opens (or creates) the store below `root` with room for `capacity` bytes, sweeps what a
    /// crash left behind, and counts what is stored afresh: the index is the truth.
    pub async fn open(root: impl AsRef<Path>, capacity: u64) -> VfsResult<Self> {
        let root = root.as_ref().to_path_buf();
        tokio::fs::create_dir_all(root.join("blocks"))
            .await
            .map_err(|err| store_err("directory", err))?;
        let (db, used, entries, last_stamp) = tokio::task::spawn_blocking({
            let root = root.clone();
            move || -> VfsResult<_> {
                let db = Database::builder()
                    .set_cache_size(8 * 1024 * 1024)
                    .create(root.join("index.redb"))
                    .map_err(|err| store_err("index", err))?;
                sweep(&db, &root)?;
                let (used, entries, last_stamp) = count_stored(&db)?;
                Ok((db, used, entries, last_stamp))
            }
        })
        .await
        .map_err(|err| store_err("index task", err))??;
        Ok(Self {
            root,
            capacity,
            index: Arc::new(Mutex::new(Index {
                db,
                capacity,
                used,
                entries,
                last_stamp,
            })),
            errors: AtomicU64::new(0),
            failures_in_a_row: AtomicU64::new(0),
        })
    }

    /// `(bytes, blocks)` stored right now.
    pub fn usage(&self) -> (u64, u64) {
        match self.index.lock() {
            Ok(index) => (index.used, index.entries),
            Err(_) => (0, 0),
        }
    }

    /// The room the store has, in bytes.
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Times an operation on the store failed.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Whether the store failed so often in a row that nothing should be asked of it any more.
    pub fn is_broken(&self) -> bool {
        self.failures_in_a_row.load(Ordering::Relaxed) >= GIVE_UP_AFTER
    }

    /// The bytes of a stored block, or `None` when it is not stored, was evicted on the way,
    /// or no longer holds what it was stored with. A store that fails answers as if it held
    /// nothing: the caller reads from the driver instead.
    pub async fn get(&self, key: BlockKey) -> Option<Bytes> {
        let index = Arc::clone(&self.index);
        let found = tokio::task::spawn_blocking(move || lookup(&index, &key)).await;
        let meta = match found {
            Ok(Ok(Some(meta))) => meta,
            Ok(Ok(None)) => return None,
            Ok(Err(err)) => {
                self.failed(&err);
                return None;
            }
            Err(err) => {
                self.failed(&store_err("index task", err));
                return None;
            }
        };
        let path = block_path(&self.root, &key.bytes());
        let data = match tokio::fs::read(&path).await {
            Ok(data) => data,
            // Indexed, but its file is gone: an eviction or a crash got in between.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.discard(key, "its file is gone").await;
                return None;
            }
            Err(err) => {
                self.failed(&store_err("read", err));
                return None;
            }
        };
        let data = Bytes::from(data);
        if data.len() as u32 != meta.size || crc_of(&data) != meta.crc {
            self.discard(key, "its bytes are no longer whole").await;
            return None;
        }
        self.failures_in_a_row.store(0, Ordering::Relaxed);
        Some(data)
    }

    /// Stores a block, evicting the least recently used ones when the room runs out. A block
    /// larger than the whole store is not kept. Returns what had to make room for it.
    pub async fn put(&self, key: BlockKey, data: Bytes) -> VfsResult<Removed> {
        let outcome = self.write_block(key, data).await;
        self.settled(&outcome);
        outcome
    }

    async fn write_block(&self, key: BlockKey, data: Bytes) -> VfsResult<Removed> {
        if data.len() as u64 > self.capacity || data.len() > u32::MAX as usize {
            return Ok(Removed::default());
        }
        let path = block_path(&self.root, &key.bytes());
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| store_err("directory", err))?;
        }
        // Written under a temporary name, and renamed into place together with being indexed.
        let temporary = path.with_extension(format!(
            "tmp-{}.part",
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        tokio::fs::write(&temporary, &data)
            .await
            .map_err(|err| store_err("write", err))?;

        let stored = Meta {
            size: data.len() as u32,
            used: 0,
            crc: crc_of(&data),
        };
        let index = Arc::clone(&self.index);
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || -> VfsResult<Removed> {
            let mut index = lock_index(&index)?;
            let removed = transact(&mut index, |write, index| {
                let again = forget(write, &root, key.bytes()..=key.bytes())?;
                book_off(index, again);
                let room = make_room(write, index, &root, stored.size)?;
                std::fs::rename(&temporary, &path).map_err(|err| store_err("rename", err))?;
                index_block(
                    write,
                    &key,
                    Meta {
                        used: index.stamp(),
                        ..stored
                    },
                )?;
                Ok(again + room)
            })?;
            index.used += u64::from(stored.size);
            index.entries += 1;
            Ok(removed)
        })
        .await
        .map_err(|err| store_err("index task", err))?
    }

    /// Drops every block of a file.
    pub async fn remove_file(&self, file: FileId) -> VfsResult<Removed> {
        let outcome = self.forget(file_range(file)).await;
        self.settled(&outcome);
        outcome
    }

    /// Empties the store.
    pub async fn clear(&self) -> VfsResult<Removed> {
        let outcome = self.forget(all_range()).await;
        self.settled(&outcome);
        outcome
    }

    /// Forgets the blocks in `range` of the index and removes their files.
    async fn forget(&self, range: RangeInclusive<StoredKey>) -> VfsResult<Removed> {
        let index = Arc::clone(&self.index);
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || -> VfsResult<Removed> {
            let mut index = lock_index(&index)?;
            transact(&mut index, |write, index| {
                let removed = forget(write, &root, range)?;
                book_off(index, removed);
                Ok(removed)
            })
        })
        .await
        .map_err(|err| store_err("index task", err))?
    }

    /// Drops one block that cannot be served, so that it stops taking up room.
    async fn discard(&self, key: BlockKey, why: &str) {
        let range = key.bytes()..=key.bytes();
        let outcome = self.forget(range).await;
        self.settled(&outcome);
        if outcome.is_ok_and(|removed| removed.blocks > 0) {
            tracing::warn!(block = %key.block, why, "block cache dropped a stored block");
        }
    }

    /// Books how an operation on the store ended.
    fn settled(&self, outcome: &VfsResult<impl Sized>) {
        match outcome {
            Ok(_) => self.failures_in_a_row.store(0, Ordering::Relaxed),
            Err(err) => self.failed(err),
        }
    }

    fn failed(&self, err: &VfsError) {
        let errors = self.errors.fetch_add(1, Ordering::Relaxed) + 1;
        let in_a_row = self.failures_in_a_row.fetch_add(1, Ordering::Relaxed) + 1;
        if errors <= FAILURES_ALWAYS_LOGGED || errors.is_power_of_two() {
            tracing::warn!(
                %err,
                errors,
                "block cache store failed; reading from the driver instead"
            );
        }
        if in_a_row == GIVE_UP_AFTER {
            tracing::error!(
                %err,
                "block cache store kept failing and is stepped over until the process restarts"
            );
        }
    }
}

/// Looks a block up in the index and moves it to the end of the eviction order: a block read
/// back counts as used.
fn lookup(index: &Mutex<Index>, key: &BlockKey) -> VfsResult<Option<Meta>> {
    let mut index = lock_index(index)?;
    let read = index
        .db
        .begin_read()
        .map_err(|err| store_err("index", err))?;
    // A store nothing was put into yet has no table: that is a miss, not a fault.
    let table = match read.open_table(BLOCKS) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(err) => return Err(store_err("index", err)),
    };
    let meta = table
        .get(&key.bytes())
        .map_err(|err| store_err("index", err))?
        .map(|meta| Meta::decode(meta.value()));
    drop(read);
    let Some(meta) = meta else {
        return Ok(None);
    };
    let mut write = index
        .db
        .begin_write()
        .map_err(|err| store_err("index", err))?;
    write.set_durability(Durability::Eventual);
    let moved = Meta {
        used: index.stamp(),
        ..meta
    };
    move_in_order(&mut write, key, moved, meta.used)?;
    write.commit().map_err(|err| store_err("index", err))?;
    Ok(Some(moved))
}

fn lock_index(index: &Mutex<Index>) -> VfsResult<MutexGuard<'_, Index>> {
    index
        .lock()
        .map_err(|_| VfsError::Internal("block cache index lock poisoned".to_string()))
}

/// Runs `work` as one write transaction. What it removes is booked by `work` itself, as it
/// goes: making room depends on the running total.
fn transact<T>(
    index: &mut Index,
    work: impl FnOnce(&mut redb::WriteTransaction, &mut Index) -> VfsResult<T>,
) -> VfsResult<T> {
    let mut write = index
        .db
        .begin_write()
        .map_err(|err| store_err("index", err))?;
    write.set_durability(Durability::Eventual);
    let value = work(&mut write, index)?;
    write.commit().map_err(|err| store_err("index", err))?;
    Ok(value)
}

/// Takes what a transaction removed off the totals.
fn book_off(index: &mut Index, removed: Removed) {
    index.used = index.used.saturating_sub(removed.bytes);
    index.entries = index.entries.saturating_sub(removed.blocks);
}

/// Puts a block at its place in the index and at the end of the eviction order.
fn index_block(write: &mut redb::WriteTransaction, key: &BlockKey, meta: Meta) -> VfsResult<()> {
    let stored = key.bytes();
    write
        .open_table(BLOCKS)
        .map_err(|err| store_err("index", err))?
        .insert(&stored, &meta.encode())
        .map_err(|err| store_err("index", err))?;
    write
        .open_multimap_table(ORDER)
        .map_err(|err| store_err("index", err))?
        .insert(meta.used, &stored)
        .map_err(|err| store_err("index", err))?;
    Ok(())
}

/// Moves a stored block to the end of the eviction order.
fn move_in_order(
    write: &mut redb::WriteTransaction,
    key: &BlockKey,
    meta: Meta,
    from: u64,
) -> VfsResult<()> {
    let stored = key.bytes();
    write
        .open_multimap_table(ORDER)
        .map_err(|err| store_err("index", err))?
        .remove(from, &stored)
        .map_err(|err| store_err("index", err))?;
    index_block(write, key, meta)
}

/// Evicts least recently used blocks until `incoming` bytes fit, whichever file they belong
/// to: a block of the file being stored that has gone unused for long goes before a block of
/// another file that was read a moment ago.
fn make_room(
    write: &mut redb::WriteTransaction,
    index: &mut Index,
    root: &Path,
    incoming: u32,
) -> VfsResult<Removed> {
    let mut removed = Removed::default();
    while index.used + u64::from(incoming) > index.capacity {
        // The first block in the order is the one that has gone unused the longest.
        let oldest = {
            let order = write
                .open_multimap_table(ORDER)
                .map_err(|err| store_err("index", err))?;
            let mut oldest = None;
            'scan: for entry in order
                .range::<u64>(..)
                .map_err(|err| store_err("index", err))?
            {
                let (used, mut keys) = entry.map_err(|err| store_err("index", err))?;
                if let Some(stored) = keys.next() {
                    let stored = stored.map_err(|err| store_err("index", err))?;
                    oldest = Some((used.value(), stored.value().to_owned()));
                    break 'scan;
                }
            }
            oldest
        };
        let Some((used, stored)) = oldest else {
            break;
        };
        let meta = write
            .open_table(BLOCKS)
            .map_err(|err| store_err("index", err))?
            .remove(&stored)
            .map_err(|err| store_err("index", err))?
            .map(|meta| Meta::decode(meta.value()));
        write
            .open_multimap_table(ORDER)
            .map_err(|err| store_err("index", err))?
            .remove(used, &stored)
            .map_err(|err| store_err("index", err))?;
        // Ordered but no longer indexed: the leftover of an interrupted eviction.
        if let Some(meta) = meta {
            let _ = std::fs::remove_file(block_path(root, &stored));
            book_off(
                index,
                Removed {
                    blocks: 1,
                    bytes: u64::from(meta.size),
                },
            );
            removed.blocks += 1;
            removed.bytes += u64::from(meta.size);
        }
    }
    Ok(removed)
}

/// Removes the blocks in `range` from the index and their files from the disk.
fn forget(
    write: &mut redb::WriteTransaction,
    root: &Path,
    range: RangeInclusive<StoredKey>,
) -> VfsResult<Removed> {
    let mut doomed = Vec::new();
    for entry in write
        .open_table(BLOCKS)
        .map_err(|err| store_err("index", err))?
        .range::<&StoredKey>(&range.start()..=&range.end())
        .map_err(|err| store_err("index", err))?
    {
        let (stored, meta) = entry.map_err(|err| store_err("index", err))?;
        doomed.push((stored.value().to_owned(), Meta::decode(meta.value())));
    }
    let mut removed = Removed::default();
    let mut blocks = write
        .open_table(BLOCKS)
        .map_err(|err| store_err("index", err))?;
    let mut order = write
        .open_multimap_table(ORDER)
        .map_err(|err| store_err("index", err))?;
    for (stored, meta) in &doomed {
        blocks
            .remove(stored)
            .map_err(|err| store_err("index", err))?;
        order
            .remove(meta.used, stored)
            .map_err(|err| store_err("index", err))?;
        let _ = std::fs::remove_file(block_path(root, stored));
        removed.blocks += 1;
        removed.bytes += u64::from(meta.size);
    }
    Ok(removed)
}

/// `(bytes, blocks, newest time)` the index holds.
fn count_stored(db: &Database) -> VfsResult<(u64, u64, u64)> {
    let read = db.begin_read().map_err(|err| store_err("index", err))?;
    let mut counted = (0, 0, 0);
    if let Ok(table) = read.open_table(BLOCKS) {
        for entry in table.iter().map_err(|err| store_err("index", err))? {
            let (_, meta) = entry.map_err(|err| store_err("index", err))?;
            let meta = Meta::decode(meta.value());
            counted.0 += u64::from(meta.size);
            counted.1 += 1;
            counted.2 = counted.2.max(meta.used);
        }
    }
    Ok(counted)
}

/// Removes what a crash can leave: a block file the index does not know, or a half-written one.
fn sweep(db: &Database, root: &Path) -> VfsResult<()> {
    let mut known = HashSet::new();
    let read = db.begin_read().map_err(|err| store_err("index", err))?;
    if let Ok(table) = read.open_table(BLOCKS) {
        for entry in table.iter().map_err(|err| store_err("index", err))? {
            let (key, _) = entry.map_err(|err| store_err("index", err))?;
            known.insert(key.value().to_owned());
        }
    }
    drop(read);

    let mut pending = vec![root.join("blocks")];
    while let Some(dir) = pending.pop() {
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = child.file_name().to_string_lossy().into_owned();
            let indexed = name
                .strip_suffix(".blk")
                .and_then(unhex_of)
                .is_some_and(|key| known.contains(&key));
            if !indexed {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(file: u8, block: u32) -> BlockKey {
        BlockKey {
            file: [file; 16],
            block,
        }
    }

    /// `len` bytes that name their maker, so that no block can pass for another.
    fn filled(tag: u8, len: usize) -> Bytes {
        Bytes::from(vec![tag; len])
    }

    async fn open(root: &Path, capacity: u64) -> BlockStore {
        BlockStore::open(root, capacity)
            .await
            .expect("the store opens")
    }

    /// The block files below a cache directory, by their path relative to it.
    fn files_under(root: &Path) -> Vec<PathBuf> {
        fn walk(root: &Path, dir: &Path, found: &mut Vec<PathBuf>) {
            for child in std::fs::read_dir(dir).expect("a directory").flatten() {
                let path = child.path();
                if path.is_dir() {
                    walk(root, &path, found);
                } else {
                    found.push(
                        path.strip_prefix(root)
                            .expect("below the root")
                            .to_path_buf(),
                    );
                }
            }
        }
        let mut found = Vec::new();
        walk(root, &root.join("blocks"), &mut found);
        found
    }

    #[tokio::test]
    async fn gives_back_the_blocks_it_was_given() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), 1024 * 1024).await;
        for block in 0..3u32 {
            store
                .put(key(1, block), filled(block as u8 + 1, 100))
                .await
                .unwrap();
        }
        for block in 0..3u32 {
            assert_eq!(
                store.get(key(1, block)).await,
                Some(filled(block as u8 + 1, 100))
            );
        }
        assert_eq!(store.get(key(1, 3)).await, None);
        assert_eq!(store.get(key(2, 0)).await, None);
        assert_eq!(store.usage(), (300, 3));
    }

    #[tokio::test]
    async fn makes_room_by_dropping_the_least_recently_used_block() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), 300).await;
        for name in 1..=3u8 {
            store.put(key(name, 0), filled(name, 100)).await.unwrap();
        }
        // Read back, which moves the block to the end of the order.
        assert_eq!(store.get(key(1, 0)).await, Some(filled(1, 100)));

        let removed = store.put(key(4, 0), filled(4, 100)).await.unwrap();
        assert_eq!(
            removed,
            Removed {
                blocks: 1,
                bytes: 100,
            }
        );
        assert_eq!(
            store.get(key(2, 0)).await,
            None,
            "the least recently used block made room"
        );
        for name in [1u8, 3, 4] {
            assert_eq!(store.get(key(name, 0)).await, Some(filled(name, 100)));
        }
        assert_eq!(store.usage(), (300, 3));
        assert_eq!(
            files_under(dir.path()).len(),
            3,
            "an evicted block takes its file with it"
        );
    }

    #[tokio::test]
    async fn evicts_the_least_recently_used_block_whichever_file_it_belongs_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), 400).await;
        // Four blocks of one file fill the room.
        for block in 0..4u32 {
            store.put(key(1, block), filled(1, 100)).await.unwrap();
        }
        // A block of another file takes the oldest place, and is read back at once.
        store.put(key(2, 0), filled(2, 100)).await.unwrap();
        assert_eq!(store.get(key(1, 0)).await, None);
        assert_eq!(store.get(key(2, 0)).await, Some(filled(2, 100)));

        // Storing on in the first file: its own blocks, unused for longer than the other
        // file's, go first. The block read a moment ago stays.
        store.put(key(1, 4), filled(1, 100)).await.unwrap();
        assert_eq!(store.get(key(1, 1)).await, None);
        assert_eq!(store.get(key(2, 0)).await, Some(filled(2, 100)));
        assert_eq!(store.usage(), (400, 4));

        store.put(key(1, 5), filled(1, 100)).await.unwrap();
        assert_eq!(store.get(key(1, 2)).await, None);
        assert_eq!(store.get(key(2, 0)).await, Some(filled(2, 100)));
    }

    #[tokio::test]
    async fn does_not_keep_a_block_that_does_not_fit() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), 100).await;
        store.put(key(1, 0), filled(1, 101)).await.unwrap();
        assert_eq!(store.get(key(1, 0)).await, None);
        assert_eq!(store.usage(), (0, 0));
        assert!(files_under(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn counts_a_block_stored_again_once() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = open(dir.path(), 1024).await;
            store.put(key(1, 0), filled(1, 100)).await.unwrap();
            store.put(key(1, 0), filled(2, 60)).await.unwrap();
            assert_eq!(store.get(key(1, 0)).await, Some(filled(2, 60)));
            assert_eq!(store.usage(), (60, 1));
        }

        // Only the newer entry is left in the eviction order: the room is right after that.
        let small = open(dir.path(), 60).await;
        assert_eq!(small.usage(), (60, 1));
        small.put(key(3, 0), filled(3, 10)).await.unwrap();
        assert_eq!(small.get(key(1, 0)).await, None);
        assert_eq!(small.usage(), (10, 1));
    }

    #[tokio::test]
    async fn drops_the_blocks_of_one_file_and_leaves_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), 1024).await;
        for name in 1..=2u8 {
            for block in 0..2u32 {
                store
                    .put(key(name, block), filled(name, 100))
                    .await
                    .unwrap();
            }
        }
        let removed = store.remove_file([1; 16]).await.unwrap();
        assert_eq!(
            removed,
            Removed {
                blocks: 2,
                bytes: 200,
            }
        );
        assert_eq!(store.get(key(1, 0)).await, None);
        assert_eq!(store.get(key(1, 1)).await, None);
        assert_eq!(store.get(key(2, 1)).await, Some(filled(2, 100)));
        assert_eq!(store.usage(), (200, 2));
        assert_eq!(files_under(dir.path()).len(), 2);

        let removed = store.clear().await.unwrap();
        assert_eq!(
            removed,
            Removed {
                blocks: 2,
                bytes: 200,
            }
        );
        assert_eq!(store.usage(), (0, 0));
        assert!(files_under(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn finds_its_blocks_again_after_reopening_and_sweeps_what_was_left_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        {
            let store = open(&root, 4096).await;
            store.put(key(1, 0), filled(1, 100)).await.unwrap();
            store.put(key(1, 1), filled(1, 100)).await.unwrap();
        }
        // What a crash in the middle of a store leaves: a finished block file the index never
        // saw, and one that was still being written.
        let shard = root.join("blocks/ab/cd");
        std::fs::create_dir_all(&shard).unwrap();
        let stray = shard.join("0000000000000000000000000000000000000000.blk");
        std::fs::write(&stray, b"never indexed").unwrap();
        let half = shard.join("0000000000000000000000000000000000000000.tmp-7.part");
        std::fs::write(&half, b"half written").unwrap();

        let store = open(&root, 4096).await;
        assert_eq!(store.usage(), (200, 2));
        assert_eq!(store.get(key(1, 0)).await, Some(filled(1, 100)));
        assert_eq!(store.get(key(1, 1)).await, Some(filled(1, 100)));
        assert!(
            !stray.exists(),
            "an unindexed block file is swept at the next start"
        );
        assert!(!half.exists(), "so is one that was never finished");
        assert_eq!(files_under(&root).len(), 2);
    }

    #[tokio::test]
    async fn refuses_a_block_whose_bytes_did_not_survive_and_forgets_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        {
            let store = open(&root, 4096).await;
            store.put(key(1, 0), filled(7, 100)).await.unwrap();
        }
        // The index made it to the disk, the bytes behind it did not: zeros where the block was.
        let path = block_path(&root, &key(1, 0).bytes());
        assert_eq!(std::fs::read(&path).unwrap(), vec![7; 100]);
        std::fs::write(&path, [0u8; 100]).unwrap();

        let store = open(&root, 4096).await;
        assert_eq!(store.get(key(1, 0)).await, None);
        assert_eq!(
            store.usage(),
            (0, 0),
            "the block is dropped, not left as a hole"
        );
        assert!(!path.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn keeps_within_the_room_however_many_blocks_arrive_at_once() {
        const BLOCKS: u64 = 200;
        const ROOM: u64 = 50;
        const SIZE: u64 = 1000;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(open(dir.path(), SIZE * ROOM).await);
        let mut arriving = Vec::new();
        for block in 0..BLOCKS {
            let store = Arc::clone(&store);
            arriving.push(tokio::spawn(async move {
                let tag = u8::try_from(block).unwrap();
                store
                    .put(
                        key(1, u32::try_from(block).unwrap()),
                        filled(tag, SIZE as usize),
                    )
                    .await
                    .unwrap()
            }));
        }
        let mut evicted = Removed::default();
        for arriving in arriving {
            evicted = evicted + arriving.await.unwrap();
        }
        // Room for one more block is made by one block going, never by more.
        assert_eq!(
            evicted,
            Removed {
                blocks: BLOCKS - ROOM,
                bytes: (BLOCKS - ROOM) * SIZE,
            }
        );
        assert_eq!(store.usage(), (SIZE * ROOM, ROOM));
        assert_eq!(
            files_under(dir.path()).len(),
            ROOM as usize,
            "the disk holds what the index counts"
        );
        // Whatever the order kept is served as it was stored.
        let mut served = 0;
        for block in 0..BLOCKS {
            let tag = u8::try_from(block).unwrap();
            let found = store.get(key(1, u32::try_from(block).unwrap())).await;
            if found == Some(filled(tag, SIZE as usize)) {
                served += 1;
            }
        }
        assert_eq!(served, ROOM);
    }
}
