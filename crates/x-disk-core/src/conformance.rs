//! Reusable `vfs-conformance` test suite that validates every `StorageDriver`
//! against the behavioral contract in `specs/contracts/vfs-semantics.md`.
//!
//! The suite needs a writable driver and mutates the backend below distinctive
//! `/conformance-*` paths. Entries the backend holds already are left alone, so it
//! runs against a fresh in-memory driver and a seeded mock cloud account alike.

use std::fmt;
use std::future::Future;

use bytes::Bytes;
use futures::future::join_all;
use futures::{stream, StreamExt};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, VfsError, VfsResult};

use crate::driver::StorageDriver;
use crate::path::VfsPath;

/// Size of the large sample object: several driver I/O chunks.
const LARGE_LEN: usize = 256 * 1024;
/// Chunk size the drivers are exercised at; `LARGE_LEN` is a multiple of it.
const CHUNK_LEN: usize = 32 * 1024;
/// Size of the pieces a streamed upload arrives in: far below any driver's own chunking.
const PIECE_LEN: usize = 1024;
/// Small payload used by the single-request checks.
const DATA: &[u8] = b"hello x-disk conformance!";
/// Payload of the root-level file that blocks its name for `mkdir`.
const BLOCKER: &[u8] = b"blocker";
/// Directory that receives the directory-semantics checks.
const DIR: &str = "/conformance-dir";
/// Directory that receives the large-object checks.
const IO_DIR: &str = "/conformance-io";
/// Names that need no escaping on a local disk but break careless URL building.
const TRICKY_SEGMENT: &str = "nested 空间 +100%";
// `?` 在 Windows 文件名里是 NTFS 层面的非法字符（不是驱动的转义问题），那一端的合规套件
// 改用其余字符同样特殊的写法，其余平台保留它。
#[cfg(windows)]
const TRICKY_FILE: &str = "hello 文件 +100%&.txt";
#[cfg(not(windows))]
const TRICKY_FILE: &str = "hello 文件 +100%&?.txt";

/// A violated expectation: the check that failed and what the driver answered instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConformanceFailure {
    /// Name of the check, as listed in the contract's checklist.
    pub check: &'static str,
    /// The offending answer.
    pub detail: String,
}

impl fmt::Display for ConformanceFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "vfs-conformance check `{}` failed: {}",
            self.check, self.detail
        )
    }
}

impl std::error::Error for ConformanceFailure {}

/// Result of one suite step.
type Step<T> = Result<T, ConformanceFailure>;

/// Runs every check against `driver`; the first violation panics with its name.
pub async fn run_conformance_suite(driver: &dyn StorageDriver) {
    if let Err(failure) = verify_conformance(driver).await {
        panic!("{failure}");
    }
}

/// Runs every check against `driver` and reports the first violation, if any.
pub async fn verify_conformance(driver: &dyn StorageDriver) -> Result<(), ConformanceFailure> {
    Checks { driver }.run().await
}

/// Runs the streaming-write checks against `driver`; the first violation panics with its name.
pub async fn run_streaming_conformance(driver: &dyn StorageDriver) {
    if let Err(failure) = verify_streaming_conformance(driver).await {
        panic!("{failure}");
    }
}

/// Streaming writes (`vfs-semantics.md`, section 6.10): an object several driver chunks long
/// arrives in small pieces, with and without an announced length, and an upload that fails
/// halfway leaves the previous content in place.
pub async fn verify_streaming_conformance(
    driver: &dyn StorageDriver,
) -> Result<(), ConformanceFailure> {
    Checks { driver }.streaming().await
}

/// Runs the server-side copy and rename checks against `driver`; a violation panics.
pub async fn run_copy_move_conformance(driver: &dyn StorageDriver) {
    if let Err(failure) = verify_copy_move_conformance(driver).await {
        panic!("{failure}");
    }
}

/// Server-side copy and rename (`vfs-semantics.md`, section 6.11) for drivers that implement
/// them. A driver that cannot move directories answers `Unsupported`, which the VFS handles
/// by walking the tree, so that part is skipped for it.
pub async fn verify_copy_move_conformance(
    driver: &dyn StorageDriver,
) -> Result<(), ConformanceFailure> {
    Checks { driver }.copy_and_move().await
}

/// One suite run against one driver.
struct Checks<'a> {
    driver: &'a dyn StorageDriver,
}

impl Checks<'_> {
    async fn run(self) -> Step<()> {
        self.root_and_guards().await?;
        self.directories().await?;
        self.files().await?;
        self.large_object().await?;
        self.listing().await?;
        self.deletion().await?;
        Ok(())
    }

    // `stat("/")`, the operations every driver must refuse, and missing paths.
    async fn root_and_guards(&self) -> Step<()> {
        let root = VfsPath::root();
        let absent = path("/conformance-absent");
        let orphan = path("/conformance-absent/child.txt");
        let meta = self.ok("stat of /", self.driver.stat(&root).await)?;
        self.describes("stat of /", &root, &meta, EntryKind::Directory, 0)?;
        self.ok("list of /", self.driver.list(&root).await)?;

        self.rejects(
            "read of /",
            "IsADirectory",
            is_a_directory,
            self.driver.read_range(&root, ReadRange::full()).await,
        )?;
        self.rejects(
            "write to /",
            "IsADirectory",
            is_a_directory,
            self.driver.write(&root, Bytes::new()).await,
        )?;
        self.rejects(
            "mkdir of /",
            "AlreadyExists",
            already_exists,
            self.driver.mkdir(&root).await,
        )?;
        self.rejects(
            "delete of /",
            "PermissionDenied",
            permission_denied,
            self.driver.delete(&root).await,
        )?;

        self.rejects(
            "stat of a missing path",
            "NotFound",
            not_found,
            self.driver.stat(&absent).await,
        )?;
        self.rejects(
            "read of a missing path",
            "NotFound",
            not_found,
            self.driver.read_range(&absent, ReadRange::full()).await,
        )?;
        self.rejects(
            "list of a missing path",
            "NotFound",
            not_found,
            self.driver.list(&absent).await,
        )?;
        self.rejects(
            "delete of a missing path",
            "NotFound",
            not_found,
            self.driver.delete(&absent).await,
        )?;
        self.rejects(
            "mkdir below a missing parent",
            "NotFound",
            not_found,
            self.driver
                .mkdir(&path("/conformance-absent/parent/child"))
                .await,
        )?;
        self.rejects(
            "write below a missing parent",
            "NotFound",
            not_found,
            self.driver.write(&orphan, DATA.to_vec().into()).await,
        )?;
        Ok(())
    }

    // `mkdir` placement rules and the guards that keep a directory a directory.
    async fn directories(&self) -> Step<()> {
        let dir = path(DIR);
        let created = self.ok("mkdir creates a directory", self.driver.mkdir(&dir).await)?;
        self.describes(
            "mkdir creates a directory",
            &dir,
            &created,
            EntryKind::Directory,
            0,
        )?;
        self.rejects(
            "duplicate mkdir",
            "AlreadyExists",
            already_exists,
            self.driver.mkdir(&dir).await,
        )?;
        let stated = self.ok("stat of a created directory", self.driver.stat(&dir).await)?;
        self.describes(
            "stat of a created directory",
            &dir,
            &stated,
            EntryKind::Directory,
            0,
        )?;

        let blocker = path("/conformance-blocker.txt");
        let written = self.ok(
            "write creates a file",
            self.driver.write(&blocker, BLOCKER.to_vec().into()).await,
        )?;
        self.describes(
            "write creates a file",
            &blocker,
            &written,
            EntryKind::File,
            BLOCKER.len() as u64,
        )?;
        self.rejects(
            "mkdir over an existing file",
            "AlreadyExists",
            already_exists,
            self.driver.mkdir(&blocker).await,
        )?;
        self.rejects(
            "mkdir below a file",
            "NotADirectory",
            not_a_directory,
            self.driver
                .mkdir(&path("/conformance-blocker.txt/child"))
                .await,
        )?;
        self.rejects(
            "write below a file",
            "NotADirectory",
            not_a_directory,
            self.driver
                .write(
                    &path("/conformance-blocker.txt/child.txt"),
                    DATA.to_vec().into(),
                )
                .await,
        )?;

        let nested = path(&format!("{DIR}/{TRICKY_SEGMENT}"));
        let created = self.ok(
            "mkdir creates a nested directory",
            self.driver.mkdir(&nested).await,
        )?;
        self.describes(
            "mkdir creates a nested directory",
            &nested,
            &created,
            EntryKind::Directory,
            0,
        )?;
        self.rejects(
            "write to a directory",
            "IsADirectory",
            is_a_directory,
            self.driver.write(&dir, DATA.to_vec().into()).await,
        )?;
        Ok(())
    }

    // `write` / `read_range` byte-exactness and range clamping.
    async fn files(&self) -> Step<()> {
        let dir = path(DIR);
        let file = path(&format!("{DIR}/{TRICKY_FILE}"));
        let size = DATA.len() as u64;
        let written = self.ok(
            "write returns the file metadata",
            self.driver.write(&file, DATA.to_vec().into()).await,
        )?;
        self.describes(
            "write returns the file metadata",
            &file,
            &written,
            EntryKind::File,
            size,
        )?;
        let stated = self.ok("stat of a written file", self.driver.stat(&file).await)?;
        self.describes(
            "stat of a written file",
            &file,
            &stated,
            EntryKind::File,
            size,
        )?;

        // The modified time the caller carries reaches the drive when the capability says so
        // (section 4); what it reads back then says so.
        if self.driver.capabilities().supports_set_mtime {
            let original_mtime = stated.modified_at_ms;
            let set_to = original_mtime
                .map(|at| at + 60_000)
                .unwrap_or(1_800_000_000_000);
            self.ok(
                "set_mtime of a written file",
                self.driver.set_mtime(&file, set_to).await,
            )?;
            let after_set = self.ok("stat after set_mtime", self.driver.stat(&file).await)?;
            if after_set.modified_at_ms != Some(set_to) {
                return Err(ConformanceFailure {
                    check: "stat after set_mtime",
                    detail: format!(
                        "the drive keeps a modified time but reads back {:?} for one set to {set_to}",
                        after_set.modified_at_ms
                    ),
                });
            }
            self.ok(
                "set_mtime restored",
                self.driver
                    .set_mtime(&file, original_mtime.unwrap_or(set_to))
                    .await,
            )?;
        }

        self.reads("full read", &file, ReadRange::full(), DATA)
            .await?;
        self.reads("bounded read", &file, ReadRange::slice(6, 6), &DATA[6..12])
            .await?;
        let tail = DATA.len() - 4;
        self.reads(
            "read crossing EOF is truncated",
            &file,
            ReadRange::slice(tail as u64, 100),
            &DATA[tail..],
        )
        .await?;
        self.reads(
            "read from EOF returns no bytes",
            &file,
            ReadRange {
                offset: size,
                length: None,
            },
            &[],
        )
        .await?;
        self.rejects(
            "bounded read starting at EOF",
            "InvalidRange",
            invalid_range,
            self.driver
                .read_range(&file, ReadRange::slice(size, 1))
                .await,
        )?;
        self.rejects(
            "read beyond EOF",
            "InvalidRange",
            invalid_range,
            self.driver
                .read_range(&file, ReadRange::slice(size + 10, 4))
                .await,
        )?;
        self.rejects(
            "read of a directory",
            "IsADirectory",
            is_a_directory,
            self.driver.read_range(&dir, ReadRange::full()).await,
        )?;

        // Overwriting replaces the whole object, so a shorter payload shrinks it.
        let shorter = b"tiny";
        let rewritten = self.ok(
            "overwrite replaces the content",
            self.driver.write(&file, shorter.to_vec().into()).await,
        )?;
        self.describes(
            "overwrite replaces the content",
            &file,
            &rewritten,
            EntryKind::File,
            shorter.len() as u64,
        )?;
        self.reads(
            "overwrite replaces the content",
            &file,
            ReadRange::full(),
            shorter,
        )
        .await?;

        let empty = path(&format!("{DIR}/empty.txt"));
        let written = self.ok(
            "write of an empty file",
            self.driver.write(&empty, Bytes::new()).await,
        )?;
        self.describes(
            "write of an empty file",
            &empty,
            &written,
            EntryKind::File,
            0,
        )?;
        self.reads("read of an empty file", &empty, ReadRange::full(), &[])
            .await?;
        self.reads(
            "bounded read of an empty file",
            &empty,
            ReadRange::slice(0, 1),
            &[],
        )
        .await?;
        self.rejects(
            "read past an empty file",
            "InvalidRange",
            invalid_range,
            self.driver.read_range(&empty, ReadRange::slice(1, 1)).await,
        )?;
        Ok(())
    }

    // An object spanning several I/O chunks, read sequentially and concurrently.
    async fn large_object(&self) -> Step<()> {
        let dir = path(IO_DIR);
        let blob = path(&format!("{IO_DIR}/blob.bin"));
        let size = LARGE_LEN as u64;
        self.ok(
            "mkdir creates the large-object directory",
            self.driver.mkdir(&dir).await,
        )?;
        let payload = sample_bytes(LARGE_LEN);
        let written = self.ok(
            "write of a multi-chunk object",
            self.driver.write(&blob, payload.clone()).await,
        )?;
        self.describes(
            "write of a multi-chunk object",
            &blob,
            &written,
            EntryKind::File,
            size,
        )?;

        self.reads(
            "read inside one chunk",
            &blob,
            ReadRange::slice(1, (CHUNK_LEN - 2) as u64),
            &payload[1..CHUNK_LEN - 1],
        )
        .await?;
        self.reads(
            "read across chunk boundaries",
            &blob,
            ReadRange::slice((CHUNK_LEN / 2) as u64, (3 * CHUNK_LEN) as u64),
            &payload[CHUNK_LEN / 2..CHUNK_LEN / 2 + 3 * CHUNK_LEN],
        )
        .await?;
        self.reads(
            "full read of a multi-chunk object",
            &blob,
            ReadRange::full(),
            &payload,
        )
        .await?;

        // Dropping the caches must not change what the backend holds.
        self.driver.invalidate_cache().await;
        let stated = self.ok("stat after invalidate_cache", self.driver.stat(&blob).await)?;
        self.describes(
            "stat after invalidate_cache",
            &blob,
            &stated,
            EntryKind::File,
            size,
        )?;
        let entries = self.ok("list after invalidate_cache", self.driver.list(&dir).await)?;
        self.lists_exactly(
            "list after invalidate_cache",
            &entries,
            vec![("blob.bin", EntryKind::File, size)],
        )?;

        const READERS: usize = 8;
        const READ_LEN: usize = 30_000;
        let reads = join_all((0..READERS).map(|i| {
            let start = i * (LARGE_LEN / READERS);
            let blob = blob.clone();
            async move {
                let range = ReadRange::slice(start as u64, READ_LEN as u64);
                (start, self.driver.read_range(&blob, range).await)
            }
        }))
        .await;
        for (start, outcome) in reads {
            let actual = self.ok("concurrent reads", outcome)?;
            if actual.as_ref() != &payload[start..start + READ_LEN] {
                return Err(Self::fail(
                    "concurrent reads",
                    format_args!("the read at offset {start} returned different bytes"),
                ));
            }
        }
        Ok(())
    }

    // `list` contents, placement and agreement with `stat`.
    async fn listing(&self) -> Step<()> {
        let root = VfsPath::root();
        let dir = path(DIR);
        let file = path(&format!("{DIR}/{TRICKY_FILE}"));
        let nested = path(&format!("{DIR}/{TRICKY_SEGMENT}"));

        let entries = self.ok("list of a directory", self.driver.list(&dir).await)?;
        self.lists_exactly(
            "list of a directory",
            &entries,
            vec![
                (TRICKY_FILE, EntryKind::File, 4),
                ("empty.txt", EntryKind::File, 0),
                (TRICKY_SEGMENT, EntryKind::Directory, 0),
            ],
        )?;
        self.agrees_with_stat("listed entries agree with stat", &dir, &entries)
            .await?;

        let entries = self.ok("list of /", self.driver.list(&root).await)?;
        self.lists_including(
            "list of /",
            &entries,
            vec![
                (
                    "conformance-blocker.txt",
                    EntryKind::File,
                    BLOCKER.len() as u64,
                ),
                ("conformance-dir", EntryKind::Directory, 0),
                ("conformance-io", EntryKind::Directory, 0),
            ],
        )?;
        self.agrees_with_stat("listed entries agree with stat", &root, &entries)
            .await?;

        let entries = self.ok(
            "list of an empty directory",
            self.driver.list(&nested).await,
        )?;
        self.lists_exactly("list of an empty directory", &entries, vec![])?;
        self.rejects(
            "list of a file",
            "NotADirectory",
            not_a_directory,
            self.driver.list(&file).await,
        )?;
        Ok(())
    }

    // `delete` of files, missing paths and populated directories.
    async fn deletion(&self) -> Step<()> {
        let root = VfsPath::root();
        let dir = path(DIR);
        let file = path(&format!("{DIR}/{TRICKY_FILE}"));
        let deep = path(&format!("{DIR}/{TRICKY_SEGMENT}/deep.txt"));

        self.ok("delete of a file", self.driver.delete(&file).await)?;
        self.rejects(
            "stat of a deleted file",
            "NotFound",
            not_found,
            self.driver.stat(&file).await,
        )?;
        self.rejects(
            "read of a deleted file",
            "NotFound",
            not_found,
            self.driver.read_range(&file, ReadRange::full()).await,
        )?;
        self.rejects(
            "delete of a missing file",
            "NotFound",
            not_found,
            self.driver.delete(&file).await,
        )?;
        let entries = self.ok(
            "list after a file was deleted",
            self.driver.list(&dir).await,
        )?;
        self.lists_exactly(
            "list after a file was deleted",
            &entries,
            vec![
                ("empty.txt", EntryKind::File, 0),
                (TRICKY_SEGMENT, EntryKind::Directory, 0),
            ],
        )?;

        self.ok(
            "write below a nested directory",
            self.driver.write(&deep, DATA.to_vec().into()).await,
        )?;
        self.ok(
            "delete of a populated directory",
            self.driver.delete(&dir).await,
        )?;
        self.rejects(
            "stat of a deleted directory",
            "NotFound",
            not_found,
            self.driver.stat(&dir).await,
        )?;
        self.rejects(
            "stat of a file below a deleted directory",
            "NotFound",
            not_found,
            self.driver.stat(&deep).await,
        )?;
        self.rejects(
            "list of a deleted directory",
            "NotFound",
            not_found,
            self.driver.list(&dir).await,
        )?;
        self.rejects(
            "delete of a deleted directory",
            "NotFound",
            not_found,
            self.driver.delete(&dir).await,
        )?;

        self.ok(
            "delete of a large object",
            self.driver
                .delete(&path(&format!("{IO_DIR}/blob.bin")))
                .await,
        )?;
        self.ok(
            "delete of an emptied directory",
            self.driver.delete(&path(IO_DIR)).await,
        )?;
        self.ok(
            "delete of the root-level file",
            self.driver.delete(&path("/conformance-blocker.txt")).await,
        )?;

        // Nothing the suite created may survive it.
        self.driver.invalidate_cache().await;
        let entries = self.ok("list of / after cleanup", self.driver.list(&root).await)?;
        if let Some(leftover) = entries
            .iter()
            .find(|entry| entry.name.starts_with("conformance-"))
        {
            return Err(Self::fail(
                "list of / after cleanup",
                format_args!("{} survived its deletion", leftover.path),
            ));
        }
        Ok(())
    }

    // Streaming writes: small pieces with and without a size hint, and a failure halfway.
    async fn streaming(&self) -> Step<()> {
        let file = path("/conformance-streamed.bin");
        let size = LARGE_LEN as u64;
        let payload = sample_bytes(LARGE_LEN);
        let pieces = || -> Vec<VfsResult<Bytes>> {
            payload
                .chunks(PIECE_LEN)
                .map(|piece| Ok(Bytes::copy_from_slice(piece)))
                .collect()
        };

        let written = self
            .succeeds(
                "streamed write with a size hint",
                self.driver
                    .write_stream(&file, stream::iter(pieces()).boxed(), Some(size)),
            )
            .await?;
        self.describes(
            "streamed write with a size hint",
            &file,
            &written,
            EntryKind::File,
            size,
        )?;
        self.reads(
            "streamed content is byte-exact",
            &file,
            ReadRange::full(),
            &payload,
        )
        .await?;

        let written = self
            .succeeds(
                "streamed write without a size hint",
                self.driver
                    .write_stream(&file, stream::iter(pieces()).boxed(), None),
            )
            .await?;
        self.describes(
            "streamed write without a size hint",
            &file,
            &written,
            EntryKind::File,
            size,
        )?;
        self.reads(
            "streamed content is byte-exact",
            &file,
            ReadRange::full(),
            &payload,
        )
        .await?;

        // A stream that fails halfway must not replace what is stored.
        let failing: Vec<VfsResult<Bytes>> = vec![
            Ok(payload.slice(0..PIECE_LEN)),
            Ok(payload.slice(PIECE_LEN..2 * PIECE_LEN)),
            Err(VfsError::Backend("client went away".to_string())),
        ];
        self.refused(
            "failed streamed upload",
            "an error",
            any_error,
            self.driver
                .write_stream(&file, stream::iter(failing).boxed(), Some(size)),
        )
        .await?;
        self.reads(
            "failed streamed upload keeps the previous content",
            &file,
            ReadRange::full(),
            &payload,
        )
        .await?;
        self.succeeds("cleanup", self.driver.delete(&file)).await?;
        Ok(())
    }

    // Server-side copy and rename of files, and of directories where the backend can.
    async fn copy_and_move(&self) -> Step<()> {
        let dir = path("/conformance-transfer");
        let nested = path("/conformance-transfer/nested");
        let source = path("/conformance-transfer/source.bin");
        let size = LARGE_LEN as u64;
        let payload = sample_bytes(LARGE_LEN);
        self.succeeds("setup", self.driver.mkdir(&dir)).await?;
        self.succeeds("setup", self.driver.mkdir(&nested)).await?;
        self.succeeds("setup", self.driver.write(&source, payload.clone()))
            .await?;

        let target = path("/conformance-transfer/nested/copy.bin");
        let copied = self
            .succeeds(
                "copy returns the destination metadata",
                self.driver.copy(&source, &target),
            )
            .await?;
        self.describes(
            "copy returns the destination metadata",
            &target,
            &copied,
            EntryKind::File,
            size,
        )?;
        self.reads(
            "copied bytes are identical",
            &target,
            ReadRange::full(),
            &payload,
        )
        .await?;
        self.reads(
            "copy keeps the source",
            &source,
            ReadRange::full(),
            &payload,
        )
        .await?;

        // Copying replaces a destination that exists already.
        self.succeeds(
            "copy overwrites an existing destination",
            self.driver.write(&target, b"stale content".to_vec().into()),
        )
        .await?;
        self.succeeds(
            "copy overwrites an existing destination",
            self.driver.copy(&source, &target),
        )
        .await?;
        self.reads(
            "copy overwrites an existing destination",
            &target,
            ReadRange::full(),
            &payload,
        )
        .await?;

        self.refused(
            "copy onto a directory",
            "IsADirectory",
            is_a_directory,
            self.driver.copy(&source, &nested),
        )
        .await?;
        self.refused(
            "copy of a missing source",
            "NotFound",
            not_found,
            self.driver.copy(
                &path("/conformance-transfer/missing"),
                &path("/conformance-transfer/x"),
            ),
        )
        .await?;
        self.refused(
            "copy below a missing parent",
            "NotFound",
            not_found,
            self.driver
                .copy(&source, &path("/conformance-transfer/absent/x")),
        )
        .await?;

        let moved = path("/conformance-transfer/nested/moved.bin");
        let meta = self
            .succeeds("rename moves a file", self.driver.rename(&source, &moved))
            .await?;
        self.describes("rename moves a file", &moved, &meta, EntryKind::File, size)?;
        self.refused(
            "rename removes the source",
            "NotFound",
            not_found,
            self.driver.stat(&source),
        )
        .await?;
        self.reads(
            "renamed bytes are identical",
            &moved,
            ReadRange::full(),
            &payload,
        )
        .await?;

        // Renaming replaces a destination file that exists already.
        let other = path("/conformance-transfer/other.bin");
        self.succeeds(
            "rename replaces an existing destination",
            self.driver.write(&other, b"other content".to_vec().into()),
        )
        .await?;
        self.succeeds(
            "rename replaces an existing destination",
            self.driver.rename(&other, &moved),
        )
        .await?;
        self.reads(
            "rename replaces an existing destination",
            &moved,
            ReadRange::full(),
            b"other content",
        )
        .await?;

        self.refused(
            "rename of a missing source",
            "NotFound",
            not_found,
            self.driver
                .rename(&source, &path("/conformance-transfer/nested/x")),
        )
        .await?;
        self.refused(
            "rename below a missing parent",
            "NotFound",
            not_found,
            self.driver
                .rename(&moved, &path("/conformance-transfer/absent/x")),
        )
        .await?;
        self.refused(
            "rename onto a directory",
            "IsADirectory",
            is_a_directory,
            self.driver.rename(&moved, &nested),
        )
        .await?;

        // Directories: the backend moves them in one call, or the VFS walks them.
        let tree = path("/conformance-transfer/tree");
        let forest = path("/conformance-transfer/nested/forest");
        self.succeeds("setup", self.driver.mkdir(&tree)).await?;
        self.succeeds(
            "setup",
            self.driver.write(
                &path("/conformance-transfer/tree/leaf.txt"),
                b"leaf".to_vec().into(),
            ),
        )
        .await?;
        self.succeeds(
            "setup",
            self.driver
                .mkdir(&path("/conformance-transfer/tree/hollow")),
        )
        .await?;
        match self.driver.rename(&tree, &forest).await {
            Err(VfsError::Unsupported(_)) => {
                self.succeeds("cleanup", self.driver.delete(&tree)).await?;
            }
            outcome => {
                self.ok("rename moves a directory", outcome)?;
                self.refused(
                    "rename removes the moved directory",
                    "NotFound",
                    not_found,
                    self.driver.stat(&tree),
                )
                .await?;
                self.reads(
                    "rename moves a directory's files",
                    &path("/conformance-transfer/nested/forest/leaf.txt"),
                    ReadRange::full(),
                    b"leaf",
                )
                .await?;
                let hollow = path("/conformance-transfer/nested/forest/hollow");
                let meta = self
                    .succeeds("rename keeps empty directories", self.driver.stat(&hollow))
                    .await?;
                self.describes(
                    "rename keeps empty directories",
                    &hollow,
                    &meta,
                    EntryKind::Directory,
                    0,
                )?;
            }
        }

        // The driver's own view agrees with the backend afterwards.
        let entries = self.succeeds("listing", self.driver.list(&dir)).await?;
        self.lists_including(
            "listing reflects the transfers",
            &entries,
            vec![("nested", EntryKind::Directory, 0)],
        )?;
        for gone in ["source.bin", "other.bin", "tree"] {
            if entries.iter().any(|entry| entry.name == gone) {
                return Err(Self::fail(
                    "listing reflects the transfers",
                    format!("{gone:?} is still listed below {dir}"),
                ));
            }
        }
        self.succeeds("cleanup", self.driver.delete(&dir)).await?;
        Ok(())
    }

    /// Awaits an operation that must succeed.
    async fn succeeds<T: fmt::Debug>(
        &self,
        check: &'static str,
        outcome: impl Future<Output = VfsResult<T>>,
    ) -> Step<T> {
        self.ok(check, outcome.await)
    }

    /// Awaits an operation that must fail with an error `is_expected` approves.
    async fn refused<E: fmt::Debug>(
        &self,
        check: &'static str,
        expected: &str,
        is_expected: fn(&VfsError) -> bool,
        outcome: impl Future<Output = VfsResult<E>>,
    ) -> Step<()> {
        self.rejects(check, expected, is_expected, outcome.await)
    }

    fn fail(check: &'static str, detail: impl fmt::Display) -> ConformanceFailure {
        ConformanceFailure {
            check,
            detail: detail.to_string(),
        }
    }

    /// Unwraps an operation that must succeed.
    fn ok<T: fmt::Debug>(&self, check: &'static str, outcome: VfsResult<T>) -> Step<T> {
        match outcome {
            Ok(value) => Ok(value),
            Err(err) => Err(Self::fail(
                check,
                format_args!("expected success, got {err:?}"),
            )),
        }
    }

    /// Accepts an operation that must fail with an error `is_expected` approves.
    fn rejects<E: fmt::Debug>(
        &self,
        check: &'static str,
        expected: &str,
        is_expected: fn(&VfsError) -> bool,
        outcome: VfsResult<E>,
    ) -> Step<()> {
        match outcome {
            Ok(value) => Err(Self::fail(
                check,
                format_args!("expected {expected}, got success: {value:?}"),
            )),
            Err(err) if is_expected(&err) => Ok(()),
            Err(err) => Err(Self::fail(
                check,
                format_args!("expected {expected}, got {err:?}"),
            )),
        }
    }

    /// Reads `range` from `path` and compares it with `expected`.
    async fn reads(
        &self,
        check: &'static str,
        path: &VfsPath,
        range: ReadRange,
        expected: &[u8],
    ) -> Step<()> {
        let actual = self.ok(check, self.driver.read_range(path, range).await)?;
        if actual.as_ref() == expected {
            return Ok(());
        }
        let detail = if actual.len() != expected.len() {
            format!(
                "offset={} length={:?} returned {} bytes, expected {}",
                range.offset,
                range.length,
                actual.len(),
                expected.len()
            )
        } else {
            let index = actual
                .iter()
                .zip(expected)
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            format!(
                "offset={} length={:?} differs from the expected bytes at index {index}",
                range.offset, range.length
            )
        };
        Err(Self::fail(check, detail))
    }

    /// Whether `meta` describes `path` as a `kind` entry of `size` bytes.
    fn describes(
        &self,
        check: &'static str,
        path: &VfsPath,
        meta: &EntryMeta,
        kind: EntryKind,
        size: u64,
    ) -> Step<()> {
        let name = path.file_name().unwrap_or("/");
        let mismatch = if meta.path != path.as_str() {
            format!("path is {:?}, expected {:?}", meta.path, path.as_str())
        } else if meta.name != name {
            format!("name is {:?}, expected {name:?}", meta.name)
        } else if meta.kind != kind {
            format!("kind is {:?}, expected {kind:?}", meta.kind)
        } else if meta.size != size {
            format!("size is {}, expected {size}", meta.size)
        } else {
            return Ok(());
        };
        Err(Self::fail(check, mismatch))
    }

    /// Whether `entries` consists of exactly the given `name` -> `(kind, size)` children.
    fn lists_exactly(
        &self,
        check: &'static str,
        entries: &[EntryMeta],
        expected: Vec<(&str, EntryKind, u64)>,
    ) -> Step<()> {
        let missing_or_wrong = Self::missing(entries, &expected);
        let extra: Vec<&str> = entries
            .iter()
            .filter(|entry| !expected.iter().any(|(name, _, _)| name == &entry.name))
            .map(|entry| entry.name.as_str())
            .collect();
        match (missing_or_wrong, extra.is_empty()) {
            (None, true) => Ok(()),
            (None, false) => Err(Self::fail(
                check,
                format_args!("unexpected entries {extra:?}"),
            )),
            (Some(detail), true) => Err(Self::fail(check, detail)),
            (Some(detail), false) => Err(Self::fail(
                check,
                format_args!("{detail}; unexpected entries {extra:?}"),
            )),
        }
    }

    /// Whether `entries` includes every given `name` -> `(kind, size)` child.
    fn lists_including(
        &self,
        check: &'static str,
        entries: &[EntryMeta],
        expected: Vec<(&str, EntryKind, u64)>,
    ) -> Step<()> {
        match Self::missing(entries, &expected) {
            Some(detail) => Err(Self::fail(check, detail)),
            None => Ok(()),
        }
    }

    /// The first expected child `entries` lacks or describes differently.
    fn missing(entries: &[EntryMeta], expected: &[(&str, EntryKind, u64)]) -> Option<String> {
        expected.iter().find_map(|(name, kind, size)| {
            match entries.iter().find(|entry| entry.name == *name) {
                None => Some(format!("{name:?} is missing")),
                Some(entry) if entry.kind != *kind || entry.size != *size => Some(format!(
                    "{name:?} is listed as {:?} of {} bytes, expected {kind:?} of {size} bytes",
                    entry.kind, entry.size
                )),
                Some(_) => None,
            }
        })
    }

    /// Whether every listed entry sits directly below `dir` and agrees with `stat`.
    async fn agrees_with_stat(
        &self,
        check: &'static str,
        dir: &VfsPath,
        entries: &[EntryMeta],
    ) -> Step<()> {
        for entry in entries {
            let entry_path = path(&entry.path);
            if entry_path.parent().as_ref() != Some(dir) {
                return Err(Self::fail(
                    check,
                    format_args!("{} is not a child of {dir}", entry.path),
                ));
            }
            let stated = self.ok(check, self.driver.stat(&entry_path).await)?;
            let listed = (entry.name.as_str(), entry.kind, entry.size);
            let stated = (stated.name.as_str(), stated.kind, stated.size);
            if stated != listed {
                return Err(Self::fail(
                    check,
                    format_args!("{dir}/{listed:?} is stat'ed as {stated:?}"),
                ));
            }
        }
        Ok(())
    }
}

fn path(raw: &str) -> VfsPath {
    VfsPath::parse(raw).expect("suite paths are canonical")
}

fn not_found(err: &VfsError) -> bool {
    matches!(err, VfsError::NotFound(_))
}

fn already_exists(err: &VfsError) -> bool {
    matches!(err, VfsError::AlreadyExists(_))
}

fn is_a_directory(err: &VfsError) -> bool {
    matches!(err, VfsError::IsADirectory(_))
}

fn not_a_directory(err: &VfsError) -> bool {
    matches!(err, VfsError::NotADirectory(_))
}

fn invalid_range(err: &VfsError) -> bool {
    matches!(err, VfsError::InvalidRange { .. })
}

fn permission_denied(err: &VfsError) -> bool {
    matches!(err, VfsError::PermissionDenied(_))
}

fn any_error(_: &VfsError) -> bool {
    true
}

/// Deterministic pseudo-random bytes: every byte value occurs, so no encoding
/// along the way can pass unnoticed.
fn sample_bytes(len: usize) -> Bytes {
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((state >> 33) as u8);
    }
    Bytes::from(out)
}
