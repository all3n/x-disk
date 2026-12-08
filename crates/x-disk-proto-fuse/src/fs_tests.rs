//! Drives the filesystem through unifuse's own adapter, the way the kernel reaches it.

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{
    DriverCapabilities, DriverKind, EntryKind, EntryMeta, ReadRange, VfsError, VfsResult,
};

use super::*;

#[derive(Clone)]
enum Node {
    File(Vec<u8>),
    Dir,
}

/// An in-memory drive that counts the requests that reach it.
struct Drive {
    objects: Mutex<BTreeMap<String, Node>>,
    calls: AtomicUsize,
    reads: AtomicUsize,
    writes: AtomicUsize,
    /// Bytes handed out by `read_range`.
    served: AtomicUsize,
    /// Refuse every change, the way a read-only credential would.
    read_only: bool,
    /// Fail uploads, the way an outage would.
    fail_uploads: AtomicBool,
    /// Fail deletes, the way an outage would.
    fail_deletes: AtomicBool,
    /// Keeps every upload in progress until a test lets it finish.
    gate: Mutex<Option<Arc<UploadGate>>>,
}

/// Lets a test keep an upload of the drive in progress.
#[derive(Default)]
struct UploadGate {
    /// Uploads that reached the drive.
    entered: AtomicUsize,
    open: AtomicBool,
}

impl UploadGate {
    fn hold(&self) {
        self.open.store(false, Ordering::SeqCst);
    }

    /// Called by the drive in place of finishing an upload.
    async fn pass(&self) {
        self.entered.fetch_add(1, Ordering::SeqCst);
        while !self.open.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn wait_entered(&self) {
        while self.entered.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn release(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}

impl Drive {
    /// A drive holding the given files; their directories are implied.
    fn with(files: &[(&str, &str)]) -> Self {
        let mut objects = BTreeMap::new();
        objects.insert("/".to_owned(), Node::Dir);
        for (path, content) in files {
            let mut parent = path.rsplit_once('/').map_or("/", |(head, _)| head);
            while !objects.contains_key(parent) {
                objects.insert(parent.to_owned(), Node::Dir);
                parent = parent.rsplit_once('/').map_or("/", |(head, _)| head);
            }
            objects.insert((*path).to_owned(), Node::File(content.as_bytes().to_vec()));
        }
        Self {
            objects: Mutex::new(objects),
            calls: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            served: AtomicUsize::new(0),
            read_only: false,
            fail_uploads: AtomicBool::new(false),
            fail_deletes: AtomicBool::new(false),
            gate: Mutex::new(None),
        }
    }

    /// Holds the uploads of this drive from now on; the gate lets them go again.
    fn hold_uploads(&self) -> Arc<UploadGate> {
        let gate = Arc::new(UploadGate::default());
        gate.hold();
        *self.gate.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&gate));
        gate
    }

    fn objects(&self) -> MutexGuard<'_, BTreeMap<String, Node>> {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn content(&self, path: &str) -> Option<Vec<u8>> {
        match self.objects().get(path) {
            Some(Node::File(data)) => Some(data.clone()),
            _ => None,
        }
    }

    fn exists(&self, path: &str) -> bool {
        self.objects().contains_key(path)
    }

    fn hit(&self, counter: &AtomicUsize) {
        counter.fetch_add(1, Ordering::SeqCst);
    }

    fn refuse_changes(&self, path: &VfsPath) -> VfsResult<()> {
        if self.read_only {
            return Err(VfsError::PermissionDenied(path.to_string()));
        }
        Ok(())
    }
}

fn drive(files: &[(&str, &str)]) -> Drive {
    Drive::with(files)
}

fn meta_of(path: &str, node: &Node) -> EntryMeta {
    EntryMeta {
        path: path.to_owned(),
        name: path.rsplit('/').next().unwrap_or("/").to_owned(),
        kind: match node {
            Node::File(_) => EntryKind::File,
            Node::Dir => EntryKind::Directory,
        },
        size: match node {
            Node::File(data) => data.len() as u64,
            Node::Dir => 0,
        },
        etag: None,
        mime_type: None,
        modified_at_ms: Some(1_700_000_000_000),
    }
}

fn missing(path: &VfsPath) -> VfsError {
    VfsError::NotFound(path.to_string())
}

#[async_trait]
impl StorageDriver for Drive {
    fn driver_id(&self) -> &str {
        "stub"
    }

    fn driver_kind(&self) -> DriverKind {
        DriverKind::Memory
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            supports_direct_link: false,
            supports_write: !self.read_only,
            supports_range_read: true,
            case_insensitive: false,
            supports_set_mtime: false,
        }
    }

    async fn stat(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.hit(&self.calls);
        self.objects()
            .get(path.as_str())
            .map(|node| meta_of(path.as_str(), node))
            .ok_or_else(|| missing(path))
    }

    async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
        self.hit(&self.calls);
        let objects = self.objects();
        match objects.get(path.as_str()) {
            Some(Node::Dir) => {}
            Some(Node::File(_)) => return Err(VfsError::NotADirectory(path.to_string())),
            None => return Err(missing(path)),
        }
        let below = format!("{}/", path.as_str().trim_end_matches('/'));
        Ok(objects
            .iter()
            .filter(|(key, _)| {
                key.as_str() != path.as_str()
                    && key.starts_with(&below)
                    && !key[below.len()..].contains('/')
            })
            .map(|(key, node)| meta_of(key, node))
            .collect())
    }

    async fn read_range(&self, path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
        self.hit(&self.calls);
        self.hit(&self.reads);
        let objects = self.objects();
        let Some(Node::File(data)) = objects.get(path.as_str()) else {
            return Err(match objects.get(path.as_str()) {
                Some(Node::Dir) => VfsError::IsADirectory(path.to_string()),
                None => missing(path),
                Some(Node::File(_)) => unreachable!(),
            });
        };
        let total = data.len() as u64;
        if range.offset > total || (total > 0 && range.offset == total && range.length.is_some()) {
            return Err(VfsError::InvalidRange {
                offset: range.offset,
                size: total,
            });
        }
        let end = range
            .length
            .map_or(total, |length| range.offset.saturating_add(length))
            .min(total);
        let slice = &data[range.offset as usize..end as usize];
        self.served.fetch_add(slice.len(), Ordering::SeqCst);
        Ok(Bytes::copy_from_slice(slice))
    }

    async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
        self.hit(&self.calls);
        self.hit(&self.writes);
        self.refuse_changes(path)?;
        if self.fail_uploads.load(Ordering::SeqCst) {
            return Err(VfsError::Backend("the drive is unreachable".to_owned()));
        }
        let gate = self
            .gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            gate.pass().await;
        }
        let mut objects = self.objects();
        let parent = path.parent().unwrap_or_else(VfsPath::root);
        match objects.get(parent.as_str()) {
            Some(Node::Dir) => {}
            Some(Node::File(_)) => return Err(VfsError::NotADirectory(parent.to_string())),
            None => return Err(missing(&parent)),
        }
        if matches!(objects.get(path.as_str()), Some(Node::Dir)) {
            return Err(VfsError::IsADirectory(path.to_string()));
        }
        objects.insert(path.as_str().to_owned(), Node::File(data.to_vec()));
        Ok(meta_of(path.as_str(), &Node::File(data.to_vec())))
    }

    async fn rename(&self, from: &VfsPath, to: &VfsPath) -> VfsResult<EntryMeta> {
        self.hit(&self.calls);
        self.hit(&self.writes);
        self.refuse_changes(from)?;
        let mut objects = self.objects();
        let Some(node) = objects.get(from.as_str()) else {
            return Err(missing(from));
        };
        let moved = meta_of(from.as_str(), node);
        if matches!(objects.get(to.as_str()), Some(Node::Dir)) {
            return Err(VfsError::IsADirectory(to.to_string()));
        }
        let inside = format!("{}/", from.as_str());
        let keys: Vec<String> = objects
            .keys()
            .filter(|key| key.as_str() == from.as_str() || key.starts_with(&inside))
            .cloned()
            .collect();
        for key in keys {
            let node = objects.remove(&key).unwrap_or(Node::Dir);
            let target = format!("{}{}", to, &key[from.as_str().len()..]);
            objects.insert(target, node);
        }
        Ok(moved)
    }

    async fn mkdir(&self, path: &VfsPath) -> VfsResult<EntryMeta> {
        self.hit(&self.calls);
        self.hit(&self.writes);
        self.refuse_changes(path)?;
        let mut objects = self.objects();
        let parent = path.parent().unwrap_or_else(VfsPath::root);
        match objects.get(parent.as_str()) {
            Some(Node::Dir) => {}
            Some(Node::File(_)) => return Err(VfsError::NotADirectory(parent.to_string())),
            None => return Err(missing(&parent)),
        }
        if objects.contains_key(path.as_str()) {
            return Err(VfsError::AlreadyExists(path.to_string()));
        }
        objects.insert(path.as_str().to_owned(), Node::Dir);
        Ok(meta_of(path.as_str(), &Node::Dir))
    }

    async fn delete(&self, path: &VfsPath) -> VfsResult<()> {
        self.hit(&self.calls);
        self.hit(&self.writes);
        self.refuse_changes(path)?;
        if self.fail_deletes.load(Ordering::SeqCst) {
            return Err(VfsError::Backend("the drive is unreachable".to_owned()));
        }
        let mut objects = self.objects();
        if !objects.contains_key(path.as_str()) {
            return Err(missing(path));
        }
        let inside = format!("{}/", path.as_str());
        objects.retain(|key, _| key.as_str() != path.as_str() && !key.starts_with(&inside));
        Ok(())
    }
}

#[test]
fn paths_arrive_relative_to_the_mount_root() {
    assert_eq!(vfs_path(Path::new("")).unwrap().as_str(), "/");
    assert_eq!(vfs_path(Path::new("/")).unwrap().as_str(), "/");
    assert_eq!(
        vfs_path(Path::new("drive/docs")).unwrap().as_str(),
        "/drive/docs"
    );
    assert_eq!(
        vfs_path(Path::new("drive/docs/..")).unwrap().as_str(),
        "/drive"
    );
    assert_eq!(vfs_path(Path::new("..")).unwrap().as_str(), "/");
    assert_eq!(
        vfs_path(Path::new("./drive/./docs/.")).unwrap().as_str(),
        "/drive/docs"
    );
    // The VFS holds UTF-8 names only.
    assert_eq!(vfs_path(Path::new("drive\\docs")), None);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        assert_eq!(
            vfs_path(Path::new(std::ffi::OsStr::from_bytes(b"drive/\xff"))),
            None
        );
    }
}

#[test]
fn finder_metadata_is_recognised_by_its_name() {
    assert!(is_noise(".DS_Store"));
    assert!(is_noise("._photo.jpg"));
    assert!(!is_noise("..dots"));
    assert!(!is_noise(".DS_Storex"));
    assert!(!is_noise("album._notes"));
}

/// On Unix the kernel side is rfuse3, so the tests go through unifuse's own adapter and
/// speak to the filesystem exactly as the kernel would.
#[cfg(unix)]
mod kernel {
    use std::{ffi::OsStr, path::PathBuf};

    use futures::StreamExt;
    use libc::{O_CREAT, O_EXCL, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
    use rfuse3::raw::{prelude::SetAttr, Filesystem, Request};
    use rfuse3::Errno;
    use tempfile::TempDir;
    use unifuse::rfuse3_adapter::Rfuse3Adapter;
    use unifuse::{CompatSessionFs, MountContext, OpenFlags, SessionPathFs, ROOT_INODE};
    use x_disk_core::{VfsService, GATEWAY_CHUNK};
    use x_disk_spec::ReadRoute;

    use super::*;

    /// One drive behind the mount, reached the way the kernel reaches it.
    struct Mounted {
        fuse: Arc<VfsFuse>,
        adapter: Rfuse3Adapter<CompatSessionFs<VfsFuse>>,
        drive: Arc<Drive>,
        spool: PathBuf,
        _dir: TempDir,
    }

    async fn mounted(drive: Drive, read_only: bool) -> Mounted {
        let dir = TempDir::new().expect("a temp dir");
        let spool = dir.path().join("staging");
        let drive = Arc::new(drive);
        let vfs = Arc::new(VfsService::new());
        vfs.mount(
            VfsPath::parse("/drive").expect("a mount path"),
            drive.clone(),
        )
        .expect("one mount");
        let fuse = Arc::new(VfsFuse::new(
            vfs,
            FuseOptions {
                read_only,
                spool_dir: spool.clone(),
                uid: 501,
                gid: 20,
            },
        ));
        let session = Arc::new(CompatSessionFs::from_arc(Arc::clone(&fuse)));
        let started = session.start(MountContext::test(dir.path())).await;
        started.expect("the session starts");
        let state = Arc::new(());
        Mounted {
            adapter: Rfuse3Adapter::new(session, state),
            fuse,
            drive,
            spool,
            _dir: dir,
        }
    }

    fn req() -> Request {
        Request::default()
    }

    /// Whether the kernel was sent the errno `error` stands for.
    fn refused<T: std::fmt::Debug>(result: Result<T, Errno>, error: FsError) {
        let expected = format!("errno is {}", error.to_errno());
        match result {
            Err(errno) if errno.to_string() == expected => {}
            other => panic!("expected {expected}, got {other:?}"),
        }
    }

    impl Mounted {
        /// The inode of a path, looked up one component at a time as the kernel does.
        async fn inode(&self, path: &str) -> u64 {
            let mut inode = ROOT_INODE;
            for name in path.trim_start_matches('/').split('/') {
                inode = self
                    .adapter
                    .lookup(req(), inode, OsStr::new(name))
                    .await
                    .expect("the path resolves")
                    .attr
                    .ino;
            }
            inode
        }

        async fn attr(&self, path: &str) -> rfuse3::raw::reply::FileAttr {
            self.adapter
                .getattr(req(), self.inode(path).await, None, 0)
                .await
                .expect("getattr")
                .attr
        }

        async fn names(&self, path: &str) -> Vec<String> {
            let reply = self
                .adapter
                .readdir(req(), self.inode(path).await, 0, 0)
                .await
                .expect("readdir");
            reply
                .entries
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|entry| {
                    entry
                        .expect("a directory entry")
                        .name
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        }

        async fn missing(&self, path: &str) {
            let (_, name) = path.rsplit_once('/').expect("a path below the root");
            let result = self
                .adapter
                .lookup(
                    req(),
                    self.inode(&path[..path.len() - name.len() - 1]).await,
                    OsStr::new(name),
                )
                .await;
            refused(result, FsError::NotFound);
        }

        async fn create(&self, path: &str, flags: i32) -> Result<u64, Errno> {
            let (parent, name) = path.rsplit_once('/').expect("a path below the root");
            let parent = self.inode(parent).await;
            self.adapter
                .create(req(), parent, OsStr::new(name), 0o644, flags as u32)
                .await
                .map(|reply| reply.fh)
        }

        async fn open(&self, path: &str, flags: i32) -> Result<u64, Errno> {
            self.adapter
                .open(req(), self.inode(path).await, flags as u32)
                .await
                .map(|reply| reply.fh)
        }

        async fn read(&self, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
            self.adapter
                .read(req(), 0, fh, offset, size)
                .await
                .map(|reply| reply.data.to_vec())
        }

        async fn write(&self, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
            self.adapter
                .write(req(), 0, fh, offset, data, 0, 0)
                .await
                .map(|reply| reply.written)
        }

        async fn flush(&self, inode: u64, fh: u64) -> Result<(), Errno> {
            self.adapter.flush(req(), inode, fh, 0).await
        }

        async fn release(&self, inode: u64, fh: u64) -> Result<(), Errno> {
            self.adapter.release(req(), inode, fh, 0, 0, false).await
        }

        /// What an application does when it is done with a file.
        async fn close(&self, fh: u64) {
            self.flush(0, fh).await.expect("flush at close");
            self.release(0, fh).await.expect("release at close");
        }

        async fn mkdir(&self, path: &str) -> Result<(), Errno> {
            let (parent, name) = path.rsplit_once('/').expect("a path below the root");
            let parent = self.inode(parent).await;
            self.adapter
                .mkdir(req(), parent, OsStr::new(name), 0o755, 0)
                .await
                .map(|_| ())
        }

        async fn remove(&self, path: &str, directory: bool) -> Result<(), Errno> {
            let (parent, name) = path.rsplit_once('/').expect("a path below the root");
            let parent = self.inode(parent).await;
            if directory {
                self.adapter.rmdir(req(), parent, OsStr::new(name)).await
            } else {
                self.adapter.unlink(req(), parent, OsStr::new(name)).await
            }
        }

        async fn rename(&self, from: &str, to: &str, flags: u32) -> Result<(), Errno> {
            let (from_parent, from_name) = from.rsplit_once('/').expect("a path below the root");
            let (to_parent, to_name) = to.rsplit_once('/').expect("a path below the root");
            self.adapter
                .rename2(
                    req(),
                    self.inode(from_parent).await,
                    OsStr::new(from_name),
                    self.inode(to_parent).await,
                    OsStr::new(to_name),
                    flags,
                )
                .await
        }

        async fn resize(
            &self,
            path: &str,
            size: u64,
        ) -> Result<rfuse3::raw::reply::FileAttr, Errno> {
            self.adapter
                .setattr(
                    req(),
                    self.inode(path).await,
                    None,
                    SetAttr {
                        size: Some(size),
                        ..SetAttr::default()
                    },
                )
                .await
                .map(|reply| reply.attr)
        }

        /// `utimes`: times are set, the size is left alone.
        async fn touch(&self, path: &str) -> Result<rfuse3::raw::reply::FileAttr, Errno> {
            self.adapter
                .setattr(req(), self.inode(path).await, None, SetAttr::default())
                .await
                .map(|reply| reply.attr)
        }

        fn open_handles(&self) -> usize {
            lock(&self.fuse.open.handles).len()
        }

        /// The VFS behind the mount, the way the other gateways of the process reach it.
        fn vfs(&self) -> Arc<VfsService> {
            Arc::clone(&self.fuse.open.vfs)
        }

        fn staged_files(&self) -> Vec<String> {
            let mut files: Vec<String> = std::fs::read_dir(&self.spool)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            files.sort();
            files
        }
    }

    #[tokio::test]
    async fn the_namespace_reads_like_a_local_disk() {
        let m = mounted(drive(&[("/docs/hello.txt", "Hello, world!")]), false).await;
        refused(
            m.adapter
                .lookup(req(), ROOT_INODE, OsStr::new("gone"))
                .await,
            FsError::NotFound,
        );

        let drive = m.inode("drive").await;
        let docs = m.inode("drive/docs").await;
        // The adapter keeps `..` in the paths it hands over.
        let up = m
            .adapter
            .lookup(req(), docs, OsStr::new(".."))
            .await
            .expect("the parent");
        assert_eq!(up.attr.kind, rfuse3::FileType::Directory);
        assert_eq!((up.attr.uid, up.attr.gid), (501, 20));

        assert_eq!(m.names("drive").await, [".", "..", "docs"]);
        assert_eq!(m.names("drive/docs").await, [".", "..", "hello.txt"]);
        let attr = m.attr("drive/docs/hello.txt").await;
        assert_eq!(
            (attr.kind, attr.size, attr.perm),
            (rfuse3::FileType::RegularFile, 13, 0o644)
        );

        let hello = m.inode("drive/docs/hello.txt").await;
        let fh = m
            .open("drive/docs/hello.txt", O_RDONLY)
            .await
            .expect("open");
        assert_eq!(m.read(fh, 0, 5).await.expect("the head"), b"Hello");
        assert_eq!(m.read(fh, 5, 100).await.expect("the tail"), b", world!");
        assert_eq!(m.read(fh, 13, 10).await.expect("at the end"), b"");
        assert_eq!(m.read(fh, 40, 10).await.expect("past the end"), b"");
        m.release(hello, fh).await.expect("release");
        assert_eq!(
            m.drive.reads.load(Ordering::SeqCst),
            4,
            "reads at or past the end cost one request each and come back empty"
        );

        let stats = m.adapter.statfs(req(), drive).await.expect("statfs");
        assert_eq!((stats.bsize, stats.namelen), (4096, 255));
        assert!(stats.bavail > 1 << 30);
    }

    #[tokio::test]
    async fn a_new_file_is_staged_until_it_is_flushed() {
        let m = mounted(drive(&[]), false).await;
        let fh = m
            .create("drive/notes.txt", O_WRONLY | O_CREAT | O_TRUNC)
            .await
            .expect("create");
        // Created, yet nothing went to the drive.
        assert_eq!(m.drive.content("/notes.txt"), None);
        assert_eq!(m.attr("drive/notes.txt").await.size, 0);
        assert!(m.names("drive").await.contains(&"notes.txt".to_owned()));
        // `create` and the `open` that follows it share one handle.
        assert_eq!(m.open_handles(), 1);

        m.write(fh, 0, b"staged").await.expect("write");
        m.write(fh, 0, b"Hello").await.expect("overwrite");
        assert_eq!(m.attr("drive/notes.txt").await.size, 6);
        assert_eq!(m.drive.content("/notes.txt"), None);
        // Whoever reads the file sees what was written, not what the drive holds.
        let reader = m
            .open("drive/notes.txt", O_RDONLY)
            .await
            .expect("open for reading");
        assert_eq!(m.read(reader, 0, 100).await.expect("read"), b"Hellod");
        m.close(reader).await;

        m.flush(m.inode("drive/notes.txt").await, fh)
            .await
            .expect("flush");
        assert_eq!(m.drive.content("/notes.txt").unwrap(), b"Hellod");
        m.release(0, fh).await.expect("release");
        assert_eq!(m.open_handles(), 0);
        assert!(
            m.staged_files().is_empty(),
            "staging files leave with their handles"
        );
    }

    #[tokio::test]
    async fn editing_a_file_fetches_it_once_and_replaces_it_as_a_whole() {
        let m = mounted(drive(&[("/docs/hello.txt", "Hello, world!")]), false).await;
        let inode = m.inode("drive/docs/hello.txt").await;
        let fh = m.open("drive/docs/hello.txt", O_RDWR).await.expect("open");
        m.write(fh, 7, b"WORLD").await.expect("write in the middle");
        assert_eq!(
            m.drive.content("/docs/hello.txt").unwrap(),
            b"Hello, world!"
        );
        assert_eq!(
            m.read(fh, 0, 100).await.expect("own edits"),
            b"Hello, WORLD!"
        );
        m.flush(inode, fh).await.expect("flush");
        assert_eq!(
            m.drive.content("/docs/hello.txt").unwrap(),
            b"Hello, WORLD!"
        );
        assert_eq!(
            m.drive.reads.load(Ordering::SeqCst),
            1,
            "the file was fetched once"
        );

        // Writing past the end leaves a hole of zeros, as on a disk.
        m.write(fh, 15, b"!").await.expect("write past the end");
        m.close(fh).await;
        let content = m.drive.content("/docs/hello.txt").unwrap();
        assert_eq!(content.len(), 16);
        assert_eq!(&content[..13], b"Hello, WORLD!");
        assert_eq!(&content[13..], [0, 0, b'!']);
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn what_nobody_flushed_is_uploaded_when_the_file_closes() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let inode = m.inode("drive/a.txt").await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"new").await.expect("write");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"old");
        m.release(inode, fh).await.expect("release");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"new");
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn a_failed_upload_stays_staged_until_it_is_retried() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let inode = m.inode("drive/a.txt").await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"new").await.expect("write");
        m.drive.fail_uploads.store(true, Ordering::SeqCst);
        refused(m.flush(inode, fh).await, FsError::Other(String::new()));
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"old");
        assert_eq!(
            m.staged_files().len(),
            1,
            "the edits are kept for another try"
        );
        m.drive.fail_uploads.store(false, Ordering::SeqCst);
        m.adapter
            .fsync(req(), inode, fh, true)
            .await
            .expect("fsync tries again");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"new");
        m.release(inode, fh).await.expect("release");
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn closing_a_file_whose_upload_keeps_failing_drops_the_edits_without_crashing() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"new").await.expect("write");
        m.drive.fail_uploads.store(true, Ordering::SeqCst);
        m.release(0, fh).await.expect("release never fails");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"old");
        assert_eq!(m.open_handles(), 0);
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn handles_of_one_file_see_each_others_edits() {
        let m = mounted(drive(&[("/a.txt", "one")]), false).await;
        let first = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(first, 0, b"ONE").await.expect("write");
        let second = m.open("drive/a.txt", O_RDWR).await.expect("open again");
        assert_eq!(m.read(second, 0, 100).await.expect("read"), b"ONE");
        // The second handle fetches the file only once the first one's edits are on the drive.
        m.write(second, 3, b" TWO").await.expect("append");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"ONE");
        m.close(second).await;
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"ONE TWO");
        m.release(0, first).await.expect("release");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"ONE TWO");
    }

    #[tokio::test]
    async fn unlinking_an_open_file_does_not_bring_it_back() {
        let m = mounted(
            drive(&[("/kept.txt", "kept"), ("/gone.txt", "gone")]),
            false,
        )
        .await;
        // A file that is being created exists as staged content only.
        let staged = m
            .create("drive/new.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(staged, 0, b"half written").await.expect("write");
        m.remove("drive/new.txt", false)
            .await
            .expect("unlink a staged file");
        m.close(staged).await;
        assert_eq!(m.drive.content("/new.txt"), None);
        m.missing("drive/new.txt").await;

        let inode = m.inode("drive/gone.txt").await;
        let open = m.open("drive/gone.txt", O_WRONLY).await.expect("open");
        m.write(open, 0, b"edited").await.expect("write");
        m.remove("drive/gone.txt", false)
            .await
            .expect("unlink an open file");
        m.flush(inode, open)
            .await
            .expect("flushing an orphaned handle");
        m.release(inode, open).await.expect("release");
        assert_eq!(
            m.drive.content("/gone.txt"),
            None,
            "the edit did not resurrect the file"
        );
        assert_eq!(m.drive.content("/kept.txt").unwrap(), b"kept");
    }

    #[tokio::test]
    async fn renaming_uploads_pending_edits_first_and_open_handles_follow() {
        let m = mounted(
            drive(&[("/a.txt", "old"), ("/dir/inside.txt", "in")]),
            false,
        )
        .await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"saved").await.expect("write");
        // Saved the way editors do: written, renamed, closed only afterwards.
        m.rename("drive/a.txt", "drive/b.txt", 0)
            .await
            .expect("rename");
        assert_eq!(m.drive.content("/b.txt").unwrap(), b"saved");
        assert_eq!(m.drive.content("/a.txt"), None);
        assert_eq!(m.read(fh, 0, 100).await.expect("read"), b"saved");
        m.write(fh, 5, b"!").await.expect("write after the rename");
        m.close(fh).await;
        assert_eq!(m.drive.content("/b.txt").unwrap(), b"saved!");

        // A directory moves together with its open files.
        let inside = m
            .create("drive/dir/new.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(inside, 0, b"payload").await.expect("write");
        m.rename("drive/dir", "drive/moved", 0)
            .await
            .expect("rename a directory");
        m.close(inside).await;
        assert_eq!(m.drive.content("/moved/new.txt").unwrap(), b"payload");
        assert_eq!(m.drive.content("/moved/inside.txt").unwrap(), b"in");

        // Onto an empty directory a directory takes its place; onto a full one it is refused.
        m.mkdir("drive/empty").await.expect("mkdir");
        m.rename("drive/moved", "drive/empty", 0)
            .await
            .expect("rename onto an empty directory");
        assert_eq!(
            m.names("drive/empty").await,
            [".", "..", "inside.txt", "new.txt"]
        );
        m.mkdir("drive/other").await.expect("mkdir");
        let kept = m
            .create("drive/other/kept.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.close(kept).await;
        refused(
            m.rename("drive/empty", "drive/other", 0).await,
            FsError::NotEmpty,
        );
        assert!(
            m.drive.exists("/other/kept.txt"),
            "a refused rename changes nothing"
        );
        assert!(m.drive.exists("/empty/new.txt"));
        refused(
            m.rename("drive/empty", "drive/elsewhere", 1).await,
            FsError::NotSupported,
        );
    }

    #[tokio::test]
    async fn truncating_cuts_extends_and_leaves_an_untouched_file_alone() {
        let m = mounted(drive(&[("/a.txt", "0123456789")]), false).await;
        // Cutting fetches only the bytes that stay.
        assert_eq!(m.resize("drive/a.txt", 4).await.expect("cut").size, 4);
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"0123");
        assert_eq!(m.drive.served.load(Ordering::SeqCst), 4);
        // Extending pads with zeros.
        m.resize("drive/a.txt", 6).await.expect("extend");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"0123\0\0");
        // Emptying writes an empty file without reading a byte.
        let served = m.drive.served.load(Ordering::SeqCst);
        m.resize("drive/a.txt", 0).await.expect("empty");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"");
        assert_eq!(m.drive.served.load(Ordering::SeqCst), served);
        // The size it has already changes nothing.
        let writes = m.drive.writes.load(Ordering::SeqCst);
        m.resize("drive/a.txt", 0).await.expect("same size");
        assert_eq!(m.drive.writes.load(Ordering::SeqCst), writes);

        // Truncating a file a handle is editing cuts the staged content, uploaded at its flush.
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"abcdef").await.expect("write");
        m.resize("drive/a.txt", 2)
            .await
            .expect("truncate an open file");
        assert_eq!(m.read(fh, 0, 100).await.expect("read"), b"ab");
        m.close(fh).await;
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"ab");

        // Times are accepted and change nothing; a missing file is still missing.
        assert_eq!(m.touch("drive/a.txt").await.expect("utimes").size, 2);
        m.missing("drive/gone.txt").await;
        // A directory has no size to set.
        refused(m.resize("drive", 0).await, FsError::IsADirectory);
    }

    #[tokio::test]
    async fn large_files_travel_in_chunks() {
        let big: Vec<u8> = (0..GATEWAY_CHUNK as usize + 5)
            .map(|index| (index % 251) as u8)
            .collect();
        let store = drive(&[]);
        store
            .objects()
            .insert("/big.bin".to_owned(), Node::File(big.clone()));
        let m = mounted(store, false).await;
        let fh = m.open("drive/big.bin", O_RDWR).await.expect("open");
        // Writing one byte at the end fetches the whole file first, in two chunks.
        let reads = m.drive.reads.load(Ordering::SeqCst);
        m.write(fh, big.len() as u64, b"!").await.expect("append");
        assert_eq!(m.drive.reads.load(Ordering::SeqCst) - reads, 2);
        m.close(fh).await;
        let content = m.drive.content("/big.bin").unwrap();
        assert_eq!(content.len(), big.len() + 1);
        assert_eq!(&content[..big.len()], &big[..]);
        assert_eq!(content.last(), Some(&b'!'));
    }

    #[tokio::test]
    async fn directories_follow_posix() {
        let m = mounted(drive(&[("/docs/hello.txt", "Hi")]), false).await;
        m.mkdir("drive/new").await.expect("mkdir");
        refused(m.mkdir("drive/new").await, FsError::AlreadyExists);
        refused(
            m.mkdir("drive/docs/hello.txt").await,
            FsError::AlreadyExists,
        );
        m.missing("drive/none").await;

        let file = m
            .create("drive/new/f.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.close(file).await;
        refused(m.remove("drive/new", true).await, FsError::NotEmpty);
        assert!(
            m.drive.exists("/new/f.txt"),
            "a refused rmdir leaves the tree alone"
        );
        refused(m.remove("drive/docs", false).await, FsError::IsADirectory);
        refused(
            m.remove("drive/docs/hello.txt", true).await,
            FsError::NotADirectory,
        );
        m.remove("drive/new/f.txt", false).await.expect("unlink");
        m.remove("drive/new", true)
            .await
            .expect("rmdir an empty directory");
        refused(m.remove("drive/new", true).await, FsError::NotFound);

        // The empty file `mknod` makes is not opened afterwards: it goes to the drive at once.
        let docs = m.inode("drive/docs").await;
        m.adapter
            .mknod(req(), docs, OsStr::new("empty"), 0o100644, 0)
            .await
            .expect("mknod");
        assert_eq!(m.drive.content("/docs/empty").unwrap(), b"");
        assert_eq!(m.open_handles(), 0);
        refused(
            m.adapter
                .mknod(req(), docs, OsStr::new("empty"), 0o100644, 0)
                .await,
            FsError::AlreadyExists,
        );
    }

    #[tokio::test]
    async fn a_read_only_mount_refuses_every_change() {
        let m = mounted(drive(&[("/docs/hello.txt", "Hi")]), true).await;
        assert_eq!(m.attr("drive/docs/hello.txt").await.perm, 0o444);
        assert_eq!(m.attr("drive/docs").await.perm, 0o555);
        assert_eq!(m.attr("drive").await.perm, 0o555);

        let inode = m.inode("drive/docs/hello.txt").await;
        let fh = m
            .open("drive/docs/hello.txt", O_RDONLY)
            .await
            .expect("reading works");
        assert_eq!(m.read(fh, 0, 10).await.expect("read"), b"Hi");
        m.release(inode, fh).await.expect("release");

        refused(
            m.open("drive/docs/hello.txt", O_WRONLY).await,
            FsError::ReadOnly,
        );
        refused(
            m.open("drive/docs/hello.txt", O_RDONLY | O_TRUNC).await,
            FsError::ReadOnly,
        );
        refused(
            m.create("drive/x.txt", O_WRONLY | O_CREAT).await,
            FsError::ReadOnly,
        );
        refused(m.mkdir("drive/x").await, FsError::ReadOnly);
        refused(
            m.remove("drive/docs/hello.txt", false).await,
            FsError::ReadOnly,
        );
        refused(
            m.rename("drive/docs/hello.txt", "drive/docs/bye.txt", 0)
                .await,
            FsError::ReadOnly,
        );
        refused(m.resize("drive/docs/hello.txt", 0).await, FsError::ReadOnly);
        assert_eq!(m.drive.content("/docs/hello.txt").unwrap(), b"Hi");
        assert_eq!(m.drive.writes.load(Ordering::SeqCst), 0);
        assert_eq!(m.open_handles(), 0);
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn macos_metadata_is_answered_here_and_never_reaches_the_drive() {
        let m = mounted(
            drive(&[
                ("/.DS_Store", "finder state"),
                ("/docs/._hello.txt", "xattrs"),
                ("/docs/hello.txt", "Hi"),
            ]),
            false,
        )
        .await;
        m.missing("drive/.DS_Store").await;
        m.missing("drive/docs/._hello.txt").await;
        assert_eq!(m.names("drive").await, [".", "..", "docs"]);
        assert_eq!(m.names("drive/docs").await, [".", "..", "hello.txt"]);

        // Finder writes these next to every file it looks at; it is told all went well.
        let before = m.drive.calls.load(Ordering::SeqCst);
        let ds_store = m
            .create("drive/.DS_Store", O_WRONLY | O_CREAT | O_TRUNC)
            .await
            .expect("create");
        m.write(ds_store, 0, b"finder state").await.expect("write");
        let apple_double = m
            .create("drive/docs/._hello.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(apple_double, 0, b"metadata").await.expect("write");
        m.close(ds_store).await;
        m.close(apple_double).await;
        m.remove("drive/.DS_Store", false).await.expect("unlink");
        m.rename("drive/docs/._hello.txt", "drive/docs/._bye.txt", 0)
            .await
            .expect("rename");
        assert_eq!(
            m.drive.calls.load(Ordering::SeqCst),
            before,
            "not one request reached the drive"
        );
        assert_eq!(m.drive.content("/.DS_Store").unwrap(), b"finder state");
        assert_eq!(m.drive.content("/docs/._hello.txt").unwrap(), b"xattrs");
        // The answer the rename left ready for the platform goes with the next sweep.
        m.fuse.open.sweep(Duration::ZERO);
        assert_eq!(m.open_handles(), 0);
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn open_flags_are_honoured() {
        let m = mounted(drive(&[("/docs/hello.txt", "Hello, world!")]), false).await;
        m.missing("drive/gone.txt").await;
        m.missing("drive/docs/gone.txt").await;

        let docs = m.inode("drive/docs").await;
        refused(
            m.adapter.open(req(), docs, O_WRONLY as u32).await,
            FsError::IsADirectory,
        );
        let listed = m
            .adapter
            .open(req(), docs, O_RDONLY as u32)
            .await
            .expect("a directory opens for reading")
            .fh;
        assert_eq!(m.read(listed, 0, 10).await.expect("nothing to read"), b"");
        m.release(docs, listed).await.expect("release");

        let inode = m.inode("drive/docs/hello.txt").await;
        let reader = m
            .open("drive/docs/hello.txt", O_RDONLY)
            .await
            .expect("open");
        refused(m.write(reader, 0, b"x").await, FsError::PermissionDenied);
        refused(
            m.create("drive/docs/hello.txt", O_WRONLY | O_CREAT | O_EXCL)
                .await,
            FsError::AlreadyExists,
        );
        // Created without O_TRUNC, an existing file keeps its content.
        let editor = m
            .create("drive/docs/hello.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create over an existing file");
        assert_eq!(
            m.read(editor, 0, 13).await.expect("still there"),
            b"Hello, world!"
        );
        m.write(editor, 0, b"HELLO").await.expect("write");
        m.close(editor).await;
        assert_eq!(
            m.drive.content("/docs/hello.txt").unwrap(),
            b"HELLO, world!"
        );
        m.release(inode, reader).await.expect("release");

        // O_TRUNC without O_CREAT empties the file.
        let truncating = m
            .open("drive/docs/hello.txt", O_WRONLY | O_TRUNC)
            .await
            .expect("open");
        m.close(truncating).await;
        assert_eq!(m.drive.content("/docs/hello.txt").unwrap(), b"");
    }

    #[tokio::test]
    async fn handles_create_left_behind_are_swept() {
        let m = mounted(drive(&[]), false).await;
        let creating = OpenFlags {
            write: true,
            create: true,
            truncate: true,
            ..OpenFlags::read_only()
        };
        // A platform that drops the handle `create` returns and never calls `open`.
        m.fuse
            .create(Path::new("drive/a.txt"), creating, 0o644)
            .await
            .expect("create");
        m.fuse
            .create(Path::new("drive/b.txt"), creating, 0o644)
            .await
            .expect("create");
        assert_eq!(m.open_handles(), 2);
        assert_eq!(m.staged_files().len(), 2);
        m.fuse.open.sweep(UNSWEPT_CREATE);
        assert_eq!(m.open_handles(), 2, "nothing is a minute old yet");
        m.fuse.open.sweep(Duration::ZERO);
        assert_eq!(m.open_handles(), 0);
        assert!(
            m.staged_files().is_empty(),
            "swept handles take their staging files"
        );
        m.missing("drive/a.txt").await;
    }

    #[tokio::test]
    async fn a_drive_that_refuses_writes_is_reported_as_permission_denied() {
        let mut stubborn = drive(&[("/docs/hello.txt", "Hi")]);
        stubborn.read_only = true;
        let m = mounted(stubborn, false).await;
        refused(
            m.create("drive/x.txt", O_WRONLY | O_CREAT).await,
            FsError::PermissionDenied,
        );
        refused(m.mkdir("drive/x").await, FsError::PermissionDenied);
        refused(
            m.remove("drive/docs/hello.txt", false).await,
            FsError::PermissionDenied,
        );
        // Opening a file for writing is refused before anything is written.
        refused(
            m.open("drive/docs/hello.txt", O_WRONLY).await,
            FsError::PermissionDenied,
        );
        refused(
            m.open("drive/docs/hello.txt", O_RDONLY | O_TRUNC).await,
            FsError::PermissionDenied,
        );
        // Reading is not.
        let inode = m.inode("drive/docs/hello.txt").await;
        let fh = m
            .open("drive/docs/hello.txt", O_RDONLY)
            .await
            .expect("open for reading");
        assert_eq!(m.read(fh, 0, 10).await.expect("read"), b"Hi");
        m.release(inode, fh).await.expect("release");
        assert_eq!(m.drive.writes.load(Ordering::SeqCst), 0);
        assert!(m.staged_files().is_empty());
    }
    #[tokio::test]
    async fn handles_that_start_writing_at_once_do_not_wait_for_each_other() {
        let m = mounted(drive(&[("/a.txt", "one")]), false).await;
        let first = m.open("drive/a.txt", O_RDWR).await.expect("open");
        let second = m.open("drive/a.txt", O_RDWR).await.expect("open again");
        // Both handles have nothing staged yet, and each has to make sure of the other first.
        let (one, two) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(m.write(first, 3, b" A"), m.write(second, 0, b"ONE"))
        })
        .await
        .expect("the writes do not deadlock");
        one.expect("write");
        two.expect("write");
        m.close(first).await;
        m.close(second).await;
        let content = m.drive.content("/a.txt").unwrap();
        assert!(
            matches!(content.as_slice(), b"ONE A" | b"one A" | b"ONE"),
            "independent writers keep whole files: {content:?}"
        );
    }

    #[tokio::test]
    async fn a_replaced_file_cannot_be_brought_back_by_its_open_handle() {
        let m = mounted(drive(&[("/a.txt", "new"), ("/b.txt", "old")]), false).await;
        let editing = m.open("drive/b.txt", O_WRONLY).await.expect("open");
        m.write(editing, 0, b"stale edits").await.expect("write");
        m.rename("drive/a.txt", "drive/b.txt", 0)
            .await
            .expect("rename over an open file");
        assert_eq!(m.drive.content("/b.txt").unwrap(), b"new");
        assert_eq!(m.drive.content("/a.txt"), None);
        m.close(editing).await;
        assert_eq!(
            m.drive.content("/b.txt").unwrap(),
            b"new",
            "the handle of the replaced file did not upload over it"
        );
    }

    #[tokio::test]
    async fn a_directory_holding_a_file_that_is_not_on_the_drive_yet_is_not_empty() {
        let m = mounted(drive(&[]), false).await;
        m.mkdir("drive/box").await.expect("mkdir");
        let inside = m
            .create("drive/box/new.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(inside, 0, b"half written").await.expect("write");
        refused(m.remove("drive/box", true).await, FsError::NotEmpty);
        assert!(m.drive.exists("/box"));
        // Once the file is unlinked the directory goes, and the open handle uploads nothing.
        m.remove("drive/box/new.txt", false).await.expect("unlink");
        m.close(inside).await;
        m.remove("drive/box", true).await.expect("rmdir");
        assert!(!m.drive.exists("/box"));
        assert!(!m.drive.exists("/box/new.txt"));
    }

    /// How long a change of the namespace is given to show that it waits for an upload.
    const HELD: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn a_file_renamed_away_and_back_still_answers_its_handle_after_unlink() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.rename("drive/a.txt", "drive/b.txt", 0)
            .await
            .expect("rename away");
        m.rename("drive/b.txt", "drive/a.txt", 0)
            .await
            .expect("rename back");
        let inode = m.inode("drive/a.txt").await;
        m.remove("drive/a.txt", false)
            .await
            .expect("unlink while open");
        // The platform asks about the file under the name it had when it was opened, at every
        // flush of the handle; a name that is both former and current must not send that
        // question round in circles.
        m.flush(inode, fh)
            .await
            .expect("the handle of the unlinked file still flushes");
        m.release(inode, fh).await.expect("release");
        assert_eq!(m.drive.content("/a.txt"), None);
        assert_eq!(m.drive.content("/b.txt"), None);
    }

    #[tokio::test]
    async fn unlinking_waits_for_an_upload_in_flight() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let inode = m.inode("drive/a.txt").await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"new").await.expect("write");
        let gate = m.drive.hold_uploads();
        let (flushed, unlinked) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(m.flush(inode, fh), async {
                gate.wait_entered().await;
                let early = tokio::time::timeout(HELD, m.remove("drive/a.txt", false)).await;
                assert!(early.is_err(), "the unlink did not wait for the upload");
                gate.release();
                m.remove("drive/a.txt", false).await
            })
        })
        .await
        .expect("neither call hangs");
        flushed.expect("flush");
        unlinked.expect("unlink");
        assert_eq!(
            m.drive.content("/a.txt"),
            None,
            "the upload in flight did not bring the file back"
        );
        m.release(inode, fh).await.expect("release");
    }

    #[tokio::test]
    async fn unlinking_waits_for_the_upload_a_release_has_started() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let inode = m.inode("drive/a.txt").await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"new").await.expect("write");
        let gate = m.drive.hold_uploads();
        let (released, unlinked) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(m.release(inode, fh), async {
                gate.wait_entered().await;
                let early = tokio::time::timeout(HELD, m.remove("drive/a.txt", false)).await;
                assert!(early.is_err(), "the unlink did not wait for the upload");
                gate.release();
                m.remove("drive/a.txt", false).await
            })
        })
        .await
        .expect("neither call hangs");
        released.expect("release");
        unlinked.expect("unlink");
        assert_eq!(
            m.drive.content("/a.txt"),
            None,
            "the upload a closing handle started did not bring the file back"
        );
        assert_eq!(m.open_handles(), 0);
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn renaming_over_a_file_waits_for_its_upload_in_flight() {
        let m = mounted(drive(&[("/a.txt", "new"), ("/b.txt", "old")]), false).await;
        let inode = m.inode("drive/b.txt").await;
        let editing = m.open("drive/b.txt", O_WRONLY).await.expect("open");
        m.write(editing, 0, b"stale edits").await.expect("write");
        let gate = m.drive.hold_uploads();
        let (flushed, renamed) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(m.flush(inode, editing), async {
                gate.wait_entered().await;
                let early =
                    tokio::time::timeout(HELD, m.rename("drive/a.txt", "drive/b.txt", 0)).await;
                assert!(early.is_err(), "the rename did not wait for the upload");
                gate.release();
                m.rename("drive/a.txt", "drive/b.txt", 0).await
            })
        })
        .await
        .expect("neither call hangs");
        flushed.expect("flush");
        renamed.expect("rename");
        assert_eq!(
            m.drive.content("/b.txt").unwrap(),
            b"new",
            "the upload in flight did not write over the new file"
        );
        assert_eq!(m.drive.content("/a.txt"), None);
        m.close(editing).await;
        assert_eq!(m.drive.content("/b.txt").unwrap(), b"new");
    }

    #[tokio::test]
    async fn a_refused_unlink_leaves_the_open_file_able_to_upload() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"edited").await.expect("write");
        m.drive.fail_deletes.store(true, Ordering::SeqCst);
        refused(
            m.remove("drive/a.txt", false).await,
            FsError::Other(String::new()),
        );
        m.drive.fail_deletes.store(false, Ordering::SeqCst);
        m.close(fh).await;
        assert_eq!(
            m.drive.content("/a.txt").unwrap(),
            b"edited",
            "a handle the drive refused to orphan still uploads its edits"
        );
    }

    fn at(path: &str) -> VfsPath {
        VfsPath::parse(path).expect("a VFS path")
    }

    /// What `vfs` gives for the whole of `path`.
    async fn shown(vfs: &VfsService, path: &str) -> Bytes {
        vfs.read_range(&at(path), ReadRange::full())
            .await
            .expect("read through the VFS")
    }

    /// The names and lengths `vfs` lists in `dir`, in order.
    async fn listed(vfs: &VfsService, dir: &str) -> Vec<(String, u64)> {
        let mut listed: Vec<(String, u64)> = vfs
            .list(&at(dir))
            .await
            .expect("list through the VFS")
            .into_iter()
            .map(|meta| (meta.name, meta.size))
            .collect();
        listed.sort();
        listed
    }

    #[tokio::test]
    async fn what_the_mount_stages_is_what_every_gateway_sees() {
        let m = mounted(drive(&[("/docs/a.txt", "old")]), false).await;
        let vfs = m.vfs();
        let a = m.open("drive/docs/a.txt", O_WRONLY).await.expect("open");
        m.write(a, 0, b"edited").await.expect("write");
        let fresh = m
            .create("drive/fresh.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(fresh, 0, b"new").await.expect("write");
        // Not one of it reached the drive.
        assert_eq!(m.drive.content("/docs/a.txt").unwrap(), b"old");
        assert_eq!(m.drive.content("/fresh.txt"), None);

        // Whoever asks the VFS, as the other gateways of the process do, finds what the mount
        // staged: the length, the listing, the content.
        let meta = vfs.stat(&at("/drive/docs/a.txt")).await.expect("stat");
        assert_eq!((meta.kind, meta.size), (EntryKind::File, 6));
        assert_eq!(
            listed(&vfs, "/drive").await,
            [("docs".to_owned(), 0), ("fresh.txt".to_owned(), 3)]
        );
        assert_eq!(shown(&vfs, "/drive/docs/a.txt").await, &b"edited"[..]);
        assert_eq!(shown(&vfs, "/drive/fresh.txt").await, &b"new"[..]);
        // A direct link would give what the drive holds: the read goes through the gateway.
        assert_eq!(
            vfs.resolve_read_route(&at("/drive/docs/a.txt"), true)
                .await
                .expect("the route"),
            ReadRoute::ProxyStream
        );

        // Once the drive holds what was staged, that is what the VFS shows.
        m.close(a).await;
        m.close(fresh).await;
        assert_eq!(m.drive.content("/docs/a.txt").unwrap(), b"edited");
        assert_eq!(m.drive.content("/fresh.txt").unwrap(), b"new");
        let meta = vfs.stat(&at("/drive/docs/a.txt")).await.expect("stat");
        assert_eq!(meta.size, 6);
        assert_eq!(shown(&vfs, "/drive/fresh.txt").await, &b"new"[..]);
    }

    #[tokio::test]
    async fn a_write_through_the_vfs_replaces_what_the_mount_staged_for_good() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let vfs = m.vfs();
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"stale edit").await.expect("write");
        assert_eq!(shown(&vfs, "/drive/a.txt").await, &b"stale edit"[..]);

        // Another gateway replaces the file.
        vfs.write(&at("/drive/a.txt"), Bytes::from_static(b"from the web"))
            .await
            .expect("write through the VFS");
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"from the web");
        assert_eq!(shown(&vfs, "/drive/a.txt").await, &b"from the web"[..]);
        assert_eq!(m.attr("drive/a.txt").await.size, 12);

        // The handle still open on the old file uploads nothing over it whenever it closes.
        m.close(fh).await;
        assert_eq!(m.drive.content("/a.txt").unwrap(), b"from the web");
        assert!(m.staged_files().is_empty());
    }

    #[tokio::test]
    async fn a_delete_through_the_vfs_stops_the_mounts_edits_for_good() {
        let m = mounted(drive(&[("/a.txt", "old")]), false).await;
        let vfs = m.vfs();
        let fh = m.open("drive/a.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"edited").await.expect("write");
        let fresh = m
            .create("drive/fresh.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(fresh, 0, b"half written").await.expect("write");

        // Another gateway deletes both: one the drive holds, and one that is staged only.
        vfs.delete(&at("/drive/a.txt")).await.expect("delete");
        vfs.delete(&at("/drive/fresh.txt"))
            .await
            .expect("delete a file that is staged only");
        assert_eq!(m.drive.content("/a.txt"), None);
        assert_eq!(m.drive.content("/fresh.txt"), None);

        // Whoever still holds the files finds them until they close, and nothing comes back.
        assert_eq!(m.attr("drive/a.txt").await.size, 6);
        assert_eq!(m.read(fh, 0, 100).await.expect("read"), b"edited");
        m.close(fh).await;
        m.close(fresh).await;
        assert_eq!(
            m.drive.content("/a.txt"),
            None,
            "the edit did not bring the file back"
        );
        assert_eq!(m.drive.content("/fresh.txt"), None);
        m.missing("drive/a.txt").await;
    }

    #[tokio::test]
    async fn a_rename_through_the_vfs_uploads_what_is_staged_and_the_handle_follows() {
        let m = mounted(
            drive(&[("/dir/x.txt", "old"), ("/dir/kept.txt", "kept")]),
            false,
        )
        .await;
        let vfs = m.vfs();
        let fh = m.open("drive/dir/x.txt", O_WRONLY).await.expect("open");
        m.write(fh, 0, b"saved").await.expect("write");

        // Another gateway renames the file an application is editing.
        vfs.rename(&at("/drive/dir/x.txt"), &at("/drive/y.txt"))
            .await
            .expect("rename through the VFS");
        assert_eq!(
            m.drive.content("/y.txt").unwrap(),
            b"saved",
            "what was staged went up first"
        );
        assert_eq!(m.drive.content("/dir/x.txt"), None);

        // A platform that keeps asking under the old name finds the file where it is now.
        assert_eq!(m.attr("drive/dir/x.txt").await.size, 5);
        assert_eq!(m.attr("drive/y.txt").await.size, 5);

        // The handle is at the new name: what is written through it lands there.
        m.write(fh, 5, b"!").await.expect("write");
        m.close(fh).await;
        assert_eq!(m.drive.content("/y.txt").unwrap(), b"saved!");
        assert_eq!(m.drive.content("/dir/x.txt"), None);
    }

    #[tokio::test]
    async fn rename_onto_self_succeeds_and_rename_into_subtree_is_rejected_without_deleting() {
        let m = mounted(drive(&[("/dir/sub/a.txt", "a")]), false).await;
        m.fuse
            .rename(Path::new("drive/dir"), Path::new("drive/dir"), 0)
            .await
            .expect("self rename");
        assert!(m.drive.content("/dir/sub/a.txt").is_some());

        let err = m
            .fuse
            .rename(Path::new("drive/dir"), Path::new("drive/dir/sub"), 0)
            .await
            .expect_err("cannot rename into own child");
        assert!(
            matches!(err, FsError::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidInput),
            "{err:?}"
        );
        assert!(m.drive.content("/dir/sub/a.txt").is_some());
    }

    #[tokio::test]
    async fn staged_mtime_survives_flush_and_read_only_mount_rejects_setattr_mtime() {
        let m = mounted(drive(&[]), false).await;
        let fh = m
            .create("drive/timed.txt", O_WRONLY | O_CREAT)
            .await
            .expect("create");
        m.write(fh, 0, b"payload").await.expect("write");
        let target = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        m.fuse
            .setattr(Path::new("drive/timed.txt"), None, None, Some(target), None)
            .await
            .expect("setattr mtime");
        m.close(fh).await;
        assert_eq!(
            m.drive
                .stat(&at("/timed.txt"))
                .await
                .unwrap()
                .modified_at_ms,
            Some(1_700_000_000_000)
        );

        let ro = mounted(drive(&[("/ro.txt", "hi")]), true).await;
        let err = ro
            .fuse
            .setattr(Path::new("drive/ro.txt"), None, None, Some(target), None)
            .await
            .expect_err("read-only rejects mtime");
        assert!(matches!(err, FsError::ReadOnly), "{err:?}");
    }
}
