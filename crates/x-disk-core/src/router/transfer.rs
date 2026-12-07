//! `VfsService::copy`, `rename` and `write_stream`: the backend fast path, the bounded
//! gateway fallback and the targets both refuse.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{stream, StreamExt};
use tokio::sync::RwLock;
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsError, VfsResult,
};

use super::*;

#[derive(Clone)]
enum StubContent {
    Dir,
    File(Bytes),
}

/// Files with content, whose "backend" can copy and rename when `backend_transfers` is set,
/// and which records every ranged read it serves.
pub(super) struct ContentStubDriver {
    nodes: RwLock<BTreeMap<String, StubContent>>,
    backend_transfers: bool,
    /// Whether changes are accepted at all.
    writable: bool,
    /// Whether every file also answers with a direct link.
    direct_links: bool,
    reads: StdMutex<Vec<(u64, Option<u64>)>>,
    backend_copies: AtomicUsize,
    backend_renames: AtomicUsize,
}

impl ContentStubDriver {
    fn new(backend_transfers: bool) -> Arc<Self> {
        Self::configured(backend_transfers, true, false)
    }

    /// A drive that takes changes or not, and that hands out direct links or not.
    pub(super) fn configured(
        backend_transfers: bool,
        writable: bool,
        direct_links: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            nodes: RwLock::new(BTreeMap::from([("/".to_string(), StubContent::Dir)])),
            backend_transfers,
            writable,
            direct_links,
            reads: StdMutex::new(Vec::new()),
            backend_copies: AtomicUsize::new(0),
            backend_renames: AtomicUsize::new(0),
        })
    }

    fn reads(&self) -> Vec<(u64, Option<u64>)> {
        self.reads.lock().unwrap().clone()
    }

    /// `(server-side copies, server-side renames)` the stub was asked for.
    fn backend_calls(&self) -> (usize, usize) {
        (
            self.backend_copies.load(Ordering::SeqCst),
            self.backend_renames.load(Ordering::SeqCst),
        )
    }

    pub(super) fn content_of(self: &Arc<Self>, path: &str) -> Option<Bytes> {
        match self.nodes.try_read().ok()?.get(path)? {
            StubContent::Dir => None,
            StubContent::File(data) => Some(data.clone()),
        }
    }

    /// Every path the stub holds, in key order.
    fn paths(&self) -> Vec<String> {
        self.nodes
            .try_read()
            .map(|nodes| nodes.keys().cloned().collect())
            .unwrap_or_default()
    }
}

fn content_meta(path: &str, content: &StubContent) -> EntryMeta {
    let (kind, size) = match content {
        StubContent::Dir => (EntryKind::Directory, 0),
        StubContent::File(data) => (EntryKind::File, data.len() as u64),
    };
    EntryMeta {
        path: path.to_string(),
        name: VfsPath::parse(path)
            .unwrap()
            .file_name()
            .unwrap_or("/")
            .to_string(),
        kind,
        size,
        etag: None,
        mime_type: None,
        modified_at_ms: None,
    }
}

#[async_trait]
impl StorageDriver for ContentStubDriver {
    fn driver_id(&self) -> &str {
        "content-stub"
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::Memory
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_direct_link: self.direct_links,
            supports_write: self.writable,
            supports_range_read: true,
            case_insensitive: false,
            supports_set_mtime: false,
        }
    }

    async fn direct_link(&self, path: &VfsPath) -> VfsResult<Option<String>> {
        Ok(self
            .direct_links
            .then(|| format!("https://cdn.example.com{path}")))
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let nodes = self.nodes.read().await;
        nodes
            .get(path.as_str())
            .map(|node| content_meta(path.as_str(), node))
            .ok_or_else(|| VfsError::NotFound(path.to_string()))
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        let nodes = self.nodes.read().await;
        if !matches!(nodes.get(path.as_str()), Some(StubContent::Dir)) {
            return Err(VfsError::NotFound(path.to_string()));
        }
        let prefix = if path.is_root() {
            "/".to_string()
        } else {
            format!("{}/", path.as_str())
        };
        Ok(nodes
            .iter()
            .filter(|(node_path, _)| {
                node_path.as_str() != path.as_str()
                    && node_path.starts_with(&prefix)
                    && !node_path[prefix.len()..].contains('/')
            })
            .map(|(node_path, node)| content_meta(node_path, node))
            .collect())
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        self.reads
            .lock()
            .unwrap()
            .push((range.offset, range.length));
        let nodes = self.nodes.read().await;
        match nodes.get(path.as_str()) {
            Some(StubContent::File(data)) => {
                let start = range.offset as usize;
                let end = match range.length {
                    Some(len) => start.saturating_add(len as usize).min(data.len()),
                    None => data.len(),
                };
                Ok(data.slice(start..end))
            }
            Some(StubContent::Dir) => Err(VfsError::IsADirectory(path.to_string())),
            None => Err(VfsError::NotFound(path.to_string())),
        }
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        let meta = content_meta(path.as_str(), &StubContent::File(data.clone()));
        self.nodes
            .write()
            .await
            .insert(path.as_str().to_string(), StubContent::File(data));
        Ok(meta)
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        let mut nodes = self.nodes.write().await;
        if nodes.contains_key(path.as_str()) {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        nodes.insert(path.as_str().to_string(), StubContent::Dir);
        Ok(content_meta(path.as_str(), &StubContent::Dir))
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        let mut nodes = self.nodes.write().await;
        if !nodes.contains_key(path.as_str()) {
            return Err(VfsError::NotFound(path.to_string()));
        }
        let prefix = format!("{}/", path.as_str());
        nodes.retain(|node_path, _| node_path != path.as_str() && !node_path.starts_with(&prefix));
        Ok(())
    }

    async fn copy(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if !self.backend_transfers {
            return Err(VfsError::Unsupported(String::new()));
        }
        let nodes = self.nodes.read().await;
        match nodes.get(from.as_str()) {
            Some(StubContent::File(data)) => {
                let data = data.clone();
                drop(nodes);
                self.backend_copies.fetch_add(1, Ordering::SeqCst);
                self.write(to, data).await
            }
            // Directories are walked by the VFS; the backend moves files only.
            Some(StubContent::Dir) => Err(VfsError::Unsupported(String::new())),
            None => Err(VfsError::NotFound(from.to_string())),
        }
    }

    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        if !self.backend_transfers {
            return Err(VfsError::Unsupported(String::new()));
        }
        let mut nodes = self.nodes.write().await;
        if !nodes.contains_key(from.as_str()) {
            return Err(VfsError::NotFound(from.to_string()));
        }
        let prefix = format!("{}/", from.as_str());
        let moved: Vec<(String, StubContent)> = nodes
            .iter()
            .filter(|(node_path, _)| {
                node_path.as_str() == from.as_str() || node_path.starts_with(&prefix)
            })
            .map(|(node_path, node)| (node_path.clone(), node.clone()))
            .collect();
        for (node_path, _) in &moved {
            nodes.remove(node_path);
        }
        for (node_path, node) in moved {
            let rest = node_path.strip_prefix(from.as_str()).unwrap_or_default();
            nodes.insert(format!("{}{}", to.as_str(), rest), node);
        }
        drop(nodes);
        self.backend_renames.fetch_add(1, Ordering::SeqCst);
        self.stat(to).await
    }
}

fn two_mounts(a: Arc<ContentStubDriver>, b: Arc<ContentStubDriver>) -> VfsService {
    let vfs = VfsService::new();
    vfs.mount(VfsPath::parse("/a").unwrap(), a).unwrap();
    vfs.mount(VfsPath::parse("/b").unwrap(), b).unwrap();
    vfs
}

fn at(path: &str) -> VfsPath {
    VfsPath::parse(path).unwrap()
}

fn pattern(len: usize) -> Bytes {
    Bytes::from((0..len).map(|i| (i % 251) as u8).collect::<Vec<u8>>())
}

fn names(entries: &[EntryMeta]) -> Vec<&str> {
    entries.iter().map(|entry| entry.name.as_str()).collect()
}

async fn seed_tree(driver: &ContentStubDriver) {
    for dir in ["/dir", "/dir/sub", "/dir/empty"] {
        driver.mkdir(&at(dir)).await.unwrap();
    }
    driver
        .write(&at("/dir/a.txt"), Bytes::from_static(b"alpha"))
        .await
        .unwrap();
    driver
        .write(&at("/dir/sub/inner.txt"), Bytes::from_static(b"inner"))
        .await
        .unwrap();
}

#[tokio::test]
async fn cross_driver_copy_streams_a_file_in_gateway_chunks() {
    const SIZE: usize = 20 * 1024 * 1024;
    let a = ContentStubDriver::new(false);
    let b = ContentStubDriver::new(false);
    let vfs = two_mounts(Arc::clone(&a), Arc::clone(&b));
    let content = pattern(SIZE);
    a.write(&at("/big.bin"), content.clone()).await.unwrap();

    let meta = vfs
        .copy(&at("/a/big.bin"), &at("/b/copy.bin"))
        .await
        .unwrap();
    assert_eq!(
        (meta.path.as_str(), meta.size),
        ("/b/copy.bin", SIZE as u64)
    );
    assert_eq!(b.content_of("/copy.bin").as_deref(), Some(content.as_ref()));
    assert_eq!(
        a.content_of("/big.bin").as_deref(),
        Some(content.as_ref()),
        "a copy keeps the source"
    );

    // Three bounded reads: never more than a gateway chunk at a time.
    let chunk = GATEWAY_CHUNK;
    assert_eq!(
        a.reads(),
        vec![
            (0, Some(chunk)),
            (chunk, Some(chunk)),
            (2 * chunk, Some(SIZE as u64 - 2 * chunk))
        ]
    );
    assert!(
        b.reads().is_empty(),
        "the destination is written, never read"
    );

    // The caches reflect the transfer right away.
    assert_eq!(names(&vfs.list(&at("/b")).await.unwrap()), vec!["copy.bin"]);
    assert_eq!(
        vfs.stat(&at("/b/copy.bin")).await.unwrap().size,
        SIZE as u64
    );
}

#[tokio::test]
async fn same_driver_transfers_stay_inside_the_backend_when_it_can() {
    let a = ContentStubDriver::new(true);
    let vfs = two_mounts(Arc::clone(&a), ContentStubDriver::new(false));
    seed_tree(&a).await;
    let mut expected = a.paths();
    expected.retain(|path| path.starts_with("/dir"));

    // Renaming a directory is one backend call: nothing is read or written back.
    let meta = vfs.rename(&at("/a/dir"), &at("/a/renamed")).await.unwrap();
    assert_eq!(
        (meta.path.as_str(), meta.kind),
        ("/a/renamed", EntryKind::Directory)
    );
    assert_eq!(a.backend_calls(), (0, 1));
    assert!(a.reads().is_empty());
    assert_eq!(
        a.content_of("/renamed/sub/inner.txt").as_deref(),
        Some(b"inner".as_slice())
    );
    assert!(matches!(
        vfs.stat(&at("/a/dir")).await,
        Err(VfsError::NotFound(_))
    ));
    assert_eq!(names(&vfs.list(&at("/a")).await.unwrap()), vec!["renamed"]);
    assert_eq!(
        a.paths().len(),
        expected.len() + 1,
        "nothing is left behind"
    );
    assert_eq!(a.backend_calls(), (0, 1));

    // Copying a file is one backend copy, and the source stays.
    vfs.copy(&at("/a/renamed/a.txt"), &at("/a/copy.txt"))
        .await
        .unwrap();
    assert_eq!(a.backend_calls(), (1, 1));
    assert!(a.reads().is_empty());
    assert_eq!(
        a.content_of("/copy.txt").as_deref(),
        Some(b"alpha".as_slice())
    );
    assert!(vfs.stat(&at("/a/renamed/a.txt")).await.is_ok());

    // Moving a file is one backend rename: nothing is read, and the source is gone.
    vfs.rename(&at("/a/copy.txt"), &at("/a/moved.txt"))
        .await
        .unwrap();
    assert_eq!(a.backend_calls(), (1, 2));
    assert!(a.reads().is_empty());
    assert_eq!(
        a.content_of("/moved.txt").as_deref(),
        Some(b"alpha".as_slice())
    );
    assert!(matches!(
        vfs.stat(&at("/a/copy.txt")).await,
        Err(VfsError::NotFound(_))
    ));
    assert_eq!(
        names(&vfs.list(&at("/a")).await.unwrap()),
        vec!["moved.txt", "renamed"]
    );

    // A driver that cannot copy streams the same request through the gateway.
    let plain = ContentStubDriver::new(false);
    let vfs = two_mounts(Arc::clone(&plain), ContentStubDriver::new(false));
    seed_tree(&plain).await;
    plain
        .write(&at("/a.txt"), Bytes::from_static(b"alpha"))
        .await
        .unwrap();
    vfs.copy(&at("/a/a.txt"), &at("/a/copy.txt")).await.unwrap();
    assert_eq!(plain.backend_calls(), (0, 0));
    assert_eq!(plain.reads(), vec![(0, Some(5))]);
    assert_eq!(
        plain.content_of("/copy.txt").as_deref(),
        Some(b"alpha".as_slice())
    );
}

#[tokio::test]
async fn gateway_move_recreates_the_tree_then_removes_the_source() {
    let a = ContentStubDriver::new(false);
    let b = ContentStubDriver::new(false);
    let vfs = two_mounts(Arc::clone(&a), Arc::clone(&b));
    seed_tree(&a).await;
    // The destination exists already and keeps what it holds.
    b.mkdir(&at("/dir")).await.unwrap();
    b.write(&at("/dir/keep.txt"), Bytes::from_static(b"keep"))
        .await
        .unwrap();

    vfs.rename(&at("/a/dir"), &at("/b/dir")).await.unwrap();

    assert_eq!(
        names(&vfs.list(&at("/b/dir")).await.unwrap()),
        vec!["a.txt", "empty", "keep.txt", "sub"]
    );
    assert_eq!(
        b.content_of("/dir/sub/inner.txt").as_deref(),
        Some(b"inner".as_slice())
    );
    assert!(
        vfs.list(&at("/b/dir/empty")).await.unwrap().is_empty(),
        "empty collections survive"
    );
    assert!(matches!(
        vfs.stat(&at("/a/dir")).await,
        Err(VfsError::NotFound(_))
    ));
    assert!(
        vfs.list(&at("/a")).await.unwrap().is_empty(),
        "the source tree is gone"
    );
}

#[tokio::test]
async fn transfers_reject_impossible_targets() {
    let a = ContentStubDriver::new(true);
    let b = ContentStubDriver::new(true);
    let vfs = two_mounts(Arc::clone(&a), Arc::clone(&b));
    a.write(&at("/a.txt"), Bytes::from_static(b"alpha"))
        .await
        .unwrap();
    a.mkdir(&at("/d")).await.unwrap();
    let before = a.paths();

    for (outcome, expected) in [
        (
            vfs.copy(&at("/a/missing"), &at("/a/x")).await,
            "missing source",
        ),
        (
            vfs.copy(&at("/a/a.txt"), &at("/a/nowhere/x")).await,
            "missing destination parent",
        ),
        (
            vfs.rename(&at("/a/d"), &at("/a/d/inside")).await,
            "destination inside the source",
        ),
        (vfs.rename(&at("/a"), &at("/b/a")).await, "mount root"),
    ] {
        let label = match &outcome {
            Err(VfsError::NotFound(_)) if expected.starts_with("missing") => Some(expected),
            Err(VfsError::InvalidPath(_)) if expected == "destination inside the source" => {
                Some(expected)
            }
            Err(VfsError::PermissionDenied(_)) if expected == "mount root" => Some(expected),
            _ => None,
        };
        assert_eq!(label, Some(expected), "{expected}: {outcome:?}");
    }
    assert!(matches!(
        vfs.copy(&at("/a/a.txt"), &at("/a/d")).await,
        Err(VfsError::IsADirectory(_))
    ));
    assert!(matches!(
        vfs.rename(&at("/a/d"), &at("/a/a.txt")).await,
        Err(VfsError::NotADirectory(_))
    ));

    // Copying onto itself changes nothing and moves nothing.
    let meta = vfs.copy(&at("/a/a.txt"), &at("/a/a.txt")).await.unwrap();
    assert_eq!(meta.path, "/a/a.txt");
    assert_eq!(a.backend_calls(), (0, 0), "nothing reached the backend");
    assert!(a.reads().is_empty());
    assert_eq!(a.paths(), before);
}

#[tokio::test]
async fn write_stream_stores_chunks_in_order_and_refuses_targets_before_reading() {
    let a = ContentStubDriver::new(false);
    let vfs = two_mounts(Arc::clone(&a), ContentStubDriver::new(false));
    a.mkdir(&at("/d")).await.unwrap();

    // A stream that counts how often it is polled.
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = {
        let polls = Arc::clone(&polls);
        stream::iter([
            Ok(b"one".to_vec()),
            Ok(b"-two".to_vec()),
            Ok(b"-three".to_vec()),
        ])
        .map(move |chunk| {
            polls.fetch_add(1, Ordering::SeqCst);
            chunk.map(Bytes::from)
        })
        .boxed()
    };
    let meta = vfs
        .write_stream(&at("/a/streamed.txt"), counted, Some(13))
        .await
        .unwrap();
    assert_eq!((meta.path.as_str(), meta.size), ("/a/streamed.txt", 13));
    assert_eq!(polls.load(Ordering::SeqCst), 3);
    assert_eq!(
        a.content_of("/streamed.txt").as_deref(),
        Some(b"one-two-three".as_slice())
    );

    // A collection, or a missing parent, is refused before the first byte is pulled.
    for target in ["/a/d", "/a/nowhere/file.txt"] {
        let polled = Arc::new(AtomicUsize::new(0));
        let body = {
            let polled = Arc::clone(&polled);
            stream::once(async move {
                polled.fetch_add(1, Ordering::SeqCst);
                Ok(Bytes::from_static(b"payload"))
            })
            .boxed()
        };
        let outcome = vfs.write_stream(&at(target), body, Some(7)).await;
        assert!(
            matches!(
                outcome,
                Err(VfsError::IsADirectory(_)) | Err(VfsError::NotFound(_))
            ),
            "{target}: {outcome:?}"
        );
        assert_eq!(polled.load(Ordering::SeqCst), 0, "{target}");
    }
}
