//! The terminal console, `x-disk tui`: a running picture of a server, and a way to see to it.

mod app;
mod form;
mod format;
mod input;
mod log_buffer;
mod message;
mod transfer;
mod view;

use std::io::{self, IsTerminal};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, KeyEventKind};
use futures::{Stream, StreamExt};
use tokio::sync::{mpsc, watch, Notify};

use crate::client::{ApiClient, MountSpec, ProxySpec, StreamEvent, Wait};
use crate::ClientOpts;
use message::{Effects, Message, Outcome, StreamCommand, Task, Told};

/// How often the loop wakes up on its own: for clocks, countdowns, and what is still going on.
const TICK: Duration = Duration::from_millis(250);

/// How many messages may wait for the loop at once.
const WAITING: usize = 64;

/// The most keys taken together with what else is waiting, for one frame.
const MOST: usize = 256;

/// How many ticks in a row that ask for nothing but a frame are not drawn.
const QUIET_TICKS: usize = 3;

/// When the frame is due. What asked for more than to be drawn has it at once. A tick that
/// asked for nothing but a frame does not, three in a row; the fourth does, and then it starts
/// again: what only a tick changes on the screen, clocks, countdowns and what goes away on
/// its own, says whole seconds, and the console idles on a page as well as it draws one.
#[derive(Debug, Default)]
struct Frames(usize);

impl Frames {
    /// A batch was taken in: `quiet_tick` says whether it was a tick that asked for nothing
    /// but a frame.
    fn took(&mut self, quiet_tick: bool) {
        self.0 = if quiet_tick { self.0 + 1 } else { 0 };
    }

    /// Whether the frame is due for what was taken in last.
    fn due(&mut self) -> bool {
        if self.0 == 0 || self.0 > QUIET_TICKS {
            self.0 = 0;
            true
        } else {
            false
        }
    }
}

/// How the loop is woken by a key that came while it was not waiting for one. Asked whether
/// anything is waiting, without waiting for it, the terminal's stream keeps the waker it was
/// handed then, and wakes that one when anything comes: it has to be a waker that reaches the
/// loop, or every key after waits for the next tick.
#[derive(Default)]
struct Knock(Notify);

impl Wake for Knock {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

/// What the terminal has waiting, read without waiting for it.
fn waiting(keys: &mut EventStream, knock: &Arc<Knock>) -> Option<Option<io::Result<Event>>> {
    let waker = Waker::from(Arc::clone(knock));
    let mut context = Context::from_waker(&waker);
    match Pin::new(keys).poll_next(&mut context) {
        Poll::Ready(next) => Some(next),
        Poll::Pending => None,
    }
}

/// Runs the console until the user leaves it, on the server at `opts`'s address.
pub(crate) async fn run(opts: &ClientOpts) -> Result<(), String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "x-disk tui needs a terminal: its standard input and output must both be one"
                .to_string(),
        );
    }
    let logs = log_buffer::LogBuffer::default();
    // The log of the process goes into the console, not onto the terminal it draws on.
    log_buffer::log_into(logs.clone());
    let mut app = app::App::new(opts.clone(), crate::build_info().display, logs);
    let mut terminal =
        ratatui::try_init().map_err(|err| format!("cannot take over the terminal: {err}"))?;
    // The terminal is given back whatever came of the loop.
    let outcome = drive(&mut terminal, &mut app).await;
    ratatui::restore();
    outcome
}

/// Draws, takes what the terminal and the server say, and has what was asked for done, until
/// the user leaves.
async fn drive(terminal: &mut ratatui::DefaultTerminal, app: &mut app::App) -> Result<(), String> {
    let (tell, mut told) = mpsc::channel::<Message>(WAITING);
    listen_for_signals(tell.clone());
    let mut api = Arc::new(ApiClient::new(&app.opts));
    let mut keys = EventStream::new();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut following: Option<tokio::task::JoinHandle<()>> = None;
    // The transfer that is being carried, by its number, and how it is told to stop.
    let mut carried: Option<(u64, tokio::task::JoinHandle<()>, watch::Sender<bool>)> = None;
    let mut frames = Frames::default();
    // Knocked by a key that came while the loop was not waiting for one.
    let knock = Arc::new(Knock::default());

    let mut effects = app.start();
    loop {
        if effects.another_client {
            api = Arc::new(ApiClient::new(&app.opts));
        }
        for (id, task) in effects.tasks {
            tokio::spawn(ask(api.clone(), id, task, tell.clone()));
        }
        // One transfer goes at a time: the console says which, once the one before it ended.
        if let Some(transfer) = effects.start.take() {
            let (saying, mut hearing) = watch::channel(false);
            let id = transfer.id;
            let (api, told) = (api.clone(), tell.clone());
            let task = tokio::spawn(async move {
                let came = transfer::carry(&api, &transfer, &mut hearing, &told).await;
                let _ = told
                    .send(Message::Transfer {
                        id,
                        told: Told::Ended(came),
                    })
                    .await;
            });
            carried = Some((id, task, saying));
        }
        // The transfer to stop is said by its number. It may have ended, and the one after
        // it gone, between the key being pressed and this being seen to: that one is not
        // stopped in its place.
        if let Some(stop) = effects.stop {
            if let Some((id, _, saying)) = &carried {
                if *id == stop {
                    // Where it is, is where it stops.
                    let _ = saying.send(true);
                }
            }
        }
        if !app.carrying() {
            carried = None;
        }
        match effects.stream {
            Some(StreamCommand::Open) => {
                if let Some(old) = following.take() {
                    old.abort();
                }
                let generation = app.stream_generation();
                following = Some(tokio::spawn(follow(api.clone(), generation, tell.clone())));
            }
            Some(StreamCommand::Drop) => {
                if let Some(old) = following.take() {
                    old.abort();
                }
            }
            None => {}
        }
        if frames.due() {
            terminal
                .draw(|frame| view::draw(app, frame))
                .map_err(|err| format!("cannot draw on the terminal: {err}"))?;
        }
        if effects.quit {
            // A transfer that is going is stopped, and given a moment to leave nothing half
            // done behind it.
            if let Some((_, task, saying)) = carried {
                let _ = saying.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
            }
            return Ok(());
        }

        let message = loop {
            let (message, knocked) = tokio::select! {
                message = told.recv() => (message, false),
                event = keys.next() => (
                    match event {
                        Some(Ok(event)) => Message::of(event),
                        // The terminal's answer could not be read: ask again in a moment, not
                        // at once.
                        Some(Err(_)) => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            Some(Message::Redraw)
                        }
                        None => None,
                    },
                    false,
                ),
                _ = tick.tick() => (Some(Message::Tick), false),
                // A key came while the loop was not waiting for one, as after it took what
                // was waiting (`waiting`): it is there now.
                _ = knock.0.notified() => (None, true),
            };
            if !knocked {
                break message;
            }
        };
        // Nothing more will be said: the terminal has stopped answering.
        let Some(message) = message else {
            return Ok(());
        };
        // Everything that is already waiting is taken together, and one frame is drawn for
        // all of it: a key held down is not a frame a key. What was read first is taken
        // first, for a key was pressed against what was on the screen before it.
        let mut batch = vec![message];
        while let Ok(next) = told.try_recv() {
            batch.push(next);
        }
        // Whether the terminal stopped answering while its keys were being taken.
        let mut terminal_gone = false;
        while batch.len() < MOST {
            match waiting(&mut keys, &knock) {
                Some(Some(Ok(event))) => batch.extend(Message::of(event)),
                Some(Some(Err(_))) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    batch.push(Message::Redraw);
                    break;
                }
                Some(None) => {
                    terminal_gone = true;
                    break;
                }
                None => break,
            }
        }
        let now = Instant::now();
        app.looked();
        effects = Effects::default();
        let ticked_only = batch.iter().all(|message| matches!(message, Message::Tick));
        for message in batch {
            effects.absorb(app.update(message, now));
        }
        if terminal_gone {
            return Ok(());
        }
        frames.took(ticked_only && effects.only_to_draw());
    }
}

/// Sends one task, and tells the console what came of it.
async fn ask(api: Arc<ApiClient>, id: u64, task: Task, tell: mpsc::Sender<Message>) {
    let result = match task {
        Task::AuthStatus => api.auth_status().await.map(Outcome::AuthStatus),
        Task::Health => api.health().await.map(Outcome::Health),
        Task::Mounts => api.mounts().await.map(Outcome::Mounts),
        Task::List { at, refresh } => api.list(&at, refresh).await.map(Outcome::Listed),
        Task::Make(path) => api
            .make_directory(&path)
            .await
            .map(|()| Outcome::Made(path)),
        Task::Remove(path) => api
            .delete_entry(&path)
            .await
            .map(|()| Outcome::Removed(path)),
        Task::Rename(from, to) => api
            .move_entry(&from, &to)
            .await
            .map(|()| Outcome::Renamed(to)),
        Task::Duplicate(from, to) => api
            .copy_entry(&from, &to)
            .await
            .map(|()| Outcome::Copied(to)),
        Task::There(path) => api.is_there(&path).await.map(Outcome::There),
        Task::LocalMount => api.local_mount().await.map(Outcome::LocalMount),
        Task::Schemas => api.driver_schemas().await.map(Outcome::Schemas),
        Task::Config(path) => api.mount_config(&path).await.map(Outcome::Config),
        Task::Secrets => api.secrets().await.map(Outcome::Secrets),
        Task::Save(mount) => {
            let spec = MountSpec {
                mount_path: &mount.mount_path,
                driver_id: mount.driver_id.as_deref(),
                proxy_id: mount.proxy_id.as_deref(),
                config: serde_json::Value::Object(mount.config.clone()),
            };
            // Building a drive can mean asking it something, and the host of the server can
            // be slow to answer: neither is hurried.
            let saved = if mount.exists {
                api.update_mount(&spec, Wait::Patient).await
            } else {
                api.create_mount(&spec, Wait::Patient).await
            };
            saved.map(Outcome::Saved)
        }
        Task::DeleteMount(path) => api
            .delete_mount(&path)
            .await
            .map(|()| Outcome::Deleted(path)),
        Task::StartHost(request) => api
            .start_local_mount(&request)
            .await
            .map(Outcome::HostStarted),
        Task::StopHost => api.stop_local_mount().await.map(Outcome::HostStopped),
        Task::SaveSecret(secret) => api
            .put_secret(&secret.key, &secret.value, secret.description.as_deref())
            .await
            .map(Outcome::SecretSaved),
        Task::DeleteSecret(key) => api
            .delete_secret(&key)
            .await
            .map(|()| Outcome::SecretDeleted(key)),
        Task::Proxies => api.proxies().await.map(Outcome::Proxies),
        Task::SaveProxy(proxy) => {
            let spec = ProxySpec {
                name: &proxy.name,
                protocol: proxy.protocol,
                host: &proxy.host,
                port: proxy.port,
                username: proxy.username.as_deref(),
                password: proxy.password.as_deref(),
                keep_existing_password: proxy.keep_password,
                no_proxy: proxy.no_proxy.as_deref(),
                description: proxy.description.as_deref(),
            };
            api.put_proxy(&proxy.id, &spec)
                .await
                .map(Outcome::ProxySaved)
        }
        Task::DeleteProxy(id) => api
            .delete_proxy(&id)
            .await
            .map(|()| Outcome::ProxyDeleted(id)),
    };
    let _ = tell.send(Message::Done { id, result }).await;
}

/// Follows the metrics stream and tells the console everything it says, until it ends.
async fn follow(api: Arc<ApiClient>, generation: u64, tell: mpsc::Sender<Message>) {
    let mut stream = match api.metrics_stream().await {
        Ok(stream) => stream,
        Err(err) => return ended(tell, generation, Some(err)).await,
    };
    if tell
        .send(Message::StreamOpened { generation })
        .await
        .is_err()
    {
        return;
    }
    loop {
        let message = match stream.next_event().await {
            Ok(Some(StreamEvent::Metrics(snapshot))) => Message::Metrics(snapshot),
            Ok(Some(StreamEvent::Credential(event))) => Message::Credential(event),
            Ok(None) => return ended(tell, generation, None).await,
            Err(err) => return ended(tell, generation, Some(err)).await,
        };
        if tell.send(message).await.is_err() {
            return;
        }
    }
}

async fn ended(
    tell: mpsc::Sender<Message>,
    generation: u64,
    why: Option<crate::client::ClientError>,
) {
    let _ = tell.send(Message::StreamEnded { generation, why }).await;
}

/// Tells the console when the process is asked to stop: Ctrl-C's signal, which the terminal
/// does not make of a Ctrl-C it hands over as a key, or a termination.
fn listen_for_signals(tell: mpsc::Sender<Message>) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut interrupt), Ok(mut terminate)) = (
                signal(SignalKind::interrupt()),
                signal(SignalKind::terminate()),
            ) else {
                return;
            };
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        }
        #[cfg(not(unix))]
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        let _ = tell.send(Message::Quit).await;
    });
}

impl Message {
    /// The message an event of the terminal is, when it is one.
    fn of(event: Event) -> Option<Self> {
        match event {
            // Only presses: some terminals tell of releases and repeats as well.
            Event::Key(key) if key.kind == KeyEventKind::Press => Some(Self::Key(key)),
            Event::Resize(_, _) => Some(Self::Redraw),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::EnvFilter;

    use super::log_buffer::LogBuffer;
    use super::*;
    use crate::client::testing;

    /// A frame is drawn at once for what asked for more than to be drawn. For ticks that
    /// asked for nothing else it is drawn once in four, and every fourth after that; and
    /// whatever else comes in between has its frame and starts the count again.
    #[test]
    fn a_frame_is_drawn_once_in_four_ticks_that_asked_for_nothing_else() {
        let mut frames = Frames::default();
        assert!(frames.due(), "the first frame is of what was asked first");
        // A key, an answer from the server: drawn at once, every time.
        for _ in 0..3 {
            frames.took(false);
            assert!(frames.due());
        }
        let mut drawn = Vec::new();
        for _ in 0..12 {
            frames.took(true);
            drawn.push(frames.due());
        }
        assert_eq!(
            drawn,
            [false, false, false, true, false, false, false, true, false, false, false, true]
        );
        // A tick that asked for something: its frame is drawn, and the quiet ticks are
        // counted from nothing again.
        frames.took(true);
        assert!(!frames.due());
        frames.took(false);
        assert!(frames.due());
        frames.took(true);
        assert!(!frames.due());
    }

    /// Everything the process says, at the most talkative there is, while the console talks to
    /// the server with a token, goes into the log the console shows; and none of it says a
    /// token, neither the one the server takes nor the one it refuses.
    #[test]
    fn the_log_never_says_the_token() {
        let logs = LogBuffer::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The log goes to whoever listens on the thread it is said on: everything runs here,
        // the HTTP library's account of it included.
        tracing::subscriber::with_default(
            log_buffer::sink(logs.clone(), EnvFilter::new("trace")),
            || {
                runtime.block_on(async {
                    let served = testing::server().await;
                    let with = |token: &str| {
                        ApiClient::new(&ClientOpts {
                            server: served.base.clone(),
                            token: Some(token.to_string()),
                        })
                    };
                    with(testing::TOKEN).health().await.unwrap();
                    with(testing::TOKEN).mounts().await.unwrap();
                    let mut stream = with(testing::TOKEN).metrics_stream().await.unwrap();
                    stream.next_event().await.unwrap().unwrap();
                    drop(stream);
                    with("SENTINEL-REFUSED").mounts().await.unwrap_err();
                    ApiClient::new(&ClientOpts {
                        server: "http://127.0.0.1:9".to_string(),
                        token: Some(testing::TOKEN.to_string()),
                    })
                    .auth_status()
                    .await
                    .unwrap_err();
                    tracing::trace!("everything that was said was written down");
                })
            },
        );
        let lines = logs.read();
        assert!(
            lines
                .iter()
                .any(|line| line.ends_with("everything that was said was written down")),
            "the least important of what is said is kept: {lines:#?}"
        );
        // The HTTP library says something of its own on the way.
        assert!(lines.len() > 1, "{lines:#?}");
        for token in [testing::TOKEN, "SENTINEL-REFUSED"] {
            let said: Vec<_> = lines.iter().filter(|line| line.contains(token)).collect();
            assert!(said.is_empty(), "the log says {token}: {said:#?}");
        }
    }
}
