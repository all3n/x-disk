//! The console's state, and how it takes what it is told. Nothing here touches the terminal or
//! the server, which is what lets the transitions be tested by feeding messages in.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use x_disk_spec::{
    CredentialEvent, CredentialState, DriverSchemaDescriptor, EntryKind, EntryMeta, HealthResponse,
    LocalMountState, LocalMountStatus, LocalMountVia, MetricsSnapshot, MountConfigSnapshot,
    MountInfo, ProxyListResponse, ProxyProtocol, ProxySummary, PutSecretResponse,
    SecretListResponse, SecretSummary, StartLocalMountRequest,
};

use super::form::{Field, Form, Kind as FieldKind, Written};
use super::format;
use super::input::TextField;
use super::log_buffer::LogBuffer;
use super::message::{
    again_after, Effects, Lane, Message, MountToSend, Outcome, ProxyToSend, SecretToSend,
    StreamCommand, Task, Told,
};
use super::transfer::{Came, Fault, Stand, Transfer, Way};
use crate::client::{ClientError, Refused};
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
    Files,
    Secrets,
    Proxies,
    Logs,
}

impl Tab {
    /// The pages, in the order of their keys.
    pub(super) const ALL: [Self; 6] = [
        Self::Overview,
        Self::Mounts,
        Self::Files,
        Self::Secrets,
        Self::Proxies,
        Self::Logs,
    ];

    /// The key that opens the page.
    pub(crate) fn key(self) -> char {
        match self {
            Self::Overview => '1',
            Self::Mounts => '2',
            Self::Files => '3',
            Self::Secrets => '4',
            Self::Proxies => '5',
            Self::Logs => '6',
        }
    }

    /// Whether things are added, changed and taken away from the page with `a`, `Enter` and
    /// `d`, as the pages of what the server keeps are.
    pub(crate) fn writes(self) -> bool {
        matches!(self, Self::Mounts | Self::Secrets | Self::Proxies)
    }

    /// Whether the page is one list that can be filtered (`vfs-semantics.md`, section 3.7
    /// of the plan): mounts, files, secrets or proxies.
    pub(crate) fn lists(self) -> bool {
        matches!(
            self,
            Self::Mounts | Self::Files | Self::Secrets | Self::Proxies
        )
    }

    /// The page behind `key`.
    pub(crate) fn behind(key: char) -> Option<Self> {
        Self::ALL.into_iter().find(|tab| tab.key() == key)
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Overview => "总览",
            Self::Mounts => "挂载",
            Self::Files => "文件",
            Self::Secrets => "密钥",
            Self::Proxies => "代理",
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

    /// The keys that open the pages, as one says them: a range, for they follow each other.
    pub(crate) fn page_keys() -> String {
        format!(
            "{}-{}",
            Self::ALL[0].key(),
            Self::ALL[Self::ALL.len() - 1].key()
        )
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
            Self::Secrets | Self::Proxies => {
                hints.extend(
                    ["↑↓ 选择", "Enter 查看/编辑", "a 新增", "d 删除", "r 刷新"].map(String::from),
                );
            }
            // In the order of what matters most, for where the row is too short for all of
            // it the last give way first. The rest is in the help.
            Self::Files => hints.extend(
                [
                    "↑↓ 选择",
                    "Enter 进入",
                    "Backspace 上级",
                    "/ 过滤",
                    "u 上传",
                    "s 下载",
                    "d 删除",
                    "n 目录",
                    "e 改名",
                    "c 复制",
                    "r 刷新",
                    "Ctrl+X 取消传输",
                ]
                .map(String::from),
            ),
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
            Self::Files => "读取目录",
            Self::Make => "新建目录",
            Self::Remove => "删除",
            Self::Rename => "改名",
            Self::Duplicate => "复制",
            Self::There => "核对同名文件",
            Self::Schemas => "读取驱动列表",
            Self::Config => "读取挂载配置",
            Self::Secrets => "读取密钥列表",
            Self::Save => "保存挂载",
            Self::Delete => "删除挂载",
            Self::HostStart => "挂载到本地目录",
            Self::HostStop => "停止本地挂载",
            Self::SecretSave => "保存密钥",
            Self::SecretDelete => "删除密钥",
            Self::Proxies => "读取代理",
            Self::ProxySave => "保存代理",
            Self::ProxyDelete => "删除代理",
        }
    }

    /// Whether the lane is of what the server keeps in its database.
    fn keeps(self) -> bool {
        matches!(
            self,
            Self::Secrets
                | Self::SecretSave
                | Self::SecretDelete
                | Self::Proxies
                | Self::ProxySave
                | Self::ProxyDelete
        )
    }

    /// Whether the lane is of something being taken away.
    fn takes_away(self) -> bool {
        matches!(
            self,
            Self::Delete | Self::SecretDelete | Self::ProxyDelete | Self::Remove
        )
    }

    /// Whether the lane is of a change made to what a drive holds, which the WebDAV gateway
    /// answers in its own way (`vfs-semantics.md`, section 3).
    fn changes_files(self) -> bool {
        matches!(
            self,
            Self::Make | Self::Remove | Self::Rename | Self::Duplicate
        )
    }

    /// Whether the user set the request in motion from a form or a confirmation. When it
    /// fails, that stays said until it is seen to; a reading is asked for again with `r`.
    fn is_work(self) -> bool {
        matches!(
            self,
            Self::Save
                | Self::Delete
                | Self::Make
                | Self::Remove
                | Self::Rename
                | Self::Duplicate
                | Self::HostStart
                | Self::HostStop
                | Self::SecretSave
                | Self::SecretDelete
                | Self::ProxySave
                | Self::ProxyDelete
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
    /// A secret or a proxy of the server's is being written.
    Kept(KeptForm),
    /// Something is about to be taken away.
    Deleting(Deleting),
    /// The server's namespace is being asked for on a directory of the host.
    Host(HostForm),
    /// The mount on the host is about to be stopped.
    StoppingHost,
    /// Several things to say at once: what came of saving a secret, for each mount that
    /// takes a credential from it.
    Told { title: String, lines: Vec<String> },
    /// One line is asked for: what something is to be called, or where a file is.
    Ask(Ask),
}

/// Something that is about to be taken away, once Enter says so after the key that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Deleting {
    Mount(String),
    Secret(String),
    Proxy(String),
    /// A file or a directory of a drive's; with a directory, what is in it.
    Entry(EntryMeta),
}

impl Deleting {
    /// What it is, as one says "删除挂载".
    pub(crate) fn called(&self) -> &'static str {
        match self {
            Self::Mount(_) => "挂载",
            Self::Secret(_) => "密钥",
            Self::Proxy(_) => "代理",
            Self::Entry(entry) => match entry.kind {
                EntryKind::Directory => "目录",
                EntryKind::File => "文件",
            },
        }
    }

    /// Its path, its key or its id.
    pub(crate) fn named(&self) -> String {
        match self {
            Self::Mount(named) | Self::Secret(named) | Self::Proxy(named) => named.clone(),
            Self::Entry(entry) => entry.path.clone(),
        }
    }

    fn task(&self) -> Task {
        match self {
            Self::Mount(path) => Task::DeleteMount(path.clone()),
            Self::Secret(key) => Task::DeleteSecret(key.clone()),
            Self::Proxy(id) => Task::DeleteProxy(id.clone()),
            Self::Entry(entry) => Task::Remove(entry.path.clone()),
        }
    }
}

/// What one line is asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Asking {
    /// A directory, in the directory that is listed.
    Directory { at: String },
    /// A new name for the entry, in the directory it is in.
    Rename { entry: EntryMeta },
    /// A name for a copy of the entry, beside it.
    Copy { entry: EntryMeta },
    /// A file of this host, to be written into the directory that is listed.
    Upload { at: String },
    /// Where on this host the file of the server's is to be written.
    Download { entry: EntryMeta },
}

/// A form of one line: what something is to be called, or where a file is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Ask {
    pub(crate) asking: Asking,
    pub(crate) text: TextField,
    /// A file is where this one would be written: Enter has to say a second time that it is
    /// to be written over.
    pub(crate) over: bool,
    /// What was asked for is on its way, or is being seen to: it is not sent twice.
    pub(crate) sent: bool,
    /// The drive is being asked whether a file is where this one would be written.
    pub(crate) checking: bool,
    pub(crate) wrong: Option<String>,
}

impl Ask {
    /// The form as it opens, with `written` in its line.
    pub(crate) fn new(asking: Asking, written: impl Into<String>) -> Self {
        Self {
            asking,
            text: TextField::new(written, false),
            over: false,
            sent: false,
            checking: false,
            wrong: None,
        }
    }

    /// The name of the file an upload would write on the server, from what is written; when
    /// what is written says.
    fn uploading(&self) -> Option<&str> {
        (matches!(self.asking, Asking::Upload { .. }))
            .then(|| file_name(self.text.value()))
            .flatten()
    }

    /// What it is, as the box over the page is called.
    pub(crate) fn called(&self) -> &'static str {
        match self.asking {
            Asking::Directory { .. } => "新建目录",
            Asking::Rename { .. } => "改名",
            Asking::Copy { .. } => "复制",
            Asking::Upload { .. } => "上传",
            Asking::Download { .. } => "下载",
        }
    }

    /// What the line is called.
    pub(crate) fn label(&self) -> &'static str {
        match self.asking {
            Asking::Directory { .. } => "名称",
            Asking::Rename { .. } => "新名称",
            Asking::Copy { .. } => "副本的名称",
            Asking::Upload { .. } => "本地文件",
            Asking::Download { .. } => "保存到",
        }
    }

    /// What is to be known of what is asked for: where it goes, and where a path of this
    /// host is taken from.
    pub(crate) fn said(&self, here: &str) -> String {
        let place = format!("相对路径从 {here} 算，~ 是主目录");
        match &self.asking {
            Asking::Directory { at } => format!("建在 {at} 下"),
            Asking::Rename { entry } => format!("现在叫 {}，还在它所在的目录里", entry.name),
            Asking::Copy { entry } => format!("{} 的副本，放在它旁边", entry.name),
            Asking::Upload { at } => format!("写进 {at}；{place}"),
            Asking::Download { entry } => format!("{} 写到这里；{place}", entry.path),
        }
    }
}

/// What a directory holds, in the order the page lists it: directories before files, each by
/// its name whatever the case of that. It is put in that order when it is read, the once, and
/// not every time it is drawn: a directory may hold a great deal more than the screen has rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entries(Vec<EntryMeta>);

impl Entries {
    /// The entries of a directory as the server listed it, in the order the page lists them.
    pub(crate) fn read(mut entries: Vec<EntryMeta>) -> Self {
        entries.sort_by(|one, other| {
            (one.kind != EntryKind::Directory)
                .cmp(&(other.kind != EntryKind::Directory))
                .then_with(|| {
                    one.name
                        .chars()
                        .flat_map(char::to_lowercase)
                        .cmp(other.name.chars().flat_map(char::to_lowercase))
                })
                .then_with(|| one.name.cmp(&other.name))
        });
        Self(entries)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether something in the directory is called `name`.
    pub(crate) fn holds(&self, name: &str) -> bool {
        self.0.iter().any(|entry| entry.name == name)
    }

    fn iter(&self) -> impl Iterator<Item = &EntryMeta> {
        self.0.iter()
    }
}

/// What the page is to pick once the directory is listed again.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    /// Whatever is called this, wherever it has come to stand in the list.
    Named(String),
    /// The row at this place.
    At(usize),
}

/// What a list is to show: only what has `word` in it, case not mattering.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Filter {
    pub(crate) word: TextField,
    /// The word is being written: the keys go to it.
    pub(crate) writing: bool,
}

/// Which of what the server keeps is being written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kept {
    Secret,
    Proxy,
}

/// A secret or a proxy of the server's, as it is being written on the screen.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeptForm {
    pub(crate) kept: Kept,
    /// The fields; the first is the key, or the id.
    pub(crate) fields: Form,
    /// The key, or the id, of one that is there: then it is not changed.
    pub(crate) existing: Option<String>,
    /// Which field the keys go to.
    pub(crate) focus: usize,
    pub(crate) wrong: Option<String>,
}

/// The ways a proxy can be spoken to, as the form offers them.
const WAYS: [ProxyProtocol; 4] = [
    ProxyProtocol::Http,
    ProxyProtocol::Https,
    ProxyProtocol::Socks5,
    ProxyProtocol::Socks5h,
];

/// Where the fields of a proxy are.
const ID: usize = 0;
const NAME: usize = 1;
const PROTOCOL: usize = 2;
const HOST: usize = 3;
const PORT: usize = 4;
const USERNAME: usize = 5;
const PASSWORD: usize = 6;
const NO_PROXY: usize = 7;

/// What is to be known of a field: that it has to be filled, or that the server keeps what it
/// has while it is left empty.
fn mark_of(field: &Field) -> &'static str {
    if field.kept {
        "已保存，留空不变"
    } else if field.required {
        "必填"
    } else {
        "可留空"
    }
}

/// A field of a form that is not a drive's to say, with what it is for.
fn field(name: &str, description: &str, kind: FieldKind, required: bool) -> Field {
    Field {
        name: name.to_string(),
        description: Some(description.to_string()),
        kind,
        nullable: !required,
        required,
        kept: false,
    }
}

/// What a form that is open has in common, whoever's fields they are: where the keys can go,
/// and what each field is called, shows and is for. The one drawing of a form and the one way
/// of giving it keys work on this.
pub(crate) trait Sheet {
    /// The fields the keys can go to, in the order Tab goes through them.
    fn stops(&self) -> Vec<usize>;
    /// The field that has the keys.
    fn focused(&self) -> usize;
    /// Gives a key to the field that has the keys; `false` when the key is not the field's to
    /// take.
    fn take(&mut self, key: KeyEvent) -> bool;
    /// What the field at `stop` is called on the screen.
    fn label(&self, stop: usize) -> String;
    /// What is written in the field at `stop`, for a field that is written into: the text as
    /// it shows in `width` cells, and the column the cursor is at in it.
    fn shown(&self, stop: usize, width: u16) -> Option<(String, u16)>;
    /// What the field at `stop` shows, for a field that is not written into.
    fn mark_shown(&self, stop: usize) -> Option<String>;
    /// What is to be known of the field at `stop`.
    fn mark(&self, stop: usize) -> &'static str;
    /// What the field at `stop` is for, when anything is said of it.
    fn said(&self, stop: usize) -> Option<String>;
    /// What the form says is wrong with it, as it stands: what was written that will not do,
    /// or what the server refused. Nothing is said until Enter was pressed.
    fn said_wrong(&self) -> Option<String>;

    /// The field `way` places from `stop` in the order of Tab, round the ends.
    fn moved(&self, stop: usize, way: isize) -> usize {
        let stops = self.stops();
        let at = stops.iter().position(|said| *said == stop).unwrap_or(0) as isize;
        stops[(at + way).rem_euclid(stops.len().max(1) as isize) as usize]
    }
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
    /// Whether the form is of the mount at `path`.
    fn is_of(&self, path: &str) -> bool {
        self.existing.as_ref().map_or_else(
            || self.path.value().trim() == path,
            |existing| existing.mount_path == path,
        )
    }

    fn text_at(&self, stop: usize) -> Option<&TextField> {
        match stop {
            PATH => Some(&self.path),
            DRIVER_ID => Some(&self.driver_id),
            PROXY => self.proxy.as_ref(),
            at => self.config.written(at - FIRST_CONFIG).text(),
        }
    }
}

impl Sheet for MountForm {
    /// The fields the keys can go to, in the order Tab goes through them. A mount that is
    /// there already keeps its path.
    fn stops(&self) -> Vec<usize> {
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

    fn focused(&self) -> usize {
        self.focus
    }

    fn take(&mut self, key: KeyEvent) -> bool {
        match self.focus {
            PATH => self.path.take(key),
            DRIVER_ID => self.driver_id.take(key),
            PROXY => self.proxy.as_mut().is_some_and(|proxy| proxy.take(key)),
            at => self.config.take(at - FIRST_CONFIG, key),
        }
    }

    fn label(&self, stop: usize) -> String {
        match stop {
            PATH => "挂载路径".to_string(),
            DRIVER_ID => "驱动标识".to_string(),
            PROXY => "代理".to_string(),
            at => self.config.field(at - FIRST_CONFIG).name.clone(),
        }
    }

    fn shown(&self, stop: usize, width: u16) -> Option<(String, u16)> {
        self.text_at(stop).map(|text| text.shown(width))
    }

    fn mark_shown(&self, stop: usize) -> Option<String> {
        (stop >= FIRST_CONFIG)
            .then(|| self.config.shown(stop - FIRST_CONFIG))
            .flatten()
    }

    fn mark(&self, stop: usize) -> &'static str {
        match stop {
            PATH => "必填",
            DRIVER_ID | PROXY => "可留空",
            at => mark_of(self.config.field(at - FIRST_CONFIG)),
        }
    }

    fn said_wrong(&self) -> Option<String> {
        self.wrong.clone()
    }

    fn said(&self, stop: usize) -> Option<String> {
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

impl Kept {
    /// What it is, as one says "保存密钥".
    pub(crate) fn called(self) -> &'static str {
        match self {
            Self::Secret => "密钥",
            Self::Proxy => "代理",
        }
    }

    fn saving(self) -> Lane {
        match self {
            Self::Secret => Lane::SecretSave,
            Self::Proxy => Lane::ProxySave,
        }
    }

    /// What the field of a form of it is called on the screen.
    fn label(self, name: &str) -> &'static str {
        match (self, name) {
            (Self::Secret, "key") => "键",
            (Self::Secret, "value") => "值",
            (Self::Secret, _) => "说明",
            (Self::Proxy, "id") => "标识",
            (Self::Proxy, "name") => "名称",
            (Self::Proxy, "protocol") => "协议",
            (Self::Proxy, "host") => "主机",
            (Self::Proxy, "port") => "端口",
            (Self::Proxy, "username") => "用户名",
            (Self::Proxy, "password") => "密码",
            (Self::Proxy, "no_proxy") => "不走代理",
            (Self::Proxy, _) => "说明",
        }
    }
}

impl KeptForm {
    /// The form of a secret: a new one, or one that is there to have its value replaced. The
    /// server never says what a value is, so it is written again.
    pub(crate) fn secret(existing: Option<SecretSummary>) -> Self {
        let mut fields = Form::the(vec![
            field(
                "key",
                "服务端保存它的名字；引用时写 secret://<键>。不能含 / 或 \\",
                FieldKind::Text,
                true,
            ),
            field(
                "value",
                "凭据的值。服务端加密保存，界面上不回显",
                FieldKind::Secret,
                true,
            ),
            field("description", "它是什么的凭据", FieldKind::Text, false),
        ]);
        let existing = existing.map(|secret| {
            fields.fill(&serde_json::json!({ "description": secret.description }));
            secret.key
        });
        Self::the(Kept::Secret, fields, existing)
    }

    /// The form of a proxy: a new one, or one that is there to be changed. Its password is the
    /// server's: the field starts empty, and left empty it stays.
    pub(crate) fn proxy(existing: Option<ProxySummary>) -> Self {
        let mut fields = Form::the(vec![
            field(
                "id",
                "挂载引用它时写的名字。不能含 / 或 \\",
                FieldKind::Text,
                true,
            ),
            field("name", "给人看的名字", FieldKind::Text, true),
            field(
                "protocol",
                "http 或 https；socks5h 是由代理来解析域名",
                FieldKind::Choice(WAYS.iter().map(|way| way.scheme().to_string()).collect()),
                true,
            ),
            field("host", "代理服务器的主机名或地址", FieldKind::Text, true),
            field(
                "port",
                "代理服务器的端口，1 到 65535",
                FieldKind::Number,
                true,
            ),
            field("username", "留给不需要认证的代理", FieldKind::Text, false),
            field("password", "留给不需要认证的代理", FieldKind::Secret, false),
            field(
                "no_proxy",
                "不走代理的地址，逗号分隔",
                FieldKind::Text,
                false,
            ),
            field("description", "它是什么的代理", FieldKind::Text, false),
        ]);
        if existing.is_none() {
            // A new proxy is spoken to the common way until another is chosen.
            fields.choose(PROTOCOL, Some(0));
        }
        let existing = existing.map(|proxy| {
            fields.fill(&serde_json::json!({
                "name": proxy.name,
                "protocol": proxy.protocol,
                "host": proxy.host,
                "port": proxy.port,
                "username": proxy.username,
                "no_proxy": proxy.no_proxy,
                "description": proxy.description,
            }));
            if proxy.has_password {
                fields.kept(&["password".to_string()]);
            }
            proxy.id
        });
        Self::the(Kept::Proxy, fields, existing)
    }

    fn the(kept: Kept, mut fields: Form, existing: Option<String>) -> Self {
        // One that is there keeps its key: the keys start at the next field, and the key is
        // not asked for again.
        let focus = usize::from(existing.is_some());
        if existing.is_some() {
            fields.fields[0].kept = true;
        }
        Self {
            kept,
            fields,
            existing,
            focus,
            wrong: None,
        }
    }

    /// What is written in the field at `at`, trimmed, when anything is.
    fn written(&self, at: usize) -> Option<String> {
        let text = self.fields.written(at).text()?;
        let said = text.value().trim();
        (!said.is_empty()).then(|| said.to_string())
    }

    /// Whether the form is of the `kept` called `named`.
    fn is_of(&self, kept: Kept, named: &str) -> bool {
        self.kept == kept
            && named
                == self
                    .existing
                    .clone()
                    .unwrap_or_else(|| self.written(ID).unwrap_or_default())
    }

    /// The way the proxy is spoken to, as chosen.
    fn protocol(&self) -> ProxyProtocol {
        let chosen = match (
            &self.fields.field(PROTOCOL).kind,
            self.fields.written(PROTOCOL),
        ) {
            (FieldKind::Choice(choices), Written::Choice(Some(at))) => choices.get(*at).cloned(),
            _ => None,
        };
        WAYS.iter()
            .find(|way| chosen.as_deref() == Some(way.scheme()))
            .copied()
            .unwrap_or(ProxyProtocol::Http)
    }

    /// What is wrong with what was written, when something is: a key the server would not
    /// take, a port that is not one, or what a field requires. Checked when Enter is pressed,
    /// and not before: a form half filled out is not wrong.
    pub(crate) fn what_is_wrong(&self) -> Option<String> {
        if self.existing.is_none() {
            let named = self.written(ID).unwrap_or_default();
            if named.contains('/') || named.contains('\\') {
                return Some(format!(
                    "{}里不能有 / 或 \\",
                    self.kept.label(&self.fields.field(0).name)
                ));
            }
        }
        if self.kept == Kept::Proxy {
            let port = self.written(PORT).and_then(|port| port.parse::<u64>().ok());
            if port.is_some_and(|port| !(1..=65535).contains(&port)) {
                return Some("端口要在 1 到 65535 之间".to_string());
            }
        }
        self.fields
            .wrong_as(|field| self.kept.label(&field.name).to_string())
    }
}

impl Sheet for KeptForm {
    fn stops(&self) -> Vec<usize> {
        (usize::from(self.existing.is_some())..self.fields.len()).collect()
    }

    fn focused(&self) -> usize {
        self.focus
    }

    fn take(&mut self, key: KeyEvent) -> bool {
        self.fields.take(self.focus, key)
    }

    fn label(&self, stop: usize) -> String {
        self.kept.label(&self.fields.field(stop).name).to_string()
    }

    fn shown(&self, stop: usize, width: u16) -> Option<(String, u16)> {
        self.fields
            .written(stop)
            .text()
            .map(|text| text.shown(width))
    }

    fn mark_shown(&self, stop: usize) -> Option<String> {
        self.fields.shown(stop)
    }

    fn mark(&self, stop: usize) -> &'static str {
        mark_of(self.fields.field(stop))
    }

    fn said(&self, stop: usize) -> Option<String> {
        self.fields.field(stop).description.clone()
    }

    fn said_wrong(&self) -> Option<String> {
        self.wrong.clone()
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum How {
    /// A mount that was not there.
    New,
    /// A change to one that is there.
    Changed,
    /// New credentials for one whose drive refused them: the drive is waited for after.
    Authorized,
}

/// What is on its way to be saved from a form, and from which form: a mount by its path, a
/// secret by its key, a proxy by its id. What comes of it is said in that form, if it is still
/// open; at most one of each is on its way.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Sending {
    mount: Option<(String, How)>,
    secret: Option<String>,
    proxy: Option<String>,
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
    /// The keys of the secrets the server keeps, once they are read, and when they were read:
    /// what each says of when it was changed is said against that.
    pub(crate) secrets: Option<SecretListResponse>,
    pub(crate) secrets_read_at_ms: i64,
    /// The proxies the server keeps, once they are read.
    pub(crate) proxies: Option<ProxyListResponse>,
    /// The directory the page of the files is in, and what is in it once it is read.
    pub(crate) at: String,
    pub(crate) entries: Option<Entries>,
    /// What the page is to pick once the directory is read.
    wanted: Option<Wanted>,
    /// The last reading of that directory failed: what is said of it at the bottom goes
    /// away on its own, so the list says that it is not being read any more.
    pub(crate) unreadable: bool,
    /// What the list on the page shows: only what has the word in it, once there is one.
    pub(crate) filter: Option<Filter>,
    /// Where the console was started: a path of this host that does not start from the root
    /// is from here.
    pub(crate) here: String,
    /// What is on its way between this host and the server, in the order it was asked for.
    /// One goes at a time; the rest wait. What came of the last is shown as long as the note
    /// of it is, and then they are let go of: the log keeps them.
    pub(crate) transfers: Vec<Transfer>,
    carried_until: Option<Instant>,
    /// The transfer that was on the screen, going, when what was taken in last happened. It is
    /// what Ctrl-X stops: a transfer that went since, in what is taken in with the key, was
    /// not on the screen when the key was pressed, and is not what was meant.
    seen: Option<u64>,
    /// The forms a download was sent from, by the transfer it started: one opens again where
    /// a file is already where it would be written.
    asked: HashMap<u64, Ask>,
    /// A secret of the server's is being picked, to fill the field of the form that has the
    /// keys with a reference to it.
    pub(crate) picking: Option<Picking>,
    authorizing: Option<Authorizing>,
    /// What the user asked for and the server has not answered yet, and what it is.
    pub(crate) working: Option<(Lane, String)>,
    sending: Sending,
    /// What is on its way to be taken away, while the server has not answered.
    deleting: Option<Deleting>,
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
            secrets_read_at_ms: 0,
            proxies: None,
            at: "/".to_string(),
            entries: None,
            wanted: None,
            unreadable: false,
            filter: None,
            here: std::env::current_dir()
                .map(|here| here.to_string_lossy().to_string())
                .unwrap_or_default(),
            transfers: Vec::new(),
            carried_until: None,
            seen: None,
            asked: HashMap::new(),
            picking: None,
            authorizing: None,
            working: None,
            sending: Sending::default(),
            deleting: None,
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
            Message::Quit => self.leave(),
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
            Message::Transfer { id, told } => self.transfer_told(id, told),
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
            Tab::Mounts => self.mounts_listed().len(),
            // Where everything is listed it is not gone through to be counted: a directory
            // may hold a great deal more than the screen has rows.
            Tab::Files => match self.filter.as_ref() {
                None => self.entries.as_ref().map_or(0, Entries::len),
                Some(_) => self.entries_listed().len(),
            },
            Tab::Secrets => self.secrets_listed().len(),
            Tab::Proxies => self.proxies_listed().len(),
            Tab::Logs => 0,
        }
    }

    /// Whether a thing is listed, by all that is said of it: it is, unless a word is wanted
    /// that is in none of it. The case of the word does not matter.
    fn shows(&self, said: &[&str]) -> bool {
        let Some(filter) = &self.filter else {
            return true;
        };
        let word = filter.word.value().trim().to_lowercase();
        !said.is_empty()
            && (word.is_empty() || said.iter().any(|said| said.to_lowercase().contains(&word)))
    }

    /// The mounts as the page of the mounts lists them: the ones to see to first come first,
    /// and only those the filter lets through.
    pub(crate) fn mounts_listed(&self) -> Vec<&MountInfo> {
        self.mounts_to_see_to()
            .into_iter()
            .filter(|mount| self.shows(&[&mount.mount_path, &mount.driver_id]))
            .collect()
    }

    /// The secrets the page lists, as the server lists them, that the filter lets through.
    pub(crate) fn secrets_listed(&self) -> Vec<&SecretSummary> {
        self.secrets
            .as_ref()
            .map(|kept| kept.secrets.iter())
            .unwrap_or_default()
            .filter(|secret| {
                self.shows(&[&secret.key, secret.description.as_deref().unwrap_or("")])
            })
            .collect()
    }

    /// The proxies the page lists that the filter lets through.
    pub(crate) fn proxies_listed(&self) -> Vec<&ProxySummary> {
        self.proxies
            .as_ref()
            .map(|kept| kept.proxies.iter())
            .unwrap_or_default()
            .filter(|proxy| {
                self.shows(&[
                    &proxy.id,
                    &proxy.name,
                    &proxy.host,
                    proxy.description.as_deref().unwrap_or(""),
                ])
            })
            .collect()
    }

    /// What is in the directory, as the page lists it, and only what the filter lets through.
    /// The order is that of [`Entries`], and is not found again every time.
    pub(crate) fn entries_listed(&self) -> Vec<&EntryMeta> {
        self.entries
            .iter()
            .flat_map(|entries| entries.iter())
            .filter(|entry| self.shows(&[&entry.name]))
            .collect()
    }

    /// The entry that is picked on the page of the files.
    pub(crate) fn picked_entry(&self) -> Option<&EntryMeta> {
        (self.tab == Tab::Files)
            .then(|| self.entries_listed())
            .and_then(|listed| listed.into_iter().nth(self.picked))
    }

    /// Whether the server keeps secrets and proxies: it does with a database, and does not
    /// without one (`vfs-semantics.md`, section 7). Not known until the server is asked.
    pub(crate) fn keeps(&self) -> Option<bool> {
        self.health
            .as_ref()
            .map(|health| health.database_kind.is_some())
    }

    /// The secret that is picked on the page of the secrets.
    pub(crate) fn picked_secret(&self) -> Option<&SecretSummary> {
        (self.tab == Tab::Secrets)
            .then(|| self.secrets_listed())
            .and_then(|listed| listed.into_iter().nth(self.picked))
    }

    /// The proxy that is picked on the page of the proxies.
    pub(crate) fn picked_proxy(&self) -> Option<&ProxySummary> {
        (self.tab == Tab::Proxies)
            .then(|| self.proxies_listed())
            .and_then(|listed| listed.into_iter().nth(self.picked))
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
            // `r` has the server ask the drive again, past what it has read before
            // (`vfs-semantics.md`, section 8).
            Tab::Files => {
                let again = self.picked_again();
                self.list(self.at.clone(), true, again);
            }
            Tab::Secrets => self.ask_kept(Task::Secrets),
            Tab::Proxies => self.ask_kept(Task::Proxies),
            Tab::Logs => {}
        }
    }

    /// Another page is opened, and what it shows is read.
    fn opened(&mut self, tab: Tab) {
        self.tab = tab;
        // Each page lists something else: a word looked for on one is not looked for on
        // the next.
        self.filter = None;
        match tab {
            Tab::Files => {
                let again = self.picked_again();
                self.list(self.at.clone(), false, again)
            }
            _ => self.refresh(),
        }
    }

    /// Lists the directory at `at`: as the server has read it before, unless `refresh` has
    /// it ask the drive again. Once it is read, what `wanted` says is picked.
    fn list(&mut self, at: String, refresh: bool, wanted: Option<Wanted>) {
        self.at = at.clone();
        self.entries = None;
        self.unreadable = false;
        self.picked = 0;
        self.wanted = wanted;
        self.work(Task::List { at, refresh }, "读取目录…");
    }

    /// What to pick once the directory that is listed is listed again: what is picked in it
    /// now, by its name, so that it is picked wherever it has come to stand.
    fn picked_again(&self) -> Option<Wanted> {
        self.picked_entry()
            .map(|entry| Wanted::Named(entry.name.clone()))
            .or(Some(Wanted::At(self.picked)))
    }

    /// The directory above the one that is listed, with the one just left picked in it. The
    /// root has none.
    fn up(&mut self) {
        if self.at == "/" {
            return;
        }
        let left = file_name(&self.at).map(|name| Wanted::Named(name.to_string()));
        self.list(above(&self.at), false, left);
    }

    /// Reads the secrets or the proxies the server keeps. Where the server has said it keeps
    /// none there is nothing to read (`vfs-semantics.md`, section 7); where it has not said
    /// yet, it is asked, and the reading follows that.
    fn ask_kept(&mut self, task: Task) {
        match self.health.as_ref().and_then(|health| health.database_kind) {
            Some(_) => self.ask(task),
            None if self.health.is_none() => self.ask(Task::Health),
            None => {}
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
            self.leave();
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
        // The transfer that is going is stopped from wherever the user is.
        if key.code == KeyCode::Char('x') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.stop_transfer();
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if key.code == KeyCode::Char('y') {
                self.pick_secret();
                return;
            }
            // With Ctrl held, the stream is opened again where nothing is written; where
            // something is, the keys are the field's, as `Ctrl+U` is.
            if !self.writing() && self.overlay == Overlay::Nothing {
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
        if let Overlay::Mount(_) | Overlay::Kept(_) = self.overlay {
            self.form_key(key);
            return;
        }
        if let Overlay::Ask(_) = self.overlay {
            self.ask_key(key);
            return;
        }
        if let Overlay::Host(_) = self.overlay {
            self.host_key(key);
            return;
        }
        if let Overlay::Deleting(_) = self.overlay {
            match key.code {
                // Only Enter takes it away: `d` was pressed once already.
                KeyCode::Enter => self.delete(),
                KeyCode::Esc => self.overlay = Overlay::Nothing,
                _ => {}
            }
            return;
        }
        if matches!(self.overlay, Overlay::Told { .. }) {
            // Read, and closed.
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                self.overlay = Overlay::Nothing;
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
        // While the word of the filter is being written, every key is for it but these.
        if self.writing() {
            return self.filter_key(key);
        }
        match key.code {
            KeyCode::Char('q') => self.leave(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('/') if self.tab.lists() => self.write_filter(),
            // First and last of what is listed.
            KeyCode::Char('g') if self.tab.lists() => self.picked = 0,
            KeyCode::Char('G') if self.tab.lists() => {
                self.picked = self.pickable().saturating_sub(1)
            }
            // On a page where things are written, one is added, changed and taken away.
            KeyCode::Char('a') if self.tab.writes() => self.new_thing(),
            KeyCode::Char('e') if self.tab.writes() => self.open_picked(),
            KeyCode::Char('d') if self.tab.writes() => self.ask_delete(),
            KeyCode::Up | KeyCode::Char('k') => self.pick_moved(-1),
            KeyCode::Down | KeyCode::Char('j') => self.pick_moved(1),
            KeyCode::Enter => self.open_picked(),
            KeyCode::Char(typed) => {
                if let Some(tab) = Tab::behind(typed) {
                    self.opened(tab);
                } else if self.tab == Tab::Files {
                    self.files_key(typed);
                }
            }
            KeyCode::Tab => self.opened(self.tab.next()),
            KeyCode::BackTab | KeyCode::Left => self.opened(self.tab.previous()),
            KeyCode::Right => self.opened(self.tab.next()),
            // The filter goes first, then what failed and stays said until Esc, then the
            // directory above, then what was said that goes away on its own.
            KeyCode::Esc if self.filter.take().is_some() => {}
            KeyCode::Esc if self.tab == Tab::Files && self.staying().is_some() => self.note = None,
            // Out of the root there is no directory above: there Esc clears what was said, as
            // it does everywhere, and Backspace does nothing.
            KeyCode::Esc | KeyCode::Backspace if self.tab == Tab::Files && self.at != "/" => {
                self.up()
            }
            KeyCode::Backspace if self.tab == Tab::Files => {}
            KeyCode::Esc => self.note = None,
            _ => {}
        }
    }

    /// Whether the word of the filter is being written: the keys are the word's then.
    fn writing(&self) -> bool {
        self.filter.as_ref().is_some_and(|filter| filter.writing)
    }

    /// Has the list filtered: the word is written, or written again.
    fn write_filter(&mut self) {
        match &mut self.filter {
            Some(filter) => filter.writing = true,
            None => {
                self.filter = Some(Filter {
                    word: TextField::default(),
                    writing: true,
                })
            }
        }
    }

    fn filter_key(&mut self, key: KeyEvent) {
        match key.code {
            // Written: the list stays filtered, and the keys are the page's again.
            KeyCode::Enter => {
                if let Some(filter) = &mut self.filter {
                    filter.writing = false;
                }
            }
            KeyCode::Esc => self.filter = None,
            KeyCode::Up => self.pick_moved(-1),
            KeyCode::Down => self.pick_moved(1),
            _ => {
                if let Some(filter) = &mut self.filter {
                    filter.word.take(key);
                }
            }
        }
        // A filter without a word is no filter.
        let empty = self
            .filter
            .as_ref()
            .is_some_and(|filter| !filter.writing && filter.word.value().trim().is_empty());
        if empty {
            self.filter = None;
        }
    }

    /// What the keys that are no page's do on the page of the files.
    fn files_key(&mut self, typed: char) {
        let picked = self.picked_entry().cloned();
        match typed {
            'n' => self.ask_for(
                Asking::Directory {
                    at: self.at.clone(),
                },
                String::new(),
            ),
            'e' => {
                if let Some(entry) = picked {
                    let written = entry.name.clone();
                    self.ask_for(Asking::Rename { entry }, written);
                }
            }
            'c' => {
                if let Some(entry) = picked {
                    let written = copy_of(&entry.name);
                    self.ask_for(Asking::Copy { entry }, written);
                }
            }
            'd' => self.ask_delete(),
            'u' => self.ask_for(
                Asking::Upload {
                    at: self.at.clone(),
                },
                String::new(),
            ),
            // A directory is not written to this host: what is in it is listed instead.
            's' => {
                if let Some(entry) = picked.filter(|entry| entry.kind == EntryKind::File) {
                    let written = format!("./{}", entry.name);
                    self.ask_for(Asking::Download { entry }, written);
                }
            }
            _ => {}
        }
    }

    /// Opens a form of one line over the page.
    fn ask_for(&mut self, asking: Asking, written: String) {
        self.overlay = Overlay::Ask(Ask::new(asking, written));
    }

    /// A key for the form of one line that is open.
    fn ask_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.overlay = Overlay::Nothing,
            KeyCode::Enter => self.send_ask(),
            _ => {
                if let Overlay::Ask(ask) = &mut self.overlay {
                    if !ask.sent {
                        // What was said is not said any more, and writing over is asked
                        // again.
                        ask.wrong = None;
                        ask.over = false;
                        ask.text.take(key);
                    }
                }
            }
        }
    }

    /// Sends what the form of one line asked for, once what was written will do.
    fn send_ask(&mut self) {
        let Overlay::Ask(ask) = &self.overlay else {
            return;
        };
        if ask.sent {
            return;
        }
        let asking = ask.asking.clone();
        let over = ask.over;
        let written = ask.text.value().trim().to_string();
        let Overlay::Ask(ask) = &mut self.overlay else {
            return;
        };
        if written.is_empty() {
            ask.wrong = Some(format!("{}还没有填", ask.label()));
            return;
        }
        match asking {
            Asking::Directory { at } => {
                if let Some(wrong) = name_will_do(&written, &self.entries) {
                    ask.wrong = Some(wrong);
                    return;
                }
                ask.sent = true;
                self.work(Task::Make(join(&at, &written)), "新建目录…");
            }
            Asking::Rename { entry } => {
                if entry.name == written {
                    ask.wrong = Some("名字还是原来的".to_string());
                    return;
                }
                if let Some(wrong) = name_will_do(&written, &self.entries) {
                    ask.wrong = Some(wrong);
                    return;
                }
                ask.sent = true;
                let to = join(&above(&entry.path), &written);
                self.work(Task::Rename(entry.path.clone(), to), "改名…");
            }
            Asking::Copy { entry } => {
                if let Some(wrong) = name_will_do(&written, &self.entries) {
                    ask.wrong = Some(wrong);
                    return;
                }
                ask.sent = true;
                let to = join(&above(&entry.path), &written);
                self.work(Task::Duplicate(entry.path.clone(), to), "复制…");
            }
            Asking::Upload { at } => {
                let Some(name) = ask.uploading().map(str::to_string) else {
                    ask.wrong = Some("看不出是哪个文件：路径的末尾要是它的名字".to_string());
                    return;
                };
                // A file of the drive's is written over only once that is said. Whether one
                // is there is read off the listing where the listing says so; where it does
                // not, the drive is asked, for the listing is what the server read before,
                // and something may have come to the drive since (`vfs-semantics.md`,
                // section 8). What the drive says is taken when it comes.
                let listed = self
                    .entries
                    .as_ref()
                    .is_some_and(|entries| entries.holds(&name));
                if !over && listed {
                    ask.over = true;
                    ask.wrong = Some(format!(
                        "服务端上已经有 {name} 了：再按 Enter 覆盖，或者换个名字"
                    ));
                    return;
                }
                if !over {
                    ask.sent = true;
                    ask.checking = true;
                    self.ask(Task::There(join(&at, &name)));
                    return;
                }
                self.carry_up(&at, &written, &name, over);
            }
            Asking::Download { entry } => {
                let Overlay::Ask(ask) = &self.overlay else {
                    return;
                };
                let form = ask.clone();
                self.overlay = Overlay::Nothing;
                let id = self.next_id();
                self.asked.insert(id, form);
                let transfer = Transfer {
                    id,
                    way: Way::Down,
                    host: written,
                    server: entry.path.clone(),
                    over,
                    total: None,
                    done: 0,
                    how: Stand::Waiting,
                };
                self.queue(transfer);
            }
        }
    }

    /// The number of the next transfer, which no request has.
    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Has a file carried: it waits its turn behind those asked for before it.
    fn queue(&mut self, transfer: Transfer) {
        self.transfers.push(transfer);
        self.carried_until = None;
        self.carry_next();
    }

    /// Whether a transfer is being carried.
    pub(crate) fn carrying(&self) -> bool {
        self.going().is_some()
    }

    /// The transfer that is being carried, by its number.
    pub(crate) fn going(&self) -> Option<u64> {
        self.transfers
            .iter()
            .find(|transfer| transfer.how == Stand::Going)
            .map(|transfer| transfer.id)
    }

    /// The loop says this before it takes in what it has read: the transfer that is going
    /// now is the one that was on the screen when the keys among it were pressed.
    pub(crate) fn looked(&mut self) {
        self.seen = self.going();
    }

    /// Has the file of this host at `written` written to the server as `name` in the
    /// directory `at`: the form closes, and the transfer waits its turn.
    fn carry_up(&mut self, at: &str, written: &str, name: &str, over: bool) {
        // What failed of asking whether a file is there is not said over the upload.
        if self
            .note
            .as_ref()
            .is_some_and(|note| note.failed && note.head == Lane::There.asking())
        {
            self.note = None;
        }
        self.overlay = Overlay::Nothing;
        let transfer = Transfer {
            id: self.next_id(),
            way: Way::Up,
            host: written.to_string(),
            server: join(at, name),
            over,
            total: None,
            done: 0,
            how: Stand::Waiting,
        };
        self.queue(transfer);
    }

    /// The drive has said whether a file is where the form that is open asked to write one:
    /// where nothing is, the file goes; where something is, Enter says a second time.
    fn asked_drive(&mut self, there: bool) {
        let Overlay::Ask(ask) = &self.overlay else {
            return;
        };
        // The answer is to the form that asked and is still waiting for it.
        if !ask.sent || !ask.checking {
            return;
        }
        let Asking::Upload { at } = &ask.asking else {
            return;
        };
        let (at, written) = (at.clone(), ask.text.value().trim().to_string());
        let Overlay::Ask(ask) = &mut self.overlay else {
            return;
        };
        ask.checking = false;
        ask.sent = false;
        match ask.uploading().map(str::to_string) {
            Some(name) if !there => self.carry_up(&at, &written, &name, false),
            Some(name) => {
                ask.over = true;
                ask.wrong = Some(format!(
                    "服务端上已经有 {name} 了：再按 Enter 覆盖，或者换个名字"
                ));
            }
            None => ask.wrong = Some("看不出是哪个文件：路径的末尾要是它的名字".to_string()),
        }
    }

    /// Has the next transfer carried, unless one is going, or the console cannot talk to the
    /// server.
    fn carry_next(&mut self) {
        if self.screen != Screen::Ready || self.carrying() {
            return;
        }
        if let Some(next) = self
            .transfers
            .iter_mut()
            .find(|transfer| transfer.how == Stand::Waiting)
        {
            next.how = Stand::Going;
            self.effects.start = Some(next.clone());
        }
    }

    /// Has the transfer that was on the screen as going stop where it is: what is there
    /// stays, and what is half written goes. One that went since is left alone: it is not
    /// what the key was pressed against.
    fn stop_transfer(&mut self) {
        let Some(seen) = self.seen else {
            return;
        };
        if self.going() == Some(seen) {
            self.effects.stop = Some(seen);
            self.remark("正在取消传输…");
        }
    }

    /// The user is leaving: a transfer that is going is stopped first, so that it leaves
    /// nothing half done.
    fn leave(&mut self) {
        self.effects.quit = true;
        self.effects.stop = self.going();
    }

    /// What the loop says of a transfer: how far it is, or what came of it.
    fn transfer_told(&mut self, id: u64, told: Told) {
        let Some(at) = self.transfers.iter().position(|transfer| transfer.id == id) else {
            return;
        };
        match told {
            Told::Moved { done, total } => {
                let transfer = &mut self.transfers[at];
                transfer.done = done;
                if total.is_some() {
                    transfer.total = total;
                }
            }
            Told::Ended(result) => {
                let transfer = self.transfers[at].clone();
                let came = match &result {
                    Ok(()) => Came::Well,
                    Err(Fault::Stopped) => Came::Stopped,
                    Err(fault) => Came::Badly(fault.clone()),
                };
                self.transfers[at].how = Stand::Ended(came);
                // Where the file already is, the form it was sent from opens again out of
                // what is kept of it; after that, nothing is waited for.
                self.came_of(transfer, result);
                self.asked.remove(&id);
                self.carry_next();
                // Once nothing goes and nothing waits, what came of them is shown as long as
                // the note of it is.
                self.carried_until = (!self.carrying()).then(|| self.now + FLASH);
            }
        }
    }

    /// Says what came of a transfer.
    fn came_of(&mut self, transfer: Transfer, result: Result<(), Fault>) {
        let name = transfer.name();
        let said = match transfer.way {
            Way::Up => "上传",
            Way::Down => "下载",
        };
        match result {
            Ok(()) => {
                self.logs.note(format!("已{said} {name}"));
                self.remark(format!("已{said} {name}"));
                // What the directory holds changed if a file was written into the one that
                // is on the page. A download changed nothing there.
                if transfer.way == Way::Up
                    && self.tab == Tab::Files
                    && above(&transfer.server) == self.at
                {
                    let again = self.picked_again();
                    self.list(self.at.clone(), false, again);
                }
            }
            Err(Fault::Stopped) => self.remark(format!("已取消{said} {name}")),
            Err(Fault::There) => {
                // It never started. Where nothing else is open, the form it was sent from
                // opens again, and says what is there: Enter says a second time that it is to
                // be written over. Something else that is being written is left as it is, and
                // what came of it is said at the bottom of the screen.
                self.transfers.retain(|kept| kept.id != transfer.id);
                let form = self.asked.remove(&transfer.id);
                if self.overlay == Overlay::Nothing && self.picking.is_none() {
                    if let Some(mut form) = form {
                        form.over = true;
                        form.wrong =
                            Some("这里已经有这个文件了：再按 Enter 覆盖，或者换个名字".to_string());
                        self.overlay = Overlay::Ask(form);
                    }
                } else {
                    self.stayed(format!("没法下载 {name}：这里已经有这个文件了"));
                }
            }
            Err(Fault::Local(text)) => {
                let told = format!("没法{said} {name}：{text}");
                self.logs.note(format!("失败：{told}"));
                self.stayed(told);
            }
            Err(Fault::Server(err)) => {
                if err.is_unauthorized() {
                    self.blocked(token_refused());
                    return;
                }
                let told = match &err {
                    ClientError::Refused(refused) => {
                        files_refused(refused).map(|why| format!("没法{said} {name}：{why}"))
                    }
                    _ => None,
                }
                .unwrap_or_else(|| format!("没法{said} {name}：{err}"));
                self.logs.note(format!("失败：{told}"));
                self.stayed(told);
            }
        }
    }

    /// A change to what a drive holds came off: the form it was asked from closes, and, if
    /// the directory it happened in is the one on the page, that is listed again, with what
    /// `wanted` says picked. Another directory is not read for it: it is read when it is
    /// opened.
    fn changed(&mut self, path: &str, said: &str, wanted: Option<Wanted>) {
        if matches!(&self.overlay, Overlay::Ask(ask) if ask.sent) {
            self.overlay = Overlay::Nothing;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        self.remark(format!("{said} {name}"));
        if self.tab == Tab::Files && above(path) == self.at {
            self.list(self.at.clone(), false, wanted);
        }
    }

    fn pick_moved(&mut self, way: i64) {
        let rows = self.pickable() as i64;
        self.picked = (self.picked as i64 + way).rem_euclid(rows.max(1)) as usize;
    }

    /// What Enter does to the row that is picked: a mount, a secret or a proxy is opened to be
    /// changed, and the mount on the host is asked for, or stopped.
    fn open_picked(&mut self) {
        match self.tab {
            Tab::Mounts => {
                if let Some(path) = self.picked_mount().map(|mount| mount.mount_path) {
                    self.edit_mount(path);
                }
            }
            Tab::Secrets => {
                if let Some(secret) = self.picked_secret().cloned() {
                    self.overlay = Overlay::Kept(KeptForm::secret(Some(secret)));
                }
            }
            Tab::Proxies => {
                if let Some(proxy) = self.picked_proxy().cloned() {
                    self.overlay = Overlay::Kept(KeptForm::proxy(Some(proxy)));
                }
            }
            Tab::Files => {
                if let Some(entry) = self
                    .picked_entry()
                    .filter(|entry| entry.kind == EntryKind::Directory)
                {
                    let at = join(&self.at, &entry.name);
                    self.list(at, false, Some(Wanted::At(0)));
                }
            }
            Tab::Overview => {
                if self.picked < LISTED {
                    if let Some(path) = self
                        .mounts_to_see_to()
                        .get(self.picked)
                        .map(|mount| mount.mount_path.clone())
                    {
                        self.edit_mount(path);
                        return;
                    }
                }
                if self.host_can_be_asked() {
                    self.open_host();
                }
            }
            Tab::Logs => {}
        }
    }

    /// Opens something new to be written: a mount on the page of the mounts, a secret or a
    /// proxy on theirs.
    fn new_thing(&mut self) {
        match self.tab {
            Tab::Mounts => {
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
            // Nothing can be saved where the server keeps nothing (`vfs-semantics.md`,
            // section 7).
            Tab::Secrets if self.keeps() == Some(false) => {
                self.said_nothing_is_kept();
            }
            Tab::Secrets => self.overlay = Overlay::Kept(KeptForm::secret(None)),
            Tab::Proxies if self.keeps() == Some(false) => {
                self.said_nothing_is_kept();
            }
            Tab::Proxies => self.overlay = Overlay::Kept(KeptForm::proxy(None)),
            _ => {}
        }
    }

    /// Says that the server keeps no secrets and no proxies, so that there is nothing to
    /// write on these pages.
    fn said_nothing_is_kept(&mut self) {
        self.remark("服务端没有配置数据库，不保存密钥和代理");
    }

    /// Asks whether the row that is picked is to be taken away: Enter says so after this.
    fn ask_delete(&mut self) {
        let deleting = match self.tab {
            Tab::Mounts => self
                .picked_mount()
                .map(|mount| Deleting::Mount(mount.mount_path)),
            Tab::Secrets => self
                .picked_secret()
                .map(|secret| Deleting::Secret(secret.key.clone())),
            Tab::Proxies => self
                .picked_proxy()
                .map(|proxy| Deleting::Proxy(proxy.id.clone())),
            Tab::Files => self.picked_entry().cloned().map(Deleting::Entry),
            _ => None,
        };
        if let Some(deleting) = deleting {
            self.overlay = Overlay::Deleting(deleting);
        }
    }

    /// Takes it away, as Enter says after `d`.
    fn delete(&mut self) {
        if let Overlay::Deleting(deleting) = std::mem::take(&mut self.overlay) {
            if !self.busy_with(deleting.task().lane()) {
                self.deleting = Some(deleting.clone());
                let asked = format!("删除{}…", deleting.called());
                self.work(deleting.task(), &asked);
            }
            // A row that is not there any more is not picked.
            self.picked = self.picked.min(self.pickable().saturating_sub(1));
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

    /// A key for the form that is open, whoever's fields they are. A new mount starts with its
    /// drive, picked from a list.
    fn form_key(&mut self, key: KeyEvent) {
        enum Act {
            Leave,
            Move(i64),
            Choose,
            Next,
            Before,
            Save,
            Write(KeyEvent),
        }
        let choosing = matches!(&self.overlay, Overlay::Mount(form) if form.kind.is_none());
        let act = match key.code {
            KeyCode::Esc => Act::Leave,
            _ if choosing => match key.code {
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
                    let listed = self.schemas.len().max(1) as i64;
                    form.picked = (form.picked as i64 + way).rem_euclid(listed) as usize;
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
                    form.proxy = schema.supports_proxy.then(TextField::default);
                    form.focus = PATH;
                }
            }
            Act::Next => self.keys_moved(1),
            Act::Before => self.keys_moved(-1),
            Act::Save => match self.overlay {
                Overlay::Mount(_) => self.save_mount(),
                Overlay::Kept(_) => self.save_kept(),
                _ => {}
            },
            // What was wrong is not said any more, and the key goes to the field.
            Act::Write(key) => match &mut self.overlay {
                Overlay::Mount(form) => {
                    form.wrong = None;
                    form.take(key);
                }
                Overlay::Kept(form) => {
                    form.wrong = None;
                    form.take(key);
                }
                _ => {}
            },
        }
    }

    /// The keys go to the next field of the form that is open, or the one before.
    fn keys_moved(&mut self, way: isize) {
        match &mut self.overlay {
            Overlay::Mount(form) => form.focus = form.moved(form.focus, way),
            Overlay::Kept(form) => form.focus = form.moved(form.focus, way),
            _ => {}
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
            let how = match &existing {
                Some(existing) if existing.refused.is_some() => How::Authorized,
                Some(_) => How::Changed,
                None => How::New,
            };
            self.sending.mount = Some((mount.mount_path.clone(), how));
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
        if matches!(&self.overlay, Overlay::Mount(form) if form.is_of(path)) {
            self.overlay = Overlay::Nothing;
        }
        match self.sending.mount.take() {
            Some((_, How::Authorized)) => {
                self.authorizing = Some(Authorizing {
                    mount_path: path.to_string(),
                    until: self.now + ANSWER_WITHIN,
                });
                self.remark(format!("已保存 {path} 的新凭据，等网盘的答复"));
            }
            Some((_, How::Changed)) => self.remark(format!("已更新挂载 {path}")),
            Some((_, How::New)) => self.remark(format!("已挂载 {path}")),
            None => {}
        }
        self.refresh();
    }

    /// Sends the secret or the proxy as it was written, once what was written will do.
    fn save_kept(&mut self) {
        let Overlay::Kept(form) = &self.overlay else {
            return;
        };
        if self.busy_with(form.kept.saving()) {
            return;
        }
        let wrong = form.what_is_wrong();
        let Overlay::Kept(form) = &mut self.overlay else {
            return;
        };
        let Some(wrong) = wrong else {
            form.wrong = None;
            // One that is there keeps its key.
            let key = form
                .existing
                .clone()
                .unwrap_or_else(|| form.written(0).unwrap_or_default());
            let (task, said) = match form.kept {
                Kept::Secret => {
                    // The value is what was written, spaces at its ends and all.
                    let value = form
                        .fields
                        .written(1)
                        .text()
                        .map_or_else(String::new, |text| text.value().to_string());
                    self.sending.secret = Some(key.clone());
                    let secret = SecretToSend {
                        key,
                        value,
                        description: form.written(2),
                    };
                    (Task::SaveSecret(secret), "保存密钥…")
                }
                Kept::Proxy => {
                    // A password written replaces the one the server has; left empty, it stays.
                    let password = form
                        .fields
                        .written(PASSWORD)
                        .text()
                        .map(|text| text.value().to_string())
                        .filter(|password| !password.trim().is_empty());
                    let keeps = password.is_none() && form.fields.field(PASSWORD).kept;
                    let description = form.fields.len() - 1;
                    self.sending.proxy = Some(key.clone());
                    let proxy = ProxyToSend {
                        id: key,
                        name: form.written(NAME).unwrap_or_default(),
                        protocol: form.protocol(),
                        host: form.written(HOST).unwrap_or_default(),
                        port: form
                            .written(PORT)
                            .and_then(|port| port.parse().ok())
                            .unwrap_or_default(),
                        username: form.written(USERNAME),
                        password,
                        keep_password: keeps,
                        no_proxy: form.written(NO_PROXY),
                        description: form.written(description),
                    };
                    (Task::SaveProxy(proxy), "保存代理…")
                }
            };
            self.work(task, said);
            return;
        };
        form.wrong = Some(wrong);
    }

    /// The secret is saved. What became of each mount that takes a credential from it is said,
    /// one line for each (`vfs-semantics.md`, section 15), and written down.
    fn secret_saved(&mut self, saved: PutSecretResponse) {
        let key = saved.secret.key.clone();
        let lines: Vec<String> = saved
            .mounts
            .iter()
            .map(|mount| match (mount.rebuilt, mount.reason.as_deref()) {
                (true, None) => format!("{} 已以新值重建", mount.mount_path),
                (true, Some(why)) => {
                    format!("{} 已以新值重建，但新值没能核对：{why}", mount.mount_path)
                }
                (false, Some(why)) => format!("{} 保留原值：{why}", mount.mount_path),
                (false, None) => format!("{} 保留原值", mount.mount_path),
            })
            .collect();
        for line in &lines {
            self.logs.note(format!("密钥 {key}：{line}"));
        }
        self.sending.secret = None;
        self.kept_closed(Kept::Secret, &key);
        // What came of it is told over the page, unless something else was opened in the
        // meantime: the log has it either way.
        if !lines.is_empty() && self.overlay == Overlay::Nothing {
            self.overlay = Overlay::Told {
                title: format!("已保存密钥 {key}"),
                lines,
            };
        }
        self.remark(format!("已保存密钥 {key}"));
        self.refresh();
    }

    /// The form of a secret or a proxy that was saved closes, if it is the one it was sent
    /// from and it is still open: the console does not wait for the server with it, and
    /// another may have been opened since.
    fn kept_closed(&mut self, kept: Kept, named: &str) {
        if matches!(&self.overlay, Overlay::Kept(form) if form.is_of(kept, named)) {
            self.overlay = Overlay::Nothing;
        }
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
        self.secrets_read_at_ms = now_ms();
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
            Outcome::Health(health) => {
                self.health = Some(health);
                // A page of what the server keeps waited for this to know whether to read it.
                let keeps = self
                    .health
                    .as_ref()
                    .and_then(|health| health.database_kind)
                    .is_some();
                if keeps {
                    match self.tab {
                        Tab::Secrets if self.secrets.is_none() => self.ask(Task::Secrets),
                        Tab::Proxies if self.proxies.is_none() => self.ask(Task::Proxies),
                        _ => {}
                    }
                }
            }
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
            Outcome::Proxies(proxies) => self.proxies = Some(proxies),
            // Of the directory that is listed, and not of one left meanwhile.
            Outcome::Listed(listed) => {
                if listed.path == self.at {
                    self.entries = Some(Entries::read(listed.entries));
                    if let Some(wanted) = self.wanted.take() {
                        let listed = self.entries_listed();
                        self.picked = match wanted {
                            // What is not there any more is not picked: the first row is.
                            Wanted::Named(name) => listed
                                .iter()
                                .position(|entry| entry.name == name)
                                .unwrap_or(0),
                            Wanted::At(at) => at.min(listed.len().saturating_sub(1)),
                        };
                    }
                }
            }
            Outcome::There(there) => self.asked_drive(there),
            Outcome::Made(path) => {
                let made = path.rsplit('/').next().unwrap_or(&path).to_string();
                self.changed(&path, "已建目录", Some(Wanted::Named(made)));
            }
            Outcome::Removed(path) => {
                self.deleting = None;
                // The row it stood in is picked: what stood behind it stands there now.
                let row = self
                    .entries_listed()
                    .iter()
                    .position(|entry| entry.path == path)
                    .map(Wanted::At);
                self.changed(&path, "已删除", row);
            }
            Outcome::Renamed(to) => {
                let now = file_name(&to).unwrap_or(&to).to_string();
                self.changed(&to, "已改名为", Some(Wanted::Named(now)));
            }
            Outcome::Copied(to) => {
                let copy = file_name(&to).unwrap_or(&to).to_string();
                self.changed(&to, "已复制为", Some(Wanted::Named(copy)));
            }
            Outcome::SecretSaved(saved) => self.secret_saved(saved),
            Outcome::SecretDeleted(key) => {
                self.deleting = None;
                self.remark(format!("已删除密钥 {key}"));
                self.refresh();
            }
            Outcome::ProxySaved(proxy) => {
                self.sending.proxy = None;
                self.kept_closed(Kept::Proxy, &proxy.id);
                self.remark(format!("已保存代理 {}", proxy.id));
                self.refresh();
            }
            Outcome::ProxyDeleted(id) => {
                self.deleting = None;
                self.remark(format!("已删除代理 {id}"));
                self.refresh();
            }
            Outcome::Saved(mount) => self.saved(&mount),
            Outcome::Deleted(path) => {
                self.deleting = None;
                self.remark(format!("已删除挂载 {path}"));
                self.refresh();
            }
            Outcome::HostStarted(local) => {
                // The form it was asked from closes; one of something else, opened since,
                // is left as it is.
                if matches!(self.overlay, Overlay::Host(_)) {
                    self.overlay = Overlay::Nothing;
                }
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
        self.unreadable = false;
        self.picking = None;
        self.authorizing = None;
        self.working = None;
        self.sending = Sending::default();
        self.deleting = None;
        self.next_host_look = None;
        self.pending_config = None;
        // Nothing can be carried to a server that will not take the token: what is going
        // is stopped.
        let going = self.going();
        self.transfers.clear();
        self.carried_until = None;
        self.seen = None;
        self.asked.clear();
        self.effects.stop = going;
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
        // What came of the last transfer was said for as long as a note is: the panel of
        // the transfers goes with it.
        if self.carried_until.is_some_and(|until| self.now >= until) {
            self.transfers.clear();
            self.carried_until = None;
        }
    }

    /// What is said and stays until Esc, if anything is.
    fn staying(&self) -> Option<&Note> {
        self.note.as_ref().filter(|note| note.until.is_none())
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
            // The gateway says of a directory it has not got by the drive's own name for it.
            (ClientError::Refused(refused), Lane::Files) if refused.status.as_u16() == 404 => {
                "没有这个目录：它已经不在了，或者它所在的挂载没有了".to_string()
            }
            // What the gateway's refusal of a change to a drive's files means
            // (`vfs-semantics.md`, section 3).
            (ClientError::Refused(refused), lane) if lane.changes_files() => {
                files_refused(refused).unwrap_or_else(|| err.to_string())
            }
            // The server keeps no secrets and no proxies without a database
            // (`vfs-semantics.md`, section 7).
            (ClientError::Refused(refused), _)
                if refused.status.as_u16() == 501 && lane.keeps() =>
            {
                "服务端没有配置数据库，不保存密钥和代理".to_string()
            }
            // A proxy a mount goes through is not taken away from under it. Which mount it is,
            // the console has read.
            (ClientError::Refused(refused), Lane::ProxyDelete)
                if refused.code.as_deref() == Some("VFS_ALREADY_EXISTS") =>
            {
                let using = self
                    .deleting
                    .as_ref()
                    .filter(|deleting| matches!(deleting, Deleting::Proxy(_)))
                    .and_then(|deleting| {
                        self.mounts.iter().find(|mount| {
                            mount.proxy_id.as_deref() == Some(deleting.named().as_str())
                        })
                    })
                    .map(|mount| mount.mount_path.clone());
                match using {
                    Some(path) => {
                        format!("挂载 {path} 正在用这个代理，先把那个挂载的代理改掉")
                    }
                    None => err.to_string(),
                }
            }
            _ => err.to_string(),
        };
        self.logs.note(format!("失败：{}：{said}", lane.asking()));
        // What was not taken away is no longer on its way.
        if lane.takes_away() {
            self.deleting = None;
        }
        // The directory is not being read any more, whatever is said of it below.
        if lane == Lane::Files {
            self.unreadable = true;
        }
        // What went wrong of what was sent from a form is said in that form, which stays open
        // to be put right; a form of another thing, opened since, is left alone.
        // The form a save was sent from, by what it is of.
        enum FormOf {
            Mount(String),
            Secret(String),
            Proxy(String),
        }
        let sent_from = match lane {
            Lane::Save => self
                .sending
                .mount
                .take()
                .map(|(path, _)| FormOf::Mount(path)),
            Lane::SecretSave => self.sending.secret.take().map(FormOf::Secret),
            Lane::ProxySave => self.sending.proxy.take().map(FormOf::Proxy),
            _ => None,
        };
        let stays = lane.is_work() || lane == Lane::Config;
        self.note = Some(Note {
            head: lane.asking().to_string(),
            until: (!stays).then(|| self.now + FLASH),
            failed: true,
            text: said.clone(),
        });
        // What went wrong of a change asked for from a form of one line is said in it.
        if let Overlay::Ask(ask) = &mut self.overlay {
            if ask.sent && lane.changes_files() {
                ask.wrong = Some(said.clone());
                ask.sent = false;
            }
        }
        // The drive could not say whether a file is where one would be written. That is said
        // in the form that asked, which stays open: Enter says a second time that the file is
        // to be written all the same, for no one knows what is there.
        if lane == Lane::There {
            let asked = matches!(&self.overlay, Overlay::Ask(ask) if ask.sent && ask.checking);
            if let (true, Overlay::Ask(ask)) = (asked, &mut self.overlay) {
                let name = ask.uploading().unwrap_or("这个文件").to_string();
                ask.checking = false;
                ask.sent = false;
                ask.over = true;
                ask.wrong = Some(format!(
                    "没能向网盘核对服务端上有没有 {name}：再按 Enter 直接上传，或者换个名字"
                ));
            }
        }
        match (&mut self.overlay, sent_from) {
            (Overlay::Mount(form), Some(FormOf::Mount(path))) if form.is_of(&path) => {
                form.wrong = Some(said);
            }
            (Overlay::Kept(form), Some(FormOf::Secret(key))) if form.is_of(Kept::Secret, &key) => {
                form.wrong = Some(said);
            }
            (Overlay::Kept(form), Some(FormOf::Proxy(id))) if form.is_of(Kept::Proxy, &id) => {
                form.wrong = Some(said);
            }
            (Overlay::Host(form), _) if lane == Lane::HostStart => form.wrong = Some(said),
            _ => {}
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

/// Now, as the server says of its times: milliseconds since the epoch.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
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

/// The path of `name` in the directory `at`.
fn join(at: &str, name: &str) -> String {
    let at = at.trim_end_matches('/');
    if at.is_empty() {
        format!("/{name}")
    } else {
        format!("{at}/{name}")
    }
}

/// The directory `at` is in. Of the root, the root.
fn above(at: &str) -> String {
    let trimmed = at.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(at) => trimmed[..at].to_string(),
    }
}

/// The name of the file a path of this host leads to, when it says.
fn file_name(path: &str) -> Option<&str> {
    path.trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
}

/// What a copy of `name` is called.
fn copy_of(name: &str) -> String {
    match name.rfind('.') {
        Some(at) if at > 0 => format!("{} 副本{}", &name[..at], &name[at..]),
        _ => format!("{name} 副本"),
    }
}

/// Whether `name` will do for something new where the directory holds `entries`: it is not a
/// path, and nothing there is called that already.
fn name_will_do(name: &str, entries: &Option<Entries>) -> Option<String> {
    if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Some("名称里不能有 /，也不能是 . 或 ..".to_string());
    }
    entries
        .as_ref()?
        .holds(name)
        .then(|| format!("这里已经有叫 {name} 的了"))
}

/// What the gateway's refusal of a change to a drive's files means, in words of the console's,
/// by the status it answered with (`vfs-semantics.md`, section 3).
fn files_refused(refused: &Refused) -> Option<String> {
    let status = refused.status.as_u16();
    let said = match status {
        403 => "没有权限（挂载根目录不能动，或者存储源只读）",
        404 => "路径不存在：它已经不在了，或者那个位置没有挂载",
        409 => "目标已经存在，或者与已有的目录同名",
        412 => "目标已经存在",
        423 => "目标正被别的 WebDAV 客户端锁着",
        501 => "存储源不支持这个操作",
        502 => "存储源出错",
        _ => return None,
    };
    // Of a drive that went wrong, the first line of what the gateway said of it.
    let reason: String = refused
        .message
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(160)
        .collect();
    Some(if status == 502 && !reason.is_empty() {
        format!("{said}（{reason}）")
    } else {
        said.to_string()
    })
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
