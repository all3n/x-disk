//! The locks of the WebDAV gateway: exclusive write locks, kept in the memory of the process
//! (`vfs-semantics.md`, section 2).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use uuid::Uuid;
use x_disk_core::{VfsPath, VfsService};

/// Maximum active locks held in memory at once.
const MAX_LOCKS: usize = 4096;

/// The longest a lock lasts, whatever the client asks for.
const LONGEST: Duration = Duration::from_secs(3600);

/// How long a lock lasts when the client does not say.
const UNSAID: Duration = Duration::from_secs(600);

/// How far a lock reaches below the resource it was taken on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The resource alone.
    Resource,
    /// The resource and its members one level below.
    Members,
    /// The resource and everything below it.
    Tree,
}

impl Reach {
    /// The reach of a `Depth` header, or `None` when it says something else.
    pub(crate) fn of_depth(value: Option<&str>) -> Option<Self> {
        match value.map(str::trim) {
            Some("0") => Some(Self::Resource),
            Some("1") => Some(Self::Members),
            Some("infinity") => Some(Self::Tree),
            _ => None,
        }
    }

    fn as_depth(self) -> &'static str {
        match self {
            Self::Resource => "0",
            Self::Members => "1",
            Self::Tree => "infinity",
        }
    }
}

/// How long the client asks a lock to last, from its `Timeout` header.
pub(crate) fn asked_timeout(value: Option<&str>) -> Duration {
    let Some(value) = value else {
        return UNSAID;
    };
    for part in value.split(',') {
        let part = part.trim();
        if part.eq_ignore_ascii_case("Infinite") {
            return LONGEST;
        }
        if let Ok(secs) = part
            .strip_prefix("Second-")
            .unwrap_or_default()
            .parse::<u64>()
        {
            return Duration::from_secs(secs.min(LONGEST.as_secs()));
        }
    }
    UNSAID
}

/// One lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lock {
    /// What the client shows to change or drop the lock.
    pub(crate) token: String,
    /// The resource the lock was taken on.
    pub(crate) root: VfsPath,
    reach: Reach,
    /// The `owner` element as the client sent it, given back the same way.
    pub(crate) owner: String,
    pub(crate) seconds: u64,
    expires_at: Instant,
}

impl Lock {
    /// Whether changing `path` has to show this lock's token.
    pub(crate) fn covers(&self, path: &VfsPath) -> bool {
        if path == &self.root {
            return true;
        }
        match self.reach {
            Reach::Resource => false,
            Reach::Members => path.parent().as_ref() == Some(&self.root),
            Reach::Tree => path.strip_prefix(&self.root).is_some(),
        }
    }

    /// The lock as `lockdiscovery` tells it, as an `activelock` element that uses the `D`
    /// prefix for `DAV:`.
    pub(crate) fn activelock(&self, root_href: &str) -> String {
        let owner = match self.owner.is_empty() {
            true => "<D:owner/>".to_string(),
            false => format!("<D:owner>{}</D:owner>", self.owner),
        };
        format!(
            "<D:activelock><D:locktype><D:write/></D:locktype>\
             <D:lockscope><D:exclusive/></D:lockscope><D:depth>{}</D:depth>{}\
             <D:timeout>Second-{}</D:timeout><D:locktoken><D:href>{}</D:href></D:locktoken>\
             <D:lockroot><D:href>{root_href}</D:href></D:lockroot></D:activelock>",
            self.reach.as_depth(),
            owner,
            self.seconds,
            self.token
        )
    }
}

/// Whether `path` is below `base` and is not `base` itself.
fn strictly_below(path: &VfsPath, base: &VfsPath) -> bool {
    path != base && path.strip_prefix(base).is_some()
}

/// The locks of the process, by the resource each was taken on. One lock per resource, as
/// they are all exclusive.
pub(crate) struct LockTable {
    locks: Mutex<HashMap<VfsPath, Lock>>,
    clock: fn() -> Instant,
}

impl Default for LockTable {
    fn default() -> Self {
        Self::telling_time(Instant::now)
    }
}

impl LockTable {
    /// An empty table that reads the time off `clock`.
    pub(crate) fn telling_time(clock: fn() -> Instant) -> Self {
        Self {
            locks: Mutex::new(HashMap::new()),
            clock,
        }
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    fn lock_map(&self) -> MutexGuard<'_, HashMap<VfsPath, Lock>> {
        self.locks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes a lock on `root`, or says which lock is in the way (`Err(None)` when the table is full).
    pub(crate) fn take(
        &self,
        root: VfsPath,
        reach: Reach,
        owner: String,
        seconds: u64,
    ) -> Result<Lock, Option<Lock>> {
        let mut locks = self.lock_map();
        let now = self.now();
        forget_expired(&mut locks, now);
        let in_the_way = locks.values().find(|held| {
            held.covers(&root)
                || match reach {
                    Reach::Resource => false,
                    Reach::Members => held.root.parent().as_ref() == Some(&root),
                    Reach::Tree => strictly_below(&held.root, &root),
                }
        });
        if let Some(held) = in_the_way {
            return Err(Some(held.clone()));
        }
        if locks.len() >= MAX_LOCKS {
            return Err(None);
        }
        let lock = Lock {
            token: format!("opaquelocktoken:{}", Uuid::new_v4()),
            root: root.clone(),
            reach,
            owner,
            seconds,
            expires_at: now + Duration::from_secs(seconds),
        };
        locks.insert(root, lock.clone());
        Ok(lock)
    }

    /// Extends the lock that `token` holds on `root`, if it holds one.
    pub(crate) fn extend(&self, root: &VfsPath, token: &str, seconds: u64) -> Option<Lock> {
        let mut locks = self.lock_map();
        let now = self.now();
        forget_expired(&mut locks, now);
        let held = locks.get_mut(root)?;
        if held.token != token {
            return None;
        }
        held.seconds = seconds;
        held.expires_at = now + Duration::from_secs(seconds);
        Some(held.clone())
    }

    /// Drops the lock that `token` holds on `root`, if it holds one.
    pub(crate) fn release(&self, root: &VfsPath, token: &str) -> bool {
        let mut locks = self.lock_map();
        forget_expired(&mut locks, self.now());
        let held = locks.get(root);
        if held.is_none_or(|held| held.token != token) {
            return false;
        }
        locks.remove(root);
        true
    }

    /// The lock taken on `root` itself, if there is one.
    pub(crate) fn on(&self, root: &VfsPath) -> Option<Lock> {
        let mut locks = self.lock_map();
        forget_expired(&mut locks, self.now());
        locks.get(root).cloned()
    }

    /// The locks a change of `path` has to show the tokens of.
    pub(crate) fn covering(&self, path: &VfsPath) -> Vec<Lock> {
        let mut locks = self.lock_map();
        forget_expired(&mut locks, self.now());
        locks
            .values()
            .filter(|held| held.covers(path))
            .cloned()
            .collect()
    }

    /// The locks taken below `path`, which go away with it when all of `path` goes.
    pub(crate) fn below(&self, path: &VfsPath) -> Vec<Lock> {
        let mut locks = self.lock_map();
        forget_expired(&mut locks, self.now());
        locks
            .values()
            .filter(|held| strictly_below(&held.root, path))
            .cloned()
            .collect()
    }
}

fn forget_expired(locks: &mut HashMap<VfsPath, Lock>, now: Instant) {
    locks.retain(|_, held| now < held.expires_at);
}

/// What an `If` header says (RFC 4918, section 10.4). The request goes ahead when one of the
/// lists holds entirely.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Precondition {
    lists: Vec<Vec<Condition>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Condition {
    /// The resource the condition is about: `None` when its tag names no resource here.
    path: Option<VfsPath>,
    state: State,
    negated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// Holds while the lock with this token covers the resource.
    Token(String),
    /// Holds while the resource's entity tag is this, quotes left out.
    Etag(String),
}

impl Precondition {
    /// Reads an `If` header sent with a request on `request`. `resource` tells the path a
    /// resource tag names. `None` when the header is not written as the standard has it.
    pub(crate) fn read(
        raw: &str,
        request: &VfsPath,
        resource: &dyn Fn(&str) -> Option<VfsPath>,
    ) -> Option<Self> {
        let mut precondition = Self::default();
        let mut list = Vec::new();
        // The resource the lists after a tag are about, as opposed to the one requested.
        let mut tagged: Option<Option<VfsPath>> = None;
        let mut negated = false;
        let mut depth = 0usize;
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => return None,
                ')' => {
                    depth -= 1;
                    if list.is_empty() {
                        return None;
                    }
                    precondition.lists.push(std::mem::take(&mut list));
                }
                '<' | '[' => {
                    let end = if c == '<' { '>' } else { ']' };
                    let inner = read_until(&mut chars, end)?;
                    let path = tagged.clone().unwrap_or_else(|| Some(request.clone()));
                    let state = if c == '<' {
                        if depth == 0 {
                            tagged = Some(resource(&inner));
                            continue;
                        }
                        State::Token(inner)
                    } else {
                        State::Etag(inner.trim_matches('"').to_string())
                    };
                    if depth == 0 {
                        return None;
                    }
                    list.push(Condition {
                        path,
                        state,
                        negated,
                    });
                    negated = false;
                }
                'N' => {
                    if read_while_alphabetic(&mut chars, c) != "Not" {
                        return None;
                    }
                    negated = true;
                }
                c if c.is_whitespace() => {}
                _ => return None,
            }
        }
        match depth == 0 && list.is_empty() && !negated && !precondition.lists.is_empty() {
            true => Some(precondition),
            false => None,
        }
    }

    /// Whether the request may go ahead: every condition of at least one list holds.
    pub(crate) async fn holds(&self, vfs: &VfsService, locks: &LockTable) -> bool {
        for list in &self.lists {
            let mut all = true;
            for condition in list {
                if !condition.holds(vfs, locks).await {
                    all = false;
                    break;
                }
            }
            if all {
                return true;
            }
        }
        false
    }

    /// Whether the `If` header shows `lock`: its token is offered, in a list that is not
    /// negated, for a resource the lock covers.
    pub(crate) fn shows(&self, lock: &Lock) -> bool {
        self.lists.iter().flatten().any(|condition| {
            !condition.negated
                && matches!(&condition.state, State::Token(token) if token == &lock.token)
                && condition
                    .path
                    .as_ref()
                    .is_some_and(|path| lock.covers(path))
        })
    }
}

impl Condition {
    async fn holds(&self, vfs: &VfsService, locks: &LockTable) -> bool {
        let Some(path) = &self.path else {
            return self.negated;
        };
        let holds = match &self.state {
            State::Token(token) => locks.covering(path).iter().any(|held| &held.token == token),
            State::Etag(etag) => vfs
                .stat(path)
                .await
                .ok()
                .filter(|meta| meta.etag.as_deref() == Some(etag))
                .is_some(),
        };
        holds != self.negated
    }
}

/// What the body of a `LOCK` asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Asked {
    /// No body: the lock named in the `If` header is to be extended.
    Extend,
    /// An exclusive write lock, held by this owner.
    Take { owner: String },
    /// A kind of lock the gateway does not give.
    Other,
}

/// Reads the body of a `LOCK`. `Err` when it is not a `lockinfo` element as the standard has
/// it.
pub(crate) fn asked(body: &[u8]) -> Result<Asked, ()> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return Ok(Asked::Extend);
    }
    let scope = element(text, "lockscope").ok_or(())?;
    let kind = element(text, "locktype").ok_or(())?;
    if !scope.contains("exclusive") || !kind.contains("write") {
        return Ok(Asked::Other);
    }
    // The owner is optional; normalize `<href>` or escape plain text to avoid XML injection
    // or unbound namespace prefixes when echoed in `PROPFIND`.
    Ok(Asked::Take {
        owner: sanitize_owner(element(text, "owner").unwrap_or_default()),
    })
}

fn sanitize_owner(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(href) = element(trimmed, "href") {
        return format!("<D:href>{}</D:href>", escape_xml_text(href.trim()));
    }
    escape_xml_text(trimmed)
}

fn escape_xml_text(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// What `chars` say up to `end`, which is consumed with them. `None` when `end` never comes.
fn read_until(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, end: char) -> Option<String> {
    let mut said = String::new();
    loop {
        match chars.next() {
            Some(c) if c == end => return Some(said),
            Some(c) => said.push(c),
            None => return None,
        }
    }
}

/// The letters at the head of `chars`, behind the one already read.
fn read_while_alphabetic(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    first: char,
) -> String {
    let mut word = first.to_string();
    while chars.peek().is_some_and(char::is_ascii_alphabetic) {
        word.push(chars.next().unwrap());
    }
    word
}

/// The `name` element of `xml` as written there, from its start tag to its end tag.
fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    for (at, _) in xml.match_indices('<') {
        let rest = &xml[at + 1..];
        let word: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '>' && *c != '/')
            .collect();
        let Some(prefix) = prefix_of(&word, name) else {
            continue;
        };
        let after = &rest[word.len()..];
        if !after.starts_with([' ', '>', '/']) {
            continue;
        }
        // Where the start tag ends, inside `rest`.
        let start_end = after.find('>')? + word.len();
        if rest.as_bytes()[start_end - 1] == b'/' {
            return Some("");
        }
        let content = at + 1 + start_end + 1;
        let close = format!("</{prefix}{name}>");
        let end = xml[content..].find(&close)? + content;
        return Some(&xml[content..end]);
    }
    None
}

/// The namespace prefix, colon included, under which `word` names `name`.
fn prefix_of(word: &str, name: &str) -> Option<String> {
    match word.split_once(':') {
        None if word == name => Some(String::new()),
        Some((prefix, local))
            if local == name
                && !prefix.is_empty()
                && prefix
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '.') =>
        {
            Some(format!("{prefix}:"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;

    use super::*;

    fn path(raw: &str) -> VfsPath {
        VfsPath::parse(raw).unwrap()
    }

    #[test]
    fn a_lock_reaches_as_far_as_its_depth_says() {
        let table = LockTable::default();
        let file = table
            .take(path("/d/f"), Reach::Resource, String::new(), 60)
            .unwrap();
        assert!(file.covers(&path("/d/f")));
        assert!(!file.covers(&path("/d")));
        assert!(!file.covers(&path("/d/f/x")));

        let members = table
            .take(path("/e"), Reach::Members, String::new(), 60)
            .unwrap();
        assert!(members.covers(&path("/e")));
        assert!(members.covers(&path("/e/g")));
        assert!(!members.covers(&path("/e/g/h")));

        let tree = table
            .take(path("/t"), Reach::Tree, String::new(), 60)
            .unwrap();
        assert!(tree.covers(&path("/t")));
        assert!(tree.covers(&path("/t/x/y/z")));
        assert!(!tree.covers(&path("/tx")));
    }

    #[test]
    fn locks_that_would_overlap_are_refused_and_the_one_in_the_way_is_named() {
        let table = LockTable::default();
        let dir = table
            .take(path("/d"), Reach::Members, String::new(), 60)
            .unwrap();
        // The collection itself, and the member a depth of 1 reaches.
        assert_eq!(
            table.take(path("/d"), Reach::Tree, String::new(), 60),
            Err(Some(dir.clone()))
        );
        assert_eq!(
            table.take(path("/d/f"), Reach::Resource, String::new(), 60),
            Err(Some(dir.clone()))
        );

        let table = LockTable::default();
        let deep = table
            .take(path("/t/a/b"), Reach::Resource, String::new(), 60)
            .unwrap();
        // A collection above it that reaches further than itself would cover it.
        assert_eq!(
            table.take(path("/t/a"), Reach::Members, String::new(), 60),
            Err(Some(deep.clone()))
        );
        assert_eq!(
            table.take(path("/t"), Reach::Tree, String::new(), 60),
            Err(Some(deep.clone()))
        );
        // Depth: 1 on `/t` does NOT cover grandchild `/t/a/b`, so taking it succeeds.
        assert!(table
            .take(path("/t"), Reach::Members, String::new(), 60)
            .is_ok());

        let table2 = LockTable::default();
        table2
            .take(path("/t/a/b"), Reach::Resource, String::new(), 60)
            .unwrap();
        assert!(table2
            .take(path("/t/a"), Reach::Resource, String::new(), 60)
            .is_ok());
    }

    #[test]
    fn a_lock_runs_out_on_its_own_and_loses_its_reach_over_what_is_below() {
        // The clock of the table under test: the seconds this test says have passed.
        static NOW: AtomicU64 = AtomicU64::new(0);
        static BASE: OnceLock<Instant> = OnceLock::new();
        let table = LockTable::telling_time(|| {
            *BASE.get_or_init(Instant::now) + Duration::from_secs(NOW.load(Ordering::SeqCst))
        });
        let lock = table
            .take(path("/f"), Reach::Resource, String::new(), 30)
            .unwrap();
        assert_eq!(table.covering(&path("/f")), vec![lock.clone()]);

        NOW.store(29, Ordering::SeqCst);
        assert_eq!(table.on(&path("/f")), Some(lock.clone()));
        NOW.store(30, Ordering::SeqCst);
        assert_eq!(table.on(&path("/f")), None);
    }

    #[test]
    fn a_lock_is_extended_and_released_only_by_its_token() {
        let table = LockTable::default();
        let lock = table
            .take(path("/f"), Reach::Resource, String::new(), 30)
            .unwrap();
        assert!(!table.release(&path("/f"), "opaquelocktoken:other"));
        assert!(table
            .extend(&path("/f"), "opaquelocktoken:other", 30)
            .is_none());
        assert_eq!(table.on(&path("/f")), Some(lock.clone()));

        let extended = table.extend(&path("/f"), &lock.token, 120).unwrap();
        assert_eq!(
            (extended.seconds, extended.token),
            (120, lock.token.clone())
        );

        assert!(table.release(&path("/f"), &lock.token));
        assert_eq!(table.on(&path("/f")), None);
    }

    #[test]
    fn an_if_header_is_read_as_the_standard_writes_it_or_rejected() {
        let request = path("/r/f");
        let resource = |tag: &str| Some(VfsPath::parse(tag).unwrap());
        let token = |raw: &str| State::Token(raw.to_string());

        // macOS, on a write: one untagged list about the resource requested.
        let read = Precondition::read("(<opaquelocktoken:1>)", &request, &resource).unwrap();
        assert_eq!(
            read,
            Precondition {
                lists: vec![vec![Condition {
                    path: Some(request.clone()),
                    state: token("opaquelocktoken:1"),
                    negated: false,
                }]],
            }
        );

        // A tagged list about another resource, a negated token and an entity tag.
        let read = Precondition::read(
            "</d/other> (Not <opaquelocktoken:2> [\"abc\"]) (<opaquelocktoken:3>)",
            &request,
            &resource,
        )
        .unwrap();
        assert_eq!(read.lists.len(), 2);
        let [first, etag]: &[Condition; 2] = read.lists[0].as_slice().try_into().unwrap();
        let [second]: &[Condition; 1] = read.lists[1].as_slice().try_into().unwrap();
        let other = Some(path("/d/other"));
        assert_eq!(
            (first.path.clone(), first.negated, &first.state),
            (other.clone(), true, &token("opaquelocktoken:2"))
        );
        assert_eq!(
            (etag.path.clone(), etag.negated, &etag.state),
            (other.clone(), false, &State::Etag("abc".to_string()))
        );
        assert_eq!(
            (second.path.clone(), second.negated, &second.state),
            (other, false, &token("opaquelocktoken:3"))
        );
    }

    #[test]
    fn an_if_header_that_is_not_written_as_the_standard_has_it_is_rejected() {
        let request = path("/r/f");
        let resource = |_: &str| None;
        for raw in [
            "",
            "(<opaquelocktoken:1>",
            "()",
            "<opaquelocktoken:1>",
            "(<opaquelocktoken:1>) extra",
            "(Maybe <opaquelocktoken:1>)",
            "(<opaquelocktoken:1",
        ] {
            assert!(
                Precondition::read(raw, &request, &resource).is_none(),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn a_lock_body_is_read_whatever_namespace_prefix_it_uses() {
        assert_eq!(asked(b""), Ok(Asked::Extend));
        assert_eq!(asked(b"   \n"), Ok(Asked::Extend));

        let take = asked(
            br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope>
<D:locktype><D:write/></D:locktype><D:owner><D:href>mailto:a@b.c</D:href></D:owner></D:lockinfo>"#,
        )
        .unwrap();
        assert_eq!(
            take,
            Asked::Take {
                owner: "<D:href>mailto:a@b.c</D:href>".to_string()
            }
        );

        let take = asked(
            br#"<lockinfo xmlns="DAV:"><lockscope><exclusive/></lockscope><locktype><write/></locktype></lockinfo>"#,
        )
        .unwrap();
        assert_eq!(
            take,
            Asked::Take {
                owner: String::new()
            }
        );

        assert_eq!(
            asked(
                br#"<lockinfo xmlns="DAV:"><lockscope><shared/></lockscope><locktype><write/></locktype></lockinfo>"#
            ),
            Ok(Asked::Other)
        );
        assert_eq!(
            asked(br#"<lockinfo xmlns="DAV:"><locktype><read/></locktype></lockinfo>"#),
            Err(())
        );
        assert_eq!(asked(b"not xml"), Err(()));

        // Non-D: href prefix is normalized and arbitrary XML tags in owner are escaped.
        let non_d = asked(
            br#"<d:lockinfo xmlns:d="DAV:"><d:lockscope><d:exclusive/></d:lockscope>
<d:locktype><d:write/></d:locktype><d:owner><d:href>mailto:a&b@c</d:href></d:owner></d:lockinfo>"#,
        )
        .unwrap();
        assert_eq!(
            non_d,
            Asked::Take {
                owner: "<D:href>mailto:a&amp;b@c</D:href>".to_string()
            }
        );
        let injected = asked(
            br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope>
<D:locktype><D:write/></D:locktype><D:owner><script>alert(1)</script></D:owner></D:lockinfo>"#,
        )
        .unwrap();
        assert_eq!(
            injected,
            Asked::Take {
                owner: "&lt;script&gt;alert(1)&lt;/script&gt;".to_string()
            }
        );
    }

    #[test]
    fn the_timeout_header_is_capped_and_defaults() {
        assert_eq!(asked_timeout(None), UNSAID);
        assert_eq!(asked_timeout(Some("Second-600")), Duration::from_secs(600));
        assert_eq!(asked_timeout(Some("Infinite, Second-36000")), LONGEST);
        assert_eq!(asked_timeout(Some("Second-36000")), LONGEST);
        assert_eq!(asked_timeout(Some("garbage")), UNSAID);
    }

    #[test]
    fn a_lock_is_told_as_the_standard_has_it() {
        let lock = Lock {
            token: "opaquelocktoken:1".to_string(),
            root: path("/d/f"),
            reach: Reach::Resource,
            owner: "<Z:owner xmlns:Z=\"x\"/>".to_string(),
            seconds: 600,
            expires_at: Instant::now(),
        };
        assert_eq!(
            lock.activelock("/dav/d/f"),
            "<D:activelock><D:locktype><D:write/></D:locktype>\
             <D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth>\
             <D:owner><Z:owner xmlns:Z=\"x\"/></D:owner>\
             <D:timeout>Second-600</D:timeout>\
             <D:locktoken><D:href>opaquelocktoken:1</D:href></D:locktoken>\
             <D:lockroot><D:href>/dav/d/f</D:href></D:lockroot></D:activelock>"
        );
    }
}
