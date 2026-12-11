//! The console's state, and how it takes what it is told. Nothing here touches the terminal or
//! the server, which is what lets the transitions be tested by feeding messages in.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use x_disk_spec::{
    CredentialEvent, CredentialState, DriverSchemaDescriptor, HealthResponse, LocalMountState,
    LocalMountStatus, LocalMountVia, MetricsSnapshot, MountConfigSnapshot, MountInfo,
    SecretListResponse, StartLocalMountRequest,
};

use super::form::{Form, Written};
use super::format;
use super::input::TextField;
use super::log_buffer::LogBuffer;
use super::message::{
    again_after, Effects, Lane, Message, MountToSend, Outcome, StreamCommand, Task,
};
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

/// The most mounts the overview lists before the rest are only counted.
pub(crate) const LISTED: usize = 6;

/// How long a drive is given to say whether it takes the credentials it was just given
/// (`vfs-semantics.md`, section 15).
const ANSWER_WITHIN: Duration = Duration::from_secs(20);

/// How often the mount on the host is looked at while it is mounting.
const HOST_LOOK: Duration = Duration::from_secs(1);

/// Where the keys can go in the form of a mount.
const PATH: usize = 0;
const DRIVER_ID: usize = 1;
const PROXY: usize = 2;
const FIRST_CONFIG: usize = 3;

/// The pages of the console, each behind its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tab {
    Overview,
    Mounts,
    Logs,
}

impl Tab {
    /// The pages, in the order of their keys.
    pub(super) const ALL: [Self; 3] = [Self::Overview, Self::Mounts, Self::Logs];

    /// The key that opens the page.
    pub(crate) fn key(self) -> char {
        match self {
            Self::Overview => '1',
            Self::Mounts => '2',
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
            Self::Mounts => "挂载",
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
        match self {
            Self::Overview => {
                hints.extend(["↑↓ 选择", "Enter 查看", "r 刷新"].map(String::from));
            }
            Self::Mounts => {
                hints.extend(
                    ["↑↓ 选择", "Enter 查看/编辑", "a 新增", "d 删除", "r 刷新"].map(String::from),
                );
            }
            Self::Logs => {}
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
            Self::Schemas => "读取驱动列表",
            Self::Config => "读取挂载配置",
            Self::Secrets => "读取密钥列表",
            Self::Save => "保存挂载",
            Self::Delete => "删除挂载",
            Self::HostStart => "挂载到本地目录",
            Self::HostStop => "停止本地挂载",
        }
    }

    /// Whether the user set the request in motion from a form or a confirmation. When it
    /// fails, that stays said until it is seen to; a reading is asked for again with `r`.
    fn is_work(self) -> bool {
        matches!(
            self,
            Self::Save | Self::Delete | Self::HostStart | Self::HostStop
        )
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

/// What is open over the page.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Overlay {
    #[default]
    Nothing,
    /// A mount is being written: a new one, or one that is there to be changed.
    Mount(MountForm),
    /// The mount at the path is about to be deleted.
    Deleting(String),
    /// The server's namespace is being asked for on a directory of the host.
    Host(HostForm),
    /// The mount on the host is about to be stopped.
    StoppingHost,
}

/// A mount as it is being written on the screen.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MountForm {
    /// The drive, as one of the server's schemas, once it is picked: before that the drives
    /// are listed to be picked from.
    pub(crate) kind: Option<usize>,
    /// The row of that list that is picked.
    pub(crate) picked: usize,
    pub(crate) path: TextField,
    /// What the server is to call the drive, when it is not to make up a name.
    pub(crate) driver_id: TextField,
    /// The proxy the mount goes through, for a drive that can go through one.
    pub(crate) proxy: Option<TextField>,
    pub(crate) config: Form,
    /// The mount as it is, when it is one that is there already.
    pub(crate) existing: Option<Existing>,
    /// Which field the keys go to.
    pub(crate) focus: usize,
    /// What is wrong with what was written, here or by the server.
    pub(crate) wrong: Option<String>,
}

/// A mount that is there already, as the form is to change it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Existing {
    pub(crate) mount_path: String,
    /// The drive refused the credentials it was given: what is written is a new authorization.
    pub(crate) refused: Option<String>,
}

impl MountForm {
    /// The fields the keys can go to, in the order Tab goes through them. A mount that is
    /// there already keeps its path.
    pub(crate) fn stops(&self) -> Vec<usize> {
        let mut stops = Vec::new();
        if self.existing.is_none() {
            stops.push(PATH);
        }
        stops.push(DRIVER_ID);
        if self.proxy.is_some() {
            stops.push(PROXY);
        }
        stops.extend(FIRST_CONFIG..FIRST_CONFIG + self.config.len());
        stops
    }

    fn stop_moved(&self, stop: usize, way: isize) -> usize {
        let stops = self.stops();
        let at = stops.iter().position(|said| *said == stop).unwrap_or(0) as isize;
        stops[(at + way).rem_euclid(stops.len().max(1) as isize) as usize]
    }

    /// Gives a key to the field that has the keys; `false` when the key is not the field's to
    /// take.
    pub(crate) fn take(&mut self, key: KeyEvent) -> bool {
        match self.focus {
            PATH => self.path.take(key),
            DRIVER_ID => self.driver_id.take(key),
            PROXY => self.proxy.as_mut().is_some_and(|proxy| proxy.take(key)),
            at => self.config.take(at - FIRST_CONFIG, key),
        }
    }

    /// What the field at `stop` is called on the screen.
    pub(crate) fn label(&self, stop: usize) -> String {
        match stop {
            PATH => "挂载路径".to_string(),
            DRIVER_ID => "驱动标识".to_string(),
            PROXY => "代理".to_string(),
            at => self.config.field(at - FIRST_CONFIG).name.clone(),
        }
    }

    /// What is written in the field at `stop`, for a field that is written into: the text as
    /// it shows in `width` cells, and the column the cursor is at in it.
    pub(crate) fn shown(&self, stop: usize, width: u16) -> Option<(String, u16)> {
        self.text_at(stop).map(|text| text.shown(width))
    }

    fn text_at(&self, stop: usize) -> Option<&TextField> {
        match stop {
            PATH => Some(&self.path),
            DRIVER_ID => Some(&self.driver_id),
            PROXY => self.proxy.as_ref(),
            at => self.config.written(at - FIRST_CONFIG).text(),
        }
    }

    /// What the field at `stop` shows, for a field that is not written into.
    pub(crate) fn mark_shown(&self, stop: usize) -> Option<String> {
        (stop >= FIRST_CONFIG)
            .then(|| self.config.shown(stop - FIRST_CONFIG))
            .flatten()
    }

    /// What is to be known of the field at `stop`: that it has to be filled, or that the
    /// server keeps what it has while it is left empty.
    pub(crate) fn mark(&self, stop: usize) -> &'static str {
        match stop {
            PATH => "必填",
            DRIVER_ID | PROXY => "可留空",
            at => {
                let field = self.config.field(at - FIRST_CONFIG);
                if field.kept {
                    "已保存，留空不变"
                } else if field.required {
                    "必填"
                } else {
                    "可留空"
                }
            }
        }
    }

    /// What the schema says the field at `stop` is for, when it says anything.
    pub(crate) fn said(&self, stop: usize) -> Option<String> {
        if stop < FIRST_CONFIG {
            return match stop {
                PATH => Some("以 / 开头的挂载路径，例如 /docs"),
                DRIVER_ID => Some("留空则由服务端起名"),
                _ => Some("留空则不经过代理"),
            }
            .map(str::to_string);
        }
        let at = stop - FIRST_CONFIG;
        let field = self.config.field(at);
        // What the server keeps of a field is not said again; that leaving it empty keeps it
        // is.
        let kept = if field.kept {
            "；已加密保存，留空保持不变"
        } else {
            ""
        };
        // A field shows a credential as stars, a reference to a secret of the server's among
        // them: the reference is no secret, and says here which one it is.
        let refers = match self.config.written(at) {
            Written::Text(text) if field.kind.is_secret() => text
                .value()
                .trim()
                .starts_with("secret://")
                .then(|| format!("；现在是 {}", text.value().trim())),
            _ => None,
        };
        let mut said = field.description.clone().or_else(|| {
            field.kind.is_secret().then(|| {
                "填凭据的值，或填 secret://<key> 引用服务端保存的密钥；Ctrl+Y 从列表里选"
                    .to_string()
            })
        });
        if let Some(refers) = refers {
            said = Some(match said {
                Some(said) => format!("{said}{refers}"),
                None => refers.trim_start_matches('；').to_string(),
            });
        }
        said.map(|said| format!("{said}{kept}"))
    }
}

/// The server's namespace on a directory of the host, as it is being asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HostForm {
    pub(crate) target: TextField,
    /// The ways the mount can go, as the server says, and which of them is chosen.
    pub(crate) vias: Vec<LocalMountVia>,
    pub(crate) via: usize,
    pub(crate) read_only: bool,
    pub(crate) allow_other: bool,
    /// Whether the host has FUSE, as the server last said.
    pub(crate) fuse_ready: bool,
    pub(crate) focus: usize,
    pub(crate) wrong: Option<String>,
}

const HOST_TARGET: usize = 0;
const HOST_VIA: usize = 1;
const HOST_READ_ONLY: usize = 2;
const HOST_ALLOW_OTHER: usize = 3;

impl HostForm {
    /// Whether letting other users in can be asked for: only a mount through FUSE takes it
    /// (`vfs-semantics.md`, section 17).
    fn takes_allow_other(&self) -> bool {
        match self.vias.get(self.via) {
            Some(LocalMountVia::Fuse) => true,
            Some(LocalMountVia::Auto) => self.fuse_ready,
            _ => false,
        }
    }

    /// The fields the keys can go to, in the order Tab goes through them.
    pub(crate) fn stops(&self) -> Vec<usize> {
        let mut stops = vec![HOST_TARGET, HOST_VIA, HOST_READ_ONLY];
        if self.takes_allow_other() {
            stops.push(HOST_ALLOW_OTHER);
        }
        stops
    }

    fn stop_moved(&self, way: isize) -> usize {
        let stops = self.stops();
        let at = stops
            .iter()
            .position(|said| *said == self.focus)
            .unwrap_or(0) as isize;
        stops[(at + way).rem_euclid(stops.len() as isize) as usize]
    }

    /// Gives a key to the field that has the keys.
    pub(crate) fn take(&mut self, key: KeyEvent) {
        let count = self.vias.len().max(1);
        match (self.focus, key.code) {
            (HOST_TARGET, _) => {
                self.target.take(key);
            }
            (HOST_VIA, KeyCode::Char(' ') | KeyCode::Right | KeyCode::Down) => {
                self.via = (self.via + 1).rem_euclid(count);
            }
            (HOST_VIA, KeyCode::Left | KeyCode::Up) => {
                self.via = (self.via as isize - 1).rem_euclid(count as isize) as usize;
            }
            (HOST_READ_ONLY, KeyCode::Char(' ')) => self.read_only = !self.read_only,
            (HOST_ALLOW_OTHER, KeyCode::Char(' ')) => self.allow_other = !self.allow_other,
            _ => {}
        }
    }

    /// What the field at `stop` is called on the screen.
    pub(crate) fn label(&self, stop: usize) -> &'static str {
        match stop {
            HOST_TARGET => "目标目录",
            HOST_VIA => "路线",
            HOST_READ_ONLY => "只读",
            _ => "允许其他用户",
        }
    }

    /// What the field at `stop` shows, for a field that is not written into.
    pub(crate) fn mark_shown(&self, stop: usize) -> Option<String> {
        match stop {
            HOST_VIA => Some(format!(
                "<{}>",
                self.vias
                    .get(self.via)
                    .map_or_else(String::new, |via| format!("{via:?}").to_lowercase())
            )),
            HOST_READ_ONLY => Some(checked(self.read_only)),
            HOST_ALLOW_OTHER => Some(checked(self.allow_other)),
            _ => None,
        }
    }

    /// What the field at `stop` is for.
    pub(crate) fn said(&self, stop: usize) -> Option<&str> {
        match stop {
            HOST_TARGET => Some("留空则用服务端的默认目录；不存在会创建，存在则须为空"),
            HOST_VIA => Some("auto 由服务端挑一条可用的路线"),
            HOST_ALLOW_OTHER => Some("只对 FUSE 路线有效"),
            _ => None,
        }
    }
}

fn checked(on: bool) -> String {
    if on { "[x]" } else { "[ ]" }.to_string()
}

/// A secret of the server's is being picked, to fill the field at `stop` of the form that is
/// open with a reference to it; `picked` is the row of the list that is picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Picking {
    pub(crate) stop: usize,
    pub(crate) picked: usize,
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

/// A mount was given new credentials, and its drive has not said yet whether it takes them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Authorizing {
    mount_path: String,
    until: Instant,
}

/// What a mount was sent as: it is said so when the server has it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sent {
    /// A mount that was not there.
    New,
    /// A change to one that is there.
    Changed,
    /// New credentials for one whose drive refused them: the drive is waited for after.
    Authorized,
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
    /// The row that is picked on the page.
    pub(crate) picked: usize,
    /// What is open over the page.
    pub(crate) overlay: Overlay,
    /// The drives the server can build, with what each asks for.
    pub(crate) schemas: Vec<DriverSchemaDescriptor>,
    schemas_read: bool,
    /// The keys of the secrets the server keeps, once they are read.
    pub(crate) secrets: Option<SecretListResponse>,
    /// A secret of the server's is being picked, to fill the field of the form that has the
    /// keys with a reference to it.
    pub(crate) picking: Option<Picking>,
    authorizing: Option<Authorizing>,
    /// What the user asked for and the server has not answered yet, and what it is.
    pub(crate) working: Option<(Lane, String)>,
    /// A mount is on its way to the server, and as what.
    sent: Option<Sent>,
    /// When the mount on the host is looked at again, while it is mounting.
    next_host_look: Option<Instant>,
    /// A mount's configuration came back before the schemas the form is made from did.
    pending_config: Option<MountConfigSnapshot>,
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
            picked: 0,
            overlay: Overlay::Nothing,
            schemas: Vec::new(),
            schemas_read: false,
            secrets: None,
            picking: None,
            authorizing: None,
            working: None,
            sent: None,
            next_host_look: None,
            pending_config: None,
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
        // A row that is not there any more is not picked.
        let rows = self.pickable();
        self.picked = self.picked.min(rows.saturating_sub(1));
        std::mem::take(&mut self.effects)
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

    /// The mount that is picked on the page of the mounts.
    pub(crate) fn picked_mount(&self) -> Option<MountInfo> {
        if self.tab != Tab::Mounts {
            return None;
        }
        self.mounts_to_see_to()
            .get(self.picked)
            .map(|mount| (*mount).clone())
    }

    /// Whether the mount on the host is there to be asked for: the server was asked, and it
    /// says its host can mount.
    pub(crate) fn host_can_be_asked(&self) -> bool {
        self.local.as_ref().is_some_and(|local| local.supported)
    }

    /// Whether the mount on the host is the row that is picked on the overview: it comes after
    /// the mounts that are listed.
    pub(crate) fn host_is_picked(&self) -> bool {
        self.tab == Tab::Overview
            && self.picked == self.mounts_to_see_to().len().min(LISTED)
            && self.host_can_be_asked()
    }

    /// How many rows there are to pick on the page.
    pub(crate) fn pickable(&self) -> usize {
        match self.tab {
            Tab::Overview => {
                self.mounts_to_see_to().len().min(LISTED) + usize::from(self.host_can_be_asked())
            }
            Tab::Mounts => self.mounts.len(),
            Tab::Logs => 0,
        }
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

    /// Has the server do `task`, and says what is on its way until it is answered. What
    /// failed of the same thing before is not said over the new attempt.
    fn work(&mut self, task: Task, said: &str) {
        let lane = task.lane();
        if self
            .note
            .as_ref()
            .is_some_and(|note| note.failed && note.head == lane.asking())
        {
            self.note = None;
        }
        self.working = Some((lane, said.to_string()));
        self.ask(task);
    }

    /// Reads what the page shows again.
    fn refresh(&mut self) {
        match self.tab {
            Tab::Overview => {
                self.ask(Task::Health);
                self.ask(Task::Mounts);
                self.ask(Task::LocalMount);
            }
            Tab::Mounts => {
                self.ask(Task::Mounts);
                // The forms are made from these: read them the once.
                if !self.schemas_read {
                    self.ask(Task::Schemas);
                }
            }
            Tab::Logs => {}
        }
    }

    /// Whether the console is out for the stream: opening it, or on it. What a stream it has
    /// dropped still had to say is not news.
    fn following(&self) -> bool {
        matches!(self.stream, Stream::Opening | Stream::Open)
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
            if key.code == KeyCode::Char('y') {
                self.pick_secret();
                return;
            }
            // With Ctrl held, the stream is opened again where nothing is written; where
            // something is, the keys are the field's, as `Ctrl+U` is.
            if self.overlay == Overlay::Nothing {
                if key.code == KeyCode::Char('r') {
                    self.open_stream();
                }
                return;
            }
        }
        if self.picking.is_some() {
            self.picker_key(key);
            return;
        }
        if let Overlay::Mount(_) = self.overlay {
            self.mount_key(key);
            return;
        }
        if let Overlay::Host(_) = self.overlay {
            self.host_key(key);
            return;
        }
        if matches!(self.overlay, Overlay::Deleting(_)) {
            match key.code {
                // Only Enter takes the mount away: `d` was pressed once already.
                KeyCode::Enter => self.delete_mount(),
                KeyCode::Esc => self.overlay = Overlay::Nothing,
                _ => {}
            }
            return;
        }
        if matches!(self.overlay, Overlay::StoppingHost) {
            match key.code {
                KeyCode::Enter => self.stop_host(),
                KeyCode::Esc => self.overlay = Overlay::Nothing,
                _ => {}
            }
            return;
        }
        self.page_key(key);
    }

    fn page_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q') => self.effects.quit = true,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('r') => self.refresh(),
            // On the page of the mounts a mount is added, and one is taken away.
            KeyCode::Char('a') if self.tab == Tab::Mounts => self.new_mount(),
            KeyCode::Char('d') if self.tab == Tab::Mounts => self.ask_delete(),
            KeyCode::Up | KeyCode::Char('k') => self.pick_moved(-1),
            KeyCode::Down | KeyCode::Char('j') => self.pick_moved(1),
            KeyCode::Enter => self.open_picked(),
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

    fn pick_moved(&mut self, way: i64) {
        let rows = self.pickable() as i64;
        self.picked = (self.picked as i64 + way).rem_euclid(rows.max(1)) as usize;
    }

    /// What Enter does to the row that is picked: a mount is opened to be seen to, and the
    /// mount on the host is asked for, or stopped.
    fn open_picked(&mut self) {
        let listed = match self.tab {
            Tab::Overview => LISTED,
            _ => usize::MAX,
        };
        if self.picked < listed {
            if let Some(path) = self
                .mounts_to_see_to()
                .get(self.picked)
                .map(|mount| mount.mount_path.clone())
            {
                self.edit_mount(path);
                return;
            }
        }
        if self.tab == Tab::Overview && self.host_can_be_asked() {
            self.open_host();
        }
    }

    /// Opens a new mount to be written, starting with which drive it is.
    fn new_mount(&mut self) {
        if !self.schemas_read {
            self.ask(Task::Schemas);
        }
        self.overlay = Overlay::Mount(MountForm {
            kind: None,
            picked: 0,
            // The path grows after the slash.
            path: TextField::new("/", false),
            driver_id: TextField::default(),
            proxy: None,
            config: Form::default(),
            existing: None,
            focus: PATH,
            wrong: None,
        });
    }

    fn ask_delete(&mut self) {
        let picked = self.picked_mount().map(|mount| mount.mount_path.clone());
        if let Some(path) = picked {
            self.overlay = Overlay::Deleting(path);
        }
    }

    fn delete_mount(&mut self) {
        if self.busy_with(Lane::Delete) {
            return;
        }
        if let Overlay::Deleting(path) = std::mem::take(&mut self.overlay) {
            self.work(Task::DeleteMount(path.clone()), "删除挂载…");
            self.picked = self.picked.min(self.mounts.len().saturating_sub(1));
        }
    }

    /// Opens the mount at `path` to be changed: what the server kept of it is read first.
    fn edit_mount(&mut self, path: String) {
        if !self.schemas_read {
            self.ask(Task::Schemas);
        }
        self.work(Task::Config(path.clone()), "读取挂载配置…");
    }

    /// The form of a mount that is there already, from what the server kept of it.
    fn edit_form(&mut self, kept: MountConfigSnapshot) {
        let Some(kind) = self
            .schemas
            .iter()
            .position(|schema| schema.kind == kept.driver_kind)
        else {
            return self.stayed(format!(
                "{} 的驱动（{}）不在服务端的列表里，改不了",
                kept.mount_path,
                tag(kept.driver_kind)
            ));
        };
        let mut config = Form::of(&self.schemas[kind].config_schema);
        config.fill(&kept.config);
        config.kept(&kept.redacted_secret_fields);
        // The drive refused the credentials: what is written is a new authorization.
        let refused = self
            .mounts
            .iter()
            .find(|mount| mount.mount_path == kept.mount_path)
            .and_then(|mount| mount.credential.as_ref())
            .filter(|credential| credential.state == CredentialState::Expired)
            .and_then(|credential| credential.reason.clone());
        let first_credential = config
            .fields
            .iter()
            .position(|field| field.kept && field.kind.is_secret())
            .map_or(DRIVER_ID, |at| FIRST_CONFIG + at);
        let focused = if refused.is_some() {
            first_credential
        } else {
            DRIVER_ID
        };
        self.overlay = Overlay::Mount(MountForm {
            kind: Some(kind),
            picked: 0,
            path: TextField::new(kept.mount_path.clone(), false),
            driver_id: TextField::new(kept.driver_id.clone(), false),
            proxy: self.schemas[kind]
                .supports_proxy
                .then(|| TextField::new(kept.proxy_id.clone().unwrap_or_default(), false)),
            config,
            existing: Some(Existing {
                mount_path: kept.mount_path.clone(),
                refused,
            }),
            // A mount that is there keeps its path: the name of its drive is where it starts,
            // unless the drive refused its credentials: then the first of them is.
            focus: focused,
            wrong: None,
        });
    }

    fn mount_key(&mut self, key: KeyEvent) {
        enum Act {
            Leave,
            Move(i64),
            Choose,
            Next,
            Before,
            Save,
            Write(KeyEvent),
        }
        let listed = self.schemas.len() as i64;
        let picking = matches!(&self.overlay, Overlay::Mount(form) if form.kind.is_none());
        let act = match key.code {
            KeyCode::Esc => Act::Leave,
            _ if picking => match key.code {
                KeyCode::Up | KeyCode::Char('k') => Act::Move(-1),
                KeyCode::Down | KeyCode::Char('j') => Act::Move(1),
                KeyCode::Enter => Act::Choose,
                _ => return,
            },
            KeyCode::Tab => Act::Next,
            KeyCode::BackTab => Act::Before,
            KeyCode::Enter => Act::Save,
            _ => Act::Write(key),
        };
        match act {
            Act::Leave => self.overlay = Overlay::Nothing,
            Act::Move(way) => {
                if let Overlay::Mount(form) = &mut self.overlay {
                    form.picked = (form.picked as i64 + way).rem_euclid(listed.max(1)) as usize;
                }
            }
            Act::Choose => {
                let schema = match &self.overlay {
                    Overlay::Mount(form) => self.schemas.get(form.picked).cloned(),
                    _ => None,
                };
                if let (Overlay::Mount(form), Some(schema)) = (&mut self.overlay, schema) {
                    form.kind = Some(form.picked);
                    form.config = Form::of(&schema.config_schema);
                    form.proxy = schema.supports_proxy.then(|| TextField::new("", false));
                    form.focus = PATH;
                }
            }
            Act::Next => {
                if let Overlay::Mount(form) = &mut self.overlay {
                    form.focus = form.stop_moved(form.focus, 1);
                }
            }
            Act::Before => {
                if let Overlay::Mount(form) = &mut self.overlay {
                    form.focus = form.stop_moved(form.focus, -1);
                }
            }
            Act::Save => self.save_mount(),
            Act::Write(key) => {
                if let Overlay::Mount(form) = &mut self.overlay {
                    form.wrong = None;
                    form.take(key);
                }
            }
        }
    }

    /// Whether what the user set in motion on the lane is on its way: it is not set in
    /// motion again until the server has answered.
    fn busy_with(&self, lane: Lane) -> bool {
        self.working.as_ref().is_some_and(|(busy, _)| *busy == lane)
    }

    /// Sends the mount as it was written, once what was written will do.
    fn save_mount(&mut self) {
        if self.busy_with(Lane::Save) {
            return;
        }
        let Overlay::Mount(form) = &self.overlay else {
            return;
        };
        let Some(kind) = form.kind else {
            return;
        };
        let written = form.path.value().trim().to_string();
        let existing = form.existing.clone();
        let wrong = if existing.is_none() && !path_will_do(&written) {
            Some("挂载路径要以 / 开头，不以 / 结尾，中间不含 //、. 或 ..".to_string())
        } else {
            form.config.wrong()
        };
        let Overlay::Mount(form) = &mut self.overlay else {
            return;
        };
        let Some(wrong) = wrong else {
            form.wrong = None;
            let mut config = form.config.config();
            config.insert("kind".to_string(), tag(self.schemas[kind].kind).into());
            let said = |text: &TextField| {
                let said = text.value().trim();
                (!said.is_empty()).then(|| said.to_string())
            };
            let mount = MountToSend {
                mount_path: existing
                    .as_ref()
                    .map_or_else(|| written.clone(), |existing| existing.mount_path.clone()),
                driver_id: said(&form.driver_id),
                proxy_id: form.proxy.as_ref().and_then(said),
                config,
                exists: existing.is_some(),
            };
            self.sent = Some(match &existing {
                Some(existing) if existing.refused.is_some() => Sent::Authorized,
                Some(_) => Sent::Changed,
                None => Sent::New,
            });
            self.work(Task::Save(mount), "保存挂载…");
            return;
        };
        form.wrong = Some(wrong);
    }

    /// The mount that was sent is there, as the server says of it. The form it was sent from
    /// closes, if it is still open: the console does not wait for the server with it, and
    /// another may have been opened since.
    fn saved(&mut self, mount: &MountInfo) {
        let path = mount.mount_path.as_str();
        let its_form = match &self.overlay {
            Overlay::Mount(form) => form.existing.as_ref().map_or_else(
                || form.path.value().trim() == path,
                |existing| existing.mount_path == path,
            ),
            _ => false,
        };
        if its_form {
            self.overlay = Overlay::Nothing;
        }
        match self.sent.take() {
            Some(Sent::Authorized) => {
                self.authorizing = Some(Authorizing {
                    mount_path: path.to_string(),
                    until: self.now + ANSWER_WITHIN,
                });
                self.remark(format!("已保存 {path} 的新凭据，等网盘的答复"));
            }
            Some(Sent::Changed) => self.remark(format!("已更新挂载 {path}")),
            Some(Sent::New) => self.remark(format!("已挂载 {path}")),
            _ => {}
        }
        self.refresh();
    }

    /// Offers the secrets the server keeps, to fill the field that has the keys with a
    /// reference to one of them.
    fn pick_secret(&mut self) {
        let Overlay::Mount(form) = &self.overlay else {
            return;
        };
        // The secrets are offered already.
        if self.picking.is_some() {
            return;
        }
        let stop = form.focus;
        if stop < FIRST_CONFIG || !form.config.takes_secret(stop - FIRST_CONFIG) {
            return;
        }
        // Without a database the server keeps no secrets (`vfs-semantics.md`, section 7).
        if self
            .health
            .as_ref()
            .and_then(|health| health.database_kind)
            .is_none()
        {
            self.remark("服务端没有配置数据库，没有密钥可引用");
            return;
        }
        // The keys are read, and there is none: an empty list has nothing to offer.
        if self
            .secrets
            .as_ref()
            .is_some_and(|secrets| secrets.secrets.is_empty())
        {
            self.remark("服务端还没有保存密钥");
            return;
        }
        self.picking = Some(Picking { stop, picked: 0 });
        if self.secrets.is_none() {
            self.work(Task::Secrets, "读取密钥列表…");
        }
    }

    fn picker_key(&mut self, key: KeyEvent) {
        let Some(picking) = self.picking.as_mut() else {
            return;
        };
        let secrets = self
            .secrets
            .as_ref()
            .map_or(0, |secrets| secrets.secrets.len());
        match key.code {
            KeyCode::Esc => self.picking = None,
            // Nothing is there to be picked until the keys are read.
            _ if self.secrets.is_none() => {}
            KeyCode::Up | KeyCode::Char('k') => picking.picked = picking.picked.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                picking.picked = (picking.picked + 1).min(secrets.saturating_sub(1))
            }
            KeyCode::Enter => {
                let key = self
                    .secrets
                    .as_ref()
                    .and_then(|secrets| secrets.secrets.get(picking.picked))
                    .map(|secret| secret.key.clone());
                // The row the keys are on is the one that is filled in, when there is one.
                if let Some(key) = key {
                    let stop = picking.stop;
                    self.picking = None;
                    if let Overlay::Mount(form) = &mut self.overlay {
                        form.config.refer_to(stop - FIRST_CONFIG, &key);
                    }
                }
            }
            _ => {}
        }
    }

    fn took_secrets(&mut self, secrets: SecretListResponse) {
        // The keys are in, and there is none: what was opened to pick from is closed.
        let none = secrets.secrets.is_empty();
        self.secrets = Some(secrets);
        if none && self.picking.take().is_some() {
            self.remark("服务端还没有保存密钥");
        }
    }

    /// Asks for the server's namespace on a directory of its host, or to stop the one there is.
    fn open_host(&mut self) {
        let Some(local) = self.local.clone() else {
            return;
        };
        match local.state {
            LocalMountState::Mounted => self.overlay = Overlay::StoppingHost,
            LocalMountState::Mounting => {}
            LocalMountState::Unmounted | LocalMountState::Error => {
                let vias = if local.supported_vias.is_empty() {
                    vec![LocalMountVia::Auto]
                } else {
                    local.supported_vias.clone()
                };
                let via = vias
                    .iter()
                    .position(|via| *via == LocalMountVia::Auto)
                    .unwrap_or(0);
                self.overlay = Overlay::Host(HostForm {
                    target: TextField::new(local.default_target, false),
                    vias,
                    via,
                    read_only: local.read_only,
                    allow_other: false,
                    fuse_ready: local.fuse_ready,
                    focus: HOST_TARGET,
                    wrong: None,
                });
            }
        }
    }

    fn host_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.overlay = Overlay::Nothing,
            KeyCode::Tab | KeyCode::Down => {
                if let Overlay::Host(form) = &mut self.overlay {
                    form.focus = form.stop_moved(1);
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Overlay::Host(form) = &mut self.overlay {
                    form.focus = form.stop_moved(-1);
                }
            }
            KeyCode::Enter => self.start_host(),
            _ => {
                if let Overlay::Host(form) = &mut self.overlay {
                    form.take(key);
                    // A way that does not take other users in does not ask for them.
                    if form.focus == HOST_ALLOW_OTHER && !form.takes_allow_other() {
                        form.allow_other = false;
                        form.focus = HOST_READ_ONLY;
                    }
                }
            }
        }
    }

    /// Asks the server for the mount on its host. The form stays until the server says the
    /// mount is there: when it says no, what is wrong with the form is said in it.
    fn start_host(&mut self) {
        if self.busy_with(Lane::HostStart) {
            return;
        }
        let Overlay::Host(form) = &self.overlay else {
            return;
        };
        let target = form.target.value().trim().to_string();
        let request = StartLocalMountRequest {
            target: (!target.is_empty()).then_some(target),
            via: form.vias.get(form.via).copied(),
            read_only: form.read_only,
            allow_other: form.allow_other && form.takes_allow_other(),
        };
        self.work(Task::StartHost(request), "挂载到本地目录…");
    }

    fn stop_host(&mut self) {
        if self.busy_with(Lane::HostStop) {
            return;
        }
        self.overlay = Overlay::Nothing;
        self.work(Task::StopHost, "停止本地挂载…");
    }

    /// The mount on the host is as the server now says; while it is mounting it is looked at
    /// again, and when it is mounted or fails, that is said.
    fn host_changed(&mut self, local: LocalMountStatus) {
        let was = self.local.as_ref().map(|local| local.state);
        self.local = Some(local);
        let local = self.local.as_ref().expect("it was just put there");
        self.next_host_look =
            (local.state == LocalMountState::Mounting).then(|| self.now + HOST_LOOK);
        let target = local.target.clone().unwrap_or_default();
        match local.state {
            LocalMountState::Mounted if was != Some(LocalMountState::Mounted) => {
                self.remark(format!("已挂载到 {target}"));
            }
            LocalMountState::Error if was != Some(LocalMountState::Error) => {
                let why = local.last_error.clone().unwrap_or_default();
                self.stayed(format!("本地挂载出错：{why}"));
            }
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
        if self
            .working
            .as_ref()
            .is_some_and(|(working, _)| *working == lane)
        {
            self.working = None;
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
            Outcome::LocalMount(local) => self.host_changed(local),
            Outcome::AuthStatus(_) => {}
            Outcome::Schemas(schemas) => {
                self.schemas = schemas;
                self.schemas_read = true;
                // A mount's configuration that came first was waiting for these.
                if let Some(kept) = self.pending_config.take() {
                    self.edit_form(kept);
                }
            }
            Outcome::Config(kept) => {
                // The form is made from the schemas: they are had before it is.
                if self.schemas_read {
                    self.edit_form(kept);
                } else {
                    self.pending_config = Some(kept);
                }
            }
            Outcome::Secrets(secrets) => self.took_secrets(secrets),
            Outcome::Saved(mount) => self.saved(&mount),
            Outcome::Deleted(path) => {
                self.remark(format!("已删除挂载 {path}"));
                self.refresh();
            }
            Outcome::HostStarted(local) => {
                self.overlay = Overlay::Nothing;
                self.host_changed(local);
            }
            Outcome::HostStopped(local) => self.host_changed(local),
        }
    }

    fn credential(&mut self, event: CredentialEvent) {
        match self
            .mounts
            .iter_mut()
            .find(|mount| mount.mount_path == event.mount_path)
        {
            // Told at once, without waiting for the next reading of the mounts.
            Some(mount) => mount.credential = event.credential.clone(),
            // A mount the console has not heard of, or one that is gone: read the mounts again.
            None => self.ask(Task::Mounts),
        }
        // The drive was given new credentials, and this is it saying whether it takes them.
        if self
            .authorizing
            .as_ref()
            .is_some_and(|waiting| waiting.mount_path == event.mount_path)
        {
            let said = match event.credential.as_ref().map(|credential| credential.state) {
                // Nothing was asked of the drive yet.
                Some(CredentialState::Unknown) | None => return,
                Some(CredentialState::Valid) => {
                    Some(format!("网盘接受了 {} 的新凭据", event.mount_path))
                }
                Some(CredentialState::Expiring) => Some(format!(
                    "网盘接受了 {} 的新凭据，但它快到期了，没能续期",
                    event.mount_path
                )),
                Some(CredentialState::Expired) => {
                    let why = event
                        .credential
                        .as_ref()
                        .and_then(|credential| credential.reason.clone())
                        .unwrap_or_default();
                    Some(format!("网盘仍然拒绝 {} 的凭据：{why}", event.mount_path))
                }
            };
            self.authorizing = None;
            if let Some(said) = said {
                self.remark(said);
            }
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
        // Nothing that was being written is worth keeping: it was for a server that is gone.
        self.overlay = Overlay::Nothing;
        self.picking = None;
        self.authorizing = None;
        self.working = None;
        self.sent = None;
        self.next_host_look = None;
        self.pending_config = None;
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
        // The mount on the host is mounting: it is looked at until it is not.
        let mounting = self
            .local
            .as_ref()
            .is_some_and(|local| local.state == LocalMountState::Mounting);
        if mounting && self.next_host_look.is_some_and(|at| self.now >= at) {
            self.next_host_look = Some(self.now + HOST_LOOK);
            self.ask(Task::LocalMount);
        }
        // The drive has had its time to say whether it takes the new credentials.
        if self
            .authorizing
            .as_ref()
            .is_some_and(|waiting| self.now >= waiting.until)
        {
            let path = self.authorizing.take().map(|waiting| waiting.mount_path);
            if let Some(path) = path {
                self.remark(format!("还没得到网盘的答复，{path} 的状态见挂载列表"));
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
    fn remark(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.note = Some(Note {
            head: String::new(),
            until: Some(self.now + FLASH),
            failed: false,
            text,
        });
    }

    /// Says that asking `lane` failed, and writes it down. A reading is asked for again with
    /// `r`: what failed of it is said for a while, and the log keeps it. What the user set in
    /// motion stays said until Esc.
    fn failed(&mut self, lane: Lane, err: ClientError) {
        let said = match (&err, lane) {
            (ClientError::Decode(_), _) => unreadable(&err),
            // A mount the server kept nothing of is not one it can change: it came from the
            // server's own arguments.
            (ClientError::Refused(refused), Lane::Config)
                if refused.code.as_deref() == Some("VFS_NOT_FOUND") =>
            {
                "这个挂载不在服务端的配置里（它多半来自启动参数），在这里改不了".to_string()
            }
            (ClientError::Refused(refused), Lane::Config) if refused.status.as_u16() == 501 => {
                "服务端没有配置数据库，挂载不在这里管理".to_string()
            }
            _ => err.to_string(),
        };
        self.logs.note(format!("失败：{}：{said}", lane.asking()));
        // What was not taken was not sent.
        if lane == Lane::Save {
            self.sent = None;
        }
        let stays = lane.is_work() || lane == Lane::Config;
        self.note = Some(Note {
            head: lane.asking().to_string(),
            until: (!stays).then(|| self.now + FLASH),
            failed: true,
            text: said.clone(),
        });
        // What went wrong of what was sent from a form is said in the form too, which stays
        // open to be put right.
        let said = Some(said);
        if let Overlay::Mount(form) = &mut self.overlay {
            form.wrong = said.clone();
        }
        if let Overlay::Host(form) = &mut self.overlay {
            form.wrong = said;
        }
    }

    /// Says that something the user set in motion failed, until Esc, and writes it down.
    fn stayed(&mut self, text: String) {
        self.logs.note(format!("失败：{text}"));
        self.note = Some(Note {
            head: String::new(),
            until: None,
            failed: true,
            text,
        });
    }
}

/// The key a drive is under in a configuration, as the server reads it: spelled the way the
/// server itself spells the kind of a drive, which is not always the way its name is written
/// here (`g_drive`, not `gdrive`).
pub(crate) fn tag(kind: x_disk_spec::DriverKind) -> String {
    match serde_json::to_value(kind) {
        Ok(serde_json::Value::String(said)) => said,
        _ => unreachable!("the kind of a drive is a word"),
    }
}

/// Whether a mount path is one the server can take (`vfs-semantics.md`, section 1).
fn path_will_do(path: &str) -> bool {
    path == "/"
        || (path.starts_with('/')
            && !path.ends_with('/')
            && path
                .trim_matches('/')
                .split('/')
                .all(|segment| !segment.is_empty() && segment != "." && segment != ".."))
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
mod tests;
