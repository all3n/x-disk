//! `VfsService` with a gateway that stages writes: what is staged shows through `stat`, `list`
//! and reads, and a change of the namespace waits for it (`vfs-semantics.md`, section 12).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use x_disk_spec::{EntryKind, ReadRange, ReadRoute, VfsError, VfsResult};

use super::transfer::ContentStubDriver;
use super::*;

/// What the gateway stages for one file.
#[derive(Clone)]
struct Held {
    content: Vec<u8>,
    /// Whether the drive holds this content already.
    on_drive: bool,
    /// Stopped by `seal`: neither shown nor uploaded.
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

/// A gateway that stages writes, doing only what it is told and keeping to the rules: what it
/// holds is what a file is, and what is stopped is neither shown nor uploaded.
struct StagingGateway {
    held: Arc<StdMutex<BTreeMap<String, Held>>>,
    /// The drives, for uploading what it staged.
    vfs: AsyncMutex<Option<Arc<VfsService>>>,
    /// While a test holds one, `seal` waits before it answers.
    gate: AsyncMutex<Option<Arc<Gate>>>,
}

/// Holds every `seal` until the test lets it go.
struct Gate {
    entered: Notify,
    let_go: Notify,
}

impl Gate {
    fn let_go(&self) {
        self.let_go.notify_one();
    }
}

/// What `seal` stopped: given back when dropped, dropped for good when told so.
struct Stopped {
    held: Arc<StdMutex<BTreeMap<String, Held>>>,
    /// Shared flag per sealed entry so `relocate` moving the key does not break unsealing.
    flags: Vec<Arc<std::sync::atomic::AtomicBool>>,
    paths: Vec<String>,
}

impl Sealed for Stopped {
    fn count(&self) -> usize {
        self.paths.len()
    }

    fn keep_out(mut self: Box<Self>) {
        self.held.lock().unwrap().retain(|_, entry| {
            !self
                .flags
                .iter()
                .any(|flag| Arc::ptr_eq(flag, &entry.stopped))
        });
        self.flags.clear();
        self.paths.clear();
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        for flag in &self.flags {
            flag.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

impl StagingGateway {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            held: Arc::new(StdMutex::new(BTreeMap::new())),
            vfs: AsyncMutex::new(None),
            gate: AsyncMutex::new(None),
        })
    }

    /// Shows what it stages through `vfs`.
    async fn attach(self: &Arc<Self>, vfs: &Arc<VfsService>) {
        *self.vfs.lock().await = Some(Arc::clone(vfs));
        vfs.show_staging_of(self);
    }

    fn stage(&self, path: &str, content: &[u8], on_drive: bool) {
        self.held.lock().unwrap().insert(
            path.to_owned(),
            Held {
                content: content.to_vec(),
                on_drive,
                stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
    }

    /// What it stages at `path`, and whether the drive holds it and whether it is stopped.
    fn staged(&self, path: &str) -> Option<(Vec<u8>, bool, bool)> {
        self.held.lock().unwrap().get(path).map(|held| {
            (
                held.content.clone(),
                held.on_drive,
                held.stopped.load(std::sync::atomic::Ordering::SeqCst),
            )
        })
    }

    async fn hold_seals(self: &Arc<Self>) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            let_go: Notify::new(),
        });
        *self.gate.lock().await = Some(Arc::clone(&gate));
        gate
    }

    /// The paths at or below `path`.
    fn within(&self, path: &str) -> Vec<String> {
        let held = self.held.lock().unwrap();
        held.keys()
            .filter(|held| {
                held.as_str() == path
                    || held
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .cloned()
            .collect()
    }
}

#[async_trait]
impl StagedView for StagingGateway {
    fn staged_size(&self, path: &VfsPath) -> Option<u64> {
        self.held
            .lock()
            .unwrap()
            .get(path.as_str())
            .filter(|held| !held.stopped.load(std::sync::atomic::Ordering::SeqCst))
            .map(|held| held.content.len() as u64)
    }

    fn staged_children(&self, dir: &VfsPath) -> Vec<(String, u64)> {
        let inside = format!("{}/", dir.as_str().trim_end_matches('/'));
        self.held
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, held)| {
                !held.stopped.load(std::sync::atomic::Ordering::SeqCst)
                    && path
                        .strip_prefix(&inside)
                        .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
            })
            .map(|(path, held)| {
                (
                    path.rsplit('/').next().unwrap_or_default().to_owned(),
                    held.content.len() as u64,
                )
            })
            .collect()
    }

    async fn read_staged(
        &self,
        path: &VfsPath,
        offset: u64,
        size: u64,
    ) -> Option<VfsResult<Bytes>> {
        let held = self
            .held
            .lock()
            .unwrap()
            .get(path.as_str())
            .filter(|held| !held.stopped.load(std::sync::atomic::Ordering::SeqCst))
            .map(|held| held.content.clone())?;
        let start = (offset as usize).min(held.len());
        let end = start.saturating_add(size as usize).min(held.len());
        Some(Ok(Bytes::copy_from_slice(&held[start..end])))
    }

    async fn settle(&self, path: &VfsPath) -> VfsResult<()> {
        let vfs = self
            .vfs
            .lock()
            .await
            .clone()
            .expect("the gateway is attached to the drives");
        let staged: Vec<(String, Vec<u8>)> = self
            .within(path.as_str())
            .into_iter()
            .map(|staged| (staged.clone(), self.staged(&staged).unwrap().0))
            .collect();
        for (staged_path, content) in staged {
            vfs.write_back(
                &at(&staged_path),
                Box::pin(futures::stream::once(
                    async move { Ok(Bytes::from(content)) },
                )),
                None,
            )
            .await?;
            self.held
                .lock()
                .unwrap()
                .get_mut(&staged_path)
                .unwrap()
                .on_drive = true;
        }
        Ok(())
    }

    async fn seal(&self, path: &VfsPath) -> Box<dyn Sealed> {
        let paths = self.within(path.as_str());
        let flags = {
            let held = self.held.lock().unwrap();
            paths
                .iter()
                .map(|stopped| {
                    let flag = Arc::clone(&held.get(stopped).unwrap().stopped);
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    flag
                })
                .collect()
        };
        // Made before anything is waited for: a caller cancelled meanwhile gives it all back.
        let stopped: Box<dyn Sealed> = Box::new(Stopped {
            held: Arc::clone(&self.held),
            flags,
            paths,
        });
        let gate = self.gate.lock().await.clone();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.let_go.notified().await;
        }
        stopped
    }

    async fn relocate(&self, from: &VfsPath, to: &VfsPath) {
        let moved: Vec<(String, String)> = self
            .within(from.as_str())
            .into_iter()
            .map(|before| {
                let after = format!(
                    "{}{}",
                    to.as_str(),
                    before.strip_prefix(from.as_str()).unwrap_or_default()
                );
                (before, after)
            })
            .collect();
        let mut held = self.held.lock().unwrap();
        for (before, after) in moved {
            if let Some(what) = held.remove(&before) {
                held.insert(after, what);
            }
        }
    }
}

/// A drive with a file and a directory holding one, and a gateway that stages writes for it.
async fn drives(
    writable: bool,
    direct_links: bool,
) -> (Arc<VfsService>, Arc<ContentStubDriver>, Arc<StagingGateway>) {
    let drive = ContentStubDriver::configured(true, writable, direct_links);
    drive.mkdir(&at("/dir")).await.unwrap();
    drive
        .write(&at("/a.txt"), Bytes::from_static(b"old"))
        .await
        .unwrap();
    drive
        .write(&at("/dir/x.txt"), Bytes::from_static(b"inside"))
        .await
        .unwrap();
    let vfs = Arc::new(VfsService::new());
    vfs.mount(at("/drive"), drive.clone()).unwrap();
    let gateway = StagingGateway::new();
    gateway.attach(&vfs).await;
    (vfs, drive, gateway)
}

fn at(path: &str) -> VfsPath {
    VfsPath::parse(path).unwrap()
}

async fn read(vfs: &VfsService, path: &str, range: ReadRange) -> VfsResult<Bytes> {
    vfs.read_range(&at(path), range).await
}

#[tokio::test]
async fn what_a_gateway_stages_is_what_every_reader_sees() {
    let (vfs, _drive, gateway) = drives(true, true).await;
    // Known from the drive, and cached, before anything is staged.
    assert_eq!(vfs.stat(&at("/drive/a.txt")).await.unwrap().size, 3);

    gateway.stage("/drive/a.txt", b"brand new", false);
    gateway.stage("/drive/dir/new.txt", b"fresh", false);

    // The length is what is staged, cached or not, and a file not on the drive yet is listed.
    let staged = vfs.stat(&at("/drive/a.txt")).await.unwrap();
    assert_eq!((staged.kind, staged.size), (EntryKind::File, 9));
    let listed = vfs.list(&at("/drive/dir")).await.unwrap();
    let mut names: Vec<(&str, u64)> = listed
        .iter()
        .map(|meta| (meta.name.as_str(), meta.size))
        .collect();
    names.sort();
    assert_eq!(names, [("new.txt", 5), ("x.txt", 6)]);
    let listed = vfs.list(&at("/drive")).await.unwrap();
    assert_eq!(
        listed
            .iter()
            .find(|meta| meta.name == "a.txt")
            .unwrap()
            .size,
        9
    );

    // Reads give what is staged, within the bounds of any other file.
    assert_eq!(
        read(&vfs, "/drive/a.txt", ReadRange::full()).await.unwrap(),
        &b"brand new"[..]
    );
    assert_eq!(
        read(&vfs, "/drive/a.txt", ReadRange::slice(6, 10))
            .await
            .unwrap(),
        &b"new"[..]
    );
    assert_eq!(
        read(&vfs, "/drive/a.txt", ReadRange::slice(10, 1)).await,
        Err(VfsError::InvalidRange {
            offset: 10,
            size: 9
        })
    );
    assert_eq!(
        read(&vfs, "/drive/dir/new.txt", ReadRange::full())
            .await
            .unwrap(),
        &b"fresh"[..]
    );

    // A direct link would give what the drive holds: the read stays behind the gateway.
    assert_eq!(
        vfs.resolve_read_route(&at("/drive/a.txt"), true)
            .await
            .unwrap(),
        ReadRoute::ProxyStream
    );
    assert!(matches!(
        vfs.resolve_read_route(&at("/drive/dir/x.txt"), true)
            .await
            .unwrap(),
        ReadRoute::DirectUrl { .. }
    ));
}

#[tokio::test]
async fn a_file_that_exists_only_as_staged_content_can_be_deleted() {
    let (vfs, drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/dir/new.txt", b"half written", false);

    vfs.delete(&at("/drive/dir/new.txt")).await.unwrap();
    assert_eq!(
        drive.content_of("/dir/new.txt"),
        None,
        "never reached the drive"
    );
    assert_eq!(
        gateway.staged("/drive/dir/new.txt"),
        None,
        "dropped for good"
    );
    assert!(matches!(
        vfs.stat(&at("/drive/dir/new.txt")).await,
        Err(VfsError::NotFound(_))
    ));
    // What was on the drive all along goes the usual way.
    assert_eq!(vfs.list(&at("/drive/dir")).await.unwrap().len(), 1);
    assert_eq!(drive.content_of("/dir/x.txt").unwrap(), &b"inside"[..]);
}

#[tokio::test]
async fn deleting_waits_until_the_gateway_has_stopped_what_it_staged() {
    let (vfs, drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/a.txt", b"edited", false);
    let gate = gateway.hold_seals().await;

    let deleting = {
        let vfs = Arc::clone(&vfs);
        tokio::spawn(async move { vfs.delete(&at("/drive/a.txt")).await })
    };
    gate.entered.notified().await;
    assert!(
        drive.content_of("/a.txt").is_some(),
        "deleted before the gateway let go"
    );
    assert_eq!(
        vfs.stat(&at("/drive/a.txt")).await.unwrap().size,
        3,
        "hidden while it is stopped"
    );
    gate.let_go();
    deleting.await.unwrap().unwrap();

    assert_eq!(drive.content_of("/a.txt"), None);
    assert_eq!(gateway.staged("/drive/a.txt"), None);
}

#[tokio::test]
async fn a_delete_cancelled_while_it_waits_gives_the_staged_content_back() {
    let (vfs, drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/a.txt", b"edited", false);
    let gate = gateway.hold_seals().await;
    let deleting = {
        let vfs = Arc::clone(&vfs);
        tokio::spawn(async move { vfs.delete(&at("/drive/a.txt")).await })
    };
    gate.entered.notified().await;
    deleting.abort();
    assert!(deleting.await.unwrap_err().is_cancelled());

    assert!(!gateway.staged("/drive/a.txt").unwrap().2, "still stopped");
    assert_eq!(vfs.stat(&at("/drive/a.txt")).await.unwrap().size, 6);
    assert!(drive.content_of("/a.txt").is_some());
    gate.let_go();
    vfs.delete(&at("/drive/a.txt")).await.unwrap();
    assert_eq!(drive.content_of("/a.txt"), None);
}

#[tokio::test]
async fn a_refused_delete_leaves_what_is_staged_as_it_was() {
    // A drive that takes no change refuses before anything goes.
    let (vfs, drive, gateway) = drives(false, false).await;
    gateway.stage("/drive/a.txt", b"edited", false);

    assert_eq!(
        vfs.delete(&at("/drive/a.txt")).await,
        Err(VfsError::PermissionDenied("/drive/a.txt".to_string()))
    );
    assert!(!gateway.staged("/drive/a.txt").unwrap().2);
    assert!(drive.content_of("/a.txt").is_some());
}

#[tokio::test]
async fn renaming_uploads_what_is_staged_at_the_source_then_takes_it_along() {
    let (vfs, drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/dir/x.txt", b"saved by an editor", false);
    gateway.stage("/drive/dir/old.txt", b"stale", false);

    vfs.rename(&at("/drive/dir/x.txt"), &at("/drive/dir/old.txt"))
        .await
        .unwrap();
    // The drive was given the edits first: what moved is the final result, under the new name.
    assert_eq!(
        drive.content_of("/dir/old.txt").unwrap(),
        &b"saved by an editor"[..]
    );
    assert_eq!(drive.content_of("/dir/x.txt"), None);
    // What is staged at the source follows; what was staged at the target is gone for good.
    assert_eq!(
        gateway.staged("/drive/dir/old.txt").unwrap(),
        (b"saved by an editor".to_vec(), true, false)
    );
    assert_eq!(gateway.staged("/drive/dir/x.txt"), None);
}

#[tokio::test]
async fn a_refused_rename_gives_back_what_it_stopped() {
    let (vfs, drive, gateway) = drives(true, false).await;
    // A second drive that takes no change: the move gets as far as copying onto it.
    let refusing = ContentStubDriver::configured(false, false, false);
    refusing
        .write(&at("/x.txt"), Bytes::from_static(b"there"))
        .await
        .unwrap();
    vfs.mount(at("/ro"), refusing.clone()).unwrap();
    gateway.stage("/drive/a.txt", b"edited", false);
    gateway.stage("/ro/x.txt", b"stale", false);

    let refused = vfs.rename(&at("/drive/a.txt"), &at("/ro/x.txt")).await;
    assert_eq!(
        refused,
        Err(VfsError::PermissionDenied("/ro/x.txt".to_string()))
    );
    // Both what was stopped at the source and what was replaced at the target are as they were.
    assert!(!gateway.staged("/drive/a.txt").unwrap().2);
    assert!(!gateway.staged("/ro/x.txt").unwrap().2);
    assert_eq!(drive.content_of("/a.txt").unwrap(), &b"edited"[..]);
    assert_eq!(refusing.content_of("/x.txt").unwrap(), &b"there"[..]);
}

#[tokio::test]
async fn copying_uploads_the_source_and_drops_what_was_staged_at_the_target() {
    let (vfs, drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/a.txt", b"edited", false);
    gateway.stage("/drive/dir/x.txt", b"stale", false);

    vfs.copy(&at("/drive/a.txt"), &at("/drive/dir/x.txt"))
        .await
        .unwrap();
    assert_eq!(drive.content_of("/a.txt").unwrap(), &b"edited"[..]);
    assert_eq!(drive.content_of("/dir/x.txt").unwrap(), &b"edited"[..]);
    assert!(gateway.staged("/drive/a.txt").unwrap().1, "uploaded first");
    assert_eq!(
        gateway.staged("/drive/dir/x.txt"),
        None,
        "replaced for good"
    );
}

#[tokio::test]
async fn a_write_through_drops_what_a_gateway_staged_but_an_upload_of_it_does_not() {
    let (vfs, drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/a.txt", b"stale edit", false);

    // The upload of what the gateway itself staged leaves it staged.
    gateway.settle(&at("/drive/a.txt")).await.unwrap();
    assert_eq!(drive.content_of("/a.txt").unwrap(), &b"stale edit"[..]);
    assert_eq!(
        gateway.staged("/drive/a.txt").unwrap(),
        (b"stale edit".to_vec(), true, false)
    );

    // A write through replaces the file: what was staged must not come back over it.
    vfs.write(&at("/drive/a.txt"), Bytes::from_static(b"put"))
        .await
        .unwrap();
    assert_eq!(drive.content_of("/a.txt").unwrap(), &b"put"[..]);
    assert_eq!(gateway.staged("/drive/a.txt"), None);
    assert_eq!(vfs.stat(&at("/drive/a.txt")).await.unwrap().size, 3);
    gateway.settle(&at("/drive")).await.unwrap();
    assert_eq!(drive.content_of("/a.txt").unwrap(), &b"put"[..]);
}

#[tokio::test]
async fn a_gateway_that_is_gone_shows_nothing_any_more() {
    let (vfs, _drive, gateway) = drives(true, false).await;
    gateway.stage("/drive/a.txt", b"edited", false);
    assert_eq!(vfs.stat(&at("/drive/a.txt")).await.unwrap().size, 6);

    drop(gateway);
    assert_eq!(vfs.stat(&at("/drive/a.txt")).await.unwrap().size, 3);
}
