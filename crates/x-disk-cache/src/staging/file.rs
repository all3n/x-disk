//! The local copy of one file while a gateway writes it.
//!
//! An object store replaces whole objects, so a file is not written through to the drive as it
//! is edited: its content is fetched into this file once, the edits land here, and the result
//! is uploaded as a whole.

use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use bytes::Bytes;
use futures::{stream, Stream};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use x_disk_core::{CacheMode, VfsPath, VfsService, GATEWAY_CHUNK};
use x_disk_spec::{EntryMeta, ReadRange, VfsError};

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// The local copy of one file while a gateway writes it.
pub struct StagingFile {
    on_disk: PathBuf,
    file: Option<tokio::fs::File>,
    /// Bytes staged so far.
    len: u64,
}

impl StagingFile {
    /// Creates an empty staging file under `dir`.
    pub async fn create(dir: &Path) -> io::Result<Self> {
        tokio::fs::create_dir_all(dir).await?;
        // The name carries the process id and a counter; a file left behind by an earlier
        // process that had the same id is skipped.
        for _ in 0..16 {
            let seq = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let on_disk = dir.join(file_name(std::process::id(), seq));
            let created = tokio::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&on_disk)
                .await;
            match created {
                Ok(file) => {
                    return Ok(Self {
                        on_disk,
                        file: Some(file),
                        len: 0,
                    })
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free staging file name",
        ))
    }

    /// How many bytes are staged.
    pub fn size(&self) -> u64 {
        self.len
    }

    /// Where the staged content is, for whoever else has to read it.
    pub fn on_disk(&self) -> &Path {
        &self.on_disk
    }

    /// Fetches what the drive holds at `path` into the staging file: the first `limit` bytes,
    /// or all of it. Reading less than expected is an error, never a silently shorter file.
    pub async fn fetch(
        &mut self,
        vfs: &VfsService,
        path: &VfsPath,
        limit: Option<u64>,
    ) -> Result<(), VfsError> {
        // The size comes from the drive itself: a stale cached one would cut the file short.
        let size = vfs.stat_with(path, CacheMode::Bypass).await?.size;
        self.fetch_sized(vfs, path, size, limit).await
    }

    /// [`fetch`](Self::fetch) for a file the caller has just asked the drive about, `size`
    /// bytes long, so that the drive is not asked twice.
    pub async fn fetch_sized(
        &mut self,
        vfs: &VfsService,
        path: &VfsPath,
        size: u64,
        limit: Option<u64>,
    ) -> Result<(), VfsError> {
        let want = limit.unwrap_or(u64::MAX).min(size);
        {
            let file = self.file_mut()?;
            file.set_len(0).await.map_err(staging)?;
            file.rewind().await.map_err(staging)?;
        }
        self.len = 0;
        let mut offset = 0;
        while offset < want {
            let asked = GATEWAY_CHUNK.min(want - offset);
            let chunk = vfs
                .read_range(path, ReadRange::slice(offset, asked))
                .await?;
            if chunk.is_empty() {
                break;
            }
            if (chunk.len() as u64) > asked {
                return Err(VfsError::Internal(format!(
                    "{path} returned more bytes than requested while it is being fetched"
                )));
            }
            self.file_mut()?.write_all(&chunk).await.map_err(staging)?;
            offset += chunk.len() as u64;
        }
        if offset != want {
            return Err(VfsError::Internal(format!(
                "{path} holds fewer bytes than it reports while it is being fetched"
            )));
        }
        let file = self.file_mut()?;
        file.flush().await.map_err(staging)?;
        file.rewind().await.map_err(staging)?;
        self.len = offset;
        Ok(())
    }

    /// Overwrites the bytes at `offset`; a gap left between the end of the file and `offset`
    /// reads back as zeros.
    pub async fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), VfsError> {
        if data.is_empty() {
            return Ok(());
        }
        let file = self.file_mut()?;
        file.seek(io::SeekFrom::Start(offset))
            .await
            .map_err(staging)?;
        file.write_all(data).await.map_err(staging)?;
        file.flush().await.map_err(staging)?;
        self.len = self.len.max(offset.saturating_add(data.len() as u64));
        Ok(())
    }

    /// Reads at most `size` bytes starting at `offset`; at or past the end there is nothing.
    pub async fn read_at(&mut self, offset: u64, size: usize) -> Result<Vec<u8>, VfsError> {
        let want = self.len.saturating_sub(offset).min(size as u64);
        if want == 0 {
            return Ok(Vec::new());
        }
        let mut data = vec![0; want as usize];
        let file = self.file_mut()?;
        file.seek(io::SeekFrom::Start(offset))
            .await
            .map_err(staging)?;
        file.read_exact(&mut data).await.map_err(staging)?;
        Ok(data)
    }

    /// Grows (with zeros) or cuts the staged content to `len` bytes.
    pub async fn resize(&mut self, len: u64) -> Result<(), VfsError> {
        let file = self.file_mut()?;
        file.set_len(len).await.map_err(staging)?;
        file.flush().await.map_err(staging)?;
        self.len = len;
        Ok(())
    }

    /// Replaces what the drive holds at `path` with the staged content.
    pub async fn upload(&self, vfs: &VfsService, path: &VfsPath) -> Result<EntryMeta, VfsError> {
        let file = tokio::fs::File::open(&self.on_disk)
            .await
            .map_err(staging)?;
        // The upload of what the caller staged itself: what else is staged at `path` is left
        // alone, instead of being dropped as a write through would drop it.
        vfs.write_back(path, Box::pin(chunks(file, self.len)), Some(self.len))
            .await
    }

    fn file_mut(&mut self) -> Result<&mut tokio::fs::File, VfsError> {
        self.file
            .as_mut()
            .ok_or_else(|| VfsError::Internal("local staging file is already closed".to_string()))
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        // Close the open file handle before unlinking (required on Windows).
        drop(self.file.take());
        // Whatever a crash leaves behind is swept when the staging is next opened.
        let _ = std::fs::remove_file(&self.on_disk);
    }
}

/// The name of the staging file number `seq` of the process `pid`.
pub(super) fn file_name(pid: u32, seq: u64) -> String {
    format!("{pid}-{seq}.part")
}

/// The staging file as a stream of chunks no larger than [`GATEWAY_CHUNK`].
fn chunks(
    file: tokio::fs::File,
    len: u64,
) -> impl Stream<Item = Result<Bytes, VfsError>> + Send + 'static {
    stream::unfold((file, len), |(mut file, remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let mut chunk = vec![0u8; GATEWAY_CHUNK.min(remaining) as usize];
        let mut filled = 0;
        while filled < chunk.len() {
            match file.read(&mut chunk[filled..]).await {
                Ok(0) => {
                    return Some((
                        Err(VfsError::Internal(
                            "local staging file ended before expected length".to_string(),
                        )),
                        (file, 0),
                    ));
                }
                Ok(read) => filled += read,
                Err(err) => return Some((Err(staging(err)), (file, 0))),
            }
        }
        let left = remaining.saturating_sub(filled as u64);
        Some((Ok(Bytes::from(chunk)), (file, left)))
    })
}

fn staging(err: io::Error) -> VfsError {
    VfsError::Internal(format!("local staging file: {err}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use async_trait::async_trait;
    use x_disk_core::{ByteStream, StorageDriver};
    use x_disk_spec::{DriverCapabilities, DriverKind, EntryKind, VfsResult};

    use super::*;

    /// A drive that holds what it was last given, and says how often it was asked.
    struct Drive {
        content: std::sync::Mutex<Vec<u8>>,
        reads: AtomicU64,
        writes: AtomicU64,
        /// Set when the drive is to announce more than it gives.
        holds_back: AtomicBool,
        stats: AtomicU64,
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
            self.stats.fetch_add(1, Ordering::SeqCst);
            if path.is_root() {
                return Ok(EntryMeta {
                    path: "/".to_string(),
                    name: "/".to_string(),
                    kind: EntryKind::Directory,
                    size: 0,
                    etag: None,
                    mime_type: None,
                    modified_at_ms: None,
                });
            }
            if path.as_str() != "/file" {
                return Err(VfsError::NotFound(path.to_string()));
            }
            Ok(EntryMeta {
                path: "/file".to_string(),
                name: "file".to_string(),
                kind: EntryKind::File,
                size: self.content.lock().unwrap().len() as u64,
                etag: None,
                mime_type: None,
                modified_at_ms: None,
            })
        }

        async fn list(&self, path: &VfsPath) -> VfsResult<Vec<EntryMeta>> {
            Ok(match path.is_root() {
                true => vec![self.stat(&VfsPath::parse("/file").unwrap()).await?],
                false => Vec::new(),
            })
        }

        async fn read_range(&self, _path: &VfsPath, range: ReadRange) -> VfsResult<Bytes> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.holds_back.load(Ordering::SeqCst) {
                return Ok(Bytes::new());
            }
            let content = self.content.lock().unwrap();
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
            _path: &VfsPath,
            mut body: ByteStream,
            _size_hint: Option<u64>,
        ) -> VfsResult<EntryMeta> {
            use futures::StreamExt;

            self.writes.fetch_add(1, Ordering::SeqCst);
            let mut data = Vec::new();
            while let Some(chunk) = body.next().await {
                data.extend_from_slice(&chunk?);
            }
            *self.content.lock().unwrap() = data;
            self.stat(&VfsPath::parse("/file").unwrap()).await
        }

        async fn write(&self, path: &VfsPath, data: Bytes) -> VfsResult<EntryMeta> {
            self.write_stream(
                path,
                Box::pin(futures::stream::once(async move { Ok(data) })),
                None,
            )
            .await
        }

        async fn mkdir(&self, _path: &VfsPath) -> VfsResult<EntryMeta> {
            Err(VfsError::Unsupported("no directories here".to_string()))
        }

        async fn delete(&self, _path: &VfsPath) -> VfsResult<()> {
            Err(VfsError::Unsupported("nothing is deleted here".to_string()))
        }
    }

    fn drive() -> (Arc<VfsService>, Arc<Drive>) {
        let drive = Arc::new(Drive {
            content: std::sync::Mutex::new(b"0123456789".to_vec()),
            reads: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            holds_back: AtomicBool::new(false),
            stats: AtomicU64::new(0),
        });
        let vfs = Arc::new(VfsService::new());
        vfs.mount(VfsPath::parse("/drive").unwrap(), drive.clone())
            .unwrap();
        (vfs, drive)
    }

    #[tokio::test]
    async fn a_staging_file_takes_the_drive_and_gives_it_back_whole() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let file = VfsPath::parse("/drive/file").unwrap();

        let mut staged = StagingFile::create(dir.path()).await.unwrap();
        assert_eq!(staged.size(), 0);
        staged.fetch(&vfs, &file, None).await.unwrap();
        assert_eq!(staged.size(), 10);

        // Edits land where they are told to, and a gap reads back as zeros.
        staged.write_at(3, b"AB").await.unwrap();
        staged.write_at(12, b"C").await.unwrap();
        assert_eq!(staged.size(), 13);
        assert_eq!(staged.read_at(0, 100).await.unwrap(), b"012AB56789\0\0C");

        // Uploading is one write of the whole content, and what was fetched is what the
        // drive was asked for.
        staged.upload(&vfs, &file).await.unwrap();
        assert_eq!(drive.writes.load(Ordering::SeqCst), 1);
        assert_eq!(drive.content.lock().unwrap().as_slice(), b"012AB56789\0\0C");

        // Cutting and extending.
        staged.resize(4).await.unwrap();
        assert_eq!(staged.read_at(0, 100).await.unwrap(), b"012A");
        staged.resize(6).await.unwrap();
        assert_eq!(staged.read_at(0, 100).await.unwrap(), b"012A\0\0");
    }

    #[tokio::test]
    async fn a_staging_file_fetches_what_the_drive_actually_holds_and_no_less() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let file = VfsPath::parse("/drive/file").unwrap();
        // The drive announces ten bytes and gives none.
        drive.holds_back.store(true, Ordering::SeqCst);
        let mut staged = StagingFile::create(dir.path()).await.unwrap();
        let error = staged.fetch(&vfs, &file, None).await.unwrap_err();
        assert!(error.to_string().contains("holds fewer bytes"), "{error}");
        assert_eq!(staged.size(), 0);

        // Only the head is asked for when a limit is given.
        drive.holds_back.store(false, Ordering::SeqCst);
        let reads_before = drive.reads.load(Ordering::SeqCst);
        staged.fetch(&vfs, &file, Some(4)).await.unwrap();
        assert_eq!(staged.read_at(0, 100).await.unwrap(), b"0123");
        assert_eq!(drive.reads.load(Ordering::SeqCst), reads_before + 1);
    }

    #[tokio::test]
    async fn a_staging_file_fetches_the_size_it_is_given_without_asking_again() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let file = VfsPath::parse("/drive/file").unwrap();

        let mut staged = StagingFile::create(dir.path()).await.unwrap();
        staged.fetch_sized(&vfs, &file, 10, Some(4)).await.unwrap();
        assert_eq!(staged.read_at(0, 100).await.unwrap(), b"0123");
        assert_eq!(
            drive.stats.load(Ordering::SeqCst),
            0,
            "asked the drive again"
        );
    }

    #[tokio::test]
    async fn a_staging_file_is_gone_once_it_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let staged = StagingFile::create(dir.path()).await.unwrap();
        let on_disk = staged.on_disk().to_path_buf();
        assert!(on_disk.exists());
        drop(staged);
        assert!(!on_disk.exists(), "{on_disk:?} is still there");
    }

    #[tokio::test]
    async fn empty_write_past_eof_is_a_no_op_and_large_write_flushes_before_upload() {
        let (vfs, drive) = drive();
        let dir = tempfile::tempdir().unwrap();
        let file = VfsPath::parse("/drive/file").unwrap();

        let mut staged = StagingFile::create(dir.path()).await.unwrap();
        staged.write_at(1024, b"").await.unwrap();
        assert_eq!(staged.size(), 0);
        staged.upload(&vfs, &file).await.unwrap();
        assert!(drive.content.lock().unwrap().is_empty());

        let payload = vec![0x5a_u8; 3 * 1024 * 1024];
        staged.write_at(0, &payload).await.unwrap();
        staged.upload(&vfs, &file).await.unwrap();
        assert_eq!(*drive.content.lock().unwrap(), payload);
    }

    #[tokio::test]
    async fn chunks_errors_on_premature_eof_instead_of_looping_forever() {
        use futures::StreamExt;

        let dir = tempfile::tempdir().unwrap();
        let mut staged = StagingFile::create(dir.path()).await.unwrap();
        staged.write_at(0, b"abc").await.unwrap();
        // Truncate the underlying file on disk behind `staged.len`.
        std::fs::OpenOptions::new()
            .write(true)
            .open(staged.on_disk())
            .unwrap()
            .set_len(1)
            .unwrap();
        let reader = tokio::fs::File::open(staged.on_disk()).await.unwrap();
        let results: Vec<_> = chunks(reader, 3).collect().await;
        assert_eq!(results.len(), 1);
        assert!(matches!(results[0], Err(VfsError::Internal(_))));
    }
}
