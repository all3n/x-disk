//! What moves between the parts of the console: what it is told, and the work it asks for.

use crossterm::event::KeyEvent;
use x_disk_spec::{
    AuthStatusResponse, CredentialEvent, HealthResponse, LocalMountStatus, MetricsSnapshot,
    MountInfo,
};

use crate::client::ClientError;

/// What the console asks the server for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Task {
    /// Whether a server is at the address, and whether it takes the token.
    AuthStatus,
    Health,
    Mounts,
    LocalMount,
}

/// The data a task brings back. Answers of one lane overtake each other: when a newer request
/// has gone out, the answer to the older one is dropped however it comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Lane {
    Auth,
    Health,
    Mounts,
    LocalMount,
}

impl Task {
    pub(crate) fn lane(self) -> Lane {
        match self {
            Self::AuthStatus => Lane::Auth,
            Self::Health => Lane::Health,
            Self::Mounts => Lane::Mounts,
            Self::LocalMount => Lane::LocalMount,
        }
    }
}

/// What came back, when a task came back well.
#[derive(Debug)]
pub(crate) enum Outcome {
    AuthStatus(AuthStatusResponse),
    Health(HealthResponse),
    Mounts(Vec<MountInfo>),
    LocalMount(LocalMountStatus),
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
}

impl Effects {
    /// Takes `other` into this one.
    pub(crate) fn absorb(&mut self, other: Self) {
        self.tasks.extend(other.tasks);
        if other.stream.is_some() {
            self.stream = other.stream;
        }
        self.another_client |= other.another_client;
        self.quit |= other.quit;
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
