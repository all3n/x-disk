//! Drives the share the way `smb-server` does: through `ShareBackend` and the handles it gives,
//! over a directory of the machine that stands in for a drive.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use smb_server::{FileTimes, Handle, OpenAction, OpenIntent, OpenOptions, ShareBackend};
use x_disk_cache::{Staging, StagingConfig};
use x_disk_core::VfsPath;
use x_disk_drivers::create_local_driver;

use super::*;

/// A staging table under which nothing is uploaded unless a test asks for it.
const PATIENT: Duration = Duration::from_secs(3600);
/// A staging table that uploads what was left alone for a moment.
const SOON: Duration = Duration::from_millis(100);
/// Room for everything the tests stage.
const ROOM: u64 = 64 * 1024 * 1024;
/// Where the tests mount the drive.
const DRIVE: &str = "/drive";

/// A share over a directory of the machine, mounted at `/drive`.
struct Mounted {
    share: VfsShare,
    vfs: Arc<VfsService>,
    staging: Arc<Staging>,
    /// The directory behind the drive.
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Mounted {
    /// Opens a file on the share; `write` is whether the client may write it.
    async fn open(
        &self,
        path: &str,
        intent: OpenIntent,
        write: bool,
    ) -> (Box<dyn Handle>, OpenAction) {
        self.share
            .open(&smb(path), opening(intent, write))
            .await
            .expect("the open succeeds")
    }

    /// Opens a directory on the share.
    async fn open_dir(&self, path: &str, intent: OpenIntent) -> Box<dyn Handle> {
        let (handle, _) = self
            .share
            .open(&smb(path), directory(intent))
            .await
            .expect("the directory opens");
        handle
    }

    /// What the share answered to an open it refused.
    async fn refused(&self, path: &str, opts: OpenOptions) -> SmbError {
        self.share
            .open(&smb(path), opts)
            .await
            .err()
            .expect("the open is refused")
    }

    /// Moves or renames on the share.
    async fn rename(&self, from: &str, to: &str, replace: bool) -> Result<(), SmbError> {
        self.share.rename(&smb(from), &smb(to), replace).await
    }

    /// What the drive holds at `path` below its root.
    fn held(&self, path: &str) -> Option<Vec<u8>> {
        std::fs::read(self.root.join(path)).ok()
    }

    fn exists(&self, path: &str) -> bool {
        self.root.join(path).exists()
    }

    /// What the VFS gives for the whole of `path`, as every other gateway gets it.
    async fn shown(&self, path: &str) -> Bytes {
        self.vfs
            .read_range(&at(path), x_disk_spec::ReadRange::full())
            .await
            .expect("read through the VFS")
    }

    /// Gives up unless `so` holds on the drive within a few seconds.
    async fn until(&self, so: impl Fn(&Self) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !so(self) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the drive did not get there in time"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A share over a temporary directory of the machine. The drive refuses every change unless
/// `writable` is set, and the share lets nobody change anything when `read_only` is set. The
/// staging table uploads what is left alone after `idle`, and holds `capacity` bytes.
async fn mounted(writable: bool, read_only: bool, idle: Duration, capacity: u64) -> Mounted {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("drive");
    std::fs::create_dir(&root).expect("a directory for the drive");
    let vfs = Arc::new(VfsService::new());
    vfs.mount(
        at(DRIVE),
        create_local_driver("share-drive", &root, !writable).expect("a local drive"),
    )
    .expect("one mount");
    let staging = Staging::open(
        Arc::clone(&vfs),
        dir.path().join("staging"),
        StagingConfig {
            idle_after: idle,
            capacity,
        },
    )
    .await
    .expect("a staging table");
    let share = VfsShare::new(Arc::clone(&vfs), Arc::clone(&staging), "x-disk", read_only);
    Mounted {
        share,
        vfs,
        staging,
        root,
        _dir: dir,
    }
}

fn at(path: &str) -> VfsPath {
    VfsPath::parse(path).expect("a VFS path")
}

fn smb(path: &str) -> SmbPath {
    path.parse().expect("an SMB path")
}

fn opening(intent: OpenIntent, write: bool) -> OpenOptions {
    OpenOptions {
        intent,
        write,
        ..OpenOptions::default()
    }
}

fn directory(intent: OpenIntent) -> OpenOptions {
    OpenOptions {
        intent,
        directory: true,
        ..OpenOptions::default()
    }
}

/// Puts files on the drive, as another device would have left them.
fn seed(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let file = root.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        std::fs::write(file, content).expect("a file");
    }
}

/// The names a directory handle lists, in order.
async fn listed(handle: &dyn Handle, pattern: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = handle
        .list_dir(pattern)
        .await
        .expect("the listing")
        .into_iter()
        .map(|entry| entry.info.name)
        .collect();
    names.sort();
    names
}

/// Whether the share refused with the status `like` stands for.
fn says(refused: SmbError, like: SmbError) {
    assert_eq!(refused.to_nt_status(), like.to_nt_status(), "{refused:?}");
}

#[tokio::test]
async fn the_namespace_opens_reads_and_lists_like_a_disk() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(
        &m.root,
        &[
            ("/docs/hello.txt", "Hello, world!"),
            ("/docs/bye.txt", "Bye"),
        ],
    );

    // The share root is the VFS root, where every mount is a directory.
    let root = m.open_dir("", OpenIntent::Open).await;
    let info = root.stat().await.expect("the root as told");
    assert!(info.is_directory);
    assert_eq!(info.name, "x-disk");
    assert_eq!(listed(root.as_ref(), None).await, ["drive"]);
    root.close().await.expect("close the root");

    let docs = m.open_dir("drive/docs", OpenIntent::Open).await;
    assert_eq!(listed(docs.as_ref(), None).await, ["bye.txt", "hello.txt"]);
    assert_eq!(listed(docs.as_ref(), Some("h*.txt")).await, ["hello.txt"]);
    assert_eq!(
        listed(docs.as_ref(), Some("*.TXT")).await,
        ["bye.txt", "hello.txt"],
        "a pattern pays no regard to case"
    );
    let info = docs.stat().await.expect("the directory as told");
    assert!(info.is_directory);
    docs.close().await.expect("close the directory");

    let (hello, action) = m
        .open("drive/docs/hello.txt", OpenIntent::Open, false)
        .await;
    assert_eq!(action, OpenAction::Opened);
    assert_eq!(
        hello.read(0, 100).await.expect("read"),
        &b"Hello, world!"[..]
    );
    assert_eq!(
        hello.read(7, 100).await.expect("read from the middle"),
        &b"world!"[..]
    );
    assert_eq!(hello.read(13, 10).await.expect("read at the end"), &b""[..]);
    assert_eq!(
        hello.read(500, 10).await.expect("read past the end"),
        &b""[..]
    );
    let info = hello.stat().await.expect("the file as told");
    assert!(!info.is_directory);
    assert_eq!((info.name.as_str(), info.end_of_file), ("hello.txt", 13));
    assert_ne!(info.file_index, 0, "the file has an id");
    assert!(
        info.last_write_time > 0,
        "the drive told when it was changed"
    );
    hello.close().await.expect("close the file");
}

#[tokio::test]
async fn refusals_are_told_apart_as_clients_expect() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(&m.root, &[("/docs/hello.txt", "Hello, world!")]);
    let open = |intent| opening(intent, false);

    // A missing last name is told from a directory missing on the way.
    says(
        m.refused("drive/gone.txt", open(OpenIntent::Open)).await,
        SmbError::NotFound,
    );
    says(
        m.refused("drive/gone/dir/file.txt", open(OpenIntent::Open))
            .await,
        SmbError::PathNotFound,
    );
    says(
        m.refused("drive/gone/dir", opening(OpenIntent::Create, true))
            .await,
        SmbError::PathNotFound,
    );
    says(
        m.refused("drive/docs", open(OpenIntent::Open)).await,
        SmbError::IsDirectory,
    );
    says(
        m.refused("drive/docs/hello.txt", directory(OpenIntent::Open))
            .await,
        SmbError::NotADirectory,
    );
    says(
        m.refused("drive/docs/hello.txt/inner", open(OpenIntent::Open))
            .await,
        SmbError::NotADirectory,
    );
    says(
        m.refused("drive/docs/hello.txt", opening(OpenIntent::Create, true))
            .await,
        SmbError::Exists,
    );
    says(
        m.refused("drive/docs", directory(OpenIntent::Create)).await,
        SmbError::Exists,
    );
    says(
        m.refused("drive/gone.txt", opening(OpenIntent::Truncate, true))
            .await,
        SmbError::NotFound,
    );

    says(
        m.share.unlink(&smb("")).await.expect_err("the root stays"),
        SmbError::AccessDenied,
    );
    says(
        m.share
            .unlink(&smb("drive/gone.txt"))
            .await
            .expect_err("nothing to delete"),
        SmbError::NotFound,
    );
    says(
        m.share
            .unlink(&smb("drive/docs"))
            .await
            .expect_err("not empty"),
        SmbError::NotEmpty,
    );
    says(
        m.share
            .rename(&smb("drive/gone.txt"), &smb("drive/x.txt"), false)
            .await
            .expect_err("nothing to move"),
        SmbError::NotFound,
    );
    says(
        m.share
            .rename(&smb(""), &smb("drive/x"), false)
            .await
            .expect_err("the root stays"),
        SmbError::AccessDenied,
    );
}

#[tokio::test]
async fn a_file_made_exists_on_the_drive_at_once_and_its_writes_are_staged_until_flushed() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    let (made, action) = m.open("drive/notes.txt", OpenIntent::Create, true).await;
    assert_eq!(action, OpenAction::Created);
    assert_eq!(
        m.held("notes.txt"),
        Some(vec![]),
        "the drive holds the empty file at once"
    );

    made.write(0, b"Hello").await.expect("write");
    made.write(5, b", world!").await.expect("write after");
    assert_eq!(m.held("notes.txt"), Some(vec![]), "nothing went up");
    // Whoever asks the VFS finds what is staged, in length and in content (section 12).
    assert_eq!(
        m.vfs
            .stat(&at("/drive/notes.txt"))
            .await
            .expect("stat")
            .size,
        13
    );
    assert_eq!(m.shown("/drive/notes.txt").await, &b"Hello, world!"[..]);
    let (other, _) = m.open("drive/notes.txt", OpenIntent::Open, false).await;
    assert_eq!(
        other
            .read(0, 100)
            .await
            .expect("read through another handle"),
        &b"Hello, world!"[..]
    );
    // A hole a write leaves reads as zeros, as on a disk.
    made.write(15, b"!").await.expect("write past the end");
    assert_eq!(
        other.read(12, 10).await.expect("read across the hole"),
        &[b'!', 0, 0, b'!'][..]
    );
    other.close().await.expect("close the other handle");

    made.flush().await.expect("flush");
    let content = m.held("notes.txt").expect("on the drive");
    assert_eq!(&content[..13], b"Hello, world!");
    assert_eq!(&content[13..], [0, 0, b'!']);
    made.close().await.expect("close");
}

#[tokio::test]
async fn a_file_left_alone_is_uploaded_without_a_flush() {
    let m = mounted(true, false, SOON, ROOM).await;
    let (made, _) = m.open("drive/saved.txt", OpenIntent::Create, true).await;
    made.write(0, b"written and left alone")
        .await
        .expect("write");
    let whole = |m: &Mounted| m.held("saved.txt") == Some(b"written and left alone".to_vec());
    m.until(whole).await;
    made.close().await.expect("close");
}

#[tokio::test]
async fn overwriting_a_file_empties_it_for_every_handle() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(&m.root, &[("/a.txt", "Hello, world!")]);
    let (writer, _) = m.open("drive/a.txt", OpenIntent::Open, true).await;
    writer
        .write(7, b"THERE!")
        .await
        .expect("write through the first handle");
    assert_eq!(m.shown("/drive/a.txt").await, &b"Hello, THERE!"[..]);

    // Another handle overwrites the file: the drive holds it empty at once, and the handle that
    // was writing goes on writing the emptied file, as it would on a disk.
    let (over, action) = m
        .open("drive/a.txt", OpenIntent::OverwriteOrCreate, true)
        .await;
    assert_eq!(action, OpenAction::Overwritten);
    assert_eq!(m.held("a.txt"), Some(vec![]));
    writer
        .write(0, b"NEW")
        .await
        .expect("write through the first handle again");
    writer.flush().await.expect("flush");
    assert_eq!(m.held("a.txt"), Some(b"NEW".to_vec()));
    writer.close().await.expect("close the first handle");
    over.close().await.expect("close the second handle");
}

#[tokio::test]
async fn deleting_a_file_does_not_bring_it_back() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(&m.root, &[("/gone.txt", "old")]);
    let (writer, _) = m.open("drive/gone.txt", OpenIntent::Open, true).await;
    writer.write(0, b"edited").await.expect("write");
    m.share
        .unlink(&smb("drive/gone.txt"))
        .await
        .expect("unlink");
    assert!(!m.exists("gone.txt"));
    // The handle still open flushes and closes without a word, and uploads nothing.
    writer.flush().await.expect("flushing a deleted file");
    writer.close().await.expect("closing it");
    assert!(
        !m.exists("gone.txt"),
        "the edit did not bring the file back"
    );

    // A file that was written and never flushed is on the VFS as what is staged for it; it is
    // deleted all the same.
    let (made, _) = m.open("drive/new.txt", OpenIntent::Create, true).await;
    made.write(0, b"half written").await.expect("write");
    m.share.unlink(&smb("drive/new.txt")).await.expect("unlink");
    made.close().await.expect("close");
    assert!(!m.exists("new.txt"));
    assert_eq!(m.staging.staged_size(&at("/drive/new.txt")), None);
}

#[tokio::test]
async fn renaming_uploads_what_is_staged_and_what_is_open_follows() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    let (made, action) = m
        .share
        .open(&smb("drive/box"), directory(OpenIntent::Create))
        .await
        .expect("a directory");
    assert_eq!(action, OpenAction::Created);
    made.close().await.expect("close");
    let box_dir = m.open_dir("drive/box", OpenIntent::Open).await;

    let (writer, _) = m.open("drive/box/a.txt", OpenIntent::Create, true).await;
    writer.write(0, b"saved").await.expect("write");
    m.share
        .rename(&smb("drive/box/a.txt"), &smb("drive/box/b.txt"), false)
        .await
        .expect("rename");
    assert_eq!(
        m.held("box/b.txt"),
        Some(b"saved".to_vec()),
        "what was staged went up first"
    );
    assert!(!m.exists("box/a.txt"));
    // The handle is at the new name: what is written through it lands there.
    assert_eq!(writer.stat().await.expect("stat").name, "b.txt");
    writer.write(5, b"!").await.expect("write after the rename");
    writer.flush().await.expect("flush");
    assert_eq!(m.held("box/b.txt"), Some(b"saved!".to_vec()));
    assert!(!m.exists("box/a.txt"));
    writer.close().await.expect("close the file");

    // A directory that is renamed takes the handles open on it along.
    m.share
        .rename(&smb("drive/box"), &smb("drive/crate"), false)
        .await
        .expect("rename the directory");
    assert_eq!(listed(box_dir.as_ref(), None).await, ["b.txt"]);
    box_dir.close().await.expect("close the directory");
    assert_eq!(m.held("crate/b.txt"), Some(b"saved!".to_vec()));
}

#[tokio::test]
async fn renaming_follows_the_rules_of_a_share() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(
        &m.root,
        &[("/from.txt", "from"), ("/to.txt", "to"), ("/one/kept", "x")],
    );
    std::fs::create_dir(m.root.join("two")).expect("an empty directory");

    says(
        m.rename("drive/from.txt", "drive/to.txt", false)
            .await
            .expect_err("taken"),
        SmbError::Exists,
    );
    // A directory is never replaced, not by a file and not with `replace` asked for.
    says(
        m.rename("drive/from.txt", "drive/one", true)
            .await
            .expect_err("a directory"),
        SmbError::AccessDenied,
    );
    says(
        m.rename("drive/one", "drive/two", true)
            .await
            .expect_err("a directory"),
        SmbError::AccessDenied,
    );
    m.rename("drive/from.txt", "drive/from.txt", false)
        .await
        .expect("a name onto itself is nothing to do");

    m.rename("drive/from.txt", "drive/to.txt", true)
        .await
        .expect("replace");
    assert_eq!(m.held("to.txt"), Some(b"from".to_vec()));
    assert!(!m.exists("from.txt"));
}

#[tokio::test]
async fn finder_metadata_is_answered_here_and_never_reaches_the_drive() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(
        &m.root,
        &[
            ("/docs/hello.txt", "Hello"),
            ("/docs/._left.txt", "left behind"),
        ],
    );
    let docs = m.open_dir("drive/docs", OpenIntent::Open).await;
    assert_eq!(
        listed(docs.as_ref(), None).await,
        ["hello.txt"],
        "a metadata file is not listed"
    );
    docs.close().await.expect("close the directory");

    // What Finder writes into one is taken and dropped.
    let (made, action) = m
        .open("drive/docs/._hello.txt", OpenIntent::Create, true)
        .await;
    assert_eq!(action, OpenAction::Created);
    made.write(0, b"Finder's notes").await.expect("write");
    made.flush().await.expect("flush");
    assert_eq!(made.read(0, 100).await.expect("read"), &b""[..]);
    made.close().await.expect("close");
    assert!(
        !m.exists("docs/._hello.txt"),
        "nothing was written to the drive"
    );

    // Deleting or renaming one changes nothing on the drive either.
    m.share
        .unlink(&smb("drive/docs/._left.txt"))
        .await
        .expect("unlink");
    assert_eq!(
        m.held("docs/._left.txt"),
        Some(b"left behind".to_vec()),
        "the drive was not asked"
    );
    m.share
        .rename(
            &smb("drive/docs/._left.txt"),
            &smb("drive/docs/._right.txt"),
            false,
        )
        .await
        .expect("rename");
    assert!(m.exists("docs/._left.txt"));
    assert!(!m.exists("docs/._right.txt"));
    std::fs::write(m.root.join("docs/.DS_Store"), "finder state").expect("a file");
    let (state, _) = m
        .open("drive/docs/.DS_Store", OpenIntent::Open, false)
        .await;
    assert_eq!(state.read(0, 100).await.expect("read"), &b""[..]);
    state.close().await.expect("close");
}

#[tokio::test]
async fn a_share_or_a_drive_that_takes_no_change_refuses_it_before_anything_is_written() {
    let read_only = mounted(true, true, PATIENT, ROOM).await;
    assert!(read_only.share.capabilities().is_read_only);
    assert!(!read_only.share.capabilities().named_streams);
    assert!(!read_only.share.capabilities().extended_attributes);

    // A drive that cannot be changed at all says so at the open, not after a file is written.
    let m = mounted(false, false, PATIENT, ROOM).await;
    seed(&m.root, &[("/a.txt", "old")]);
    assert!(!m.share.capabilities().is_read_only);
    says(
        m.refused("drive/a.txt", opening(OpenIntent::Open, true))
            .await,
        SmbError::AccessDenied,
    );
    says(
        m.refused("drive/new.txt", opening(OpenIntent::Create, true))
            .await,
        SmbError::AccessDenied,
    );
    says(
        m.refused("drive/box", directory(OpenIntent::Create)).await,
        SmbError::AccessDenied,
    );
    says(
        m.refused("drive/a.txt", opening(OpenIntent::OverwriteOrCreate, false))
            .await,
        SmbError::AccessDenied,
    );
    // Reading is all the drive lets, and the share lets it.
    let (reader, _) = m.open("drive/a.txt", OpenIntent::Open, false).await;
    assert_eq!(reader.read(0, 100).await.expect("read"), &b"old"[..]);
    reader.close().await.expect("close");
}

#[tokio::test]
async fn times_and_attributes_are_taken_and_dropped() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(&m.root, &[("/a.txt", "old")]);
    let (handle, _) = m.open("drive/a.txt", OpenIntent::Open, false).await;
    let before = handle.stat().await.expect("stat");
    assert!(
        before.last_write_time > 0,
        "the drive told when the file changed"
    );
    assert_eq!(before.change_time, before.last_write_time);
    handle
        .set_times(FileTimes {
            last_write_time: Some(132_000_000_000_000_000),
            ..FileTimes::default()
        })
        .await
        .expect("setting times is taken");
    handle
        .set_attributes(0x1)
        .await
        .expect("setting attributes is taken");
    let after = handle.stat().await.expect("stat again");
    // The last write time is kept now: the drive declares the capability and takes it
    // (section 13). Attributes are still accepted and dropped.
    assert_eq!(
        (after.last_write_time, after.read_only),
        (132_000_000_000_000_000, before.read_only),
        "the time lands on the drive, the attributes do not"
    );
    handle.close().await.expect("close");
}

#[tokio::test]
async fn a_write_through_the_vfs_replaces_what_the_share_staged_for_good() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(&m.root, &[("/a.txt", "old")]);
    let (writer, _) = m.open("drive/a.txt", OpenIntent::Open, true).await;
    writer.write(0, b"stale edit").await.expect("write");
    // Another gateway replaces the file.
    m.vfs
        .write(&at("/drive/a.txt"), Bytes::from_static(b"from the web"))
        .await
        .expect("write through the VFS");
    assert_eq!(m.shown("/drive/a.txt").await, &b"from the web"[..]);

    // The handle still open flushes and closes, and its edit lands nowhere.
    writer.flush().await.expect("flush");
    writer.close().await.expect("close");
    assert_eq!(
        m.held("a.txt"),
        Some(b"from the web".to_vec()),
        "the staged edit did not land over it"
    );
}

#[tokio::test]
async fn a_file_opened_to_go_on_close_is_not_uploaded_and_then_goes() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    let (doomed, _) = m
        .share
        .open(
            &smb("drive/tmp.txt"),
            OpenOptions {
                intent: OpenIntent::Create,
                write: true,
                delete_on_close: true,
                ..OpenOptions::default()
            },
        )
        .await
        .expect("open");
    doomed
        .write(0, b"written on the way out")
        .await
        .expect("write");
    // The server closes the handle of the last open, then deletes the file.
    doomed.close().await.expect("close");
    assert_eq!(
        m.held("tmp.txt"),
        Some(vec![]),
        "what was staged for it was not worth uploading"
    );
    m.share.unlink(&smb("drive/tmp.txt")).await.expect("unlink");
    assert!(!m.exists("tmp.txt"));
}

#[tokio::test]
async fn truncating_cuts_and_extends_without_fetching_what_it_need_not() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    seed(
        &m.root,
        &[("/a.txt", "Hello, world!"), ("/b.txt", "Hello, world!")],
    );

    // Cutting to nothing writes an empty object, as no staged copy has to be cut.
    let (a, _) = m.open("drive/a.txt", OpenIntent::Open, true).await;
    a.truncate(0).await.expect("cut to nothing");
    assert_eq!(m.held("a.txt"), Some(vec![]));
    assert_eq!(
        m.staging.staged_size(&at("/drive/a.txt")),
        None,
        "nothing was fetched"
    );
    a.close().await.expect("close");

    // Any other length works on the staged copy, which goes up when it is flushed.
    let (b, _) = m.open("drive/b.txt", OpenIntent::Open, true).await;
    b.truncate(5).await.expect("cut");
    assert_eq!(m.shown("/drive/b.txt").await, &b"Hello"[..]);
    assert_eq!(
        m.held("b.txt"),
        Some(b"Hello, world!".to_vec()),
        "not before a flush"
    );
    b.truncate(7).await.expect("extend");
    assert_eq!(m.shown("/drive/b.txt").await, &b"Hello\0\0"[..]);
    b.flush().await.expect("flush");
    assert_eq!(m.held("b.txt"), Some(b"Hello\0\0".to_vec()));
    b.close().await.expect("close");
}

#[tokio::test]
async fn a_full_staging_area_is_a_full_disk_to_the_client() {
    let m = mounted(true, false, PATIENT, 16).await;
    let (made, _) = m.open("drive/big.txt", OpenIntent::Create, true).await;
    made.write(0, b"0123456789abcdef")
        .await
        .expect("write within the room");
    let refused = made
        .write(16, b"!")
        .await
        .expect_err("no room for one more byte");
    says(refused, SmbError::DiskFull);
}

#[test]
fn search_patterns_follow_the_rules_of_smb() {
    assert!(matches(None, "anything"));
    assert!(matches(Some("*"), "anything.txt"));
    assert!(matches(Some("*.txt"), "notes.txt"));
    assert!(
        matches(Some("*.TXT"), "notes.txt"),
        "without regard to case"
    );
    assert!(!matches(Some("*.txt"), "notes.csv"));
    assert!(matches(Some("n?tes.txt"), "notes.txt"));
    assert!(!matches(Some("n?tes.txt"), "notess.txt"));
    assert!(matches(Some("<.txt"), "notes.txt"), "the DOS star");
    assert!(
        !matches(Some("\"txt"), "notes.txt"),
        "the DOS dot stops at a dot"
    );
    assert!(!matches(Some("h*"), "notes.txt"));
    assert!(!is_noise("notes.txt") && !is_noise("..dots") && !is_noise("album._notes"));
    assert!(is_noise(".DS_Store") && is_noise("._photo.jpg"));
}

#[test]
fn times_and_file_ids_are_told_as_smb_wants_them() {
    assert_eq!(filetime(None), None, "a drive that told no time");
    assert_eq!(
        filetime(Some(0)),
        Some(116_444_736_000_000_000),
        "the epoch"
    );
    assert_eq!(filetime(Some(1_000)), Some(116_444_736_010_000_000));
    assert_eq!(filetime(Some(1)), Some(116_444_736_000_010_000));
    assert_eq!(filetime(Some(-1)), None, "before the epoch is told as none");
    assert_eq!(file_index(&at("/")), file_index(&at("/")));
    assert_ne!(file_index(&at("/a")), file_index(&at("/b")));
    assert_ne!(
        file_index(&at("/")) & 1,
        0,
        "never 0, which says there is none"
    );
}

#[test]
fn wildcard_matching_handles_redos_multibyte_and_dos_rules() {
    let evil_pattern = "*a".repeat(25) + "*b";
    let long_name = "a".repeat(200);
    assert!(!matches(Some(&evil_pattern), &long_name));
    assert!(matches(Some("文件?.txt"), "文件1.txt"));
    assert!(!matches(Some("a?.b"), "a.b")); // '?' matches any single char including '.'
    assert!(matches(Some("a?c"), "a.c"));
    assert!(!matches(Some("a>c"), "a.c")); // '>' does not match '.'
    assert!(matches(Some("a>"), "a")); // '>' matches empty at end
    assert!(matches(Some("a>.txt"), "a.txt")); // '>' matches empty before '.'
    assert!(matches(Some("notes\"txt"), "notes.txt")); // '"' matches '.'
    assert!(matches(Some("notes\""), "notes")); // '"' matches empty at end
}

#[tokio::test]
async fn set_times_on_staged_file_survives_close_and_delete_on_close_spares_other_handles() {
    let m = mounted(true, false, PATIENT, ROOM).await;
    let (h1, _) = m.open("drive/shared.txt", OpenIntent::Create, true).await;
    let opts = OpenOptions {
        write: true,
        delete_on_close: true,
        ..OpenOptions::default()
    };
    let (h2, _) = m
        .share
        .open(&smb("drive/shared.txt"), opts)
        .await
        .expect("open second handle");
    h1.write(0, b"keep-my-data").await.expect("write");
    // Closing h2 (delete_on_close) while h1 is open must not destroy h1's staged writes.
    h2.close().await.expect("close h2");
    assert_eq!(m.shown("/drive/shared.txt").await.as_ref(), b"keep-my-data");

    // Setting mtime while staged applies after close uploads the file.
    let target_ms: i64 = 1_700_000_000_000;
    let ticks = (target_ms as u64 / 1000 + 11_644_473_600) * 10_000_000;
    h1.set_times(FileTimes {
        last_write_time: Some(ticks),
        ..FileTimes::default()
    })
    .await
    .expect("set_times");
    h1.close().await.expect("close h1");
    assert_eq!(m.held("shared.txt"), Some(b"keep-my-data".to_vec()));
    let meta = m.vfs.stat(&at("/drive/shared.txt")).await.unwrap();
    assert_eq!(meta.modified_at_ms, Some(target_ms));
}
