//! The namespace of a [`VfsService`] as NFSv3 shows it: `nfsserve`'s [`NFSFileSystem`]
//! (`vfs-semantics.md`, section 16).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use async_trait::async_trait;
use bytes::Bytes;
use nfsserve::nfs::{self, fattr3, ftype3, nfsstat3, nfstime3, sattr3};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use tracing::warn;
use x_disk_cache::{Staging, NO_ROOM};
use x_disk_core::{VfsPath, VfsService};
use x_disk_spec::{EntryKind, EntryMeta, ReadRange, VfsError};

/// The id of the export root, fixed so that the client finds it at mount time.
const ROOT_ID: u64 = 1;

/// The file system the clients are handed: the export root is the VFS root, and every mount
/// is a directory under it.
pub struct NfsOverVfs(Arc<Inner>);

/// What the file system shares between its operations.
struct Inner {
    vfs: Arc<VfsService>,
    /// Where the files the clients write are staged, shared with every gateway of the process.
    staging: Arc<Staging>,
    /// Nothing may be changed when this is set; `nfsserve` refuses the write operations
    /// before they reach here.
    read_only: bool,
    /// The ids the clients know the paths by, in this process's memory only (section 16).
    ids: Mutex<Ids>,
}

struct Ids {
    next: u64,
    by_id: HashMap<u64, VfsPath>,
    by_path: HashMap<String, u64>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn map(err: VfsError) -> nfsstat3 {
    match err {
        VfsError::NotFound(_) => nfsstat3::NFS3ERR_NOENT,
        VfsError::AlreadyExists(_) => nfsstat3::NFS3ERR_EXIST,
        VfsError::IsADirectory(_) => nfsstat3::NFS3ERR_ISDIR,
        VfsError::NotADirectory(_) => nfsstat3::NFS3ERR_NOTDIR,
        VfsError::PermissionDenied(_) => nfsstat3::NFS3ERR_PERM,
        VfsError::InvalidPath(_) => nfsstat3::NFS3ERR_ACCES,
        VfsError::InvalidRange { .. } => nfsstat3::NFS3ERR_INVAL,
        VfsError::Unsupported(_) => nfsstat3::NFS3ERR_NOTSUPP,
        VfsError::Backend(ref text) if text == NO_ROOM => nfsstat3::NFS3ERR_NOSPC,
        other => {
            warn!(error = %other, "an NFS request failed with what the VFS had to say");
            nfsstat3::NFS3ERR_IO
        }
    }
}

/// Who owns everything, as the drive keeps no owners: whoever runs the server (section 16).
#[cfg(unix)]
fn owner() -> (u32, u32) {
    (unsafe { libc::getuid() }, unsafe { libc::getgid() })
}

#[cfg(not(unix))]
fn owner() -> (u32, u32) {
    (0, 0)
}

fn attr(id: u64, meta: &EntryMeta) -> fattr3 {
    let (seconds, nseconds) = meta
        .modified_at_ms
        .filter(|&ms| ms >= 0)
        .map_or((0, 0), |ms| {
            ((ms / 1000) as u32, ((ms % 1000) * 1_000_000) as u32)
        });
    let time = nfstime3 { seconds, nseconds };
    let (uid, gid) = owner();
    let directory = meta.kind == EntryKind::Directory;
    fattr3 {
        ftype: if directory {
            ftype3::NF3DIR
        } else {
            ftype3::NF3REG
        },
        // Everything is writable: the drive keeps no modes, and the client is its only user.
        mode: if directory { 0o40_777 } else { 0o100_666 },
        nlink: 1,
        uid,
        gid,
        size: meta.size,
        used: meta.size,
        rdev: Default::default(),
        fsid: 1,
        fileid: id,
        atime: time,
        mtime: time,
        ctime: time,
    }
}

impl NfsOverVfs {
    /// The file system over `vfs`, staging what the clients write in `staging`; the clients
    /// change nothing when `read_only` is set.
    pub fn new(vfs: Arc<VfsService>, staging: Arc<Staging>, read_only: bool) -> Self {
        let mut by_id = HashMap::new();
        by_id.insert(ROOT_ID, VfsPath::root());
        let mut by_path = HashMap::new();
        by_path.insert(VfsPath::root().as_str().to_owned(), ROOT_ID);
        Self(Arc::new(Inner {
            vfs,
            staging,
            read_only,
            ids: Mutex::new(Ids {
                next: ROOT_ID + 1,
                by_id,
                by_path,
            }),
        }))
    }

    fn path_of(&self, id: u64) -> Result<VfsPath, nfsstat3> {
        lock(&self.0.ids)
            .by_id
            .get(&id)
            .cloned()
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    /// The id of `path`, handed out once and kept for the paths the clients have seen.
    fn register(&self, path: &VfsPath) -> u64 {
        let mut ids = lock(&self.0.ids);
        if let Some(id) = ids.by_path.get(path.as_str()) {
            return *id;
        }
        let id = ids.next;
        ids.next += 1;
        ids.by_id.insert(id, path.clone());
        ids.by_path.insert(path.as_str().to_owned(), id);
        id
    }

    /// Drops the ids of `path` and of everything below it.
    fn forget(&self, path: &VfsPath) {
        let below = format!("{}/", path.as_str());
        let mut ids = lock(&self.0.ids);
        let gone: Vec<u64> = ids
            .by_path
            .iter()
            .filter(|(name, _)| name.as_str() == path.as_str() || name.starts_with(&below))
            .map(|(_, id)| *id)
            .collect();
        for id in gone {
            if let Some(old) = ids.by_id.remove(&id) {
                ids.by_path.remove(old.as_str());
            }
        }
    }

    fn is_noise_name(name: &str) -> bool {
        name == ".DS_Store" || name.starts_with("._")
    }

    /// The ids of `from` and its descendants follow it to `to`; what `to` replaced loses its
    /// own.
    fn relocate(&self, from: &VfsPath, to: &VfsPath) {
        let from_below = format!("{}/", from.as_str());
        let to_below = format!("{}/", to.as_str());
        let mut ids = lock(&self.0.ids);
        let moved: Vec<(u64, VfsPath)> = ids
            .by_id
            .iter()
            .filter(|(_, path)| {
                path.as_str() == from.as_str() || path.as_str().starts_with(&from_below)
            })
            .map(|(id, path)| (*id, path.clone()))
            .collect();
        let replaced: Vec<u64> = ids
            .by_path
            .iter()
            .filter(|(name, _)| name.as_str() == to.as_str() || name.starts_with(&to_below))
            .map(|(_, id)| *id)
            .collect();
        for id in replaced {
            if let Some(old) = ids.by_id.remove(&id) {
                ids.by_path.remove(old.as_str());
            }
        }
        for (id, old) in moved {
            let rest = old.as_str().strip_prefix(from.as_str()).unwrap_or_default();
            let fresh = VfsPath::parse(&format!("{}{}", to.as_str(), rest)).expect("a valid path");
            ids.by_path.remove(old.as_str());
            ids.by_path.insert(fresh.as_str().to_owned(), id);
            ids.by_id.insert(id, fresh);
        }
    }

    /// The path one name below `dirid`, with the names that reach neither the VFS nor the
    /// drive refused outright (section 16).
    fn child(&self, dirid: u64, name: &nfs::nfsstring) -> Result<VfsPath, nfsstat3> {
        let base = self.path_of(dirid)?;
        let name = std::str::from_utf8(&name.0).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.len() > 255
            || name == ".DS_Store"
            || name.starts_with("._")
        {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        base.join(name).map_err(map)
    }

    /// Creates a file: an empty object is on the drive at once, so the name exists for every
    /// gateway before anything is written (section 16).
    async fn create_file(
        &self,
        dirid: u64,
        filename: &nfs::nfsstring,
    ) -> Result<(u64, fattr3), nfsstat3> {
        let path = self.child(dirid, filename)?;
        match self.0.vfs.stat(&path).await {
            Ok(_) => return Err(nfsstat3::NFS3ERR_EXIST),
            Err(VfsError::NotFound(_)) => {}
            Err(err) => return Err(map(err)),
        }
        self.0.vfs.write(&path, Bytes::new()).await.map_err(map)?;
        let id = self.register(&path);
        Ok((id, self.getattr(id).await?))
    }

    /// The staged copy of `path`, holding the drive's content unless it was created just now.
    async fn staged_of(&self, path: &VfsPath) -> Result<Arc<x_disk_cache::Staged>, nfsstat3> {
        self.0.staging.open_write(path, false).await.map_err(map)
    }
}

#[async_trait]
impl NFSFileSystem for NfsOverVfs {
    fn capabilities(&self) -> VFSCapabilities {
        if self.0.read_only {
            VFSCapabilities::ReadOnly
        } else {
            VFSCapabilities::ReadWrite
        }
    }

    fn root_dir(&self) -> nfs::fileid3 {
        ROOT_ID
    }

    async fn lookup(
        &self,
        dirid: nfs::fileid3,
        filename: &nfs::filename3,
    ) -> Result<nfs::fileid3, nfsstat3> {
        let path = self.child(dirid, filename)?;
        match self.0.vfs.stat(&path).await {
            Ok(_) => Ok(self.register(&path)),
            Err(VfsError::NotFound(_)) => {
                self.forget(&path);
                Err(nfsstat3::NFS3ERR_NOENT)
            }
            Err(err) => Err(map(err)),
        }
    }

    async fn getattr(&self, id: nfs::fileid3) -> Result<fattr3, nfsstat3> {
        let path = self.path_of(id)?;
        // What a gateway stages for the file counts before what the drive holds (section 12).
        let meta = self.0.vfs.stat(&path).await.map_err(map)?;
        Ok(attr(id, &meta))
    }

    async fn setattr(&self, id: nfs::fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let path = self.path_of(id)?;
        if self.0.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        // Apply size changes before mtime so resizing does not discard pending_mtime.
        if let nfs::set_size3::size(size) = setattr.size {
            let meta = self.0.vfs.stat(&path).await.map_err(map)?;
            if meta.kind == EntryKind::Directory {
                return Err(nfsstat3::NFS3ERR_ISDIR);
            }
            match self.0.vfs.accepts_writes(&path) {
                Ok(true) => {}
                Ok(false) => return Err(nfsstat3::NFS3ERR_ROFS),
                Err(err) => return Err(map(err)),
            }
            if size == 0 && self.0.staging.staged_size(&path).is_none() {
                self.0.vfs.write(&path, Bytes::new()).await.map_err(map)?;
            } else {
                let staged = self.staged_of(&path).await?;
                staged.resize(size).await.map_err(map)?;
            }
        }
        // A modified time reaches the drive when it keeps one (section 4); what it cannot is
        // accepted and dropped.
        let mtime_ms = match setattr.mtime {
            nfs::set_mtime::SET_TO_CLIENT_TIME(at) => {
                Some(i64::from(at.seconds) * 1000 + i64::from(at.nseconds / 1_000_000))
            }
            nfs::set_mtime::SET_TO_SERVER_TIME => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)),
            _ => None,
        };
        if let Some(ms) = mtime_ms {
            if !self.0.staging.note_mtime(&path, ms).await {
                let _ = self.0.vfs.set_mtime(&path, ms).await;
            }
        }
        self.getattr(id).await
    }

    async fn read(
        &self,
        id: nfs::fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let path = self.path_of(id)?;
        // The size is the staged one while there is staged content (section 12).
        let size = self.0.vfs.stat(&path).await.map_err(map)?.size;
        let available = size.saturating_sub(offset);
        if available == 0 {
            return Ok((Vec::new(), true));
        }
        let want = u64::from(count).min(available);
        let data = match self
            .0
            .vfs
            .read_range(&path, ReadRange::slice(offset, want))
            .await
        {
            Ok(data) => data,
            // The file got shorter since it was asked how long it is: nothing is left.
            Err(VfsError::InvalidRange { .. }) => return Ok((Vec::new(), true)),
            Err(err) => return Err(map(err)),
        };
        let eof = offset.saturating_add(data.len() as u64) >= size;
        Ok((data.to_vec(), eof))
    }

    async fn write(&self, id: nfs::fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        if self.0.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let path = self.path_of(id)?;
        let meta = self.0.vfs.stat(&path).await.map_err(map)?;
        if meta.kind == EntryKind::Directory {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        match self.0.vfs.accepts_writes(&path) {
            Ok(true) => {}
            Ok(false) => return Err(nfsstat3::NFS3ERR_ROFS),
            Err(err) => return Err(map(err)),
        }
        let staged = self.staged_of(&path).await?;
        staged.write_at(offset, data).await.map_err(map)?;
        self.getattr(id).await
    }

    async fn create(
        &self,
        dirid: nfs::fileid3,
        filename: &nfs::filename3,
        _attr: sattr3,
    ) -> Result<(nfs::fileid3, fattr3), nfsstat3> {
        self.create_file(dirid, filename).await
    }

    async fn create_exclusive(
        &self,
        dirid: nfs::fileid3,
        filename: &nfs::filename3,
    ) -> Result<nfs::fileid3, nfsstat3> {
        self.create_file(dirid, filename).await.map(|(id, _)| id)
    }

    async fn mkdir(
        &self,
        dirid: nfs::fileid3,
        dirname: &nfs::filename3,
    ) -> Result<(nfs::fileid3, fattr3), nfsstat3> {
        let path = self.child(dirid, dirname)?;
        self.0.vfs.mkdir(&path).await.map_err(map)?;
        let id = self.register(&path);
        Ok((id, self.getattr(id).await?))
    }

    async fn remove(&self, dirid: nfs::fileid3, filename: &nfs::filename3) -> Result<(), nfsstat3> {
        if self.0.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let path = self.child(dirid, filename)?;
        // What was staged for it is kept from uploading by the VFS itself (section 12).
        self.0.vfs.delete(&path).await.map_err(map)?;
        self.forget(&path);
        Ok(())
    }

    async fn rename(
        &self,
        from_dirid: nfs::fileid3,
        from_filename: &nfs::filename3,
        to_dirid: nfs::fileid3,
        to_filename: &nfs::filename3,
    ) -> Result<(), nfsstat3> {
        if self.0.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let from = self.child(from_dirid, from_filename)?;
        let to = self.child(to_dirid, to_filename)?;
        if from != to {
            let from_meta = self.0.vfs.stat(&from).await.map_err(map)?;
            if from_meta.kind == EntryKind::Directory {
                if let Ok(to_meta) = self.0.vfs.stat(&to).await {
                    if to_meta.kind == EntryKind::Directory {
                        let children = self.0.vfs.list(&to).await.map_err(map)?;
                        if children
                            .iter()
                            .any(|child| !Self::is_noise_name(&child.name))
                        {
                            return Err(nfsstat3::NFS3ERR_NOTEMPTY);
                        }
                        self.0.vfs.delete(&to).await.map_err(map)?;
                    }
                }
            }
        }
        // What is staged goes up before the name changes: the VFS does it (section 12), and
        // NFS has no close for the client to tell when it was done.
        self.0.vfs.rename(&from, &to).await.map_err(map)?;
        self.relocate(&from, &to);
        Ok(())
    }

    async fn readdir(
        &self,
        dirid: nfs::fileid3,
        start_after: nfs::fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let path = self.path_of(dirid)?;
        let listed = self.0.vfs.list(&path).await.map_err(map)?;
        let mut entries: Vec<(String, u64, EntryMeta)> = Vec::with_capacity(listed.len());
        for meta in listed {
            // The noise the OS writes next to files never reaches the drive (section 4).
            if meta.name == ".DS_Store" || meta.name.starts_with("._") {
                continue;
            }
            let child = path.join(&meta.name).map_err(map)?;
            let id = self.register(&child);
            entries.push((meta.name.clone(), id, meta));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let start = if start_after == 0 {
            0
        } else {
            entries
                .iter()
                .position(|entry| entry.1 == start_after)
                .map(|at| at + 1)
                .ok_or(nfsstat3::NFS3ERR_BAD_COOKIE)?
        };
        let page: Vec<_> = entries[start..]
            .iter()
            .take(max_entries.max(1))
            .cloned()
            .collect();
        let end = start + page.len() >= entries.len();
        Ok(ReadDirResult {
            entries: page
                .into_iter()
                .map(|(name, id, meta)| DirEntry {
                    fileid: id,
                    name: nfs::nfsstring(name.into_bytes()),
                    attr: attr(id, &meta),
                })
                .collect(),
            end,
        })
    }

    async fn symlink(
        &self,
        _dirid: nfs::fileid3,
        _linkname: &nfs::filename3,
        _symlink: &nfs::nfspath3,
        _attr: &sattr3,
    ) -> Result<(nfs::fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: nfs::fileid3) -> Result<nfs::nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}
