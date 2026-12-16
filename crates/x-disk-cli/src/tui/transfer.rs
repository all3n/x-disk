//! A file on its way between this host and a drive of the server's: read and written a block
//! at a time, so that the size of the file is not the size of the memory; telling how far it
//! has got; and stopping when asked, leaving nothing half done.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::{stream, Stream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use super::message::{Message, Told};
use crate::client::{request_failure, ApiClient, ClientError};
use crate::local_mount::host_home_dir;

/// How much is read or written at a time.
pub(crate) const BLOCK: u64 = 1 << 20;

/// Which way a file goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    /// From this host to the server.
    Up,
    /// From the server to this host.
    Down,
}

/// How a transfer stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stand {
    /// Waiting for the one before it.
    Waiting,
    Going,
    Ended(Came),
}

/// What came of a transfer in the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Came {
    Well,
    Stopped,
    Badly(Fault),
}

/// Why a transfer did not come off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fault {
    /// The server did not take it, or could not be reached.
    Server(ClientError),
    /// Something on this host went wrong: a file is not there, or cannot be written.
    Local(String),
    /// There is a file where this one would be written: it takes saying so to write over it.
    There,
    /// It was stopped.
    Stopped,
}

/// A transfer as the console keeps it: one file on its way, and how far it has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Transfer {
    pub(crate) id: u64,
    pub(crate) way: Way,
    /// The file on this host, as the user wrote it, and the file on the server.
    pub(crate) host: String,
    pub(crate) server: String,
    /// A file where this one would be written is written over.
    pub(crate) over: bool,
    pub(crate) total: Option<u64>,
    pub(crate) done: u64,
    pub(crate) how: Stand,
}

impl Transfer {
    /// The file's name, whichever end it comes from.
    pub(crate) fn name(&self) -> &str {
        let whole = match self.way {
            Way::Up => &self.host,
            Way::Down => &self.server,
        };
        whole
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(whole)
    }

    /// How much of it has gone over, in percent, once that is anything to say.
    pub(crate) fn percent(&self) -> Option<u64> {
        let total = self.total?;
        (total > 0).then(|| 100 * self.done / total)
    }
}

/// Carries the file of `transfer`, telling how it goes, until it is there, goes wrong, or
/// `stop` says to leave off. One at a time: the console sees to that.
pub(crate) async fn carry(
    api: &ApiClient,
    transfer: &Transfer,
    stop: &mut watch::Receiver<bool>,
    tell: &mpsc::Sender<Message>,
) -> Result<(), Fault> {
    match transfer.way {
        Way::Up => put_up(api, transfer, stop, tell).await,
        Way::Down => take_down(api, transfer, stop, tell).await,
    }
}

/// What the reading of a file has come to, for whoever is left holding the request once
/// the reading has given up.
#[derive(Debug, Default)]
struct Progress {
    /// How much has been read.
    done: u64,
    /// What went wrong with the reading, the way it said so itself.
    wrong: Option<String>,
}

/// Writes the file of this host to the server, a block at a time. Stopped on the way, the
/// request is left short of what it promised, and the server keeps nothing of it
/// (`vfs-semantics.md`, section 3).
async fn put_up(
    api: &ApiClient,
    transfer: &Transfer,
    stop: &mut watch::Receiver<bool>,
    tell: &mpsc::Sender<Message>,
) -> Result<(), Fault> {
    let from = on_host(&transfer.host)?;
    // 先看它是什么再打开：Windows 上打开目录本来就报拒绝访问，等到打开之后才分拣的话，
    // 两端给出的说法就不一样了。
    let meta = tokio::fs::metadata(&from)
        .await
        .map_err(|err| Fault::Local(format!("打不开 {}：{err}", transfer.host)))?;
    // A directory is not written, nor anything else that is not a file.
    if !meta.is_file() {
        return Err(Fault::Local(format!("{} 不是一个文件", transfer.host)));
    }
    let file = tokio::fs::File::open(&from)
        .await
        .map_err(|err| Fault::Local(format!("打不开 {}：{err}", transfer.host)))?;
    let total = meta.len();
    let progress = Arc::new(Mutex::new(Progress::default()));
    let blocks = blocks(
        file,
        transfer.id,
        total,
        stop.clone(),
        tell.clone(),
        Arc::clone(&progress),
    );
    let request = api.upload(
        &transfer.server,
        Some(total),
        reqwest::Body::wrap_stream(blocks),
    );
    let sent = tokio::select! {
        biased;
        _ = stopped(stop) => return Err(Fault::Stopped),
        sent = api.sent(request) => sent,
    };
    let progress = progress
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    read_came_of(sent, &progress, &transfer.host, total)
}

/// What came of an upload whose request is over, from what the server said and from what the
/// reading of the file came to. The server is left with a request short of what it promised
/// when the reading gives out, and says so in words of its own: the reading is this host's
/// doing, and is said to be.
fn read_came_of(
    sent: Result<(), ClientError>,
    progress: &Progress,
    host: &str,
    total: u64,
) -> Result<(), Fault> {
    if sent.is_ok() {
        return Ok(());
    }
    if let Some(wrong) = &progress.wrong {
        return Err(Fault::Local(format!("读不了 {host}：{wrong}")));
    }
    // The file was smaller than it said it was when it was opened.
    if progress.done < total {
        return Err(Fault::Local(format!(
            "{host} 读着读着变小了：原以为有 {}，只读到 {}",
            super::format::bytes(total),
            super::format::bytes(progress.done)
        )));
    }
    Err(Fault::Server(
        sent.expect_err("the upload did not come off"),
    ))
}

/// Writes the file of the server to this host, a block at a time: into a file beside the one
/// asked for, which is put in its place once it is whole. So a transfer stopped on the way, or
/// one that goes wrong, leaves nothing behind, and a file that is there is written over only
/// once the new one is whole.
async fn take_down(
    api: &ApiClient,
    transfer: &Transfer,
    stop: &mut watch::Receiver<bool>,
    tell: &mpsc::Sender<Message>,
) -> Result<(), Fault> {
    let to = on_host(&transfer.host)?;
    // A directory is not written over, whether that was said or not.
    if to.is_dir() {
        return Err(Fault::Local(format!(
            "{} 是一个目录：要写到它里面，把文件名写在后面",
            transfer.host
        )));
    }
    if !transfer.over && to.exists() {
        return Err(Fault::There);
    }
    let beside = to.with_file_name(format!(
        "{}.part",
        to.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("download")
    ));
    // What is beside it already was not put there by this transfer: a download that was cut
    // off for good leaves one, and so may whoever else uses the directory. It is not written
    // over.
    if beside.exists() {
        return Err(Fault::Local(format!(
            "{}.part 已经在了：先把它改名或挪走",
            transfer.host
        )));
    }
    let id = transfer.id;
    let mut response = tokio::select! {
        biased;
        _ = stopped(stop) => return Err(Fault::Stopped),
        started = api.started_download(&transfer.server) => started.map_err(Fault::Server)?,
    };
    let total = response.content_length();
    let mut file = tokio::fs::File::create(&beside)
        .await
        .map_err(|err| Fault::Local(format!("写不了 {}：{err}", transfer.host)))?;
    let mut done = 0;
    let mut said = 0;
    let came = loop {
        let next = tokio::select! {
            biased;
            _ = stopped(stop) => Err(Fault::Stopped),
            next = write_next(&mut response, &mut file, &transfer.host) => next,
        };
        match next {
            Err(fault) => break Err(fault),
            // The whole of it has come.
            Ok(None) => break Ok(()),
            Ok(Some(written)) => {
                done += written as u64;
                // Said once a block has gone by, and not with every piece the wire brings.
                if done - said >= BLOCK || Some(done) == total {
                    said = done;
                    moved(tell, id, done, total);
                }
            }
        }
    };
    let _ = file.shutdown().await;
    match came {
        Ok(()) => tokio::fs::rename(&beside, &to)
            .await
            .map_err(|err| Fault::Local(format!("写不了 {}：{err}", transfer.host))),
        Err(fault) => {
            let _ = tokio::fs::remove_file(&beside).await;
            Err(fault)
        }
    }
}

/// Writes what the wire brings next to `file`: how much that was, or nothing once all of it
/// has come.
async fn write_next(
    response: &mut reqwest::Response,
    file: &mut tokio::fs::File,
    host: &str,
) -> Result<Option<usize>, Fault> {
    let block = match response.chunk().await {
        Ok(Some(block)) => block,
        Ok(None) => return Ok(None),
        Err(err) => return Err(Fault::Server(ClientError::Read(request_failure(err)))),
    };
    file.write_all(&block)
        .await
        .map_err(|err| Fault::Local(format!("写不了 {host}：{err}")))?;
    Ok(Some(block.len()))
}

/// The file as it is read, a block at a time, each once the one before it has gone out. It
/// says how far it has got, and ends where it is once `stop` says so.
fn blocks(
    file: tokio::fs::File,
    id: u64,
    total: u64,
    stop: watch::Receiver<bool>,
    tell: mpsc::Sender<Message>,
    progress: Arc<Mutex<Progress>>,
) -> impl Stream<Item = io::Result<Vec<u8>>> {
    /// Where the reading stands.
    enum Reading {
        More(tokio::fs::File, u64),
        /// What went wrong is being said, and nothing comes after it.
        Last,
    }
    stream::unfold(Reading::More(file, 0), move |reading| {
        let stop = stop.clone();
        let tell = tell.clone();
        let progress = Arc::clone(&progress);
        async move {
            match reading {
                // Read to the end, or stopped: nothing more.
                Reading::More(..) if *stop.borrow() => None,
                Reading::More(mut file, done) => {
                    let mut block = vec![0u8; BLOCK as usize];
                    let read = match file.read(&mut block).await {
                        Ok(read) => read,
                        Err(err) => {
                            progress
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .wrong = Some(err.to_string());
                            return Some((Err(err), Reading::Last));
                        }
                    };
                    if read == 0 {
                        return None;
                    }
                    block.truncate(read);
                    let done = done + read as u64;
                    progress
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .done = done;
                    moved(&tell, id, done, Some(total));
                    Some((Ok(block), Reading::More(file, done)))
                }
                Reading::Last => None,
            }
        }
    })
}

/// Ends when `stop` says so, or when no one is left to say it.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// Says how far the transfer has got. A console too busy to hear it now hears the next.
fn moved(tell: &mpsc::Sender<Message>, id: u64, done: u64, total: Option<u64>) {
    let _ = tell.try_send(Message::Transfer {
        id,
        told: Told::Moved { done, total },
    });
}

/// Where a path as the user wrote it is on this host: `~` is the home directory, and a path
/// that does not start from the root is from where the console was started.
fn on_host(written: &str) -> Result<PathBuf, Fault> {
    let written = written.trim();
    let (root, rest) = match written.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => (
            host_home_dir()
                .ok_or_else(|| Fault::Local("找不到主目录：没有设定 HOME".to_string()))?,
            rest.trim_start_matches('/'),
        ),
        _ => (
            std::env::current_dir().map_err(|_| Fault::Local("找不到当前目录".to_string()))?,
            written,
        ),
    };
    Ok(root.join(rest))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tokio::sync::mpsc;

    use super::*;
    use crate::client::testing;

    /// A path as the user wrote it, found on this host.
    #[test]
    fn a_path_as_the_user_wrote_it_is_found_on_this_host() {
        // 以 / 开头的写法落在根上：Unix 是文件系统根，Windows 是当前盘的根。
        #[cfg(unix)]
        assert_eq!(
            on_host("/tmp/x-disk/a b.bin").unwrap(),
            PathBuf::from("/tmp/x-disk/a b.bin")
        );
        #[cfg(windows)]
        {
            // `Path::push` 的根替换正是 `on_host` 落到当前盘根的写法。
            let mut expected = std::env::current_dir().unwrap();
            expected.push("/tmp/x-disk/a b.bin");
            assert_eq!(on_host("/tmp/x-disk/a b.bin").unwrap(), expected);
        }
        assert_eq!(
            on_host(" a b.bin ").unwrap(),
            std::env::current_dir().unwrap().join("a b.bin")
        );
        assert_eq!(
            on_host("./c.bin").unwrap(),
            std::env::current_dir().unwrap().join("./c.bin")
        );
        if let Some(home) = host_home_dir() {
            assert_eq!(on_host("~/d.bin").unwrap(), home.join("d.bin"));
            assert_eq!(on_host("~").unwrap(), home);
        }
    }

    /// What a transfer is called, and how far it is said to be.
    #[test]
    fn a_transfer_is_called_by_its_file_and_says_how_far_it_is() {
        let mut transfer = Transfer {
            id: 1,
            way: Way::Up,
            host: "/tmp/归档 2026.zip".to_string(),
            server: "/disk/归档 2026.zip".to_string(),
            over: false,
            total: None,
            done: 0,
            how: Stand::Waiting,
        };
        assert_eq!(transfer.name(), "归档 2026.zip");
        assert_eq!(transfer.percent(), None);
        transfer.total = Some(0);
        assert_eq!(transfer.percent(), None);
        transfer.total = Some(300);
        transfer.done = 100;
        assert_eq!(transfer.percent(), Some(33));
        transfer.way = Way::Down;
        assert_eq!(transfer.name(), "归档 2026.zip");
    }

    /// A transfer waiting to go.
    fn transfer(id: u64, way: Way, host: &Path, server: &str) -> Transfer {
        Transfer {
            id,
            way,
            host: host.to_string_lossy().to_string(),
            server: server.to_string(),
            over: false,
            total: None,
            done: 0,
            how: Stand::Waiting,
        }
    }

    /// An upload whose request did not come off is said to be this host's doing where the
    /// reading of the file gave out, or where the file turned out smaller than it said it was;
    /// and the server's where the reading was whole.
    #[test]
    fn an_upload_that_did_not_come_off_is_said_to_be_whose_doing_it_was() {
        let refused = || ClientError::Connect("SENTINEL-SERVER".to_string());
        let mut progress = Progress {
            done: 300,
            wrong: Some("SENTINEL-READ".to_string()),
        };
        assert_eq!(
            read_came_of(Err(refused()), &progress, "./a.bin", 900),
            Err(Fault::Local("读不了 ./a.bin：SENTINEL-READ".to_string()))
        );
        progress.wrong = None;
        assert_eq!(
            read_came_of(Err(refused()), &progress, "./a.bin", 900),
            Err(Fault::Local(
                "./a.bin 读着读着变小了：原以为有 900 B，只读到 300 B".to_string()
            ))
        );
        progress.done = 900;
        assert_eq!(
            read_came_of(Err(refused()), &progress, "./a.bin", 900),
            Err(Fault::Server(refused()))
        );
        assert_eq!(read_came_of(Ok(()), &progress, "./a.bin", 900), Ok(()));
    }

    /// What is not a file is not carried up, and is said to be this host's doing. A download
    /// writes over nothing that it did not put there itself: neither a directory, nor the file
    /// beside the one asked for, be it of a download cut off for good or of anything else.
    #[tokio::test]
    async fn what_is_not_a_file_is_not_carried_up_and_a_download_writes_nothing_over() {
        use crate::ClientOpts;

        let dir = tempfile::tempdir().unwrap();
        let vfs = std::sync::Arc::new(x_disk_core::VfsService::new());
        std::fs::create_dir(dir.path().join("drive")).unwrap();
        vfs.mount(
            x_disk_core::VfsPath::parse("/disk").unwrap(),
            x_disk_drivers::create_local_driver("disk", dir.path().join("drive"), false).unwrap(),
        )
        .unwrap();
        let served = testing::serving(vfs).await;
        let api = ApiClient::new(&ClientOpts {
            server: served.base.clone(),
            token: Some(testing::TOKEN.to_string()),
        });
        let (tell, _told) = mpsc::channel(16);
        let (_say, mut hear) = watch::channel(false);
        let said = |path: &Path| path.to_string_lossy().to_string();

        // A directory is not carried up, and nothing is written to the drive.
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let carried = transfer(1, Way::Up, &folder, "/disk/folder");
        assert_eq!(
            carry(&api, &carried, &mut hear, &tell).await,
            Err(Fault::Local(format!("{} 不是一个文件", said(&folder))))
        );
        assert!(api.list("/disk", true).await.unwrap().entries.is_empty());

        // A file on the drive, to be carried down.
        let held = b"what the drive holds";
        std::fs::write(dir.path().join("drive").join("a.bin"), held).unwrap();

        // Onto a directory: nothing is written into it, whether or not it was said that what
        // is there is to be written over.
        let onto = dir.path().join("onto");
        std::fs::create_dir(&onto).unwrap();
        for over in [false, true] {
            let mut carried = transfer(2, Way::Down, &onto, "/disk/a.bin");
            carried.over = over;
            assert_eq!(
                carry(&api, &carried, &mut hear, &tell).await,
                Err(Fault::Local(format!(
                    "{} 是一个目录：要写到它里面，把文件名写在后面",
                    said(&onto)
                )))
            );
        }
        assert_eq!(std::fs::read_dir(&onto).unwrap().count(), 0);

        // Beside where it would be written there is a file already: it is not written over,
        // said or not said.
        let beside = dir.path().join("beside.bin");
        let part = dir.path().join("beside.bin.part");
        std::fs::write(&part, b"SENTINEL-KEPT").unwrap();
        for over in [false, true] {
            let mut carried = transfer(3, Way::Down, &beside, "/disk/a.bin");
            carried.over = over;
            assert_eq!(
                carry(&api, &carried, &mut hear, &tell).await,
                Err(Fault::Local(format!(
                    "{}.part 已经在了：先把它改名或挪走",
                    said(&beside)
                )))
            );
        }
        assert_eq!(std::fs::read(&part).unwrap(), b"SENTINEL-KEPT");
        assert!(!beside.exists());

        // With nothing beside it, it is written beside and put in its place as before.
        std::fs::remove_file(&part).unwrap();
        carry(
            &api,
            &transfer(4, Way::Down, &beside, "/disk/a.bin"),
            &mut hear,
            &tell,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&beside).unwrap(), held);
    }

    /// A file far larger than the memory the process may hold of it.
    #[cfg(unix)]
    mod big {
        use std::collections::hash_map::DefaultHasher;
        use std::fs;
        use std::hash::Hasher;
        use std::io::{Read, Write};

        use tokio::sync::watch;

        use super::*;
        use crate::ClientOpts;

        /// How much is carried, in mebibytes.
        const SIZE: u64 = 256;
        const WHOLE: u64 = SIZE << 20;
        /// How much the channel that carries what a transfer says may hold.
        const WAITING: usize = 256;

        /// A file of `SIZE` mebibytes that changes all over.
        fn original(at: &Path) {
            let mut writer = std::io::BufWriter::new(fs::File::create(at).unwrap());
            // Each block is filled from where the one before it ended, so that nothing of
            // the file repeats by block.
            let mut state = 0x2545_f491_4f6c_dd1du64;
            for _ in 0..SIZE {
                let mut block = Vec::with_capacity(BLOCK as usize);
                for _ in 0..(BLOCK / 8) {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    block.extend_from_slice(&state.to_le_bytes());
                }
                writer.write_all(&block).unwrap();
            }
            writer.into_inner().unwrap();
        }

        /// What a file hashes to, read a block at a time.
        fn digest(at: &Path) -> u64 {
            let mut file = fs::File::open(at).unwrap();
            let mut hasher = DefaultHasher::new();
            let mut block = vec![0u8; BLOCK as usize];
            loop {
                let read = file.read(&mut block).unwrap();
                if read == 0 {
                    return hasher.finish();
                }
                hasher.write(&block[..read]);
            }
        }

        /// The most memory this process has had at once, in bytes.
        fn peak() -> u64 {
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
            assert_eq!(
                unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) },
                0
            );
            let said = unsafe { usage.assume_init().ru_maxrss };
            // Linux says it in kilobytes; the other systems in bytes.
            if cfg!(target_os = "linux") {
                said as u64 * 1024
            } else {
                said as u64
            }
        }

        /// Everything the transfer has said so far.
        fn heard(told: &mut mpsc::Receiver<Message>, id: u64) -> Vec<Told> {
            let mut all = Vec::new();
            while let Ok(Message::Transfer { id: said, told }) = told.try_recv() {
                assert_eq!(said, id);
                all.push(told);
            }
            all
        }

        /// A file far larger than the memory the process may hold of it goes up and comes
        /// back whole; stopped on the way down, it leaves nothing behind.
        #[tokio::test]
        async fn a_big_file_goes_up_and_comes_back_whole_without_being_held_in_memory() {
            let dir = tempfile::tempdir().unwrap();
            let vfs = std::sync::Arc::new(x_disk_core::VfsService::new());
            fs::create_dir(dir.path().join("drive")).unwrap();
            vfs.mount(
                x_disk_core::VfsPath::parse("/disk").unwrap(),
                x_disk_drivers::create_local_driver("disk", dir.path().join("drive"), false)
                    .unwrap(),
            )
            .unwrap();
            let served = testing::serving(vfs).await;
            let api = ApiClient::new(&ClientOpts {
                server: served.base.clone(),
                token: Some(testing::TOKEN.to_string()),
            });

            let from = dir.path().join("original.bin");
            original(&from);
            let whole = digest(&from);
            let before = peak();
            let api = std::sync::Arc::new(api);

            // Up: said a block at a time, to the last byte. What it says is taken as it
            // comes, for a console has better things to do than keep every word.
            let (tell, mut told) = mpsc::channel(WAITING);
            let (_say, mut hear) = watch::channel(false);
            let carrying = transfer(1, Way::Up, &from, "/disk/big.bin");
            let task = tokio::spawn({
                let api = std::sync::Arc::clone(&api);
                async move { carry(&api, &carrying, &mut hear, &tell).await }
            });
            let mut said = Vec::new();
            while let Some(Message::Transfer { told: told_of, .. }) = told.recv().await {
                said.push(told_of);
            }
            task.await.unwrap().unwrap();
            assert!(!said.is_empty());
            assert!(said.iter().all(|told| matches!(
                told,
                Told::Moved {
                    total: Some(WHOLE),
                    ..
                }
            )));
            let gone: Vec<u64> = said
                .iter()
                .filter_map(|told| match told {
                    Told::Moved { done, .. } => Some(*done),
                    _ => None,
                })
                .collect();
            // Each says more than the one before, and the last says all of it.
            assert!(gone.windows(2).all(|pair| pair[0] < pair[1]), "{said:?}");
            assert_eq!(gone.last(), Some(&WHOLE));

            // Down, and stopped once the first block has come: nothing is left behind.
            let to = dir.path().join("copy.bin");
            let (say, mut hear) = watch::channel(false);
            let (telling, mut told) = mpsc::channel(WAITING);
            let task = tokio::spawn({
                let (api, telling) = (std::sync::Arc::clone(&api), telling.clone());
                let carrying = transfer(2, Way::Down, &to, "/disk/big.bin");
                async move { carry(&api, &carrying, &mut hear, &telling).await }
            });
            while !heard(&mut told, 2)
                .iter()
                .any(|told| matches!(told, Told::Moved { .. }))
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let _ = say.send(true);
            assert_eq!(task.await.unwrap(), Err(Fault::Stopped));
            assert!(!to.exists());
            assert!(
                !dir.path().join("copy.bin.part").exists(),
                "nothing half written is left: {:?}",
                fs::read_dir(dir.path()).unwrap().collect::<Vec<_>>()
            );

            // Down, whole: it is what went up.
            let (_say, mut hear) = watch::channel(false);
            carry(
                &api,
                &transfer(3, Way::Down, &to, "/disk/big.bin"),
                &mut hear,
                &telling,
            )
            .await
            .unwrap();
            assert_eq!(digest(&to), whole);

            // A file that is there is not written over without saying so.
            assert_eq!(
                carry(
                    &api,
                    &transfer(4, Way::Down, &to, "/disk/big.bin"),
                    &mut hear,
                    &telling
                )
                .await,
                Err(Fault::There)
            );

            // The process held no more of the file than its buffers, all the way: it grew by
            // a great deal less than the file is big. The gateway runs in this process too,
            // and holds buffers of its own, so this is a generous bound; four times the file
            // grows it by the same.
            let grown = peak().saturating_sub(before);
            assert!(grown < 96 << 20, "the process grew by {grown} bytes");
        }
    }
}
