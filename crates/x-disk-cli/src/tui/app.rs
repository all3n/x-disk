//! The console's state, and how it takes what it is told. Nothing here touches the terminal or
//! the server, which is what lets the transitions be tested by feeding messages in.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use x_disk_spec::{
    CredentialEvent, CredentialState, HealthResponse, LocalMountStatus, MetricsSnapshot, MountInfo,
};

use super::format;
use super::input::TextField;
use super::log_buffer::LogBuffer;
use super::message::{again_after, Effects, Lane, Message, Outcome, StreamCommand, Task};
use crate::client::ClientError;
use crate::ClientOpts;

/// The smallest terminal the console draws on.
pub(crate) const LEAST_WIDTH: u16 = 60;
pub(crate) const LEAST_HEIGHT: u16 = 20;

/// How long a message stays at the bottom of the screen when it goes away on its own.
const FLASH: Duration = Duration::from_secs(5);

/// How many snapshots the rate is drawn from: five minutes at one every five seconds.
const SNAPSHOTS: usize = 60;

/// What the server says when it takes no token of the console's: it wants another one.
const NO_TOKEN_TAKEN: &str = "服务端要求令牌，它没有接受现在这个";

/// The pages of the console, each behind its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Overview,
    Logs,
}

impl Tab {
    /// The pages, in the order of their keys.
    pub(super) const ALL: [Self; 2] = [Self::Overview, Self::Logs];

    /// The key that opens the page.
    pub(crate) fn key(self) -> char {
        match self {
            Self::Overview => '1',
            Self::Logs => '6',
        }
    }

    /// The page behind `key`.
    pub(crate) fn behind(key: char) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.key() == key)
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Overview => "总览",
            Self::Logs => "日志",
        }
    }

    fn moved(self, way: isize) -> Self {
        let at = Self::ALL.iter().position(|page| *page == self).unwrap_or(0) as isize;
        Self::ALL[(at + way).rem_euclid(Self::ALL.len() as isize) as usize]
    }

    fn next(self) -> Self {
        self.moved(1)
    }

    fn previous(self) -> Self {
        self.moved(-1)
    }

    /// The keys that open a page, as one says them: a range when they follow each other, each
    /// of them while some are still missing in between.
    pub(crate) fn page_keys() -> String {
        let first = Self::ALL[0].key();
        let last = Self::ALL[Self::ALL.len() - 1].key();
        if (last as u8).saturating_sub(first as u8) as usize == Self::ALL.len() - 1 {
            return format!("{first}-{last}");
        }
        Self::ALL
            .iter()
            .map(|tab| tab.key().to_string())
            .collect::<Vec<_>>()
            .join("/")
    }

    /// What the page takes, for the line at the bottom of the screen.
    pub(crate) fn hints(self) -> Vec<String> {
        let mut hints = Vec::new();
        if self == Self::Overview {
            hints.push("r 刷新".to_string());
        }
        hints.push(format!("{} 页签", Self::page_keys()));
        hints.extend(["? 帮助", "q 退出"].map(String::from));
        hints
    }
}

impl Lane {
    /// What the lane asks, for when asking fails.
    fn asking(self) -> &'static str {
        match self {
            Self::Auth => "连接服务端",
            Self::Health => "读取健康状态",
            Self::Mounts => "读取挂载",
            Self::LocalMount => "读取本地挂载状态",
        }
    }
}

/// Whether the console talks to the server, or is still finding out how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Screen {
    /// A request is on its way to learn whether the server is there.
    Connecting,
    /// The server cannot be reached, or will not take the token: its address and the token
    /// are being seen to.
    Connect,
    /// The server is there and takes the token.
    Ready,
}

/// Why the console cannot talk to the server: what is wrong, in a sentence, and which kind of
/// wrong it is, for what there is to be done about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Trouble {
    kind: Kind,
    why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Nothing at the address answers the way a server would.
    Unreachable,
    /// The server is there, and takes no token of the console's.
    Token,
    /// Something answered, but not the way an x-disk server answers to this console: another
    /// service at the address, or a version this console does not read.
    NotServer,
}

impl Trouble {
    fn new(kind: Kind, why: impl Into<String>) -> Self {
        Self {
            kind,
            why: why.into(),
        }
    }

    /// What is wrong, in a sentence.
    pub(crate) fn said(&self) -> &str {
        &self.why
    }

    /// What there is to be done about it.
    pub(crate) fn hint(&self) -> &'static str {
        match self.kind {
            Kind::Unreachable => "确认服务端已经启动（x-disk serve），地址与端口写对了",
            Kind::Token => "令牌要与服务端启动时设定的（--api-token）一致",
            Kind::NotServer => "确认地址指向的是 x-disk 的控制面，版本与本程序相配",
        }
    }
}

/// The server's address and the token, as they are while the console is not talking to the
/// server.
#[derive(Debug, Clone)]
pub(crate) struct Connect {
    /// Why the console is not talking to the server, in a sentence.
    pub(crate) why: String,
    /// What there is to be done about it.
    pub(crate) hint: &'static str,
    pub(crate) server: TextField,
    pub(crate) token: TextField,
    /// Whether the keys go to the token rather than to the address.
    pub(crate) on_token: bool,
}

/// Where the metrics stream stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    /// Not being followed.
    Idle,
    /// Being opened.
    Opening,
    /// Open: the server tells of every change as it comes.
    Open,
    /// Ended, and opened again at `at`.
    Retry { at: Instant },
}

/// A message at the bottom of the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Note {
    /// What it is about, such as the reading that failed; empty for a remark.
    pub(crate) head: String,
    /// What there is to say of it.
    pub(crate) text: String,
    /// When it goes away on its own; `None` to stay until Esc.
    pub(crate) until: Option<Instant>,
    pub(crate) failed: bool,
}

/// The console: all of its state, and nothing of the terminal or the server.
pub(crate) struct App {
    /// What the binary is, the way its version says.
    pub(crate) version: String,
    /// The server the console talks to, and the token it presents.
    pub(crate) opts: ClientOpts,
    pub(crate) screen: Screen,
    pub(crate) connect: Connect,
    pub(crate) tab: Tab,
    pub(crate) help: bool,
    pub(crate) note: Option<Note>,
    pub(crate) stream: Stream,
    /// Which opening of the stream is the current one: what an earlier one has to say is not
    /// news.
    generation: u64,
    /// The stream was away, and is being opened again.
    missed: bool,
    /// How many times in a row the stream ended without a snapshot coming through in between:
    /// each one waits longer before the stream is opened again.
    ended_in_a_row: u32,
    pub(crate) health: Option<HealthResponse>,
    pub(crate) mounts: Vec<MountInfo>,
    pub(crate) local: Option<LocalMountStatus>,
    pub(crate) metrics: Metrics,
    pub(crate) logs: LogBuffer,
    now: Instant,
    next_id: u64,
    /// What each request still out was for.
    pending: HashMap<u64, Lane>,
    /// The number of the latest request gone out on each lane.
    latest: HashMap<Lane, u64>,
    effects: Effects,
}

impl App {
    pub(crate) fn new(opts: ClientOpts, version: String, logs: LogBuffer) -> Self {
        let connect = Connect {
            why: String::new(),
            hint: "",
            server: TextField::new(opts.server.clone(), false),
            token: TextField::new(opts.token.clone().unwrap_or_default(), true),
            on_token: false,
        };
        Self {
            version,
            opts,
            screen: Screen::Connecting,
            connect,
            tab: Tab::Overview,
            help: false,
            note: None,
            stream: Stream::Idle,
            generation: 0,
            missed: false,
            ended_in_a_row: 0,
            health: None,
            mounts: Vec::new(),
            local: None,
            metrics: Metrics::default(),
            logs,
            now: Instant::now(),
            next_id: 0,
            pending: HashMap::new(),
            latest: HashMap::new(),
            effects: Effects::default(),
        }
    }

    /// Asks whether the server is there: what the console does first.
    pub(crate) fn start(&mut self) -> Effects {
        self.probe();
        std::mem::take(&mut self.effects)
    }

    pub(crate) fn stream_generation(&self) -> u64 {
        self.generation
    }

    /// How the stream stands, for the top of the screen.
    pub(crate) fn stream_said(&self) -> String {
        match self.stream {
            Stream::Idle => "指标流未打开".to_string(),
            Stream::Opening => "正在打开指标流".to_string(),
            Stream::Open => "指标流正常".to_string(),
            Stream::Retry { at } => {
                // The whole seconds still to wait: a wait that is not over is not "0 秒".
                let left = at.saturating_duration_since(self.now).as_millis();
                format!("指标流 {} 秒后重连", left.div_ceil(1000))
            }
        }
    }

    /// Takes one message and says what has to happen now.
    pub(crate) fn update(&mut self, message: Message, now: Instant) -> Effects {
        self.now = now;
        match message {
            Message::Key(key) => self.key(key),
            Message::Tick => self.tick(),
            Message::Redraw => {}
            Message::Quit => self.effects.quit = true,
            Message::Done { id, result } => self.done(id, result),
            Message::StreamOpened { generation } => {
                if generation == self.generation && self.following() {
                    // A stream that was never away is not news; one that came back is.
                    if self.missed {
                        self.missed = false;
                        self.remark("指标流重新连上了");
                    }
                    self.stream = Stream::Open;
                }
            }
            Message::Metrics(snapshot) => {
                if self.following() {
                    self.stream = Stream::Open;
                    // A snapshot came through: the stream works.
                    self.ended_in_a_row = 0;
                    self.metrics.take(snapshot);
                }
            }
            Message::Credential(event) => {
                if self.following() {
                    self.credential(event);
                }
            }
            Message::StreamEnded { generation, why } => self.stream_ended(generation, why),
        }
        std::mem::take(&mut self.effects)
    }

    /// Whether the console is out for the stream: opening it, or on it. What a stream it has
    /// dropped still had to say is not news.
    fn following(&self) -> bool {
        matches!(self.stream, Stream::Opening | Stream::Open)
    }

    /// The mounts as the console lists them: the ones to see to first come first.
    pub(crate) fn mounts_to_see_to(&self) -> Vec<&MountInfo> {
        let worry = |state: Option<CredentialState>| match state {
            Some(CredentialState::Expired) => 0,
            Some(CredentialState::Expiring) => 1,
            Some(CredentialState::Unknown) => 2,
            Some(CredentialState::Valid) => 3,
            None => 4,
        };
        let mut mounts: Vec<&MountInfo> = self.mounts.iter().collect();
        mounts.sort_by_key(|mount| {
            (
                worry(mount.credential.as_ref().map(|credential| credential.state)),
                &mount.mount_path,
            )
        });
        mounts
    }

    /// Asks the server whether it is there. Nothing asked before is waited for any more.
    fn probe(&mut self) {
        self.screen = Screen::Connecting;
        self.pending.clear();
        self.latest.clear();
        self.ask(Task::AuthStatus);
    }

    fn ask(&mut self, task: Task) {
        let id = self.next_id;
        self.next_id += 1;
        self.latest.insert(task.lane(), id);
        self.pending.insert(id, task.lane());
        self.effects.tasks.push((id, task));
    }

    /// Reads what the page shows again.
    fn refresh(&mut self) {
        match self.tab {
            Tab::Overview => {
                self.ask(Task::Health);
                self.ask(Task::Mounts);
                self.ask(Task::LocalMount);
            }
            Tab::Logs => {}
        }
    }

    fn key(&mut self, key: KeyEvent) {
        // Ctrl-C comes as a key: in raw mode the terminal no longer turns it into a signal.
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.effects.quit = true;
            return;
        }
        if self.screen == Screen::Connect {
            self.connect_key(key);
            return;
        }
        if self.screen == Screen::Connecting {
            if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                self.effects.quit = true;
            }
            return;
        }
        if self.help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.help = false;
            }
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code == KeyCode::Char('r') {
                self.open_stream();
            }
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.effects.quit = true,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char(typed) => {
                if let Some(tab) = Tab::behind(typed) {
                    self.tab = tab;
                    self.refresh();
                }
            }
            KeyCode::Tab => {
                self.tab = self.tab.next();
                self.refresh();
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.tab = self.tab.previous();
                self.refresh();
            }
            KeyCode::Right => {
                self.tab = self.tab.next();
                self.refresh();
            }
            KeyCode::Esc => self.note = None,
            _ => {}
        }
    }

    fn connect_key(&mut self, key: KeyEvent) {
        // On this screen every character is meant for a field, `q` among them.
        if matches!(
            key.code,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down
        ) {
            self.connect.on_token = !self.connect.on_token;
        } else if key.code == KeyCode::Enter {
            self.connect_now();
        } else {
            let field = if self.connect.on_token {
                &mut self.connect.token
            } else {
                &mut self.connect.server
            };
            field.take(key);
        }
    }

    /// Talks to the server at the address on the screen, with the token on it.
    fn connect_now(&mut self) {
        let server = self.connect.server.value().trim().to_string();
        if server.is_empty() {
            return;
        }
        let token = self.connect.token.value().trim().to_string();
        let token = (!token.is_empty()).then_some(token);
        self.opts = ClientOpts { server, token };
        self.effects.another_client = true;
        self.probe();
    }

    fn done(&mut self, id: u64, result: Result<Outcome, ClientError>) {
        let Some(lane) = self.pending.remove(&id) else {
            return;
        };
        // A newer request of the same lane has gone out: this answer is to what was asked
        // before.
        if lane != Lane::Auth && self.latest.get(&lane) != Some(&id) {
            return;
        }
        // The gateway turning the console away is about the token, whatever was asked of it.
        if lane != Lane::Auth
            && result
                .as_ref()
                .err()
                .is_some_and(ClientError::is_unauthorized)
        {
            self.blocked(token_refused());
            return;
        }
        match (lane, result) {
            (Lane::Auth, Ok(Outcome::AuthStatus(status))) => {
                if status.auth_required && !status.authenticated {
                    self.blocked(token_refused());
                } else {
                    self.enter();
                }
            }
            (Lane::Auth, Err(err)) => self.blocked(not_reached(&err)),
            (_, Ok(outcome)) => self.take_in(outcome),
            (_, Err(err)) => self.failed(lane, err),
        }
    }

    fn take_in(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Health(health) => self.health = Some(health),
            Outcome::Mounts(mounts) => self.mounts = mounts,
            Outcome::LocalMount(local) => self.local = Some(local),
            Outcome::AuthStatus(_) => {}
        }
    }

    fn credential(&mut self, event: CredentialEvent) {
        match self
            .mounts
            .iter_mut()
            .find(|mount| mount.mount_path == event.mount_path)
        {
            // Told at once, without waiting for the next reading of the mounts.
            Some(mount) => mount.credential = event.credential,
            // A mount the console has not heard of, or one that is gone: read the mounts again.
            None => self.ask(Task::Mounts),
        }
    }

    fn enter(&mut self) {
        self.screen = Screen::Ready;
        self.connect.why.clear();
        self.refresh();
        self.open_stream();
        self.logs.note("已连上服务端");
    }

    /// The console cannot talk to the server: the address and the token are seen to instead.
    fn blocked(&mut self, trouble: Trouble) {
        self.screen = Screen::Connect;
        self.connect.why = trouble.said().to_string();
        self.connect.hint = trouble.hint();
        self.help = false;
        self.note = None;
        self.stream = Stream::Idle;
        self.ended_in_a_row = 0;
        self.pending.clear();
        self.latest.clear();
        self.effects.stream = Some(StreamCommand::Drop);
        self.logs.note(format!("没有连上：{}", trouble.said()));
    }

    fn open_stream(&mut self) {
        self.missed = matches!(self.stream, Stream::Retry { .. });
        self.generation += 1;
        self.stream = Stream::Opening;
        self.effects.stream = Some(StreamCommand::Open);
    }

    fn stream_ended(&mut self, generation: u64, why: Option<ClientError>) {
        // An opening that was dropped has nothing to say, whichever way it was dropped.
        if generation != self.generation || !self.following() {
            return;
        }
        if why.as_ref().is_some_and(ClientError::is_unauthorized) {
            self.blocked(token_refused());
            return;
        }
        // Opening is not the stream working: an ending counts against the ones before it until
        // a snapshot has come through.
        self.ended_in_a_row = self.ended_in_a_row.saturating_add(1);
        let wait = again_after(self.ended_in_a_row);
        self.stream = Stream::Retry {
            at: self.now + wait,
        };
        let told = match &why {
            None => "服务端关闭了指标流".to_string(),
            Some(err) => format!("指标流断开：{err}"),
        };
        self.logs
            .note(format!("{told}；{} 秒后重连", wait.as_secs()));
    }

    fn tick(&mut self) {
        if let Stream::Retry { at } = self.stream {
            if self.now >= at {
                self.open_stream();
            }
        }
        if self
            .note
            .as_ref()
            .is_some_and(|note| note.until.is_some_and(|until| self.now >= until))
        {
            self.note = None;
        }
    }

    /// Says something that goes away on its own.
    fn remark(&mut self, text: &str) {
        self.note = Some(Note {
            head: String::new(),
            text: text.to_string(),
            until: Some(self.now + FLASH),
            failed: false,
        });
    }

    /// Says that asking `lane` failed, and writes it down. A reading is asked for again with
    /// `r`: what failed of it is said for a while, and the log keeps it.
    fn failed(&mut self, lane: Lane, err: ClientError) {
        let said = match err {
            // A server that answers in a shape this console does not read is usually one of
            // another version.
            ClientError::Decode(_) => unreadable(&err),
            _ => err.to_string(),
        };
        self.logs.note(format!("失败：{}：{said}", lane.asking()));
        self.note = Some(Note {
            head: lane.asking().to_string(),
            text: said,
            until: Some(self.now + FLASH),
            failed: true,
        });
    }
}

/// The server is there, and takes no token of the console's: it wants another one.
fn token_refused() -> Trouble {
    Trouble::new(Kind::Token, NO_TOKEN_TAKEN)
}

/// Why the server could not be asked whether it is there, in a sentence.
fn not_reached(err: &ClientError) -> Trouble {
    match err {
        ClientError::Connect(why) => {
            Trouble::new(Kind::Unreachable, format!("无法连接到服务端：{why}"))
        }
        ClientError::Read(why) => {
            Trouble::new(Kind::Unreachable, format!("服务端的应答没有读完：{why}"))
        }
        ClientError::Decode(_) => Trouble::new(Kind::NotServer, unreadable(err)),
        // What was answered is kept to its first line: it can be a page of something else.
        ClientError::Refused(_) => Trouble::new(
            Kind::NotServer,
            format!(
                "服务端没有照请求应答：{}",
                err.to_string().lines().next().unwrap_or_default()
            ),
        ),
    }
}

/// An answer this console cannot read as what it asked for, and what to make of that.
fn unreadable(err: &ClientError) -> String {
    format!("无法解析服务端的响应，版本是否匹配：{err}")
}

/// What the snapshots said of the block cache, and what is drawn from it.
#[derive(Debug, Default)]
pub(crate) struct Metrics {
    pub(crate) latest: Option<MetricsSnapshot>,
    /// The bytes the block cache had served at each snapshot, and when.
    served: VecDeque<Served>,
    /// The rate between each two neighbours, in bytes a second, the oldest first.
    rates: VecDeque<f64>,
}

#[derive(Debug, Clone, Copy)]
struct Served {
    at_ms: u64,
    bytes: u64,
}

impl Metrics {
    fn take(&mut self, snapshot: MetricsSnapshot) {
        if let Some(cache) = snapshot.block_cache.as_ref().filter(|cache| cache.enabled) {
            if let Some(last) = self.served.back() {
                let ms = snapshot.timestamp_ms.saturating_sub(last.at_ms);
                // A server that started again counts from zero: that interval says nothing.
                if ms > 0 && cache.bytes_served >= last.bytes {
                    self.rates
                        .push_back((cache.bytes_served - last.bytes) as f64 * 1000.0 / ms as f64);
                    if self.rates.len() > SNAPSHOTS {
                        self.rates.pop_front();
                    }
                }
            }
            self.served.push_back(Served {
                at_ms: snapshot.timestamp_ms,
                bytes: cache.bytes_served,
            });
            if self.served.len() > SNAPSHOTS {
                self.served.pop_front();
            }
        } else {
            // Without the block cache nothing is counted that a rate could be taken of.
            self.served.clear();
            self.rates.clear();
        }
        self.latest = Some(snapshot);
    }

    /// The rate of the last interval, in bytes a second, when there was one.
    pub(crate) fn rate(&self) -> Option<f64> {
        self.rates.back().copied()
    }

    /// The rates of the last intervals as one line of `width` characters.
    pub(crate) fn spark(&self, width: usize) -> String {
        format::spark(&self.rates.iter().copied().collect::<Vec<_>>(), width)
    }

    /// The share of blocks the cache handed out without a read of the drive.
    pub(crate) fn hit_share(&self) -> Option<f64> {
        let cache = self.latest.as_ref()?.block_cache.as_ref()?;
        let asked = cache.hits + cache.misses;
        (asked > 0).then(|| cache.hits as f64 / asked as f64)
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use reqwest::StatusCode;
    use x_disk_spec::{
        AuthStatusResponse, BlockCacheStats, CredentialEvent, CredentialState, CredentialStatus,
        DriverKind, MetricsSnapshot, MountInfo, ResourceUsage,
    };

    use super::*;
    use crate::client::Refused;

    const TOKEN: &str = "SENTINEL-TOKEN";

    const SECOND: Duration = Duration::from_secs(1);

    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn control(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    /// The console as it starts: not yet talking to any server.
    fn console() -> App {
        App::new(
            ClientOpts {
                server: "http://127.0.0.1:8080".to_string(),
                token: Some(TOKEN.to_string()),
            },
            "0.1.0".to_string(),
            Default::default(),
        )
    }

    /// What the server says of a token it takes.
    fn taken() -> Outcome {
        Outcome::AuthStatus(AuthStatusResponse {
            auth_required: true,
            authenticated: true,
            auth_method: Some("bearer".to_string()),
        })
    }

    /// What the gateway answers a request that carries a token it does not take.
    fn refused_token() -> ClientError {
        Refused {
            status: StatusCode::UNAUTHORIZED,
            code: Some("VFS_AUTH_EXPIRED".to_string()),
            message: "authentication expired: missing or invalid bearer token".to_string(),
        }
        .into()
    }

    fn mount(path: &str, state: Option<CredentialState>) -> MountInfo {
        MountInfo {
            mount_path: path.to_string(),
            driver_kind: DriverKind::Memory,
            driver_id: path.trim_start_matches('/').to_string(),
            proxy_id: None,
            capabilities: Default::default(),
            credential: state.map(|state| CredentialStatus {
                state,
                reason: None,
                expires_at_ms: None,
            }),
        }
    }

    fn snapshot(at_ms: u64, served: Option<u64>) -> Message {
        Message::Metrics(MetricsSnapshot {
            timestamp_ms: at_ms,
            active_mounts: 1,
            cache_entry_count: 0,
            block_cache: served.map(|bytes_served| BlockCacheStats {
                enabled: true,
                hits: 3,
                misses: 1,
                bytes_served,
                capacity_bytes: 1 << 30,
                ..Default::default()
            }),
            resources: ResourceUsage {
                uptime_ms: at_ms,
                memory_rss_bytes: 1,
                cpu_percent: 0.0,
                host_memory_used_bytes: 1,
                host_memory_total_bytes: 2,
                host_cpu_percent: 0.0,
            },
        })
    }

    /// What was asked for, in the order it was asked in.
    fn asked(effects: &Effects) -> Vec<Task> {
        effects.tasks.iter().map(|(_, task)| *task).collect()
    }

    /// The numbers of what was asked for, which are `N`.
    fn numbers<const N: usize>(effects: Effects) -> [u64; N] {
        assert_eq!(effects.tasks.len(), N, "{effects:?}");
        let mut numbers = [0; N];
        for (at, (id, _)) in effects.tasks.iter().enumerate() {
            numbers[at] = *id;
        }
        numbers
    }

    fn paths(app: &App) -> Vec<&str> {
        app.mounts
            .iter()
            .map(|mount| mount.mount_path.as_str())
            .collect()
    }

    /// The console as it is once the server took the token, on its overview page, with the
    /// stream open.
    fn ready() -> App {
        let mut app = console();
        let now = Instant::now();
        let [probe] = numbers(app.start());
        app.update(
            Message::Done {
                id: probe,
                result: Ok(taken()),
            },
            now,
        );
        let generation = app.stream_generation();
        app.update(Message::StreamOpened { generation }, now);
        app
    }

    /// Asks the server at the address on the connect screen again, with the token on it, and
    /// has it answer that it takes the token.
    fn connects_again(app: &mut App, now: Instant) -> Effects {
        let effects = app.update(Message::Key(plain(KeyCode::Enter)), now);
        let [probe] = numbers(effects);
        app.update(
            Message::Done {
                id: probe,
                result: Ok(taken()),
            },
            now,
        )
    }

    /// Nothing answers the first question: the address and the token are seen to, with another
    /// token in place of the first, and the server takes that one.
    #[test]
    fn a_server_that_is_not_there_is_asked_for_again_with_another_token() {
        let mut app = console();
        let now = Instant::now();

        // First the console asks whether the server is there, and for nothing else.
        let effects = app.start();
        assert_eq!(app.screen, Screen::Connecting);
        assert_eq!(asked(&effects), [Task::AuthStatus]);
        assert!(effects.stream.is_none() && !effects.quit && !effects.another_client);

        let [probe] = numbers(effects);
        let effects = app.update(
            Message::Done {
                id: probe,
                result: Err(ClientError::Connect("connection refused".to_string())),
            },
            now,
        );
        assert_eq!(app.screen, Screen::Connect);
        assert_eq!(app.connect.why, "无法连接到服务端：connection refused");
        // Both are there to be corrected, the token among them, though it is not shown.
        assert_eq!(app.connect.server.value(), "http://127.0.0.1:8080");
        assert_eq!(app.connect.token.value(), TOKEN);
        assert_eq!(
            (effects.tasks.is_empty(), effects.stream),
            (true, Some(StreamCommand::Drop))
        );

        // On this screen every character is meant for the address or the token, `q` among them.
        let effects = app.update(Message::Key(plain(KeyCode::Char('q'))), now);
        assert!(!effects.quit);
        assert!(app.connect.server.value().ends_with('q'));
        assert_eq!(app.connect.token.value(), TOKEN);

        // The token is replaced, and Enter asks again, through another client.
        app.update(Message::Key(plain(KeyCode::Tab)), now);
        app.update(Message::Key(control(KeyCode::Char('u'))), now);
        for typed in "SENTINEL-OTHER".chars() {
            app.update(Message::Key(plain(KeyCode::Char(typed))), now);
        }
        let effects = app.update(Message::Key(plain(KeyCode::Enter)), now);
        assert!(effects.another_client);
        assert_eq!(app.opts.token.as_deref(), Some("SENTINEL-OTHER"));
        assert_eq!(app.screen, Screen::Connecting);
        assert_eq!(asked(&effects), [Task::AuthStatus]);
        assert!(!app.connect.why.is_empty());

        // The server takes it: the page is read, the stream is opened, and that is written down.
        let [probe] = numbers(effects);
        let effects = app.update(
            Message::Done {
                id: probe,
                result: Ok(taken()),
            },
            now,
        );
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(
            asked(&effects),
            [Task::Health, Task::Mounts, Task::LocalMount]
        );
        assert_eq!(effects.stream, Some(StreamCommand::Open));
        assert_eq!(app.stream, Stream::Opening);
        assert!(app.connect.why.is_empty());
        assert!(app.logs.read().contains(&"已连上服务端".to_string()));
    }

    /// A token the server does not take is asked about as often as the server says so: by the
    /// first question, by any request, and by the stream ending. Nothing says the token.
    #[test]
    fn a_token_the_server_does_not_take_is_asked_about_whenever_the_server_says_so() {
        let mut app = console();
        let now = Instant::now();
        let [probe] = numbers(app.start());
        let effects = app.update(
            Message::Done {
                id: probe,
                result: Ok(Outcome::AuthStatus(AuthStatusResponse {
                    auth_required: true,
                    authenticated: false,
                    auth_method: None,
                })),
            },
            now,
        );
        assert_eq!(app.screen, Screen::Connect);
        assert_eq!(app.connect.why, NO_TOKEN_TAKEN);
        assert_eq!(
            (effects.stream, effects.quit),
            (Some(StreamCommand::Drop), false)
        );

        let effects = connects_again(&mut app, now);
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(effects.stream, Some(StreamCommand::Open));
        let generation = app.stream_generation();
        app.update(Message::StreamOpened { generation }, now);
        assert_eq!(app.stream, Stream::Open);

        // Then the gateway turns a reading of the page away.
        let [_, mounts, _] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        let effects = app.update(
            Message::Done {
                id: mounts,
                result: Err(refused_token()),
            },
            now,
        );
        assert_eq!(app.screen, Screen::Connect);
        assert_eq!(app.connect.why, NO_TOKEN_TAKEN);
        assert_eq!(
            app.connect.hint,
            "令牌要与服务端启动时设定的（--api-token）一致"
        );
        assert_eq!(app.stream, Stream::Idle);
        assert_eq!(effects.stream, Some(StreamCommand::Drop));
        assert!(app.note.is_none() && !effects.quit);

        // What the dropped stream still had to say is not news.
        let effects = app.update(snapshot(1, Some(0)), now);
        assert_eq!(app.stream, Stream::Idle);
        assert!(app.metrics.latest.is_none() && effects.tasks.is_empty());
        let effects = app.update(
            Message::StreamEnded {
                generation,
                why: None,
            },
            now,
        );
        assert_eq!(app.stream, Stream::Idle);
        assert!(effects.stream.is_none() && app.note.is_none());

        // In again with another token, until the stream itself ends that way.
        let effects = connects_again(&mut app, now);
        assert_eq!(effects.stream, Some(StreamCommand::Open));
        let generation = app.stream_generation();
        assert_ne!(generation, 1);
        app.update(Message::StreamOpened { generation }, now);
        assert_eq!(app.stream, Stream::Open);
        let effects = app.update(
            Message::StreamEnded {
                generation,
                why: Some(refused_token()),
            },
            now,
        );
        assert_eq!(app.screen, Screen::Connect);
        assert_eq!(app.connect.why, NO_TOKEN_TAKEN);
        assert_eq!(
            app.connect.hint,
            "令牌要与服务端启动时设定的（--api-token）一致"
        );
        assert_eq!(app.stream, Stream::Idle);
        assert_eq!(effects.stream, Some(StreamCommand::Drop));
        // The console is left the ordinary way still.
        assert!(
            app.update(Message::Key(control(KeyCode::Char('c'))), now)
                .quit
        );

        let said = format!("{:?}{}", app.connect.why, app.logs.read().join("\n"));
        assert!(!said.contains("SENTINEL"), "{said}");
    }

    /// A reading that was asked for again before the first one came back is dropped, well or
    /// badly, and what was taken once is not taken twice.
    #[test]
    fn an_answer_to_what_was_asked_before_is_dropped() {
        let mut app = ready();
        let now = Instant::now();
        let [health, mounts, local] =
            numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        let [again_health, again_mounts, _] =
            numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));

        let effects = app.update(
            Message::Done {
                id: mounts,
                result: Ok(Outcome::Mounts(vec![mount("/old", None)])),
            },
            now,
        );
        assert!(app.mounts.is_empty() && app.note.is_none());
        assert!(effects.tasks.is_empty() && effects.stream.is_none());
        let effects = app.update(
            Message::Done {
                id: health,
                result: Err(ClientError::Connect("connection reset".to_string())),
            },
            now,
        );
        assert!(app.health.is_none() && app.note.is_none());
        assert!(effects.tasks.is_empty() && effects.stream.is_none());
        // However badly it went: the newer request tells whether the token still passes.
        let effects = app.update(
            Message::Done {
                id: local,
                result: Err(refused_token()),
            },
            now,
        );
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!((effects.stream.is_none(), app.note.is_none()), (true, true));

        let effects = app.update(
            Message::Done {
                id: again_mounts,
                result: Ok(Outcome::Mounts(vec![mount("/new", None)])),
            },
            now,
        );
        assert_eq!(paths(&app), ["/new"]);
        assert!(effects.tasks.is_empty());
        app.update(
            Message::Done {
                id: again_mounts,
                result: Ok(Outcome::Mounts(vec![mount("/twice", None)])),
            },
            now,
        );
        assert_eq!(paths(&app), ["/new"]);
        app.update(
            Message::Done {
                id: again_health,
                result: Ok(Outcome::Health(HealthResponse {
                    status: "ok".to_string(),
                    version: "0.1.0".to_string(),
                    mount_count: 1,
                    database_kind: None,
                })),
            },
            now,
        );
        assert_eq!(
            app.health.as_ref().map(|health| health.mount_count),
            Some(1)
        );
    }

    /// What the server says of itself when it is well.
    fn health() -> Outcome {
        Outcome::Health(HealthResponse {
            status: "ok".to_string(),
            version: "0.1.0".to_string(),
            mount_count: 1,
            database_kind: None,
        })
    }

    /// What failed of a reading is said for a while and then goes away, and the log keeps it;
    /// an answer that cannot be read says what to make of it; a remark goes away on its own.
    #[test]
    fn what_failed_of_a_reading_is_said_for_a_while_and_the_log_keeps_it() {
        let mut app = ready();
        let now = Instant::now();
        let [first, _, _] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        app.update(
            Message::Done {
                id: first,
                result: Err(ClientError::Connect("connection reset".to_string())),
            },
            now,
        );
        let said = "读取健康状态：failed to connect to x-disk server: connection reset";
        assert_eq!(
            app.note,
            Some(Note {
                head: "读取健康状态".to_string(),
                text: "failed to connect to x-disk server: connection reset".to_string(),
                until: Some(now + FLASH),
                failed: true,
            })
        );
        assert!(app.logs.read().contains(&format!("失败：{said}")));

        // A reading that comes back well afterwards does not blot it out; time does.
        let [second, _, _] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        app.update(
            Message::Done {
                id: second,
                result: Ok(health()),
            },
            now,
        );
        app.update(Message::Tick, now + FLASH - Duration::from_millis(1));
        assert!(app.note.is_some());
        app.update(Message::Tick, now + FLASH);
        assert!(app.note.is_none());
        assert!(app.logs.read().contains(&format!("失败：{said}")));

        // Esc sends it away sooner.
        let [third, _, _] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        app.update(
            Message::Done {
                id: third,
                result: Err(ClientError::Connect("connection reset".to_string())),
            },
            now,
        );
        assert!(app.note.is_some());
        app.update(Message::Key(plain(KeyCode::Esc)), now);
        assert!(app.note.is_none());

        // An answer of a shape this console does not read says what to make of that.
        let [_, mounts, _] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        app.update(
            Message::Done {
                id: mounts,
                result: Err(ClientError::Decode(
                    "invalid type: string \"x\"".to_string(),
                )),
            },
            now,
        );
        assert_eq!(
            app.note.as_ref().map(|note| (note.head.as_str(), note.text.as_str())),
            Some((
                "读取挂载",
                "无法解析服务端的响应，版本是否匹配：invalid JSON from server: invalid type: string \"x\""
            ))
        );

        // The stream went and came back, which is said for a while.
        let generation = app.stream_generation();
        app.update(
            Message::StreamEnded {
                generation,
                why: None,
            },
            now,
        );
        let back = now + SECOND;
        app.update(Message::Tick, back);
        app.update(
            Message::StreamOpened {
                generation: generation + 1,
            },
            back,
        );
        let remark = app.note.clone().expect("the stream coming back is said");
        assert!(!remark.failed && remark.text == "指标流重新连上了");
        assert_eq!(remark.until, Some(back + FLASH));
        app.update(Message::Tick, back + FLASH - Duration::from_millis(1));
        assert!(app.note.is_some());
        let effects = app.update(Message::Tick, back + FLASH);
        assert!(app.note.is_none() && effects.stream.is_none() && !effects.quit);
    }

    /// A stream that ends is opened again, after a wait that grows as long as it keeps ending;
    /// what an opening that was dropped has to say is not news; and Ctrl+R does not wait.
    #[test]
    fn a_stream_that_ends_is_opened_again_after_a_wait_that_grows() {
        let mut app = ready();
        let now = Instant::now();
        let generation = app.stream_generation();
        app.update(
            Message::StreamEnded {
                generation,
                why: None,
            },
            now,
        );
        assert_eq!(app.stream, Stream::Retry { at: now + SECOND });
        assert_eq!(app.stream_said(), "指标流 1 秒后重连");
        assert!(app
            .logs
            .read()
            .contains(&"服务端关闭了指标流；1 秒后重连".to_string()));

        // Not before the wait is over.
        let effects = app.update(Message::Tick, now + SECOND - Duration::from_millis(1));
        assert!(effects.stream.is_none() && app.note.is_none());
        assert_eq!(app.stream_said(), "指标流 1 秒后重连");
        let effects = app.update(Message::Tick, now + SECOND);
        assert_eq!(effects.stream, Some(StreamCommand::Open));
        assert_eq!(app.stream, Stream::Opening);
        assert_eq!(app.stream_said(), "正在打开指标流");
        assert!(app.note.is_none());

        // It opens: that it is back is said, for a while.
        let again = now + SECOND;
        app.update(
            Message::StreamOpened {
                generation: generation + 1,
            },
            again,
        );
        assert_eq!(app.stream, Stream::Open);
        assert_eq!(
            app.note.as_ref().map(|note| note.text.as_str()),
            Some("指标流重新连上了")
        );

        // It ends again at once, before a snapshot came through: that is the same going on, and
        // the wait doubles, with what the server said of it.
        app.update(
            Message::StreamEnded {
                generation: generation + 1,
                why: Some(ClientError::Read("connection closed".to_string())),
            },
            again,
        );
        assert_eq!(
            app.stream,
            Stream::Retry {
                at: again + 2 * SECOND
            }
        );
        assert_eq!(app.stream_said(), "指标流 2 秒后重连");
        assert!(app.logs.read().contains(
            &"指标流断开：failed to read server response: connection closed；2 秒后重连"
                .to_string()
        ));
        // The ending of an opening that was dropped says nothing.
        let effects = app.update(
            Message::StreamEnded {
                generation,
                why: None,
            },
            again,
        );
        assert!(effects.stream.is_none());
        assert_eq!(
            app.stream,
            Stream::Retry {
                at: again + 2 * SECOND
            }
        );

        // The user does not wait for it.
        let effects = app.update(Message::Key(control(KeyCode::Char('r'))), again + SECOND);
        assert_eq!(effects.stream, Some(StreamCommand::Open));
        assert_eq!(app.stream, Stream::Opening);
        assert_eq!(app.stream_generation(), generation + 2);
        app.update(
            Message::StreamOpened {
                generation: generation + 2,
            },
            again + SECOND,
        );
        assert_eq!(app.stream, Stream::Open);
        assert_eq!(
            app.note.as_ref().map(|note| note.text.as_str()),
            Some("指标流重新连上了")
        );

        // A snapshot comes through, and the stream ends a long while after: the count starts
        // over.
        app.update(snapshot(1, None), again + SECOND);
        let much_later = again + Duration::from_secs(3_600);
        app.update(
            Message::StreamEnded {
                generation: generation + 2,
                why: None,
            },
            much_later,
        );
        assert_eq!(
            app.stream,
            Stream::Retry {
                at: much_later + SECOND
            }
        );
        app.update(Message::Tick, much_later + SECOND);
        app.update(
            Message::StreamOpened {
                generation: generation + 3,
            },
            much_later + SECOND,
        );
        assert_eq!(app.stream, Stream::Open);

        // Opened again while it is open: nothing is said, for it never went away. What was said
        // before is left as it was, until it goes on its own.
        let before = app.note.clone();
        assert!(before.is_some());
        app.update(
            Message::Key(control(KeyCode::Char('r'))),
            much_later + SECOND,
        );
        app.update(
            Message::StreamOpened {
                generation: generation + 4,
            },
            much_later + SECOND,
        );
        assert_eq!((app.stream, app.note.clone()), (Stream::Open, before));
        app.update(Message::Tick, much_later + SECOND + FLASH);
        assert!(app.note.is_none());
        app.update(
            Message::Key(control(KeyCode::Char('r'))),
            much_later + SECOND + FLASH,
        );
        app.update(
            Message::StreamOpened {
                generation: generation + 5,
            },
            much_later + SECOND + FLASH,
        );
        assert_eq!((app.stream, app.note.clone()), (Stream::Open, None));
    }

    /// The rate is taken between two snapshots, from what the block cache served; a server
    /// that started again says nothing of the interval; and only five minutes of it are kept.
    #[test]
    fn a_rate_is_taken_between_two_snapshots_and_never_from_a_server_that_started_again() {
        let mut metrics = Metrics::default();
        assert_eq!(metrics.rate(), None);
        assert_eq!(metrics.spark(10), " ".repeat(10));
        assert_eq!(metrics.hit_share(), None);

        // One snapshot says no rate.
        metrics.take(snapshot(0, Some(0)).into_metrics());
        assert_eq!(metrics.rate(), None);
        assert_eq!(metrics.hit_share(), Some(0.75));

        // Five seconds, five MiB: a MiB a second, whatever the snapshots weigh.
        metrics.take(snapshot(5_000, Some(5 << 20)).into_metrics());
        assert_eq!(metrics.rate(), Some(f64::from(1 << 20)));
        metrics.take(snapshot(6_000, Some(6 << 20)).into_metrics());
        assert_eq!(metrics.rate(), Some(f64::from(1 << 20)));

        // The server started again and counts from zero: that interval says nothing.
        metrics.take(snapshot(11_000, Some(1 << 20)).into_metrics());
        assert_eq!(metrics.rate(), Some(f64::from(1 << 20)));
        // Nor do two snapshots at one time.
        metrics.take(snapshot(11_000, Some(2 << 20)).into_metrics());
        assert_eq!(metrics.rate(), Some(f64::from(1 << 20)));

        // Without the block cache nothing is counted that a rate could be taken of.
        metrics.take(snapshot(16_000, None).into_metrics());
        assert_eq!((metrics.rate(), metrics.hit_share()), (None, None));
        metrics.take(snapshot(21_000, Some(0)).into_metrics());
        assert_eq!(metrics.rate(), None);

        // Five minutes of it are kept, and no more. A block of 8 KiB is served in every other
        // interval, and nothing in the rest: the line says so, in the room it is given.
        let mut served = 0;
        for step in 0..(SNAPSHOTS * 2) as u64 {
            served += (step % 2) * 8192;
            metrics.take(snapshot(26_000 + step * 5_000, Some(served)).into_metrics());
        }
        assert_eq!(
            (metrics.served.len(), metrics.rates.len()),
            (SNAPSHOTS, SNAPSHOTS)
        );
        assert_eq!(metrics.spark(8), " @ @ @ @");
        assert_eq!(metrics.spark(200).len(), 200);
    }

    /// What became of a mount's credentials is taken at once; of a mount the console has not
    /// heard of, or that is gone, it has the mounts read.
    #[test]
    fn what_became_of_a_mount_s_credentials_is_taken_at_once() {
        let mut app = ready();
        let now = Instant::now();
        let [_, mounts, _] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
        app.update(
            Message::Done {
                id: mounts,
                result: Ok(Outcome::Mounts(vec![
                    mount("/fine", Some(CredentialState::Valid)),
                    mount("/bare", None),
                ])),
            },
            now,
        );
        assert_eq!(paths(&app), ["/fine", "/bare"]);

        let expired = CredentialStatus {
            state: CredentialState::Expired,
            reason: Some("Cookie 已失效".to_string()),
            expires_at_ms: None,
        };
        let effects = app.update(
            Message::Credential(CredentialEvent {
                mount_path: "/fine".to_string(),
                credential: Some(expired.clone()),
            }),
            now,
        );
        assert!(effects.tasks.is_empty());
        assert_eq!(
            app.mounts[0].credential,
            Some(CredentialStatus {
                state: CredentialState::Expired,
                ..expired
            })
        );
        // The one to see to first comes first from now on.
        assert_eq!(paths(&app), ["/fine", "/bare"]);

        for told_of in ["/new", "/gone"] {
            let effects = app.update(
                Message::Credential(CredentialEvent {
                    mount_path: told_of.to_string(),
                    credential: None,
                }),
                now,
            );
            assert_eq!(asked(&effects), [Task::Mounts]);
        }

        // With no stream to hear it from, the same says nothing.
        let generation = app.stream_generation();
        app.update(
            Message::StreamEnded {
                generation,
                why: None,
            },
            now,
        );
        let effects = app.update(
            Message::Credential(CredentialEvent {
                mount_path: "/new".to_string(),
                credential: None,
            }),
            now,
        );
        assert!(effects.tasks.is_empty());
    }

    /// The keys do what the bottom of the screen and the help say they do.
    #[test]
    fn the_keys_do_what_the_screen_says_they_do() {
        let mut app = ready();
        let now = Instant::now();
        assert!(app
            .update(Message::Key(plain(KeyCode::Char('6'))), now)
            .tasks
            .is_empty());
        assert_eq!(app.tab, Tab::Logs);
        // The logs are read from memory: nothing is asked of the server.
        assert!(app
            .update(Message::Key(plain(KeyCode::Char('r'))), now)
            .tasks
            .is_empty());
        assert_eq!(
            app.update(Message::Key(plain(KeyCode::Tab)), now)
                .tasks
                .len(),
            3
        );
        assert_eq!(app.tab, Tab::Overview);
        app.update(Message::Key(plain(KeyCode::BackTab)), now);
        assert_eq!(app.tab, Tab::Logs);
        // The arrows go the same way as Tab and Shift+Tab.
        app.update(Message::Key(plain(KeyCode::Right)), now);
        assert_eq!(app.tab, Tab::Overview);
        app.update(Message::Key(plain(KeyCode::Left)), now);
        assert_eq!(app.tab, Tab::Logs);
        // A key of a page that is not there yet does nothing.
        app.update(Message::Key(plain(KeyCode::Char('3'))), now);
        assert_eq!(app.tab, Tab::Logs);

        // The help is opened over any page, and takes every key while it is open.
        app.update(Message::Key(plain(KeyCode::Char('?'))), now);
        assert!(app.help);
        let effects = app.update(Message::Key(plain(KeyCode::Char('q'))), now);
        assert!(!effects.quit && effects.tasks.is_empty());
        assert_eq!((app.tab, app.help), (Tab::Logs, true));
        app.update(Message::Key(plain(KeyCode::Esc)), now);
        assert!(!app.help);
        app.update(Message::Key(plain(KeyCode::Char('?'))), now);
        app.update(Message::Key(plain(KeyCode::Char('?'))), now);
        assert!(!app.help);

        // Leaving: `q`, Ctrl+C, or the process being asked to stop.
        assert!(
            app.update(Message::Key(plain(KeyCode::Char('q'))), now)
                .quit
        );
        assert!(
            app.update(Message::Key(control(KeyCode::Char('c'))), now)
                .quit
        );
        assert!(app.update(Message::Quit, now).quit);

        // While the first question is on its way, `q` and Esc leave as well; nothing is asked
        // for over it.
        let mut waiting = console();
        let effects = waiting.start();
        assert_eq!(
            (waiting.screen, waiting.tab),
            (Screen::Connecting, Tab::Overview)
        );
        assert_eq!(asked(&effects), [Task::AuthStatus]);
        assert!(
            !waiting
                .update(Message::Key(plain(KeyCode::Char('r'))), now)
                .quit
        );
        assert!(
            waiting
                .update(Message::Key(plain(KeyCode::Char('q'))), now)
                .quit
        );
        assert!(waiting.update(Message::Key(plain(KeyCode::Esc)), now).quit);
    }

    /// The connect screen says what to do about it by what went wrong: nothing answers, the
    /// token is not taken, or something else answers.
    #[test]
    fn the_connect_screen_says_what_to_do_about_whatever_went_wrong() {
        let asked = |err: ClientError| {
            let mut app = console();
            let now = Instant::now();
            let [probe] = numbers(app.start());
            app.update(
                Message::Done {
                    id: probe,
                    result: Err(err),
                },
                now,
            );
            (app.connect.why.clone(), app.connect.hint)
        };
        const REACH: &str = "确认服务端已经启动（x-disk serve），地址与端口写对了";
        assert_eq!(
            asked(ClientError::Connect("connection refused".to_string())),
            ("无法连接到服务端：connection refused".to_string(), REACH)
        );
        assert_eq!(
            asked(ClientError::Read("unexpected EOF".to_string())),
            ("服务端的应答没有读完：unexpected EOF".to_string(), REACH)
        );
        assert_eq!(
            asked(ClientError::Decode("invalid type: string".to_string())),
            (
                "无法解析服务端的响应，版本是否匹配：invalid JSON from server: invalid type: string".to_string(),
                "确认地址指向的是 x-disk 的控制面，版本与本程序相配"
            )
        );
        // What some other page answered is kept to its first line.
        let page = Refused {
            status: StatusCode::NOT_FOUND,
            code: None,
            message: "<!doctype html>\n<html>404</html>".to_string(),
        };
        assert_eq!(
            asked(page.into()),
            (
                "服务端没有照请求应答：server returned HTTP 404 Not Found: <!doctype html>"
                    .to_string(),
                "确认地址指向的是 x-disk 的控制面，版本与本程序相配"
            )
        );
    }

    /// The keys of the pages are said as they are: a range once they follow each other, each of
    /// them while some are missing in between.
    #[test]
    fn the_keys_of_the_pages_are_said_as_they_are() {
        assert_eq!(Tab::page_keys(), "1/6");
        assert_eq!(Tab::behind('1'), Some(Tab::Overview));
        assert_eq!(Tab::behind('6'), Some(Tab::Logs));
        assert_eq!(Tab::behind('3'), None);
        assert_eq!(
            Tab::Overview.hints(),
            ["r 刷新", "1/6 页签", "? 帮助", "q 退出"]
        );
        assert_eq!(Tab::Logs.hints(), ["1/6 页签", "? 帮助", "q 退出"]);
        // Around the ends, with two pages: each way leads to the other.
        assert_eq!(
            (Tab::Overview.next(), Tab::Overview.previous()),
            (Tab::Logs, Tab::Logs)
        );
        assert_eq!(
            (Tab::Logs.next(), Tab::Logs.previous()),
            (Tab::Overview, Tab::Overview)
        );
    }

    impl Message {
        /// The snapshot this message carries.
        fn into_metrics(self) -> MetricsSnapshot {
            let Self::Metrics(snapshot) = self else {
                unreachable!()
            };
            snapshot
        }
    }
}
