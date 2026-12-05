//! Temporary files that stand in for a file until an upload or a copy is complete: an upload
//! body parked on the local disk, or a copy growing beside the file it will replace.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use x_disk_core::ByteStream;
use x_disk_spec::{VfsError, VfsResult};

/// A temporary file a driver writes an upload body to. It disappears when the value is dropped,
/// however the upload ends: by returning, by failing or by being cancelled.
pub(crate) struct StagingFile {
    path: PathBuf,
}

impl StagingFile {
    /// A new empty file in the system temporary directory.
    pub(crate) async fn in_temp_dir() -> VfsResult<Self> {
        Self::create(unique_name()).await
    }

    /// A new empty file beside `target`, on the same volume, so that [`Self::move_to`] is a rename.
    pub(crate) async fn beside(target: &Path) -> VfsResult<Self> {
        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let path = target.with_file_name(format!(
            ".{name}.xdisk-upload-{}-{}.part",
            std::process::id(),
            timestamp_nanos()
        ));
        Self::create(path).await
    }

    /// Creates the file at `path`, refusing to touch one that is already there.
    async fn create(path: PathBuf) -> VfsResult<Self> {
        tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|err| VfsError::Backend(format!("upload staging file failed: {err}")))?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The name of a file beside `target` with nothing at it. A copy into that name creates
    /// the file itself, which is what lets the volume clone the source instead of copying its
    /// bytes. The name is claimed first, so that it cannot be anyone else's.
    pub(crate) async fn reserved_beside(target: &Path) -> VfsResult<Self> {
        let staging = Self::beside(target).await?;
        tokio::fs::remove_file(&staging.path)
            .await
            .map_err(|err| VfsError::Backend(format!("upload staging file failed: {err}")))?;
        Ok(staging)
    }

    /// The file opened for reading and writing, positioned at its start.
    pub(crate) async fn open(&self) -> VfsResult<tokio::fs::File> {
        tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .await
            .map_err(|err| VfsError::Backend(format!("upload staging file failed: {err}")))
    }

    /// Renames the file onto `target`. From then on the file is `target` and outlives this value.
    pub(crate) async fn move_to(mut self, target: &Path) -> VfsResult<()> {
        tokio::fs::rename(&self.path, target)
            .await
            .map_err(|err| VfsError::Backend(format!("upload staging rename failed: {err}")))?;
        self.path.clear();
        Ok(())
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            // Best effort: a file still held open on Windows stays until its last handle closes.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Drains `body` into `file` chunk by chunk and returns how many bytes arrived.
pub(crate) async fn spool_body(
    file: &mut tokio::fs::File,
    body: &mut ByteStream,
) -> VfsResult<u64> {
    let mut size = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        file.write_all(&chunk)
            .await
            .map_err(|err| VfsError::Backend(format!("upload staging write failed: {err}")))?;
        size += chunk.len() as u64;
    }
    file.flush()
        .await
        .map_err(|err| VfsError::Backend(format!("upload staging write failed: {err}")))?;
    Ok(size)
}

/// `x-disk-upload-<pid>-<nanos>.part` in the system temporary directory.
fn unique_name() -> PathBuf {
    std::env::temp_dir().join(format!(
        "x-disk-upload-{}-{}.part",
        std::process::id(),
        timestamp_nanos()
    ))
}

fn timestamp_nanos() -> String {
    format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    )
}

/// What tests need to know about the files left in the temporary directory. Other tests of
/// the same binary spool there too, so a check waits for theirs to come and go.
#[cfg(test)]
pub(crate) mod test_support {
    use std::time::Duration;

    /// Files this process parked in the temporary directory.
    pub(crate) fn staging_files() -> usize {
        let prefix = format!("x-disk-upload-{}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
                    .count()
            })
            .unwrap_or(0)
    }

    /// Waits for the files parked by the caller's own uploads to be removed again.
    pub(crate) async fn assert_staging_removed(baseline: usize) {
        let removed = tokio::time::timeout(Duration::from_secs(5), async {
            while staging_files() > baseline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(
            removed.is_ok(),
            "{} staging files were left behind",
            staging_files() - baseline
        );
    }
}
