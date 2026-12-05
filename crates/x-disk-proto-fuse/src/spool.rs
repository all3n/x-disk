//! Local staging copies of the files an application edits through the mount.
//!
//! An object store replaces whole objects, so a file is not written through to the drive as it
//! is edited: its content is fetched into a staging file once, the edits land there, and the
//! result is uploaded as a whole when the application flushes or closes the file.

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

/// Keeps the staging file names of one process apart.
static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Spool {
    path: PathBuf,
    file: tokio::fs::File,
    /// Bytes staged so far.
    len: u64,
}

impl Spool {
    /// Creates an empty staging file under `dir`.
    pub(crate) async fn create(dir: &Path) -> io::Result<Self> {
        tokio::fs::create_dir_all(dir).await?;
        // The name carries the process id and a counter; a file left behind by an earlier
        // process that had the same id is skipped.
        for _ in 0..16 {
            let seq = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{}-{seq}.part", std::process::id()));
            let created = tokio::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .await;
            match created {
                Ok(file) => return Ok(Self { path, file, len: 0 }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free staging file name",
        ))
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Fetches what the drive holds at `path` into the staging file: the first `limit` bytes,
    /// or all of it. Reading less than expected is an error, never a silently shorter file.
    pub(crate) async fn fetch(
        &mut self,
        vfs: &VfsService,
        path: &VfsPath,
        limit: Option<u64>,
    ) -> Result<(), VfsError> {
        // The size comes from the drive itself: a stale cached one would cut the file short.
        let size = vfs.stat_with(path, CacheMode::Bypass).await?.size;
        let want = limit.unwrap_or(u64::MAX).min(size);
        let mut offset = 0;
        while offset < want {
            let asked = GATEWAY_CHUNK.min(want - offset);
            let chunk = vfs
                .read_range(path, ReadRange::slice(offset, asked))
                .await?;
            if chunk.is_empty() {
                break;
            }
            self.file.write_all(&chunk).await.map_err(staging)?;
            offset += chunk.len() as u64;
        }
        if offset < want {
            return Err(VfsError::Internal(format!(
                "{path} holds fewer bytes than it reports while it is being fetched"
            )));
        }
        self.len = offset;
        self.file.rewind().await.map_err(staging)?;
        Ok(())
    }

    /// Overwrites the bytes at `offset`; a gap left between the end of the file and `offset`
    /// reads back as zeros.
    pub(crate) async fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), VfsError> {
        self.file
            .seek(io::SeekFrom::Start(offset))
            .await
            .map_err(staging)?;
        self.file.write_all(data).await.map_err(staging)?;
        self.len = self.len.max(offset.saturating_add(data.len() as u64));
        Ok(())
    }

    /// Reads at most `size` bytes starting at `offset`; at or past the end there is nothing.
    pub(crate) async fn read_at(&mut self, offset: u64, size: usize) -> Result<Vec<u8>, VfsError> {
        let want = self.len.saturating_sub(offset).min(size as u64);
        if want == 0 {
            return Ok(Vec::new());
        }
        let mut data = vec![0; want as usize];
        self.file
            .seek(io::SeekFrom::Start(offset))
            .await
            .map_err(staging)?;
        self.file.read_exact(&mut data).await.map_err(staging)?;
        Ok(data)
    }

    /// Grows (with zeros) or cuts the staged content to `len` bytes.
    pub(crate) async fn resize(&mut self, len: u64) -> Result<(), VfsError> {
        self.file.set_len(len).await.map_err(staging)?;
        self.len = len;
        Ok(())
    }

    /// Replaces what the drive holds at `path` with the staged content.
    pub(crate) async fn upload(
        &self,
        vfs: &VfsService,
        path: &VfsPath,
    ) -> Result<EntryMeta, VfsError> {
        let file = tokio::fs::File::open(&self.path).await.map_err(staging)?;
        vfs.write_stream(path, Box::pin(chunks(file, self.len)), Some(self.len))
            .await
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        // Whatever a crash leaves behind is the temp directory cleaner's business.
        let _ = std::fs::remove_file(&self.path);
    }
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
                Ok(0) => break,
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
