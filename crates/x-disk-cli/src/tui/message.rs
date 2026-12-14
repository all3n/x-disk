//! What moves between the parts of the console: what it is told, and the work it asks for.

use crossterm::event::KeyEvent;
use x_disk_spec::{
    AuthStatusResponse, CredentialEvent, DriverSchemaDescriptor, HealthResponse,
    ListEntriesResponse, LocalMountStatus, MetricsSnapshot, MountConfigSnapshot, MountInfo,
    ProxyListResponse, ProxyProtocol, ProxySummary, PutSecretResponse, SecretListResponse,
    StartLocalMountRequest,
};

use super::transfer::{Fault, Transfer};
use crate::client::ClientError;

/// What the console asks the server for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Task {
    /// Whether a server is at the address, and whether it takes the token.
    AuthStatus,
    Health,
    Mounts,
    LocalMount,
    /// What is in a directory: as the server has read it, unless `refresh` has it ask the
    /// drive again (`vfs-semantics.md`, section 8).
    List {
        at: String,
        refresh: bool,
    },
    /// A directory to be made.
    Make(String),
    /// A file or a directory, and with a directory what is in it, to be taken away.
    Remove(String),
    /// A file or a directory to be given another place.
    Rename(String, String),
    /// A file or a directory to be copied to another place.
    Duplicate(String, String),
    /// Whether something is at the path on the drive. The drive is asked, and not what the
    /// server has read before (`vfs-semantics.md`, section 8).
    There(String),
    /// The drives the server can build, with what each of them asks for.
    Schemas,
    /// What the server kept of a mount's configuration, for the mount to be changed.
    Config(String),
    /// The keys of the secrets the server keeps.
    Secrets,
    /// A mount to be created, or one that is there to be changed.
    Save(MountToSend),
    DeleteMount(String),
    /// The server's namespace, mounted on a directory of the server's host.
    StartHost(StartLocalMountRequest),
    StopHost,
    /// A secret to be saved, with its value in the clear, the way the server keeps it encrypted.
    SaveSecret(SecretToSend),
    DeleteSecret(String),
    /// The proxies the server keeps, without their passwords.
    Proxies,
    /// A proxy to be saved.
    SaveProxy(ProxyToSend),
    DeleteProxy(String),
}

/// The data a task brings back. Answers of one lane overtake each other: when a newer request
/// has gone out, the answer to the older one is dropped however it comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Lane {
    Auth,
    Health,
    Mounts,
    LocalMount,
    Files,
    Make,
    Remove,
    Rename,
    Duplicate,
    There,
    Schemas,
    Config,
    Secrets,
    Save,
    Delete,
    HostStart,
    HostStop,
    SecretSave,
    SecretDelete,
    Proxies,
    ProxySave,
    ProxyDelete,
}

impl Task {
    pub(crate) fn lane(&self) -> Lane {
        match self {
            Self::AuthStatus => Lane::Auth,
            Self::Health => Lane::Health,
            Self::Mounts => Lane::Mounts,
            Self::LocalMount => Lane::LocalMount,
            Self::List { .. } => Lane::Files,
            Self::Make(_) => Lane::Make,
            Self::Remove(_) => Lane::Remove,
            Self::Rename(..) => Lane::Rename,
            Self::Duplicate(..) => Lane::Duplicate,
            Self::There(_) => Lane::There,
            Self::Schemas => Lane::Schemas,
            Self::Config(_) => Lane::Config,
            Self::Secrets => Lane::Secrets,
            Self::Save(_) => Lane::Save,
            Self::DeleteMount(_) => Lane::Delete,
            Self::StartHost(_) => Lane::HostStart,
            Self::StopHost => Lane::HostStop,
            Self::SaveSecret(_) => Lane::SecretSave,
            Self::DeleteSecret(_) => Lane::SecretDelete,
            Self::SaveProxy(_) => Lane::ProxySave,
            Self::DeleteProxy(_) => Lane::ProxyDelete,
            Self::Proxies => Lane::Proxies,
        }
    }
}

/// A secret as it is sent to the server: under which key, with which value, and what the key
/// is for.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SecretToSend {
    pub(crate) key: String,
    pub(crate) value: String,
    pub(crate) description: Option<String>,
}

// Said without the value.
impl std::fmt::Debug for SecretToSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretToSend")
            .field("key", &self.key)
            .field("value", &"[REDACTED]")
            .field("description", &self.description)
            .finish()
    }
}

/// A proxy as it is sent to the server. A password given takes the place of the one the
/// server has; without one, it keeps it where `keep_password` says so.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProxyToSend {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) protocol: ProxyProtocol,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) keep_password: bool,
    pub(crate) no_proxy: Option<String>,
    pub(crate) description: Option<String>,
}

// Said without the password.
impl std::fmt::Debug for ProxyToSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyToSend")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("keep_password", &self.keep_password)
            .field("no_proxy", &self.no_proxy)
            .field("description", &self.description)
            .finish()
    }
}

/// A mount as it is sent to the server, to be created or to be changed: where it goes, and
/// the drive's configuration with its credentials in the clear or as references to secrets the
/// server keeps.
#[derive(Clone, PartialEq)]
pub(crate) struct MountToSend {
    pub(crate) mount_path: String,
    pub(crate) driver_id: Option<String>,
    pub(crate) proxy_id: Option<String>,
    pub(crate) config: serde_json::Map<String, serde_json::Value>,
    /// The mount is there already and is to be changed; else it is to be created.
    pub(crate) exists: bool,
}

// Said without the configuration: what is in it is not for whoever looks at the task.
impl std::fmt::Debug for MountToSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountToSend")
            .field("mount_path", &self.mount_path)
            .field("driver_id", &self.driver_id)
            .field("proxy_id", &self.proxy_id)
            .field("config", &"[REDACTED]")
            .field("exists", &self.exists)
            .finish()
    }
}

/// What came back, when a task came back well.
#[derive(Debug)]
pub(crate) enum Outcome {
    AuthStatus(AuthStatusResponse),
    Health(HealthResponse),
    Mounts(Vec<MountInfo>),
    LocalMount(LocalMountStatus),
    Schemas(Vec<DriverSchemaDescriptor>),
    Config(MountConfigSnapshot),
    Secrets(SecretListResponse),
    Saved(MountInfo),
    /// The mount at the path is gone.
    Deleted(String),
    HostStarted(LocalMountStatus),
    HostStopped(LocalMountStatus),
    /// What is in a directory.
    Listed(ListEntriesResponse),
    /// The directory is made.
    Made(String),
    /// The file or the directory is gone.
    Removed(String),
    /// It is where it was moved to.
    Renamed(String),
    /// The copy is where it was asked to be.
    Copied(String),
    /// Whether a file is where the form that is open asked to write one, the drive having
    /// been asked.
    There(bool),
    /// The secret as the server keeps it, and what became of each mount that takes a
    /// credential from it.
    SecretSaved(PutSecretResponse),
    /// The secret under the key is gone.
    SecretDeleted(String),
    Proxies(ProxyListResponse),
    ProxySaved(ProxySummary),
    /// The proxy under the id is gone.
    ProxyDeleted(String),
}

/// What the console is told of.
#[derive(Debug)]
pub(crate) enum Message {
    Key(KeyEvent),
    /// The loop woke up on its own: clocks move, and what is due happens.
    Tick,
    /// The terminal changed size, or something else asks for the screen to be drawn again.
    Redraw,
    /// The process was sent Ctrl-C's signal or asked to terminate.
    Quit,
    Done {
        id: u64,
        result: Result<Outcome, ClientError>,
    },
    StreamOpened {
        generation: u64,
    },
    Metrics(MetricsSnapshot),
    Credential(CredentialEvent),
    /// The metrics stream ended. `why` is `None` when the server simply closed it.
    StreamEnded {
        generation: u64,
        why: Option<ClientError>,
    },
    /// How a transfer is going, or what came of it.
    Transfer {
        id: u64,
        told: Told,
    },
}

/// What is told of a transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Told {
    /// How much has gone over, and how much there is in all once that is known.
    Moved { done: u64, total: Option<u64> },
    /// It is there, or it is not coming.
    Ended(Result<(), Fault>),
}

/// What has to happen after the console took a message.
#[derive(Debug, Default)]
pub(crate) struct Effects {
    /// Requests to send, each with the number its answer comes back with.
    pub(crate) tasks: Vec<(u64, Task)>,
    /// What to do with the metrics stream.
    pub(crate) stream: Option<StreamCommand>,
    /// The address or the token changed: what goes out now goes through another client.
    pub(crate) another_client: bool,
    pub(crate) quit: bool,
    /// A transfer to start carrying.
    pub(crate) start: Option<Transfer>,
    /// The transfer with this number is to stop where it is. It is said by its number, for
    /// the one that was going when the key was pressed may have ended by the time this is
    /// seen to, and the one after it must not be stopped in its place.
    pub(crate) stop: Option<u64>,
}

impl Effects {
    /// Whether all it asks for is that the screen be drawn again.
    pub(crate) fn only_to_draw(&self) -> bool {
        self.tasks.is_empty()
            && self.stream.is_none()
            && !self.another_client
            && !self.quit
            && self.start.is_none()
            && self.stop.is_none()
    }

    /// Takes `other` into this one.
    pub(crate) fn absorb(&mut self, other: Self) {
        self.tasks.extend(other.tasks);
        if other.stream.is_some() {
            self.stream = other.stream;
        }
        self.another_client |= other.another_client;
        self.quit |= other.quit;
        if other.start.is_some() {
            self.start = other.start;
        }
        if other.stop.is_some() {
            self.stop = other.stop;
        }
    }
}

/// What to do with the metrics stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamCommand {
    /// Open it, dropping whatever attempt was going on.
    Open,
    /// Stop following it.
    Drop,
}

/// How long the console waits before it opens the stream again, after `failures` endings in a
/// row: a second, and twice as long each time, up to half a minute.
pub(crate) fn again_after(failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs([1, 2, 4, 8, 16, 30][failures.saturating_sub(1).min(5) as usize])
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::again_after;

    /// The wait grows with each ending in a row and stops at half a minute.
    #[test]
    fn the_wait_before_opening_the_stream_again_grows_to_half_a_minute() {
        let waits: Vec<_> = (0..8).map(again_after).collect();
        assert_eq!(
            waits,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
                Duration::from_secs(30),
            ]
        );
    }
}
