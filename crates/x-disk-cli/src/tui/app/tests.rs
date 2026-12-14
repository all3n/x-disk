use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use reqwest::StatusCode;
use serde_json::json;
use x_disk_drivers::builtin_driver_schema_descriptors;
use x_disk_spec::{
    AuthStatusResponse, BlockCacheStats, CreateMountRequest, CredentialEvent, CredentialState,
    CredentialStatus, DatabaseKind, DriverKind, EntryKind, EntryMeta, HealthResponse,
    ListEntriesResponse, LocalMountState, LocalMountStatus, LocalMountVia, MetricsSnapshot,
    MountConfigSnapshot, MountInfo, ProxyListResponse, ProxyProtocol, ProxySummary,
    PutSecretResponse, ResourceUsage, SecretListResponse, SecretMountUpdate, SecretSummary,
    StartLocalMountRequest,
};

use super::*;
use crate::client::Refused;
use crate::tui::form::Kind;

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
    effects.tasks.iter().map(|(_, task)| task.clone()).collect()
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
    let [health, mounts, local] = numbers(app.update(Message::Key(plain(KeyCode::Char('r'))), now));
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
        &"指标流断开：failed to read server response: connection closed；2 秒后重连".to_string()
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
    // The page of the files is behind 3, and lists where it is as it opens.
    let effects = app.update(Message::Key(plain(KeyCode::Char('3'))), now);
    assert_eq!(app.tab, Tab::Files);
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );
    app.update(Message::Key(plain(KeyCode::Char('6'))), now);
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
            "无法解析服务端的响应，版本是否匹配：invalid JSON from server: invalid type: string"
                .to_string(),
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
            "服务端没有照请求应答：server returned HTTP 404 Not Found: <!doctype html>".to_string(),
            "确认地址指向的是 x-disk 的控制面，版本与本程序相配"
        )
    );
}

/// The keys of the pages are said as they are: a range, for the six pages follow each other.
#[test]
fn the_keys_of_the_pages_are_said_as_they_are() {
    assert_eq!(Tab::page_keys(), "1-6");
    assert_eq!(Tab::behind('1'), Some(Tab::Overview));
    assert_eq!(Tab::behind('2'), Some(Tab::Mounts));
    assert_eq!(Tab::behind('3'), Some(Tab::Files));
    assert_eq!(Tab::behind('4'), Some(Tab::Secrets));
    assert_eq!(Tab::behind('5'), Some(Tab::Proxies));
    assert_eq!(Tab::behind('6'), Some(Tab::Logs));
    assert_eq!(Tab::behind('7'), None);
    assert_eq!(
        Tab::Overview.hints(),
        [
            "↑↓ 选择",
            "Enter 查看",
            "r 刷新",
            "1-6 页签",
            "? 帮助",
            "q 退出"
        ]
    );
    let written = [
        "↑↓ 选择",
        "Enter 查看/编辑",
        "a 新增",
        "d 删除",
        "r 刷新",
        "1-6 页签",
        "? 帮助",
        "q 退出",
    ];
    assert_eq!(Tab::Mounts.hints(), written);
    assert_eq!(Tab::Secrets.hints(), written);
    assert_eq!(Tab::Proxies.hints(), written);
    assert_eq!(Tab::Logs.hints(), ["1-6 页签", "? 帮助", "q 退出"]);
    // Around the ends: the first page comes after the last.
    assert_eq!(
        (Tab::Overview.previous(), Tab::Logs.next()),
        (Tab::Logs, Tab::Overview)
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

// What the page of the mounts does from here on: a mount is written and sent, one that is
// there is changed or authorized again, one is taken away, a secret of the server's is
// referred to, and the mount on the host is asked for and stopped.

fn pressed(app: &mut App, now: Instant, code: KeyCode) -> Effects {
    app.update(Message::Key(plain(code)), now)
}

/// Presses a key with Ctrl held.
fn held(app: &mut App, now: Instant, code: KeyCode) -> Effects {
    app.update(Message::Key(control(code)), now)
}

/// Types `text` into whatever has the keys.
fn write(app: &mut App, now: Instant, text: &str) {
    for typed in text.chars() {
        pressed(app, now, KeyCode::Char(typed));
    }
}

/// The console on its page of the mounts, with the server's drives read.
fn on_mounts() -> App {
    let mut app = ready();
    app.tab = Tab::Mounts;
    app.schemas = builtin_driver_schema_descriptors();
    app.schemas_read = true;
    app
}

/// Where in the server's list the drive is.
fn drive(app: &App, kind: DriverKind) -> usize {
    app.schemas
        .iter()
        .position(|schema| schema.kind == kind)
        .expect("the drive is listed")
}

/// Opens a new mount of the drive to be written, as `a` does, and picks the drive.
fn new_mount(app: &mut App, now: Instant, kind: DriverKind) {
    pressed(app, now, KeyCode::Char('a'));
    for _ in 0..drive(app, kind) {
        pressed(app, now, KeyCode::Down);
    }
    pressed(app, now, KeyCode::Enter);
}

/// The form of the mount that is open.
fn form(app: &App) -> &MountForm {
    match &app.overlay {
        Overlay::Mount(form) => form,
        _ => panic!("a mount is being written: {:?}", app.overlay),
    }
}

/// Moves the keys to the field called `label` of the form that is open, with Tab.
fn focus_on(app: &mut App, now: Instant, label: &str) {
    for _ in 0..64 {
        if form(app).label(form(app).focus) == label {
            return;
        }
        pressed(app, now, KeyCode::Tab);
    }
    panic!("{label} is a field of the form");
}

/// Where in the form of the mount that is open the field of a configuration key is.
fn field_of(app: &App, name: &str) -> usize {
    form(app)
        .config
        .fields
        .iter()
        .position(|field| field.name == name)
        .unwrap_or_else(|| panic!("{name} is a field"))
}

/// What is written in the field of a configuration key of the form that is open.
fn written_in(app: &App, name: &str) -> Option<String> {
    form(app)
        .config
        .written(field_of(app, name))
        .text()
        .map(|text| text.value().to_string())
}

/// Writes into every field of the form that is open, once round it with Tab: the path as
/// given, then for each of the drive's properties a number where one is asked for, a
/// reference to a secret of the server's where a credential is, and a word everywhere else.
fn fill(app: &mut App, now: Instant, path: &str) {
    let stops = form(app).stops();
    let Overlay::Mount(open) = &mut app.overlay else {
        unreachable!("it was just looked at")
    };
    open.focus = stops[0];
    for stop in stops {
        while form(app).focus != stop {
            pressed(app, now, KeyCode::Tab);
        }
        if stop == PATH {
            write(app, now, path);
        } else if stop >= FIRST_CONFIG && form(app).shown(stop, 80).is_some() {
            let word = match form(app).config.field(stop - FIRST_CONFIG).kind {
                Kind::Number => "4".to_string(),
                Kind::Secret => format!("secret://of-{}", form(app).label(stop)),
                _ => format!("of-{}", form(app).label(stop)),
            };
            write(app, now, &word);
        }
    }
}

/// The mount that was asked to be sent.
fn sent(effects: &Effects) -> MountToSend {
    match asked(effects).as_slice() {
        [Task::Save(mount)] => mount.clone(),
        other => panic!("{other:?}"),
    }
}

/// What the note at the bottom says, if there is one: of what, what, and whether it failed.
fn noted(app: &App) -> Option<(String, String, bool)> {
    app.note
        .as_ref()
        .map(|note| (note.head.clone(), note.text.clone(), note.failed))
}

/// The status of the mount on the host of a server that can mount.
fn local(state: LocalMountState) -> LocalMountStatus {
    LocalMountStatus {
        supported: true,
        state,
        default_target: "/tmp/x-disk-tui-scratch/host".to_string(),
        target: None,
        configured_via: None,
        effective_via: None,
        read_only: false,
        allow_other: false,
        supported_vias: vec![LocalMountVia::Auto, LocalMountVia::Webdav],
        fuse_ready: false,
        fuse_summary: None,
        fuse_hint: Some("FUSE 不可用".to_string()),
        mounted_at_ms: None,
        last_error: None,
    }
}

/// What the server kept of the quark mount: its cookie blanked, as it says of a secret it
/// keeps (`vfs-semantics.md`, section 7).
fn kept_quark() -> MountConfigSnapshot {
    MountConfigSnapshot {
        mount_path: "/quark".to_string(),
        driver_id: "quark-quark".to_string(),
        driver_kind: DriverKind::Quark,
        proxy_id: Some("corp".to_string()),
        config: json!({
            "kind": "quark",
            "cookie": "",
            "root_fid": "0",
            "referer": null,
            "user_agent": null,
            "heartbeat_interval_secs": null,
        }),
        redacted_secret_fields: vec!["cookie".to_string()],
    }
}

/// The quark mount with its credentials as the drive last said of them.
fn quark(state: CredentialState, reason: &str) -> MountInfo {
    let mut quark = mount("/quark", Some(state));
    quark.driver_kind = DriverKind::Quark;
    if let Some(credential) = quark.credential.as_mut() {
        credential.reason = (!reason.is_empty()).then(|| reason.to_string());
    }
    quark
}

/// What the server says of a mount's credentials.
fn told_of(path: &str, state: CredentialState, reason: &str) -> Message {
    Message::Credential(CredentialEvent {
        mount_path: path.to_string(),
        credential: Some(CredentialStatus {
            state,
            reason: (!reason.is_empty()).then(|| reason.to_string()),
            expires_at_ms: None,
        }),
    })
}

/// The mount that is picked is opened, new credentials are written into its cookie and
/// saved, and the server says it saved them. What the drive says of them comes after.
fn save_new_credentials(app: &mut App, now: Instant) {
    let [config] = numbers(pressed(app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: config,
            result: Ok(Outcome::Config(kept_quark())),
        },
        now,
    );
    focus_on(app, now, "cookie");
    write(app, now, "SENTINEL-NEW-COOKIE");
    let [save] = numbers(pressed(app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::Saved(mount("/quark", None))),
        },
        now,
    );
}

/// The drives the server lists, as its answer to reading them comes.
fn drives_listed() -> Outcome {
    Outcome::Schemas(builtin_driver_schema_descriptors())
}

/// A new mount is written as the drive's schema asks for it, and sent as it was written.
#[test]
fn a_new_mount_is_sent_as_it_was_written() {
    let mut app = on_mounts();
    let now = Instant::now();
    // `a` opens the drives to pick from. They are read: nothing is asked.
    assert!(pressed(&mut app, now, KeyCode::Char('a')).tasks.is_empty());
    assert!(form(&app).kind.is_none());

    // Down to the drive of a local directory, and Enter: its form.
    let at = drive(&app, DriverKind::Local);
    for _ in 0..at {
        pressed(&mut app, now, KeyCode::Down);
    }
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(form(&app).kind, Some(at));
    // The path starts at the root, and grows after the slash.
    assert_eq!((form(&app).path.value(), form(&app).focus), ("/", PATH));
    // A drive that takes no proxy has no field for one.
    assert!(form(&app).proxy.is_none());

    write(&mut app, now, "docs");
    pressed(&mut app, now, KeyCode::Tab);
    assert_eq!(form(&app).focus, DRIVER_ID);
    // What is written around a name is not part of it.
    write(&mut app, now, " my-docs ");
    pressed(&mut app, now, KeyCode::Tab);
    assert_eq!(form(&app).focus, FIRST_CONFIG);
    // The first property of the drive is a flag: Space sets it.
    pressed(&mut app, now, KeyCode::Char(' '));
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "/tmp/x-disk-tui-scratch/demo1");
    // Round the form, the keys are back where they started.
    pressed(&mut app, now, KeyCode::Tab);
    assert_eq!(form(&app).focus, PATH);

    // Enter sends it, with the kind of the drive spelled as the server reads it.
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        asked(&effects),
        [Task::Save(MountToSend {
            mount_path: "/docs".to_string(),
            driver_id: Some("my-docs".to_string()),
            proxy_id: None,
            config: json!({
                "readonly": true,
                "root_dir": "/tmp/x-disk-tui-scratch/demo1",
                "kind": "local",
            })
            .as_object()
            .expect("an object")
            .clone(),
            exists: false,
        })]
    );
    assert_eq!(
        app.working
            .as_ref()
            .map(|(lane, said)| (*lane, said.as_str())),
        Some((Lane::Save, "保存挂载…"))
    );
    // The form stays while it is on its way, and nothing is sent twice.
    assert!(matches!(app.overlay, Overlay::Mount(_)));
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());

    // The server says it is there: the form closes, the page is read again, and it is said.
    let [save] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::Saved(mount("/docs", None))),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(app.working.is_none());
    assert_eq!(asked(&effects), [Task::Mounts]);
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已挂载 /docs")
    );
}

/// Until the server's drives are read, a new mount waits for them: they are asked for, once.
#[test]
fn a_new_mount_waits_for_the_drives_to_be_read() {
    let mut app = on_mounts();
    let now = Instant::now();
    app.schemas.clear();
    app.schemas_read = false;
    let effects = pressed(&mut app, now, KeyCode::Char('a'));
    assert_eq!(asked(&effects), [Task::Schemas]);
    // There is nothing to pick from yet: Enter does nothing.
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert!(form(&app).kind.is_none());
    let [schemas] = numbers(effects);
    app.update(
        Message::Done {
            id: schemas,
            result: Ok(drives_listed()),
        },
        now,
    );
    // Then the drives are there to be picked from, and are not asked for again.
    assert_eq!(app.schemas.len(), 6);
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(form(&app).kind, Some(0));
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(
        asked(&pressed(&mut app, now, KeyCode::Char('r'))),
        [Task::Mounts]
    );
}

/// What is written is checked before anything is sent: the path, then the drive's fields.
#[test]
fn what_was_written_wrong_is_said_before_anything_is_sent() {
    let mut app = on_mounts();
    let now = Instant::now();
    new_mount(&mut app, now, DriverKind::Local);
    const NO_PATH: &str = "挂载路径要以 / 开头，不以 / 结尾，中间不含 //、. 或 ..";
    for path in ["docs", "/docs/", "/a//b", "/a/./b", "/a/../b", "/.", ""] {
        held(&mut app, now, KeyCode::Char('u'));
        write(&mut app, now, path);
        assert!(
            pressed(&mut app, now, KeyCode::Enter).tasks.is_empty(),
            "{path:?}"
        );
        assert_eq!(form(&app).wrong.as_deref(), Some(NO_PATH), "{path:?}");
    }
    // The root is a path: what is wrong then is the drive's.
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "/");
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(form(&app).wrong.as_deref(), Some("root_dir 还没有填"));
    // What was said stays while the keys move; writing clears it, to have it said again only
    // if it is still wrong.
    focus_on(&mut app, now, "root_dir");
    assert_eq!(form(&app).wrong.as_deref(), Some("root_dir 还没有填"));
    write(&mut app, now, "/tmp/x-disk-tui-scratch/demo1");
    assert!(form(&app).wrong.is_none());
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(sent(&effects).mount_path, "/");
    // The form is left while the mount is on its way: when the server has it, that is said.
    let [save] = numbers(effects);
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);
    app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::Saved(mount("/", None))),
        },
        now,
    );
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已挂载 /")
    );

    // A number that is not one is said where it is written.
    new_mount(&mut app, now, DriverKind::Baidu);
    fill(&mut app, now, "pan");
    focus_on(&mut app, now, "chunk_size_bytes");
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "many");
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        form(&app).wrong.as_deref(),
        Some("chunk_size_bytes 不是一个数字：many")
    );
    assert!(app.working.is_none());
}

/// Every drive the server lists is a form whose mount is sent as the server reads a mount:
/// the kind is spelled its way, and each of the drive's properties is in what is sent.
#[test]
fn what_every_drive_asks_for_is_sent_as_the_server_reads_it() {
    let now = Instant::now();
    for schema in builtin_driver_schema_descriptors() {
        let mut app = on_mounts();
        new_mount(&mut app, now, schema.kind);
        fill(&mut app, now, &format!("/of-{}", tag(schema.kind)));
        let mount = sent(&pressed(&mut app, now, KeyCode::Enter));
        assert!(!mount.exists, "{:?}", schema.kind);
        // The body of the request, as the client sends it.
        let body = json!({
            "mount_path": mount.mount_path,
            "driver_id": mount.driver_id,
            "proxy_id": mount.proxy_id,
            "config": mount.config,
        });
        let request: CreateMountRequest =
            serde_json::from_value(body).unwrap_or_else(|err| panic!("{:?}: {err}", schema.kind));
        assert_eq!(request.config.kind(), schema.kind);
        let sent = request.config.to_unredacted_json();
        let properties = schema.config_schema["properties"]
            .as_object()
            .expect("a drive's schema has properties");
        for name in properties.keys() {
            assert!(sent.get(name).is_some(), "{:?}.{name}", schema.kind);
        }
        // A drive that can go through a proxy has the field for one.
        assert_eq!(
            form(&app).proxy.is_some(),
            schema.supports_proxy,
            "{:?}",
            schema.kind
        );
    }
}

/// The kind of a drive is spelled in a configuration as the server spells it, which is not
/// always its name here in lowercase.
#[test]
fn the_kind_of_a_drive_is_spelled_as_the_server_spells_it() {
    assert_eq!(tag(DriverKind::GDrive), "g_drive");
    for kind in [
        DriverKind::Memory,
        DriverKind::Local,
        DriverKind::S3,
        DriverKind::GDrive,
        DriverKind::Baidu,
        DriverKind::Quark,
        DriverKind::Wasm,
    ] {
        assert_eq!(
            serde_json::to_value(kind).ok(),
            Some(json!(tag(kind))),
            "{kind:?}"
        );
    }
}

/// A mount that is there is sent back with the secret the server keeps left empty: the
/// server keeps what it has of it.
#[test]
fn a_mount_that_is_there_is_sent_with_its_secret_left_as_it_was() {
    let mut app = on_mounts();
    let now = Instant::now();
    app.mounts = vec![quark(CredentialState::Valid, "")];
    // Enter on the mount: what the server kept of it is read first.
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::Config("/quark".to_string())]);
    assert_eq!(
        app.working
            .as_ref()
            .map(|(lane, said)| (*lane, said.as_str())),
        Some((Lane::Config, "读取挂载配置…"))
    );
    let [config] = numbers(effects);
    app.update(
        Message::Done {
            id: config,
            result: Ok(Outcome::Config(kept_quark())),
        },
        now,
    );
    assert!(app.working.is_none());
    // The mount keeps its path: the keys start at the name of its drive.
    assert_eq!(form(&app).focus, DRIVER_ID);
    assert!(!form(&app).stops().contains(&PATH));
    assert_eq!(form(&app).path.value(), "/quark");
    assert_eq!(form(&app).driver_id.value(), "quark-quark");
    assert_eq!(
        form(&app).proxy.as_ref().map(|proxy| proxy.value()),
        Some("corp")
    );
    // The cookie is the server's: the field says so, and is empty.
    assert!(form(&app).config.field(field_of(&app, "cookie")).kept);
    assert_eq!(written_in(&app, "cookie").as_deref(), Some(""));

    // Something else is changed, and sent with the rest as it was.
    focus_on(&mut app, now, "root_fid");
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "123");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    let mut config = kept_quark().config;
    config["root_fid"] = json!("123");
    assert_eq!(
        asked(&effects),
        [Task::Save(MountToSend {
            mount_path: "/quark".to_string(),
            driver_id: Some("quark-quark".to_string()),
            proxy_id: Some("corp".to_string()),
            config: config.as_object().expect("an object").clone(),
            exists: true,
        })]
    );
    // Saved: it is an update, and no drive is waited for.
    let [save] = numbers(effects);
    app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::Saved(mount("/quark", None))),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已更新挂载 /quark")
    );
    assert!(app.authorizing.is_none());

    // Opened again and left with Esc: nothing is sent.
    let [config] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: config,
            result: Ok(Outcome::Config(kept_quark())),
        },
        now,
    );
    assert!(matches!(app.overlay, Overlay::Mount(_)));
    let effects = pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(effects.tasks.is_empty());
}

/// A mount whose drive refused its credentials is opened to be authorized again, the keys
/// starting at them. What is saved is new credentials, and whether the drive takes them is
/// the drive's to say: the console waits for it to say, and says when it does not.
#[test]
fn new_credentials_wait_for_the_drive_to_say_whether_it_takes_them() {
    let mut app = on_mounts();
    let now = Instant::now();
    app.mounts = vec![quark(CredentialState::Expired, "Cookie 已失效")];
    let [config] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: config,
            result: Ok(Outcome::Config(kept_quark())),
        },
        now,
    );
    // The drive refused what it was given: the form says so, and the keys are at the cookie.
    assert_eq!(
        form(&app)
            .existing
            .as_ref()
            .and_then(|existing| existing.refused.as_deref()),
        Some("Cookie 已失效")
    );
    assert_eq!(form(&app).label(form(&app).focus), "cookie");
    write(&mut app, now, "SENTINEL-NEW-COOKIE");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    let saved = sent(&effects);
    assert!(saved.exists);
    assert_eq!(
        saved.config.get("cookie"),
        Some(&json!("SENTINEL-NEW-COOKIE"))
    );
    let [save] = numbers(effects);
    app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::Saved(mount("/quark", None))),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        noted(&app),
        Some((
            String::new(),
            "已保存 /quark 的新凭据，等网盘的答复".to_string(),
            false
        ))
    );
    assert_eq!(
        app.authorizing
            .as_ref()
            .map(|waiting| waiting.mount_path.as_str()),
        Some("/quark")
    );

    // The server tells of every mount as it is mounted again. That the drive was not asked
    // yet is not the drive's answer.
    app.update(told_of("/quark", CredentialState::Unknown, ""), now);
    assert!(app.authorizing.is_some());

    // The drive takes them.
    app.update(told_of("/quark", CredentialState::Valid, ""), now);
    assert!(app.authorizing.is_none());
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("网盘接受了 /quark 的新凭据")
    );
    // What it says later is not news.
    app.note = None;
    app.update(told_of("/quark", CredentialState::Valid, ""), now);
    assert!(app.note.is_none());

    // The drive refuses again later: the mount is to be authorized again, and what is saved
    // then is waited for as the first was. Still refused: said with the drive's reason.
    app.update(
        told_of("/quark", CredentialState::Expired, "Cookie 又失效了"),
        now,
    );
    save_new_credentials(&mut app, now);
    assert!(app.authorizing.is_some());
    app.update(
        told_of("/quark", CredentialState::Expired, "Cookie 无效"),
        now,
    );
    assert!(app.authorizing.is_none());
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("网盘仍然拒绝 /quark 的凭据：Cookie 无效")
    );
    // The mount is to be authorized again: its form starts at the credentials still.
    let [config] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: config,
            result: Ok(Outcome::Config(kept_quark())),
        },
        now,
    );
    assert_eq!(form(&app).label(form(&app).focus), "cookie");

    // The drive says nothing: after twenty seconds that is said, and where to look.
    save_new_credentials(&mut app, now);
    app.update(Message::Tick, now + Duration::from_secs(19));
    assert!(app.authorizing.is_some());
    app.update(Message::Tick, now + Duration::from_secs(20));
    assert!(app.authorizing.is_none());
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("还没得到网盘的答复，/quark 的状态见挂载列表")
    );
    app.note = None;
    let later = now + Duration::from_secs(21);
    app.update(told_of("/quark", CredentialState::Valid, ""), later);
    assert!(app.note.is_none());

    // Another mount's credentials are not what is waited for.
    app.mounts = vec![
        quark(CredentialState::Expired, "Cookie 已失效"),
        mount("/other", None),
    ];
    save_new_credentials(&mut app, later);
    assert!(app.authorizing.is_some());
    app.update(told_of("/other", CredentialState::Valid, ""), later);
    assert!(app.authorizing.is_some());

    // The credentials are nowhere to be read: not in what is said, nor in the log.
    let said = format!(
        "{}{}{:?}",
        app.note
            .as_ref()
            .map(|note| note.text.clone())
            .unwrap_or_default(),
        app.logs.read().join("\n"),
        app.overlay
    );
    assert!(!said.contains("SENTINEL-NEW-COOKIE"), "{said}");
}

/// What the server refuses stays in the form with what the server said, until it is put
/// right and sent again.
#[test]
fn what_the_server_refuses_stays_in_the_form_to_be_put_right() {
    let mut app = on_mounts();
    let now = Instant::now();
    new_mount(&mut app, now, DriverKind::Local);
    fill(&mut app, now, "docs");
    let [save] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: save,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::CONFLICT,
                code: Some("VFS_EXISTS".to_string()),
                message: "entry already exists: /docs".to_string(),
            })),
        },
        now,
    );
    // The form stays, with what the server said in it.
    assert!(matches!(app.overlay, Overlay::Mount(_)));
    assert!(form(&app)
        .wrong
        .as_deref()
        .is_some_and(|wrong| wrong.contains("entry already exists: /docs")));
    assert_eq!(
        noted(&app).map(|(head, text, failed)| (
            head,
            text.contains("entry already exists: /docs"),
            failed
        )),
        Some(("保存挂载".to_string(), true, true))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
    assert!(app.working.is_none());

    // Put right, and sent again: what was said is gone from the form, and with it.
    focus_on(&mut app, now, "挂载路径");
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "/docs2");
    assert!(form(&app).wrong.is_none());
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(sent(&effects).mount_path, "/docs2");
    assert!(app.note.is_none());

    // Refused again, and the form left with Esc: what was said stays, under a form opened
    // meanwhile.
    let [save] = numbers(effects);
    app.update(
        Message::Done {
            id: save,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::CONFLICT,
                code: Some("VFS_EXISTS".to_string()),
                message: "entry already exists: /docs2".to_string(),
            })),
        },
        now,
    );
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(app.note.is_some());
    new_mount(&mut app, now, DriverKind::Local);
    assert!(app.note.is_some());
    // The next attempt is not said over by what came of the one before.
    fill(&mut app, now, "docs5");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(sent(&effects).mount_path, "/docs5");
    assert!(app.note.is_none());
    // A key of the page clears it too.
    let effects = pressed(&mut app, now, KeyCode::Esc);
    assert!(effects.tasks.is_empty());
}

/// A mount is taken away by `d` and then Enter: `d` alone asks, and anything else leaves it.
#[test]
fn a_mount_is_taken_away_only_once_enter_is_pressed_after_d() {
    let mut app = on_mounts();
    let now = Instant::now();
    app.mounts = vec![mount("/a", None), mount("/b", None)];
    // `d` asks; nothing is asked of the server until Enter.
    assert!(pressed(&mut app, now, KeyCode::Char('d')).tasks.is_empty());
    assert_eq!(
        app.overlay,
        Overlay::Deleting(Deleting::Mount("/a".to_string()))
    );
    for code in [
        KeyCode::Char('d'),
        KeyCode::Char('x'),
        KeyCode::Down,
        KeyCode::Tab,
    ] {
        pressed(&mut app, now, code);
        assert_eq!(
            app.overlay,
            Overlay::Deleting(Deleting::Mount("/a".to_string()))
        );
    }
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);

    // Another mount picked: that is the one asked about, and Enter takes it away.
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(
        app.overlay,
        Overlay::Deleting(Deleting::Mount("/b".to_string()))
    );
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::DeleteMount("/b".to_string())]);
    assert_eq!(app.overlay, Overlay::Nothing);
    let [gone] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: gone,
            result: Ok(Outcome::Deleted("/b".to_string())),
        },
        now,
    );
    assert_eq!(asked(&effects), [Task::Mounts]);
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已删除挂载 /b")
    );

    // The server does not take it: said, and it stays said until Esc.
    app.mounts = vec![mount("/a", None)];
    app.update(Message::Redraw, now);
    pressed(&mut app, now, KeyCode::Char('d'));
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: gone,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::NOT_FOUND,
                code: Some("VFS_NOT_FOUND".to_string()),
                message: "entry not found: /a".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app).map(|(head, text, failed)| (
            head,
            text.contains("entry not found: /a"),
            failed
        )),
        Some(("删除挂载".to_string(), true, true))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
    pressed(&mut app, now, KeyCode::Esc);
    assert!(app.note.is_none());

    // With no mount there is nothing to ask about.
    app.mounts.clear();
    app.update(Message::Redraw, now);
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(app.overlay, Overlay::Nothing);
}

/// A credential can be a reference to a secret the server keeps: the secrets are offered by
/// their keys, and Enter fills the reference in.
#[test]
fn a_secret_of_the_server_s_is_referred_to_by_its_key() {
    let mut app = on_mounts();
    let now = Instant::now();
    new_mount(&mut app, now, DriverKind::S3);
    write(&mut app, now, "r2");
    focus_on(&mut app, now, "secret_access_key");
    let pick = control(KeyCode::Char('y'));
    // Without a database the server keeps no secrets: that is said, and nothing is asked.
    app.health = None;
    let effects = app.update(Message::Key(pick), now);
    assert!(effects.tasks.is_empty() && app.picking.is_none());
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("服务端没有配置数据库，没有密钥可引用")
    );

    // With one, the keys are read, and offered over the form.
    app.health = Some(HealthResponse {
        status: "ok".to_string(),
        version: "0.1.0".to_string(),
        mount_count: 0,
        database_kind: Some(DatabaseKind::Sqlite),
    });
    let effects = app.update(Message::Key(pick), now);
    assert_eq!(asked(&effects), [Task::Secrets]);
    assert_eq!(
        app.picking,
        Some(Picking {
            stop: form(&app).focus,
            picked: 0,
        })
    );
    // Until they are read there is nothing to pick: Enter picks nothing, and it stays open.
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert!(app.picking.is_some());
    let [secrets] = numbers(effects);
    let list = SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets: vec![
            SecretSummary {
                key: "r2-secret".to_string(),
                description: Some("R2 的 Secret Access Key".to_string()),
                updated_at_ms: 0,
            },
            SecretSummary {
                key: "corp-cookie".to_string(),
                description: None,
                updated_at_ms: 1,
            },
        ],
    };
    app.update(
        Message::Done {
            id: secrets,
            result: Ok(Outcome::Secrets(list.clone())),
        },
        now,
    );
    assert!(app.working.is_none());
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(app.picking, None);
    assert_eq!(
        written_in(&app, "secret_access_key").as_deref(),
        Some("secret://corp-cookie")
    );

    // The keys are read once: offered again without asking. Esc leaves the field as it was.
    let effects = app.update(Message::Key(pick), now);
    assert!(effects.tasks.is_empty());
    assert!(app.picking.is_some());
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.picking, None);
    assert_eq!(
        written_in(&app, "secret_access_key").as_deref(),
        Some("secret://corp-cookie")
    );

    // The server keeps none: said, and nothing is offered.
    app.secrets = Some(SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets: Vec::new(),
    });
    let effects = app.update(Message::Key(pick), now);
    assert!(effects.tasks.is_empty() && app.picking.is_none());
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("服务端还没有保存密钥")
    );

    // A field that takes no credential is offered nothing.
    app.secrets = Some(list);
    focus_on(&mut app, now, "bucket");
    let effects = app.update(Message::Key(pick), now);
    assert!(effects.tasks.is_empty() && app.picking.is_none());
}

/// On the overview, Enter on a mount opens it to be changed, once the server's drives and
/// what it kept of the mount are both in, whichever comes first.
#[test]
fn the_overview_opens_the_mount_that_is_picked_to_be_changed() {
    let mut app = ready();
    let now = Instant::now();
    app.schemas.clear();
    app.schemas_read = false;
    app.mounts = vec![mount("/a", None), mount("/b", None)];
    pressed(&mut app, now, KeyCode::Down);
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        asked(&effects),
        [Task::Schemas, Task::Config("/b".to_string())]
    );
    let [schemas, config] = numbers(effects);
    // What was kept of the mount comes first: it waits for the drives the form is made from.
    let effects = app.update(
        Message::Done {
            id: config,
            result: Ok(Outcome::Config(MountConfigSnapshot {
                mount_path: "/b".to_string(),
                driver_id: "b".to_string(),
                driver_kind: DriverKind::Memory,
                proxy_id: None,
                config: json!({"kind": "memory", "readonly": false}),
                redacted_secret_fields: Vec::new(),
            })),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(effects.tasks.is_empty() && app.working.is_none());
    // The drives in: the form is the mount's.
    app.update(
        Message::Done {
            id: schemas,
            result: Ok(drives_listed()),
        },
        now,
    );
    assert_eq!(form(&app).path.value(), "/b");
    assert_eq!(form(&app).driver_id.value(), "b");
    pressed(&mut app, now, KeyCode::Esc);
    // `a` and `d` are of the page of the mounts: here they are nothing.
    let effects = pressed(&mut app, now, KeyCode::Char('a'));
    assert!(effects.tasks.is_empty() && app.overlay == Overlay::Nothing);
    assert_eq!(
        asked(&pressed(&mut app, now, KeyCode::Char('d'))),
        Vec::<Task>::new()
    );
}

/// The mount on the host is asked for from its row on the overview, looked at every second
/// while it mounts, and said to be there; it is stopped the same way.
#[test]
fn the_mount_on_the_host_is_asked_for_and_looked_at_until_it_is_there() {
    let mut app = ready();
    let now = Instant::now();
    app.mounts = vec![mount("/a", None)];
    app.local = Some(local(LocalMountState::Unmounted));
    const TARGET: &str = "/tmp/x-disk-tui-scratch/host";
    // The row of the mount on the host comes after the mounts.
    pressed(&mut app, now, KeyCode::Down);
    assert!(app.host_is_picked());
    pressed(&mut app, now, KeyCode::Enter);
    let Overlay::Host(form) = &app.overlay else {
        panic!(
            "the form of the mount on the host is open: {:?}",
            app.overlay
        );
    };
    assert_eq!((form.target.value(), form.via, form.focus), (TARGET, 0, 0));
    // Tab goes to the way, and Space takes the next one; then whether it is read-only.
    pressed(&mut app, now, KeyCode::Tab);
    pressed(&mut app, now, KeyCode::Char(' '));
    pressed(&mut app, now, KeyCode::Tab);
    pressed(&mut app, now, KeyCode::Char(' '));
    let Overlay::Host(form) = &app.overlay else {
        unreachable!("it was just open")
    };
    // A way that is not FUSE does not let other users in: there is no field for it.
    assert_eq!(form.stops(), [0, 1, 2], "{form:?}");
    assert!(form.read_only);

    // Enter asks for it; the form stays until the server has answered.
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        asked(&effects),
        [Task::StartHost(StartLocalMountRequest {
            target: Some(TARGET.to_string()),
            via: Some(LocalMountVia::Webdav),
            read_only: true,
            allow_other: false,
        })]
    );
    assert!(matches!(app.overlay, Overlay::Host(_)));
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    let [start] = numbers(effects);
    let mut mounting = local(LocalMountState::Mounting);
    mounting.target = Some(TARGET.to_string());
    let effects = app.update(
        Message::Done {
            id: start,
            result: Ok(Outcome::HostStarted(mounting.clone())),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(effects.tasks.is_empty());

    // Looked at again a second later, and every second while it is mounting.
    let second = Duration::from_secs(1);
    let just_before = Duration::from_millis(999);
    assert!(app
        .update(Message::Tick, now + just_before)
        .tasks
        .is_empty());
    let effects = app.update(Message::Tick, now + second);
    assert_eq!(asked(&effects), [Task::LocalMount]);
    let [look] = numbers(effects);
    let later = now + second;
    app.update(
        Message::Done {
            id: look,
            result: Ok(Outcome::LocalMount(mounting.clone())),
        },
        later,
    );
    assert!(app
        .update(Message::Tick, later + just_before)
        .tasks
        .is_empty());
    let effects = app.update(Message::Tick, later + second);
    assert_eq!(asked(&effects), [Task::LocalMount]);
    let [look] = numbers(effects);
    let later = later + second;
    let mut mounted = mounting.clone();
    mounted.state = LocalMountState::Mounted;
    mounted.effective_via = Some(LocalMountVia::Webdav);
    app.update(
        Message::Done {
            id: look,
            result: Ok(Outcome::LocalMount(mounted)),
        },
        later,
    );
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已挂载到 /tmp/x-disk-tui-scratch/host")
    );
    // There it is: no more looking.
    assert!(app
        .update(Message::Tick, later + 10 * second)
        .tasks
        .is_empty());

    // Enter on its row asks whether it is meant; Enter again stops it.
    assert_eq!(app.picked, 1);
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(app.overlay, Overlay::StoppingHost);
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(app.overlay, Overlay::StoppingHost);
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(app.update(Message::Redraw, later).tasks.is_empty());
    pressed(&mut app, now, KeyCode::Enter);
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::StopHost]);
    assert_eq!(app.overlay, Overlay::Nothing);
    let [stop] = numbers(effects);
    app.update(
        Message::Done {
            id: stop,
            result: Ok(Outcome::HostStopped(local(LocalMountState::Unmounted))),
        },
        later,
    );
    assert_eq!(
        app.local.as_ref().map(|status| status.state),
        Some(LocalMountState::Unmounted)
    );
    // Not mounted any more: Enter asks for it again, from its form.
    pressed(&mut app, now, KeyCode::Enter);
    assert!(matches!(app.overlay, Overlay::Host(_)));
    pressed(&mut app, now, KeyCode::Esc);

    // It did not stay: read again, said with what went wrong, and it stays said.
    let effects = pressed(&mut app, now, KeyCode::Char('r'));
    let [_, _, look] = numbers(effects);
    let mut failed = local(LocalMountState::Error);
    failed.last_error = Some("mount failed".to_string());
    app.update(
        Message::Done {
            id: look,
            result: Ok(Outcome::LocalMount(failed)),
        },
        later,
    );
    assert_eq!(
        noted(&app),
        Some((
            String::new(),
            "本地挂载出错：mount failed".to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
}

/// A server that cannot mount on its host has no row for it.
#[test]
fn a_mount_on_the_host_the_server_cannot_make_is_not_a_row() {
    let mut app = ready();
    let now = Instant::now();
    app.mounts = vec![mount("/a", None)];
    let mut status = local(LocalMountState::Unmounted);
    status.supported = false;
    app.local = Some(status);
    assert_eq!(app.pickable(), 1);
    // Down goes round to the mount, as the mount on the host is not there to be picked.
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(app.picked, 0);
    assert!(!app.host_is_picked());
}

/// What the server says no to, of the mount on the host, stays in its form.
#[test]
fn what_the_server_refuses_of_the_mount_on_the_host_stays_in_its_form() {
    let mut app = ready();
    let now = Instant::now();
    app.local = Some(local(LocalMountState::Unmounted));
    pressed(&mut app, now, KeyCode::Enter);
    assert!(matches!(app.overlay, Overlay::Host(_)));
    let [start] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: start,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::NOT_IMPLEMENTED,
                code: Some("VFS_UNSUPPORTED".to_string()),
                message:
                    "unsupported operation: host local mount controller is not enabled on this server"
                        .to_string(),
            })),
        },
        now,
    );
    let Overlay::Host(form) = &app.overlay else {
        panic!("the form stays: {:?}", app.overlay);
    };
    assert!(form
        .wrong
        .as_deref()
        .is_some_and(|wrong| wrong.contains("unsupported operation")));
    assert_eq!(
        noted(&app).map(|(head, _, failed)| (head, failed)),
        Some(("挂载到本地目录".to_string(), true))
    );
    assert!(app.working.is_none());
}

/// A mount the server kept nothing of cannot be changed here: that is said, and why.
#[test]
fn a_mount_the_server_kept_nothing_of_is_said_to_be_out_of_reach_here() {
    let mut app = on_mounts();
    let now = Instant::now();
    app.mounts = vec![mount("/boot", None)];
    for (status, code, message, said) in [
        (
            StatusCode::NOT_FOUND,
            "VFS_NOT_FOUND",
            "entry not found: persisted mount config not found: /boot",
            "这个挂载不在服务端的配置里（它多半来自启动参数），在这里改不了",
        ),
        (
            StatusCode::NOT_IMPLEMENTED,
            "VFS_UNSUPPORTED",
            "unsupported operation: mount store is not configured",
            "服务端没有配置数据库，挂载不在这里管理",
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "VFS_INTERNAL",
            "database is locked",
            "database is locked",
        ),
    ] {
        let [config] = numbers(pressed(&mut app, now, KeyCode::Enter));
        let effects = app.update(
            Message::Done {
                id: config,
                result: Err(ClientError::Refused(Refused {
                    status,
                    code: Some(code.to_string()),
                    message: message.to_string(),
                })),
            },
            now,
        );
        assert_eq!(app.overlay, Overlay::Nothing);
        assert_eq!(
            noted(&app).map(|(head, text, failed)| (head, text.contains(said), failed)),
            Some(("读取挂载配置".to_string(), true, true)),
            "{message}"
        );
        assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
        assert!(effects.tasks.is_empty() && app.working.is_none());
        assert!(app.logs.read().join("\n").contains(said));
        pressed(&mut app, now, KeyCode::Esc);
        assert!(app.note.is_none());
    }
}

/// Nothing that says what is asked of the server says what was written into it.
#[test]
fn what_is_asked_of_the_server_never_says_what_was_written_into_it() {
    let mount = MountToSend {
        mount_path: "/quark".to_string(),
        driver_id: None,
        proxy_id: None,
        config: json!({
            "kind": "quark",
            "cookie": "SENTINEL-COOKIE",
            "root_fid": "0",
        })
        .as_object()
        .expect("an object")
        .clone(),
        exists: true,
    };
    let mut effects = Effects::default();
    effects.tasks.push((7, Task::Save(mount)));
    let said = format!("{effects:?}");
    assert!(said.contains("[REDACTED]"), "{said}");
    assert!(!said.contains("SENTINEL-COOKIE"), "{said}");

    // Nor does the form it was written in.
    let mut app = on_mounts();
    let now = Instant::now();
    new_mount(&mut app, now, DriverKind::Quark);
    focus_on(&mut app, now, "cookie");
    write(&mut app, now, "SENTINEL-COOKIE");
    let said = format!("{:?}", app.overlay);
    assert!(said.contains("[REDACTED]"), "{said}");
    assert!(!said.contains("SENTINEL-COOKIE"), "{said}");
}

/// The pick moves over the mounts and round the ends, and opens what it is on; a row that is
/// no longer there is not picked.
#[test]
fn the_pick_moves_over_the_mounts_and_opens_what_it_is_on() {
    let mut app = on_mounts();
    let now = Instant::now();
    // The ones to see to first come first: by path where all are alike.
    app.mounts = vec![mount("/b", None), mount("/a", None)];
    let listed = |app: &App| {
        app.mounts_to_see_to()
            .iter()
            .map(|mount| mount.mount_path.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&app), ["/a".to_string(), "/b".to_string()]);
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(
        app.picked_mount().map(|mount| mount.mount_path),
        Some("/b".to_string())
    );
    // Round the ends, both ways.
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(app.picked, 0);
    pressed(&mut app, now, KeyCode::Up);
    assert_eq!(app.picked, 1);
    pressed(&mut app, now, KeyCode::Char('j'));
    assert_eq!(app.picked, 0);
    pressed(&mut app, now, KeyCode::Char('k'));
    assert_eq!(app.picked, 1);
    assert_eq!(
        asked(&pressed(&mut app, now, KeyCode::Enter)),
        [Task::Config("/b".to_string())]
    );

    // On another page no mount is picked.
    app.tab = Tab::Logs;
    assert!(app.picked_mount().is_none());
    app.tab = Tab::Mounts;

    // Fewer mounts than before: the pick stays on one that is there.
    app.mounts = vec![mount("/a", None)];
    app.update(Message::Redraw, now);
    assert_eq!(app.picked, 0);
}

// What the pages of the secrets and the proxies do from here on: a secret is written and
// sent, and what became of each mount that takes a credential from it is told; a proxy is
// written and sent, keeping the password it has; one of either is taken away.

/// A secret as the server lists it, changed at the epoch of these tests.
fn secret(key: &str, description: Option<&str>) -> SecretSummary {
    SecretSummary {
        key: key.to_string(),
        description: description.map(str::to_string),
        updated_at_ms: 1_700_000_000_000,
    }
}

/// A proxy as the server lists it.
fn proxy(id: &str, has_password: bool) -> ProxySummary {
    proxy_named(id, &format!("{id} 出口"), has_password)
}

/// A proxy as the server lists it, by the name it goes by.
fn proxy_named(id: &str, name: &str, has_password: bool) -> ProxySummary {
    ProxySummary {
        id: id.to_string(),
        name: name.to_string(),
        protocol: ProxyProtocol::Socks5,
        host: "127.0.0.1".to_string(),
        port: 1080,
        username: Some("sentinel-user".to_string()),
        has_password,
        no_proxy: Some("localhost,127.0.0.1".to_string()),
        description: Some("公司出口".to_string()),
        endpoint: "socks5://127.0.0.1:1080".to_string(),
        updated_at_ms: 1_700_000_000_000,
    }
}

/// What the secrets the server keeps are listed as.
fn secrets(secrets: Vec<SecretSummary>) -> Outcome {
    Outcome::Secrets(SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets,
    })
}

/// What the proxies the server keeps are listed as.
fn proxies(proxies: Vec<ProxySummary>) -> Outcome {
    Outcome::Proxies(ProxyListResponse {
        database_kind: DatabaseKind::Sqlite,
        proxies,
    })
}

/// What the server says of itself, with the database it keeps secrets and proxies in, or
/// with none.
fn said_of(kind: Option<DatabaseKind>) -> Outcome {
    Outcome::Health(HealthResponse {
        status: "ok".to_string(),
        version: "0.1.0".to_string(),
        mount_count: 0,
        database_kind: kind,
    })
}

/// The console on its page of the secrets, with the server's secrets read and the server
/// known to keep them.
fn on_secrets(listed: Vec<SecretSummary>) -> App {
    let mut app = ready();
    app.tab = Tab::Secrets;
    app.health = Some(HealthResponse {
        status: "ok".to_string(),
        version: "0.1.0".to_string(),
        mount_count: 0,
        database_kind: Some(DatabaseKind::Sqlite),
    });
    app.secrets = Some(SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets: listed,
    });
    app
}

/// The console on its page of the proxies, with the server's proxies read.
fn on_proxies(listed: Vec<ProxySummary>) -> App {
    let mut app = on_secrets(Vec::new());
    app.tab = Tab::Proxies;
    app.proxies = Some(ProxyListResponse {
        database_kind: DatabaseKind::Sqlite,
        proxies: listed,
    });
    app
}

/// The form of the secret or the proxy that is open.
fn kept(app: &App) -> &KeptForm {
    match &app.overlay {
        Overlay::Kept(form) => form,
        _ => panic!("a secret or a proxy is being written: {:?}", app.overlay),
    }
}

/// Moves the keys to the field called `label` of the form that is open, with Tab.
fn kept_on(app: &mut App, now: Instant, label: &str) {
    for _ in 0..64 {
        if kept(app).label(kept(app).focus) == label {
            return;
        }
        pressed(app, now, KeyCode::Tab);
    }
    panic!("{label} is a field of the form");
}

/// The secret or the proxy that was asked to be sent.
fn kept_saving(effects: &Effects) -> Task {
    match asked(effects).as_slice() {
        [task] => task.clone(),
        other => panic!("{other:?}"),
    }
}

/// A new secret is written with its value masked, and sent whole. The form stays while it
/// is on its way, and nothing is sent twice. What became of each mount that takes a
/// credential from it is told, a line for each, and written down.
#[test]
fn a_new_secret_is_sent_whole_and_what_became_of_the_mounts_is_told() {
    let mut app = on_secrets(vec![secret("r2-key", Some("R2 的密钥"))]);
    let now = Instant::now();
    // A new one starts at its key.
    assert!(pressed(&mut app, now, KeyCode::Char('a')).tasks.is_empty());
    assert_eq!(kept(&app).focus, 0);
    write(&mut app, now, "quark-cookie");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, " SENTINEL-SECRET-VALUE ");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "夸克的 Cookie");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    let Task::SaveSecret(sent) = kept_saving(&effects) else {
        panic!("{:?}", asked(&effects));
    };
    assert_eq!(sent.key, "quark-cookie");
    // The value is what was written, spaces at its ends and all.
    assert_eq!(sent.value, " SENTINEL-SECRET-VALUE ");
    assert_eq!(sent.description.as_deref(), Some("夸克的 Cookie"));

    // On its way: the form stays, and Enter sends nothing twice.
    assert!(kept(&app).is_of(Kept::Secret, "quark-cookie"));
    assert_eq!(
        app.working.as_ref().map(|(_, said)| said.as_str()),
        Some("保存密钥…")
    );
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    // The value is nowhere to be read: not in what is said, nor in the log, nor in what is
    // asked of the server as it is written down.
    let said = format!(
        "{}{:?}{:?}",
        app.logs.read().join("\n"),
        effects,
        asked(&effects)
    );
    assert!(!said.contains("SENTINEL-SECRET-VALUE"), "{said}");

    // Saved: what became of each mount is told, a line for each, and written down.
    let [save] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::SecretSaved(PutSecretResponse {
                secret: secret("quark-cookie", Some("夸克的 Cookie")),
                mounts: vec![
                    SecretMountUpdate {
                        mount_path: "/quark".to_string(),
                        rebuilt: true,
                        reason: None,
                    },
                    SecretMountUpdate {
                        mount_path: "/quark-b".to_string(),
                        rebuilt: false,
                        reason: Some("drive is busy".to_string()),
                    },
                    SecretMountUpdate {
                        mount_path: "/quark-c".to_string(),
                        rebuilt: true,
                        reason: Some("could not check".to_string()),
                    },
                ],
            })),
        },
        now,
    );
    let lines = [
        "/quark 已以新值重建",
        "/quark-b 保留原值：drive is busy",
        "/quark-c 已以新值重建，但新值没能核对：could not check",
    ];
    assert_eq!(
        app.overlay,
        Overlay::Told {
            title: "已保存密钥 quark-cookie".to_string(),
            lines: lines.iter().map(|line| line.to_string()).collect(),
        }
    );
    let log = app.logs.read().join("\n");
    for line in lines {
        assert!(log.contains(&format!("密钥 quark-cookie：{line}")), "{log}");
    }
    assert!(!log.contains("SENTINEL-SECRET-VALUE"), "{log}");
    assert_eq!(
        noted(&app),
        Some((String::new(), "已保存密钥 quark-cookie".to_string(), false))
    );
    // The list is read again, and when it was read is kept.
    assert_eq!(asked(&effects), [Task::Secrets]);
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(secrets(vec![secret("quark-cookie", None)])),
        },
        now,
    );
    assert!(app.secrets_read_at_ms > 1_700_000_000_000);
    // Read, and closed: Enter or Esc.
    pressed(&mut app, now, KeyCode::Char('x'));
    assert!(matches!(app.overlay, Overlay::Told { .. }));
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(app.overlay, Overlay::Nothing);
}

/// A secret that is there is written again, for the server never says what its value is: its
/// key is kept, its description is there to be changed, and the value is written anew.
#[test]
fn a_secret_that_is_there_is_written_again_with_its_value() {
    let mut app = on_secrets(vec![secret("r2-key", Some("R2 的密钥"))]);
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Enter);
    // One that is there keeps its key: the keys start at the value.
    assert_eq!(kept(&app).stops(), [1, 2]);
    assert_eq!(kept(&app).focus, 1);
    // The value is empty, and Enter says so before anything is sent.
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert!(effects.tasks.is_empty());
    assert_eq!(kept(&app).wrong.as_deref(), Some("值 还没有填"));

    write(&mut app, now, "SENTINEL-REPLACED");
    pressed(&mut app, now, KeyCode::Tab);
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "换过的");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    let Task::SaveSecret(sent) = kept_saving(&effects) else {
        panic!("{:?}", asked(&effects));
    };
    assert_eq!(
        (
            sent.key.as_str(),
            sent.value.as_str(),
            sent.description.as_deref()
        ),
        ("r2-key", "SENTINEL-REPLACED", Some("换过的"))
    );

    // Saved, with no mount taking a credential from it: the form closes, and that is all.
    let [save] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::SecretSaved(PutSecretResponse {
                secret: secret("r2-key", Some("换过的")),
                mounts: Vec::new(),
            })),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已保存密钥 r2-key")
    );
    assert_eq!(asked(&effects), [Task::Secrets]);
}

/// What is written is checked before anything is sent: a key the server would not take, and
/// a field that cannot be left empty, each named as it is on the screen.
#[test]
fn what_is_written_of_a_secret_wrong_is_said_before_anything_is_sent() {
    let mut app = on_secrets(Vec::new());
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('a'));
    // Nothing written: the key has to be, and the value after it.
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(kept(&app).wrong.as_deref(), Some("键 还没有填"));
    write(&mut app, now, "a/b");
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(kept(&app).wrong.as_deref(), Some("键里不能有 / 或 \\"));
    // Put right: what was said is gone, and the value is asked for.
    held(&mut app, now, KeyCode::Char('u'));
    assert!(kept(&app).wrong.is_none());
    write(&mut app, now, "ab");
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(kept(&app).wrong.as_deref(), Some("值 还没有填"));
    // Nothing is on its way, and nothing failed.
    assert!(app.working.is_none());
    assert!(!app.logs.read().iter().any(|line| line.contains("失败")));
}

/// What came of a secret is told over the page unless something else was opened meanwhile:
/// then the log has it, and the form opened is left as it is.
#[test]
fn what_became_of_a_secret_is_told_unless_something_else_is_open() {
    let mut app = on_secrets(Vec::new());
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('a'));
    write(&mut app, now, "k");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "SENTINEL-ONE");
    let [save] = numbers(pressed(&mut app, now, KeyCode::Enter));

    // Left with Esc, and another opened meanwhile.
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('a'));
    write(&mut app, now, "other");
    app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::SecretSaved(PutSecretResponse {
                secret: secret("k", None),
                mounts: vec![SecretMountUpdate {
                    mount_path: "/quark".to_string(),
                    rebuilt: true,
                    reason: None,
                }],
            })),
        },
        now,
    );
    // The other form is left as it is, with what was written in it.
    assert!(kept(&app).is_of(Kept::Secret, "other"));
    assert_eq!(kept(&app).written(0).as_deref(), Some("other"));
    assert!(app
        .logs
        .read()
        .contains(&"密钥 k：/quark 已以新值重建".to_string()));
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已保存密钥 k")
    );
}

/// What the server refuses of a secret is said in the form it was sent from, which stays
/// with what was written; a form of another, opened meanwhile, is left alone.
#[test]
fn what_the_server_refuses_of_a_secret_stays_in_the_form_that_sent_it() {
    let mut app = on_secrets(Vec::new());
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('a'));
    write(&mut app, now, "one");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "SENTINEL-ONE");
    let [first] = numbers(pressed(&mut app, now, KeyCode::Enter));

    // Left with Esc, and another opened before the answer comes.
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('a'));
    write(&mut app, now, "two");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "SENTINEL-TWO");
    let refused = || {
        Err(ClientError::Refused(Refused {
            status: StatusCode::BAD_REQUEST,
            code: Some("VFS_INVALID_ARGUMENT".to_string()),
            message: "secret value rejected".to_string(),
        }))
    };
    app.update(
        Message::Done {
            id: first,
            result: refused(),
        },
        now,
    );
    let said = "server returned HTTP 400 Bad Request [VFS_INVALID_ARGUMENT]: secret value rejected";
    // Said under the page, and in no form: the one that is open is of another secret.
    assert!(kept(&app).is_of(Kept::Secret, "two"));
    assert!(kept(&app).wrong.is_none());
    assert_eq!(
        noted(&app),
        Some(("保存密钥".to_string(), said.to_string(), true))
    );

    // The second is refused too: in its form, which stays with what was written.
    let [second] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: second,
            result: refused(),
        },
        now,
    );
    assert_eq!(kept(&app).wrong.as_deref(), Some(said));
    assert_eq!(kept(&app).written(1).as_deref(), Some("SENTINEL-TWO"));
    // Put right, and sent again: what was said is gone from the form, and with it.
    write(&mut app, now, "!");
    assert!(kept(&app).wrong.is_none());
    let Task::SaveSecret(sent) = kept_saving(&pressed(&mut app, now, KeyCode::Enter)) else {
        panic!("it is sent again");
    };
    assert_eq!(sent.value, "SENTINEL-TWO!");
    assert!(app.note.is_none());
}

/// The gateway turning a save away is about the token: nothing of what was written is kept.
#[test]
fn a_token_refused_while_a_secret_is_saved_leaves_nothing_of_it() {
    let mut app = on_secrets(Vec::new());
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('a'));
    write(&mut app, now, "k");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "SENTINEL-VALUE");
    let [save] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: save,
            result: Err(refused_token()),
        },
        now,
    );
    assert_eq!(app.screen, Screen::Connect);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert!(app.working.is_none());
    let said = format!("{:?}{}", app.overlay, app.logs.read().join("\n"));
    assert!(!said.contains("SENTINEL-VALUE"), "{said}");
}

/// A secret is taken away by `d` and then Enter. When it is gone the list is read again;
/// when the server says there is none, that stays said until Esc.
#[test]
fn a_secret_is_taken_away_only_once_enter_is_pressed_after_d() {
    let mut app = on_secrets(vec![secret("gone", None), secret("kept", None)]);
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Down);
    assert!(pressed(&mut app, now, KeyCode::Char('d')).tasks.is_empty());
    assert_eq!(
        app.overlay,
        Overlay::Deleting(Deleting::Secret("kept".to_string()))
    );
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);

    pressed(&mut app, now, KeyCode::Char('d'));
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::DeleteSecret("kept".to_string())]);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        app.working.as_ref().map(|(_, said)| said.as_str()),
        Some("删除密钥…")
    );
    let [gone] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: gone,
            result: Ok(Outcome::SecretDeleted("kept".to_string())),
        },
        now,
    );
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已删除密钥 kept")
    );
    assert_eq!(asked(&effects), [Task::Secrets]);
    // The list is read again: one is left, and it is the one picked.
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(secrets(vec![secret("gone", None)])),
        },
        now,
    );
    assert_eq!(app.picked, 0);
    assert_eq!(
        app.picked_secret().map(|secret| secret.key.as_str()),
        Some("gone")
    );

    // The server says there is none: said, and it stays said until Esc.
    pressed(&mut app, now, KeyCode::Char('d'));
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: gone,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::NOT_FOUND,
                code: Some("VFS_NOT_FOUND".to_string()),
                message: "entry not found: secret not found: gone".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            "删除密钥".to_string(),
            "server returned HTTP 404 Not Found [VFS_NOT_FOUND]: entry not found: secret not found: gone"
                .to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
    assert!(app.working.is_none());
}

/// A new proxy is written and sent as it was written, its password too; its protocol is one
/// of the ways there are to speak to it, and its port has to be one.
#[test]
fn a_new_proxy_is_written_and_sent_as_it_was_written() {
    let mut app = on_proxies(Vec::new());
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('a'));
    // A new one is spoken to the common way until another is chosen.
    assert_eq!(kept(&app).protocol(), ProxyProtocol::Http);
    write(&mut app, now, "corp");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "公司出口");
    pressed(&mut app, now, KeyCode::Tab);
    // Round the ways there are.
    for way in [
        ProxyProtocol::Https,
        ProxyProtocol::Socks5,
        ProxyProtocol::Socks5h,
        ProxyProtocol::Http,
        ProxyProtocol::Https,
    ] {
        pressed(&mut app, now, KeyCode::Char(' '));
        assert_eq!(kept(&app).protocol(), way);
    }
    pressed(&mut app, now, KeyCode::Char(' '));
    assert_eq!(kept(&app).protocol(), ProxyProtocol::Socks5);
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "proxy.corp.example");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "abc");
    // A port that is not a number, and one that is not a port: said, and nothing sent.
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(kept(&app).wrong.as_deref(), Some("端口 不是一个数字：abc"));
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "70000");
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(
        kept(&app).wrong.as_deref(),
        Some("端口要在 1 到 65535 之间")
    );
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "1080");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "sentinel-user");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "SENTINEL-PROXY-PASSWORD");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "localhost");
    pressed(&mut app, now, KeyCode::Tab);
    write(&mut app, now, "走公司出口");

    let effects = pressed(&mut app, now, KeyCode::Enter);
    let Task::SaveProxy(sent) = kept_saving(&effects) else {
        panic!("{:?}", asked(&effects));
    };
    assert_eq!(
        sent,
        ProxyToSend {
            id: "corp".to_string(),
            name: "公司出口".to_string(),
            protocol: ProxyProtocol::Socks5,
            host: "proxy.corp.example".to_string(),
            port: 1080,
            username: Some("sentinel-user".to_string()),
            password: Some("SENTINEL-PROXY-PASSWORD".to_string()),
            keep_password: false,
            no_proxy: Some("localhost".to_string()),
            description: Some("走公司出口".to_string()),
        }
    );
    // The form stays while it is on its way, and nothing is sent twice; the password is
    // nowhere to be read.
    assert!(kept(&app).is_of(Kept::Proxy, "corp"));
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    let said = format!(
        "{}{:?}{:?}",
        app.logs.read().join("\n"),
        effects,
        asked(&effects)
    );
    assert!(!said.contains("SENTINEL-PROXY-PASSWORD"), "{said}");

    // Saved: the form closes, and the list is read again.
    let [save] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::ProxySaved(proxy("corp", true))),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已保存代理 corp")
    );
    assert_eq!(asked(&effects), [Task::Proxies]);
}

/// A proxy that is there is changed with the password the server keeps left as it is; one
/// that is written takes its place. Its id stays.
#[test]
fn a_proxy_that_is_there_keeps_its_password_unless_one_is_written() {
    let mut app = on_proxies(vec![proxy("corp", true)]);
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Enter);
    // One that is there keeps its id: the keys start at the name.
    assert_eq!(kept(&app).stops(), (1..9).collect::<Vec<_>>());
    assert!(kept(&app).fields.field(PASSWORD).kept);

    // Only the name is changed: the password the server has stays.
    kept_on(&mut app, now, "名称");
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "别的名字");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    let Task::SaveProxy(sent) = kept_saving(&effects) else {
        panic!("{:?}", asked(&effects));
    };
    assert_eq!(
        sent,
        ProxyToSend {
            id: "corp".to_string(),
            name: "别的名字".to_string(),
            protocol: ProxyProtocol::Socks5,
            host: "127.0.0.1".to_string(),
            port: 1080,
            username: Some("sentinel-user".to_string()),
            password: None,
            keep_password: true,
            no_proxy: Some("localhost,127.0.0.1".to_string()),
            description: Some("公司出口".to_string()),
        }
    );
    let [save] = numbers(effects);
    let changed = || proxy_named("corp", "别的名字", true);
    let effects = app.update(
        Message::Done {
            id: save,
            result: Ok(Outcome::ProxySaved(changed())),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    // The list is read again.
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(proxies(vec![changed()])),
        },
        now,
    );

    // A password written takes the place of the one there is.
    pressed(&mut app, now, KeyCode::Enter);
    kept_on(&mut app, now, "密码");
    write(&mut app, now, "SENTINEL-NEW-PASSWORD");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    let Task::SaveProxy(sent) = kept_saving(&effects) else {
        panic!("{:?}", asked(&effects));
    };
    assert_eq!(
        (sent.password.as_deref(), sent.keep_password),
        (Some("SENTINEL-NEW-PASSWORD"), false)
    );
    // Nothing else of it was touched.
    assert_eq!(sent.name, "别的名字");
    assert_eq!(sent.username.as_deref(), Some("sentinel-user"));
}

/// A proxy a mount goes through is not taken away from under it: which mount it is, the
/// console says. Where it knows of no such mount, the server's words are said.
#[test]
fn a_proxy_a_mount_goes_through_is_not_taken_away() {
    let mut app = on_proxies(vec![proxy("corp", true)]);
    let now = Instant::now();
    let mut quark = mount("/quark", None);
    quark.proxy_id = Some("corp".to_string());
    app.mounts = vec![quark];
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(
        app.overlay,
        Overlay::Deleting(Deleting::Proxy("corp".to_string()))
    );
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    assert_eq!(
        asked(&app.update(Message::Redraw, now)).as_slice(),
        [].as_slice()
    );
    app.update(
        Message::Done {
            id: gone,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::CONFLICT,
                code: Some("VFS_ALREADY_EXISTS".to_string()),
                message: "proxy 'corp' is currently in use by mount '/quark'".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            "删除代理".to_string(),
            "挂载 /quark 正在用这个代理，先把那个挂载的代理改掉".to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
    assert!(app.overlay == Overlay::Nothing && app.working.is_none());

    // A mount the console has not read of: the server's words are said.
    app.mounts.clear();
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('d'));
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: gone,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::CONFLICT,
                code: Some("VFS_ALREADY_EXISTS".to_string()),
                message: "proxy 'corp' is currently in use by mount '/elsewhere'".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app).map(|(head, text, failed)| (head, failed, text.contains(
            "server returned HTTP 409 Conflict [VFS_ALREADY_EXISTS]: proxy 'corp' is currently in use by mount '/elsewhere'"
        ))),
        Some(("删除代理".to_string(), true, true))
    );

    // Gone from under no mount, it is taken away, and the list is read again.
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('d'));
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::DeleteProxy("corp".to_string())]);
    let [gone] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: gone,
            result: Ok(Outcome::ProxyDeleted("corp".to_string())),
        },
        now,
    );
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("已删除代理 corp")
    );
    assert_eq!(asked(&effects), [Task::Proxies]);
}

/// Where the server keeps no secrets and no proxies, the pages ask for nothing and say why,
/// and nothing is written on them. Before the server has said whether it keeps any, it is
/// asked, and the reading follows that.
#[test]
fn where_the_server_keeps_no_secrets_or_proxies_nothing_is_asked_for() {
    let now = Instant::now();
    let mut app = ready();
    // The server has not said yet: it is asked, and the list follows.
    assert_eq!(app.keeps(), None);
    let effects = pressed(&mut app, now, KeyCode::Char('4'));
    assert_eq!(asked(&effects), [Task::Health]);
    let [health] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: health,
            result: Ok(said_of(Some(DatabaseKind::Sqlite))),
        },
        now,
    );
    assert_eq!(app.keeps(), Some(true));
    assert_eq!(asked(&effects), [Task::Secrets]);
    let [reading] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: reading,
            result: Ok(secrets(vec![secret("k", None)])),
        },
        now,
    );
    assert!(effects.tasks.is_empty());
    // Read once: opening the page again reads it again, as `r` does.
    let effects = pressed(&mut app, now, KeyCode::Char('5'));
    assert_eq!(asked(&effects), [Task::Proxies]);
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(proxies(Vec::new())),
        },
        now,
    );

    // A server that keeps none: nothing is asked for, and nothing can be written.
    let mut app = ready();
    let effects = app.update(Message::Key(plain(KeyCode::Char('r'))), now);
    let [health, _, _] = numbers(effects);
    app.update(
        Message::Done {
            id: health,
            result: Ok(said_of(None)),
        },
        now,
    );
    assert_eq!(app.keeps(), Some(false));
    for page in ['4', '5', '4', '5'] {
        assert!(pressed(&mut app, now, KeyCode::Char(page)).tasks.is_empty());
        assert!(pressed(&mut app, now, KeyCode::Char('r')).tasks.is_empty());
    }
    assert!(
        pressed(&mut app, now, KeyCode::Char('a')).tasks.is_empty()
            && app.overlay == Overlay::Nothing
    );
    assert_eq!(
        app.note.as_ref().map(|note| note.text.as_str()),
        Some("服务端没有配置数据库，不保存密钥和代理")
    );
    // Nothing is there to take away, either.
    pressed(&mut app, now, KeyCode::Char('d'));
    assert!(app.overlay == Overlay::Nothing);
}

/// A reading of what the server keeps that fails is said for a while and written down, and
/// `r` asks again; a server that keeps none says so in the words of the console.
#[test]
fn a_reading_of_what_the_server_keeps_that_fails_is_said_for_a_while() {
    let mut app = on_secrets(Vec::new());
    let now = Instant::now();
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Char('r')));
    app.update(
        Message::Done {
            id: reading,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: Some("VFS_IO".to_string()),
                message: "database is locked".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            "读取密钥列表".to_string(),
            "server returned HTTP 500 Internal Server Error [VFS_IO]: database is locked"
                .to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_some()));
    assert!(app
        .logs
        .read()
        .contains(&"失败：读取密钥列表：server returned HTTP 500 Internal Server Error [VFS_IO]: database is locked".to_string()));

    // Asked again, and answered: what was said goes with time, not with the answer.
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Char('r')));
    app.update(
        Message::Done {
            id: reading,
            result: Ok(secrets(vec![secret("k", None)])),
        },
        now,
    );
    assert!(app.note.is_some());
    app.update(Message::Tick, now + FLASH);
    assert!(app.note.is_none());

    // The server has stopped keeping any: said so, and for a while.
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Char('r')));
    app.update(
        Message::Done {
            id: reading,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::NOT_IMPLEMENTED,
                code: Some("VFS_UNSUPPORTED".to_string()),
                message: "secret store is not enabled on this server".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            "读取密钥列表".to_string(),
            "服务端没有配置数据库，不保存密钥和代理".to_string(),
            true
        ))
    );
}

// What the page of the files does from here on: a directory is listed, entered and left,
// and what is listed is filtered; a directory is made, an entry is renamed, copied and taken
// away; and a file is carried up and down, told of as it goes, and stopped.

/// An entry as the server lists it.
fn entry(at: &str, kind: EntryKind, size: u64) -> EntryMeta {
    EntryMeta {
        path: at.to_string(),
        name: at.rsplit('/').next().unwrap_or(at).to_string(),
        kind,
        size,
        etag: None,
        mime_type: None,
        modified_at_ms: Some(1_700_000_000_000),
    }
}

/// What the directory `at` is listed as.
fn listed(at: &str, entries: Vec<EntryMeta>) -> Outcome {
    Outcome::Listed(ListEntriesResponse {
        path: at.to_string(),
        entries,
    })
}

/// The console on its page of the files, in the directory `at`, with what the server lists
/// there.
fn on_files(at: &str, entries: Vec<EntryMeta>) -> App {
    let mut app = ready();
    app.tab = Tab::Files;
    app.at = at.to_string();
    app.entries = Some(Entries::read(entries));
    app
}

/// The names of what the page of the files lists, in the order it lists them.
fn names(app: &App) -> Vec<&str> {
    app.entries_listed()
        .iter()
        .map(|entry| entry.name.as_str())
        .collect()
}

/// The form of one line that is open.
fn line(app: &App) -> &Ask {
    match &app.overlay {
        Overlay::Ask(ask) => ask,
        _ => panic!("a line is being asked for: {:?}", app.overlay),
    }
}

/// The drive answers, as it still is asked to, whether a file is where the form that is open
/// asked to write one.
fn drove(app: &mut App, now: Instant, there: bool) -> Effects {
    let asked = app
        .pending
        .iter()
        .find(|(_, lane)| **lane == Lane::There)
        .map(|(id, _)| *id)
        .expect("the drive was asked whether something is where a file would be written");
    app.update(
        Message::Done {
            id: asked,
            result: Ok(Outcome::There(there)),
        },
        now,
    )
}

/// A transfer as it is asked for from a form, before anything has gone over.
fn going(id: u64, way: Way, host: &str, server: &str, over: bool) -> Transfer {
    Transfer {
        id,
        way,
        host: host.to_string(),
        server: server.to_string(),
        over,
        total: None,
        done: 0,
        how: Stand::Going,
    }
}

/// The page of the files opens on the root and lists it. A directory is entered with Enter
/// and left with Esc or Backspace; `r` has the drive asked again, past what it read before.
/// What the server says of a directory left meanwhile is not taken.
#[test]
fn the_page_of_the_files_lists_a_directory_and_goes_into_it_and_out_of_it() {
    let mut app = ready();
    let now = Instant::now();
    let effects = pressed(&mut app, now, KeyCode::Char('3'));
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );
    assert_eq!(app.tab, Tab::Files);
    assert_eq!(
        app.working.as_ref().map(|(_, said)| said.as_str()),
        Some("读取目录…")
    );
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![
                    entry("/b.txt", EntryKind::File, 2),
                    entry("/A.txt", EntryKind::File, 1),
                    entry("/资料", EntryKind::Directory, 0),
                    entry("/apps", EntryKind::Directory, 0),
                ],
            )),
        },
        now,
    );
    // Directories before files, each by name, the case of a letter not mattering.
    assert_eq!(names(&app), ["apps", "资料", "A.txt", "b.txt"]);
    assert!(app.working.is_none());

    // Into the one that is picked.
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/apps".to_string(),
            refresh: false
        }]
    );
    assert_eq!((app.at.as_str(), app.picked), ("/apps", 0));
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/apps",
                vec![entry("/apps/x", EntryKind::Directory, 0)],
            )),
        },
        now,
    );
    assert_eq!(names(&app), ["x"]);

    // Out of it with Esc; then `r` asks the drive again. The reading asked for on the way
    // out was still out: its answer is to what was asked before, and is dropped.
    let effects = pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );
    let [out] = numbers(effects);
    assert_eq!(app.at, "/");
    let effects = pressed(&mut app, now, KeyCode::Char('r'));
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: true
        }]
    );
    let [again] = numbers(effects);
    app.update(
        Message::Done {
            id: out,
            result: Ok(listed("/", Vec::new())),
        },
        now,
    );
    assert_eq!(app.entries, None);
    app.update(
        Message::Done {
            id: again,
            result: Ok(listed("/", vec![entry("/new", EntryKind::Directory, 0)])),
        },
        now,
    );
    assert_eq!(names(&app), ["new"]);

    // Backspace goes up too. Out of the root there is nowhere to go, and there Esc clears
    // what was said.
    pressed(&mut app, now, KeyCode::Enter);
    let [out] = numbers(pressed(&mut app, now, KeyCode::Backspace));
    assert_eq!(app.at, "/");
    app.update(
        Message::Done {
            id: out,
            result: Ok(listed("/", vec![entry("/new", EntryKind::Directory, 0)])),
        },
        now,
    );
    assert!(pressed(&mut app, now, KeyCode::Backspace).tasks.is_empty());
    assert!(pressed(&mut app, now, KeyCode::Esc).tasks.is_empty());
    assert_eq!(app.at, "/");

    // The page is opened again on the directory it was left on, without asking the drive.
    pressed(&mut app, now, KeyCode::Char('1'));
    assert_eq!(app.tab, Tab::Overview);
    let effects = pressed(&mut app, now, KeyCode::Char('3'));
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );
}

/// What is listed is filtered by a word while it is being written, and stays so once that is
/// done; the pick moves over what is left, and `g` and `G` go to its ends. Esc clears the
/// word before it does anything else. A page takes no filter that is not a list, and a word
/// looked for on one page is not looked for on the next.
#[test]
fn what_is_listed_is_filtered_by_a_word_and_the_pick_stays_in_what_is_left() {
    let mut app = on_files(
        "/",
        vec![
            entry("/归档 2024.zip", EntryKind::File, 1),
            entry("/归档 2025.zip", EntryKind::File, 1),
            entry("/notes.txt", EntryKind::File, 1),
            entry("/照片", EntryKind::Directory, 0),
        ],
    );
    let now = Instant::now();
    // First and last of what is listed.
    pressed(&mut app, now, KeyCode::Char('G'));
    assert_eq!(app.picked, 3);
    assert_eq!(
        app.picked_entry().map(|entry| entry.name.as_str()),
        Some("归档 2025.zip")
    );
    pressed(&mut app, now, KeyCode::Char('g'));
    assert_eq!(app.picked, 0);

    // While the word is being written every key is for it: not `d`, not a page, not `q`.
    pressed(&mut app, now, KeyCode::Char('/'));
    assert_eq!(
        app.filter,
        Some(Filter {
            word: TextField::default(),
            writing: true
        })
    );
    write(&mut app, now, "归档");
    assert_eq!(names(&app), ["归档 2024.zip", "归档 2025.zip"]);
    write(&mut app, now, "dq3");
    assert!(names(&app).is_empty());
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(app.tab, Tab::Files);
    assert!(!app.effects.quit);
    held(&mut app, now, KeyCode::Char('u'));
    assert_eq!(
        app.filter.as_ref().map(|filter| filter.word.value()),
        Some("")
    );
    assert_eq!(names(&app).len(), 4);

    // The case of the word does not matter. Written, the keys are the page's again, and
    // what is listed stays filtered.
    write(&mut app, now, "NOTES");
    assert_eq!(names(&app), ["notes.txt"]);
    pressed(&mut app, now, KeyCode::Enter);
    assert!(app.filter.as_ref().is_some_and(|filter| !filter.writing));
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(
        app.overlay,
        Overlay::Deleting(Deleting::Entry(entry("/notes.txt", EntryKind::File, 1)))
    );
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(names(&app), ["notes.txt"]);

    // Over what is left, and round its ends.
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(app.picked, 0);
    pressed(&mut app, now, KeyCode::Up);
    assert_eq!(app.picked, 0);

    // Esc clears the word first, and then does what it does.
    pressed(&mut app, now, KeyCode::Esc);
    assert!(app.filter.is_none());
    assert_eq!(names(&app).len(), 4);
    assert_eq!(
        app.picked_entry().map(|entry| entry.name.as_str()),
        Some("照片")
    );

    // A word begun and left is no filter; nor is one with nothing in it.
    pressed(&mut app, now, KeyCode::Char('/'));
    pressed(&mut app, now, KeyCode::Esc);
    assert!(app.filter.is_none());
    pressed(&mut app, now, KeyCode::Char('/'));
    pressed(&mut app, now, KeyCode::Enter);
    assert!(app.filter.is_none());

    // With more than one left, `g` and `G` go to the first and the last of them.
    pressed(&mut app, now, KeyCode::Char('/'));
    write(&mut app, now, "归档");
    pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(names(&app), ["归档 2024.zip", "归档 2025.zip"]);
    pressed(&mut app, now, KeyCode::Char('G'));
    assert_eq!(app.picked, 1);
    pressed(&mut app, now, KeyCode::Char('g'));
    assert_eq!(app.picked, 0);
    // The word is written again: `/` has the keys go back to it, and Ctrl+U is the word's
    // then too.
    pressed(&mut app, now, KeyCode::Char('/'));
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "2025");
    assert_eq!(app.tab, Tab::Files);
    // A row that is not there any more is not picked.
    assert_eq!(app.picked, 0);
    assert_eq!(names(&app), ["归档 2025.zip"]);
    // A page's key goes to the word while it is being written.
    pressed(&mut app, now, KeyCode::Char('2'));
    assert_eq!(
        (
            app.tab,
            app.filter.as_ref().map(|filter| filter.word.value())
        ),
        (Tab::Files, Some("20252"))
    );
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "2025");
    pressed(&mut app, now, KeyCode::Enter);

    // Opening another page is not looking for the word there.
    pressed(&mut app, now, KeyCode::Char('2'));
    assert!(app.filter.is_none());
    assert_eq!(app.tab, Tab::Mounts);

    // The other pages that are lists are filtered by what is said of their rows.
    let mut app = on_mounts();
    app.mounts = vec![mount("/quark", None), mount("/baidu", None)];
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('/'));
    write(&mut app, now, "QUARK");
    assert_eq!(
        app.mounts_listed()
            .iter()
            .map(|mount| mount.mount_path.as_str())
            .collect::<Vec<_>>(),
        ["/quark"]
    );
    let mut app = on_secrets(vec![
        secret("quark-cookie", None),
        secret("r2-secret", None),
    ]);
    pressed(&mut app, now, KeyCode::Char('/'));
    // By what it is for, too.
    write(&mut app, now, "R2");
    assert_eq!(
        app.secrets_listed()
            .iter()
            .map(|secret| secret.key.as_str())
            .collect::<Vec<_>>(),
        ["r2-secret"]
    );
    let mut app = on_proxies(vec![proxy("corp", true)]);
    pressed(&mut app, now, KeyCode::Char('/'));
    write(&mut app, now, "出口");
    assert_eq!(
        app.proxies_listed()
            .iter()
            .map(|proxy| proxy.id.as_str())
            .collect::<Vec<_>>(),
        ["corp"]
    );
    write(&mut app, now, "x");
    assert!(app.proxies_listed().is_empty());

    // A page that is not one list takes no word.
    for tab in [Tab::Overview, Tab::Logs] {
        let mut app = ready();
        app.tab = tab;
        pressed(&mut app, now, KeyCode::Char('/'));
        assert!(app.filter.is_none(), "{tab:?}");
    }
}

/// A directory is made in the one that is listed, by the name that was written. What will
/// not do is said before anything is sent; what the server refuses is said in the form, which
/// stays with what was written to be put right and sent again.
#[test]
fn a_directory_is_made_by_the_name_that_was_written() {
    let mut app = on_files("/", vec![entry("/docs", EntryKind::Directory, 0)]);
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('n'));
    assert_eq!(
        app.overlay,
        Overlay::Ask(Ask::new(
            Asking::Directory {
                at: "/".to_string()
            },
            ""
        ))
    );
    assert_eq!(line(&app).called(), "新建目录");
    assert_eq!(line(&app).label(), "名称");
    assert!(line(&app).said(&app.here).starts_with("建在 / 下"));

    // Nothing; the name of something there; a path.
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(line(&app).wrong.as_deref(), Some("名称还没有填"));
    write(&mut app, now, "docs");
    assert!(line(&app).wrong.is_none());
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(line(&app).wrong.as_deref(), Some("这里已经有叫 docs 的了"));
    held(&mut app, now, KeyCode::Char('u'));
    for (written, said) in [
        ("a/b", "名称里不能有 /，也不能是 . 或 .."),
        (".", "名称里不能有 /，也不能是 . 或 .."),
    ] {
        write(&mut app, now, written);
        assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
        assert_eq!(line(&app).wrong.as_deref(), Some(said));
        held(&mut app, now, KeyCode::Char('u'));
    }

    // Sent as it was written. The form stays while it is on its way, and nothing is sent
    // twice.
    write(&mut app, now, "新建 目录");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::Make("/新建 目录".to_string())]);
    assert!(line(&app).sent);
    assert_eq!(
        app.working.as_ref().map(|(_, said)| said.as_str()),
        Some("新建目录…")
    );
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());

    // Closed meanwhile; once the server says it is made, that is said and the directory is
    // listed again.
    pressed(&mut app, now, KeyCode::Esc);
    assert_eq!(app.overlay, Overlay::Nothing);
    let [made] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: made,
            result: Ok(Outcome::Made("/新建 目录".to_string())),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((String::new(), "已建目录 新建 目录".to_string(), false))
    );
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );

    // What the server refuses is said in the form it was sent from, which stays.
    pressed(&mut app, now, KeyCode::Char('n'));
    write(&mut app, now, "elsewhere");
    let [made] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let refused = |status: StatusCode, message: &str| {
        ClientError::Refused(Refused {
            status,
            code: None,
            message: message.to_string(),
        })
    };
    app.update(
        Message::Done {
            id: made,
            result: Err(refused(StatusCode::FORBIDDEN, "root cannot be changed")),
        },
        now,
    );
    assert!(!line(&app).sent);
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("没有权限（挂载根目录不能动，或者存储源只读）")
    );
    assert_eq!(line(&app).text.value(), "elsewhere");
    assert_eq!(
        noted(&app),
        Some((
            "新建目录".to_string(),
            "没有权限（挂载根目录不能动，或者存储源只读）".to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));

    // Put right: nothing is said any more, what failed is not said either, and it is sent
    // again.
    write(&mut app, now, "2");
    assert!(line(&app).wrong.is_none());
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::Make("/elsewhere2".to_string())]);
    assert!(app.note.is_none());

    // A form of another thing, opened since, is left alone by what is said of it.
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('u'));
    let [made] = numbers(effects);
    app.update(
        Message::Done {
            id: made,
            result: Err(refused(
                StatusCode::CONFLICT,
                "entry already exists: /elsewhere2",
            )),
        },
        now,
    );
    assert!(matches!(
        &app.overlay,
        Overlay::Ask(Ask {
            asking: Asking::Upload { .. },
            sent: false,
            wrong: None,
            ..
        })
    ));
    assert_eq!(
        noted(&app),
        Some((
            "新建目录".to_string(),
            "目标已经存在，或者与已有的目录同名".to_string(),
            true
        ))
    );
}

/// An entry is renamed, and copied beside itself, by the name that was written: in the
/// directory it is in, whichever is picked.
#[test]
fn an_entry_is_renamed_and_copied_beside_itself() {
    let mut app = on_files(
        "/docs",
        vec![
            entry("/docs/报告 v1.docx", EntryKind::File, 1),
            entry("/docs/notes.txt", EntryKind::File, 1),
        ],
    );
    let now = Instant::now();
    // Files come by their names as they are spelled, which puts the one in Latin letters
    // first; the report is the second.
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Char('e'));
    assert_eq!(
        app.overlay,
        Overlay::Ask(Ask::new(
            Asking::Rename {
                entry: entry("/docs/报告 v1.docx", EntryKind::File, 1)
            },
            "报告 v1.docx"
        ))
    );
    assert_eq!(line(&app).label(), "新名称");
    // The name it has is no new name; nor is the name of something there.
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(line(&app).wrong.as_deref(), Some("名字还是原来的"));
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "notes.txt");
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("这里已经有叫 notes.txt 的了")
    );

    // Sent: from where it is, to where it is, under the new name.
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "报告 v2.docx");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        asked(&effects),
        [Task::Rename(
            "/docs/报告 v1.docx".to_string(),
            "/docs/报告 v2.docx".to_string()
        )]
    );
    assert_eq!(
        app.working.as_ref().map(|(_, said)| said.as_str()),
        Some("改名…")
    );
    let [renamed] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: renamed,
            result: Ok(Outcome::Renamed("/docs/报告 v2.docx".to_string())),
        },
        now,
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        noted(&app),
        Some((String::new(), "已改名为 报告 v2.docx".to_string(), false))
    );
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/docs".to_string(),
            refresh: false
        }]
    );

    // The directory is listed again: what is picked is said once it is.
    assert!(app.entries.is_none());
    assert!(pressed(&mut app, now, KeyCode::Char('c')).tasks.is_empty());
    assert_eq!(app.overlay, Overlay::Nothing);
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/docs",
                vec![
                    entry("/docs/notes.txt", EntryKind::File, 1),
                    entry("/docs/报告 v2.docx", EntryKind::File, 1),
                ],
            )),
        },
        now,
    );
    // It is what was asked for that is picked, wherever it has come to stand.
    assert_eq!(app.picked, 1);
    assert_eq!(
        app.picked_entry().map(|entry| entry.name.as_str()),
        Some("报告 v2.docx")
    );

    // A copy of the one that is picked, under a name of its own.
    pressed(&mut app, now, KeyCode::Char('c'));
    assert_eq!(
        app.overlay,
        Overlay::Ask(Ask::new(
            Asking::Copy {
                entry: entry("/docs/报告 v2.docx", EntryKind::File, 1)
            },
            "报告 v2 副本.docx"
        ))
    );
    assert_eq!(line(&app).label(), "副本的名称");
    // It is not said yet that there is something of the name that is written.
    assert!(line(&app).wrong.is_none());
    let [copied] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: copied,
            result: Ok(Outcome::Copied("/docs/报告 v2 副本.docx".to_string())),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            String::new(),
            "已复制为 报告 v2 副本.docx".to_string(),
            false
        ))
    );
    assert_eq!(asked(&effects).len(), 1);
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/docs",
                vec![
                    entry("/docs/notes.txt", EntryKind::File, 1),
                    entry("/docs/报告 v2.docx", EntryKind::File, 1),
                    entry("/docs/报告 v2 副本.docx", EntryKind::File, 1),
                ],
            )),
        },
        now,
    );
    // The copy is picked too.
    assert_eq!(
        app.picked_entry().map(|entry| entry.name.as_str()),
        Some("报告 v2 副本.docx")
    );

    // A directory is copied under a name of its own too, and with nothing picked nothing
    // is asked for.
    // A directory is copied under a name of its own too; where that name is taken, it is
    // said.
    app.entries = Some(Entries::read(vec![
        entry("/docs/资料", EntryKind::Directory, 0),
        entry("/docs/资料 副本", EntryKind::Directory, 0),
    ]));
    app.update(Message::Redraw, now);
    pressed(&mut app, now, KeyCode::Char('g'));
    pressed(&mut app, now, KeyCode::Char('c'));
    assert_eq!(line(&app).text.value(), "资料 副本");
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("这里已经有叫 资料 副本 的了")
    );
    pressed(&mut app, now, KeyCode::Esc);
    app.entries = Some(Entries::read(Vec::new()));
    app.update(Message::Redraw, now);
    for code in [KeyCode::Char('e'), KeyCode::Char('c')] {
        pressed(&mut app, now, code);
        assert_eq!(app.overlay, Overlay::Nothing);
    }
}

/// An entry is taken away by `d` and then Enter, a directory with what is in it. Once it is
/// gone the directory is listed again; what the server says no to stays said until Esc.
#[test]
fn an_entry_is_taken_away_only_once_enter_is_pressed_after_d() {
    let mut app = on_files(
        "/",
        vec![
            entry("/gone", EntryKind::Directory, 0),
            entry("/kept.txt", EntryKind::File, 1),
        ],
    );
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(
        app.overlay,
        Overlay::Deleting(Deleting::Entry(entry("/kept.txt", EntryKind::File, 1)))
    );
    assert!(pressed(&mut app, now, KeyCode::Esc).tasks.is_empty());
    assert_eq!(app.overlay, Overlay::Nothing);

    pressed(&mut app, now, KeyCode::Char('g'));
    pressed(&mut app, now, KeyCode::Char('d'));
    let Overlay::Deleting(deleting) = &app.overlay else {
        panic!("{:?}", app.overlay);
    };
    assert_eq!(
        (deleting.called(), deleting.named()),
        ("目录", "/gone".to_string())
    );
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::Remove("/gone".to_string())]);
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(
        app.working.as_ref().map(|(_, said)| said.as_str()),
        Some("删除目录…")
    );
    let [gone] = numbers(effects);
    let effects = app.update(
        Message::Done {
            id: gone,
            result: Ok(Outcome::Removed("/gone".to_string())),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((String::new(), "已删除 gone".to_string(), false))
    );
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );
    assert!(app.deleting.is_none());

    // The gateway says it is not there: in the words of the console, and until Esc.
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed("/", vec![entry("/kept.txt", EntryKind::File, 1)])),
        },
        now,
    );
    pressed(&mut app, now, KeyCode::Char('d'));
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: gone,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::NOT_FOUND,
                code: Some("VFS_NOT_FOUND".to_string()),
                message: "entry not found: /kept.txt".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            "删除".to_string(),
            "路径不存在：它已经不在了，或者那个位置没有挂载".to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
    assert!(app.deleting.is_none());

    // With nothing listed, there is nothing to take away.
    app.entries = Some(Entries::read(Vec::new()));
    app.update(Message::Redraw, now);
    pressed(&mut app, now, KeyCode::Char('d'));
    assert_eq!(app.overlay, Overlay::Nothing);
}

/// A file of this host is carried up into the directory that is listed, from the path as it
/// was written. One goes at a time and the rest wait; how far it is is taken as it goes, and
/// what came of it is said. A file the drive already has is written over only once that is
/// said.
#[test]
fn a_file_is_carried_up_as_it_was_written_and_one_goes_at_a_time() {
    let mut app = on_files("/", vec![entry("/docs", EntryKind::Directory, 0)]);
    let now = Instant::now();
    pressed(&mut app, now, KeyCode::Char('u'));
    assert_eq!(
        app.overlay,
        Overlay::Ask(Ask::new(
            Asking::Upload {
                at: "/".to_string()
            },
            ""
        ))
    );
    assert_eq!(
        (line(&app).called(), line(&app).label()),
        ("上传", "本地文件")
    );
    assert!(line(&app)
        .said("/home/someone")
        .contains("相对路径从 /home/someone 算"));
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(line(&app).wrong.as_deref(), Some("本地文件还没有填"));
    write(&mut app, now, "./");
    assert!(pressed(&mut app, now, KeyCode::Enter).tasks.is_empty());
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("看不出是哪个文件：路径的末尾要是它的名字")
    );

    // The drive is asked first whether a file is where this one would be written, for the
    // listing is what the server read before. The form stays open until it says.
    write(&mut app, now, "a.bin");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(asked(&effects), [Task::There("/a.bin".to_string())]);
    assert!(effects.start.is_none() && line(&app).sent);
    // Nothing there: carried from where it was said, to the directory that is listed. Its
    // number follows those of the first question, the overview's readings and the asking.
    let effects = drove(&mut app, now, false);
    let first = going(5, Way::Up, "./a.bin", "/a.bin", false);
    assert_eq!(effects.start, Some(first.clone()));
    assert!(effects.tasks.is_empty());
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(app.transfers.as_slice(), std::slice::from_ref(&first));
    assert!(app.carrying());

    // A second waits its turn.
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "/elsewhere/b.bin");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert!(effects.start.is_none());
    let effects = drove(&mut app, now, false);
    assert!(effects.start.is_none());
    let second = Transfer {
        id: 7,
        way: Way::Up,
        host: "/elsewhere/b.bin".to_string(),
        server: "/b.bin".to_string(),
        over: false,
        total: None,
        done: 0,
        how: Stand::Waiting,
    };
    assert_eq!(app.transfers, [first, second]);

    // How far it is, as it goes; of a transfer the console does not know, nothing.
    app.update(
        Message::Transfer {
            id: 5,
            told: Told::Moved {
                done: 3 << 20,
                total: Some(10 << 20),
            },
        },
        now,
    );
    assert_eq!(
        (app.transfers[0].done, app.transfers[0].total),
        (3 << 20, Some(10 << 20))
    );
    assert_eq!(app.transfers[0].percent(), Some(30));
    app.update(
        Message::Transfer {
            id: 9,
            told: Told::Moved {
                done: 9 << 20,
                total: Some(10 << 20),
            },
        },
        now,
    );
    assert_eq!(app.transfers[0].done, 3 << 20);

    // There: said, written down, the directory listed again, and the next one goes.
    let effects = app.update(
        Message::Transfer {
            id: 5,
            told: Told::Ended(Ok(())),
        },
        now,
    );
    assert_eq!(app.transfers[0].how, Stand::Ended(Came::Well));
    assert_eq!(
        noted(&app),
        Some((String::new(), "已上传 a.bin".to_string(), false))
    );
    // The next one goes, so nothing is let go of yet.
    app.update(Message::Tick, now + FLASH);
    assert_eq!(app.transfers.len(), 2);
    assert!(app.logs.read().contains(&"已上传 a.bin".to_string()));
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: false
        }]
    );
    assert_eq!(
        effects.start,
        Some(going(7, Way::Up, "/elsewhere/b.bin", "/b.bin", false))
    );

    // The one that goes is stopped with Ctrl+X, wherever the user is; nothing else starts
    // until it has stopped. What is stopped is the one that was on the screen as going.
    app.looked();
    let effects = held(&mut app, now, KeyCode::Char('x'));
    assert_eq!(effects.stop, Some(7));
    assert_eq!(
        noted(&app),
        Some((String::new(), "正在取消传输…".to_string(), false))
    );
    let effects = app.update(
        Message::Transfer {
            id: 7,
            told: Told::Ended(Err(Fault::Stopped)),
        },
        now,
    );
    assert!(effects.start.is_none() && effects.stop.is_none());
    assert_eq!(app.transfers[1].how, Stand::Ended(Came::Stopped));
    assert_eq!(
        noted(&app),
        Some((String::new(), "已取消上传 b.bin".to_string(), false))
    );
    assert!(held(&mut app, now, KeyCode::Char('x')).stop.is_none());
    // Out of the root, Esc clears what was said, as it does everywhere; Backspace does
    // nothing.
    assert!(app.note.is_some());
    assert!(pressed(&mut app, now, KeyCode::Backspace).tasks.is_empty());
    assert!(app.note.is_some());
    assert!(pressed(&mut app, now, KeyCode::Esc).tasks.is_empty());
    assert!(app.note.is_none());
    // What came of them is shown as long as the note of it is: then the panel goes, and
    // the log keeps them.
    assert_eq!(app.transfers.len(), 2);
    app.update(Message::Tick, now + FLASH);
    assert!(app.transfers.is_empty());
    assert!(app.logs.read().contains(&"已上传 a.bin".to_string()));

    // Leaving while one goes stops it, so that nothing is left half done.
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./c.bin");
    assert!(pressed(&mut app, now, KeyCode::Enter).start.is_none());
    assert!(drove(&mut app, now, false).start.is_some());
    // Whatever is going is stopped then, whether it was on the screen as going or not.
    let effects = pressed(&mut app, now, KeyCode::Char('q'));
    assert!(effects.quit);
    assert_eq!(effects.stop, Some(10));

    // A file the drive already has is written over only once that is said: the first Enter
    // says there is one, the second sends it.
    let mut app = on_files("/", vec![entry("/a.bin", EntryKind::File, 1)]);
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./a.bin");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert!(effects.start.is_none() && effects.tasks.is_empty());
    assert!(line(&app).over);
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("服务端上已经有 a.bin 了：再按 Enter 覆盖，或者换个名字")
    );
    assert_eq!(
        pressed(&mut app, now, KeyCode::Enter).start,
        Some(going(4, Way::Up, "./a.bin", "/a.bin", true))
    );
    // Another name is not writing over it.
    let mut app = on_files("/", vec![entry("/a.bin", EntryKind::File, 1)]);
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./a.bin");
    pressed(&mut app, now, KeyCode::Enter);
    write(&mut app, now, "2");
    assert!(!line(&app).over);
    assert!(line(&app).wrong.is_none());
    // Nothing by that name is in the listing: the drive is asked.
    assert_eq!(
        asked(&pressed(&mut app, now, KeyCode::Enter)),
        [Task::There("/a.bin2".to_string())]
    );
    assert_eq!(
        drove(&mut app, now, false).start,
        Some(going(5, Way::Up, "./a.bin2", "/a.bin2", false))
    );

    // What the listing does not have, the drive may: a file that came to it since the
    // directory was read. The drive saying so is the listing saying so.
    let mut app = on_files("/", Vec::new());
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./late.bin");
    pressed(&mut app, now, KeyCode::Enter);
    let effects = drove(&mut app, now, true);
    assert!(effects.start.is_none() && effects.tasks.is_empty());
    assert!(line(&app).over && !line(&app).sent);
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("服务端上已经有 late.bin 了：再按 Enter 覆盖，或者换个名字")
    );
    assert_eq!(
        pressed(&mut app, now, KeyCode::Enter).start,
        Some(going(5, Way::Up, "./late.bin", "/late.bin", true))
    );

    // The drive not saying is said in the form, which stays open: Enter says a second time
    // that the file is to be written all the same, for no one knows what is there. What was
    // said of the asking does not outlive it.
    let mut app = on_files("/", Vec::new());
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./unsure.bin");
    let [asking] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: asking,
            result: Err(ClientError::Connect("connection refused".to_string())),
        },
        now,
    );
    assert!(effects.tasks.is_empty() && effects.start.is_none());
    assert!(!line(&app).sent && line(&app).over);
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("没能向网盘核对服务端上有没有 unsure.bin：再按 Enter 直接上传，或者换个名字")
    );
    assert_eq!(
        noted(&app).as_ref().map(|(of, _, _)| of.as_str()),
        Some("核对同名文件")
    );
    assert!(app.logs.read().contains(
        &"失败：核对同名文件：failed to connect to x-disk server: connection refused".to_string()
    ));
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        effects.start,
        Some(going(5, Way::Up, "./unsure.bin", "/unsure.bin", true))
    );
    assert!(effects.tasks.is_empty());
    assert!(app.note.is_none());
    // Another name after that is asked of the drive again.
    let mut app = on_files("/", Vec::new());
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./unsure.bin");
    let [asking] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: asking,
            result: Err(ClientError::Connect("connection refused".to_string())),
        },
        now,
    );
    write(&mut app, now, "2");
    assert!(!line(&app).over);
    assert_eq!(
        asked(&pressed(&mut app, now, KeyCode::Enter)),
        [Task::There("/unsure.bin2".to_string())]
    );

    // The form closed while the drive was being asked: its answer is to nothing.
    let mut app = on_files("/", Vec::new());
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./gone.bin");
    let [asking] = numbers(pressed(&mut app, now, KeyCode::Enter));
    pressed(&mut app, now, KeyCode::Esc);
    let effects = app.update(
        Message::Done {
            id: asking,
            result: Ok(Outcome::There(false)),
        },
        now,
    );
    assert!(effects.start.is_none() && effects.tasks.is_empty());
    assert_eq!((app.overlay, app.transfers.len()), (Overlay::Nothing, 0));
}

/// A file of the server's is carried down to where it was written on this host; a directory
/// is not. Where a file is already, the form opens again and says so: Enter has to say a
/// second time that it is written over. What goes wrong is said until Esc and written down.
#[test]
fn a_file_is_carried_down_to_where_it_was_written() {
    // In a directory that has one above it.
    let mut app = on_files(
        "/disk",
        vec![
            entry("/disk/docs", EntryKind::Directory, 0),
            entry("/disk/a.bin", EntryKind::File, 10 << 20),
        ],
    );
    let now = Instant::now();
    // A directory is not written to this host.
    pressed(&mut app, now, KeyCode::Char('s'));
    assert_eq!(app.overlay, Overlay::Nothing);

    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Char('s'));
    assert_eq!(
        app.overlay,
        Overlay::Ask(Ask::new(
            Asking::Download {
                entry: entry("/disk/a.bin", EntryKind::File, 10 << 20)
            },
            "./a.bin"
        ))
    );
    assert_eq!(line(&app).label(), "保存到");
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        effects.start,
        Some(going(4, Way::Down, "./a.bin", "/disk/a.bin", false))
    );
    assert_eq!(app.overlay, Overlay::Nothing);
    assert_eq!(app.asked.len(), 1);

    // There is a file where it would be written: it never started, and the form opens again.
    let effects = app.update(
        Message::Transfer {
            id: 4,
            told: Told::Ended(Err(Fault::There)),
        },
        now,
    );
    assert!(effects.start.is_none() && app.transfers.is_empty() && app.asked.is_empty());
    assert!(line(&app).over);
    assert_eq!(
        line(&app).wrong.as_deref(),
        Some("这里已经有这个文件了：再按 Enter 覆盖，或者换个名字")
    );
    assert_eq!(line(&app).text.value(), "./a.bin");
    // Enter says so.
    assert_eq!(
        pressed(&mut app, now, KeyCode::Enter).start,
        Some(going(5, Way::Down, "./a.bin", "/disk/a.bin", true))
    );

    // Another name is not writing over it.
    app.update(
        Message::Transfer {
            id: 5,
            told: Told::Ended(Err(Fault::There)),
        },
        now,
    );
    write(&mut app, now, "2");
    assert!(!line(&app).over);
    assert!(line(&app).wrong.is_none());
    let effects = pressed(&mut app, now, KeyCode::Enter);
    assert_eq!(
        effects.start,
        Some(going(6, Way::Down, "./a.bin2", "/disk/a.bin", false))
    );
    assert!(effects.tasks.is_empty());

    // Down, how far it is is said without a total until the server says one.
    app.update(
        Message::Transfer {
            id: 6,
            told: Told::Moved {
                done: 5 << 20,
                total: None,
            },
        },
        now,
    );
    assert_eq!(
        (app.transfers[0].done, app.transfers[0].total),
        (5 << 20, None)
    );
    // Whole: said and written down. Nothing in the directory changed: it is not listed
    // again.
    let effects = app.update(
        Message::Transfer {
            id: 6,
            told: Told::Ended(Ok(())),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((String::new(), "已下载 a.bin".to_string(), false))
    );
    assert!(effects.tasks.is_empty());
    assert!(app.logs.read().contains(&"已下载 a.bin".to_string()));

    // What went wrong, on this host or at the server: said until Esc, and written down.
    let refused = |status: StatusCode, message: &str| {
        Fault::Server(ClientError::Refused(Refused {
            status,
            code: None,
            message: message.to_string(),
        }))
    };
    for (fault, said) in [
        (
            Fault::Local("打不开 ./a.bin：No such file or directory".to_string()),
            "没法下载 a.bin：打不开 ./a.bin：No such file or directory",
        ),
        (
            refused(StatusCode::NOT_IMPLEMENTED, "not supported"),
            "没法下载 a.bin：存储源不支持这个操作",
        ),
        (
            refused(StatusCode::BAD_GATEWAY, "drive is busy\nand more"),
            "没法下载 a.bin：存储源出错（drive is busy）",
        ),
        (
            refused(StatusCode::LOCKED, "locked by another client"),
            "没法下载 a.bin：目标正被别的 WebDAV 客户端锁着",
        ),
        (
            Fault::Server(ClientError::Connect("connection refused".to_string())),
            "没法下载 a.bin：failed to connect to x-disk server: connection refused",
        ),
    ] {
        app.transfers = vec![going(7, Way::Down, "./a.bin", "/disk/a.bin", false)];
        app.update(
            Message::Transfer {
                id: 7,
                told: Told::Ended(Err(fault.clone())),
            },
            now,
        );
        assert_eq!(
            app.transfers[0].how,
            Stand::Ended(Came::Badly(fault)),
            "{said}"
        );
        assert_eq!(
            noted(&app),
            Some((String::new(), said.to_string(), true)),
            "{said}"
        );
        assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
        assert!(app.logs.read().contains(&format!("失败：{said}")));
        // Said until Esc; on the page of the files, Esc clears it before it does anything
        // else, such as going to the directory above.
        pressed(&mut app, now, KeyCode::Down);
        assert!(app.note.is_some());
        assert!(pressed(&mut app, now, KeyCode::Esc).tasks.is_empty());
        assert!(app.note.is_none());
        assert_eq!(app.at, "/disk");
    }

    // Something else being written where the form would open again: that is left as it is,
    // and what came of the download is said at the bottom until Esc.
    app.asked.insert(
        4,
        Ask::new(
            Asking::Download {
                entry: entry("/disk/a.bin", EntryKind::File, 10 << 20),
            },
            "./a.bin".to_string(),
        ),
    );
    app.transfers = vec![going(4, Way::Down, "./a.bin", "/disk/a.bin", false)];
    pressed(&mut app, now, KeyCode::Char('n'));
    write(&mut app, now, "SEN");
    let effects = app.update(
        Message::Transfer {
            id: 4,
            told: Told::Ended(Err(Fault::There)),
        },
        now,
    );
    assert_eq!(
        (line(&app).called(), line(&app).text.value()),
        ("新建目录", "SEN")
    );
    assert!(effects.start.is_none() && effects.tasks.is_empty());
    assert!(app.transfers.is_empty() && app.asked.is_empty());
    assert_eq!(
        noted(&app),
        Some((
            String::new(),
            "没法下载 a.bin：这里已经有这个文件了".to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_none()));
    assert!(app
        .logs
        .read()
        .contains(&"失败：没法下载 a.bin：这里已经有这个文件了".to_string()));

    // The gateway turning the console away is about the token: nothing is carried any more.
    app.transfers = vec![going(8, Way::Down, "./a.bin", "/disk/a.bin", false)];
    let effects = app.update(
        Message::Transfer {
            id: 8,
            told: Told::Ended(Err(Fault::Server(refused_token()))),
        },
        now,
    );
    assert_eq!(app.screen, Screen::Connect);
    assert!(app.transfers.is_empty() && app.asked.is_empty());
    // The one the gateway turned away has ended already, and nothing else was going: there
    // is nothing left to stop.
    assert!(effects.stop.is_none());
}

/// Ctrl-X stops the transfer that was on the screen as going when the key was pressed, and
/// no other. One that went in the same breath as the key was not on the screen then, whether
/// the key was read before the ending of the one before it or after it: it is not stopped in
/// that one's place. Leaving stops whatever is going.
#[test]
fn ctrl_x_stops_the_transfer_that_was_on_the_screen_and_no_other() {
    let mut app = on_files("/", Vec::new());
    let now = Instant::now();
    // Two are asked for: one goes, one waits.
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "./a.bin");
    pressed(&mut app, now, KeyCode::Enter);
    let first = going(5, Way::Up, "./a.bin", "/a.bin", false);
    assert_eq!(drove(&mut app, now, false).start, Some(first.clone()));
    pressed(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "/elsewhere/b.bin");
    pressed(&mut app, now, KeyCode::Enter);
    let second = Transfer {
        id: 7,
        way: Way::Up,
        host: "/elsewhere/b.bin".to_string(),
        server: "/b.bin".to_string(),
        over: false,
        total: None,
        done: 0,
        how: Stand::Waiting,
    };
    let effects = drove(&mut app, now, false);
    assert!(effects.start.is_none() && effects.stop.is_none());
    assert_eq!(app.transfers, [first.clone(), second.clone()]);

    let ended = |id: u64| Message::Transfer {
        id,
        told: Told::Ended(Ok(())),
    };
    let mut next = second.clone();
    next.how = Stand::Going;

    // The first ends on its own, and the key is read after that was: the first is what was on
    // the screen as going. It is gone already, and the second is not stopped in its place.
    app.looked();
    let mut effects = app.update(ended(5), now);
    assert_eq!(effects.start, Some(next.clone()));
    effects.absorb(held(&mut app, now, KeyCode::Char('x')));
    assert!(effects.stop.is_none(), "{effects:?}");
    assert_eq!(
        noted(&app),
        Some((String::new(), "已上传 a.bin".to_string(), false))
    );

    // The key pressed against the second, on the screen as going: it is stopped.
    app.looked();
    assert_eq!(held(&mut app, now, KeyCode::Char('x')).stop, Some(7));
    assert_eq!(
        noted(&app),
        Some((String::new(), "正在取消传输…".to_string(), false))
    );

    // The key read first, and the ending of the first read with it: the first is stopped, by
    // its number, and what goes after it is not.
    app.transfers = vec![first.clone(), second.clone()];
    app.looked();
    let mut effects = held(&mut app, now, KeyCode::Char('x'));
    assert_eq!(effects.stop, Some(5));
    effects.absorb(app.update(ended(5), now));
    assert_eq!(effects.start, Some(next));

    // Nothing was on the screen as going: a key pressed then stops nothing of what went
    // since.
    app.transfers.clear();
    app.looked();
    app.note = None;
    app.transfers = vec![first.clone()];
    let effects = held(&mut app, now, KeyCode::Char('x'));
    assert!(effects.stop.is_none() && app.note.is_none());

    // Leaving stops whatever is going, on the screen as going or not.
    let effects = pressed(&mut app, now, KeyCode::Char('q'));
    assert!(effects.quit);
    assert_eq!(effects.stop, Some(5));
}

/// What is picked stays picked when the directory is read again, by its name, wherever it has
/// come to stand; out of a directory, the one just left is picked in the one above; and what
/// was made, renamed or copied is picked, as is the row of what was taken away.
#[test]
fn the_pick_stays_on_what_it_was_on_and_goes_to_what_was_asked_for() {
    let file = |path: &str| entry(path, EntryKind::File, 1);
    let folder = |path: &str| entry(path, EntryKind::Directory, 0);
    let mut app = on_files("/", vec![file("/a.txt"), file("/b.txt"), file("/c.txt")]);
    let now = Instant::now();
    // What is picked, by name.
    fn picked(app: &App) -> Option<&str> {
        app.picked_entry().map(|entry| entry.name.as_str())
    }
    // The third is picked. `r` has the directory read again, and it is picked still, wherever
    // it has come to stand in what is read.
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(picked(&app), Some("c.txt"));
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Char('r')));
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![
                    file("/0.txt"),
                    file("/a.txt"),
                    file("/b.txt"),
                    file("/c.txt"),
                ],
            )),
        },
        now,
    );
    assert_eq!((app.picked, picked(&app)), (3, Some("c.txt")));
    // What is not there any more is not picked: the first row is.
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Char('r')));
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![file("/0.txt"), file("/a.txt"), file("/b.txt")],
            )),
        },
        now,
    );
    assert_eq!((app.picked, picked(&app)), (0, Some("0.txt")));

    // Renamed: what it was renamed to is picked.
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Char('e'));
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "bb.txt");
    let [renamed] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: renamed,
            result: Ok(Outcome::Renamed("/bb.txt".to_string())),
        },
        now,
    );
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![file("/0.txt"), file("/a.txt"), file("/bb.txt")],
            )),
        },
        now,
    );
    assert_eq!(picked(&app), Some("bb.txt"));

    // Copied: the copy is picked.
    pressed(&mut app, now, KeyCode::Char('c'));
    let [copied] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: copied,
            result: Ok(Outcome::Copied("/bb 副本.txt".to_string())),
        },
        now,
    );
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![
                    file("/0.txt"),
                    file("/a.txt"),
                    file("/bb.txt"),
                    file("/bb 副本.txt"),
                ],
            )),
        },
        now,
    );
    assert_eq!(picked(&app), Some("bb 副本.txt"));

    // A directory made: it is picked, first as directories are.
    pressed(&mut app, now, KeyCode::Char('n'));
    write(&mut app, now, "新目录");
    let [made] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: made,
            result: Ok(Outcome::Made("/新目录".to_string())),
        },
        now,
    );
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![
                    folder("/新目录"),
                    file("/0.txt"),
                    file("/a.txt"),
                    file("/bb 副本.txt"),
                    file("/bb.txt"),
                ],
            )),
        },
        now,
    );
    assert_eq!((app.picked, picked(&app)), (0, Some("新目录")));

    // The last one taken away: the last row there is now is picked. One taken away out of the
    // middle: what stood behind it stands in its row.
    pressed(&mut app, now, KeyCode::Char('G'));
    assert_eq!(picked(&app), Some("bb.txt"));
    pressed(&mut app, now, KeyCode::Char('d'));
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: gone,
            result: Ok(Outcome::Removed("/bb.txt".to_string())),
        },
        now,
    );
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![
                    folder("/新目录"),
                    file("/0.txt"),
                    file("/a.txt"),
                    file("/bb 副本.txt"),
                ],
            )),
        },
        now,
    );
    assert_eq!((app.picked, picked(&app)), (3, Some("bb 副本.txt")));
    pressed(&mut app, now, KeyCode::Char('g'));
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(picked(&app), Some("0.txt"));
    pressed(&mut app, now, KeyCode::Char('d'));
    let [gone] = numbers(pressed(&mut app, now, KeyCode::Enter));
    let effects = app.update(
        Message::Done {
            id: gone,
            result: Ok(Outcome::Removed("/0.txt".to_string())),
        },
        now,
    );
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/",
                vec![folder("/新目录"), file("/a.txt"), file("/bb 副本.txt")],
            )),
        },
        now,
    );
    assert_eq!((app.picked, picked(&app)), (1, Some("a.txt")));

    // Out of a directory: the one just left is picked in the one above.
    let mut app = on_files(
        "/disk",
        vec![
            folder("/disk/apps"),
            folder("/disk/docs"),
            file("/disk/a.txt"),
        ],
    );
    pressed(&mut app, now, KeyCode::Down);
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Enter));
    assert_eq!(app.at, "/disk/docs");
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed("/disk/docs", vec![file("/disk/docs/x.txt")])),
        },
        now,
    );
    assert_eq!(picked(&app), Some("x.txt"));
    // Backspace: the one just left is picked in the one above.
    let [out] = numbers(pressed(&mut app, now, KeyCode::Backspace));
    assert_eq!(app.at, "/disk");
    app.update(
        Message::Done {
            id: out,
            result: Ok(listed(
                "/disk",
                vec![
                    folder("/disk/apps"),
                    folder("/disk/docs"),
                    file("/disk/a.txt"),
                ],
            )),
        },
        now,
    );
    assert_eq!((app.picked, picked(&app)), (1, Some("docs")));
}

/// A change that came off where the page is not does not have the page's directory read
/// again, and moves nothing on the page that is on: that directory is read when its page is
/// opened. The same of a change in a directory that is not the one listed.
#[test]
fn a_change_that_came_off_elsewhere_does_not_read_the_page_s_directory() {
    let mut app = on_files("/", vec![entry("/docs", EntryKind::Directory, 0)]);
    let now = Instant::now();

    // The one that is listed is renamed. Before that comes off, another directory is gone
    // into, and what is in it has been read: that is not read again for it.
    pressed(&mut app, now, KeyCode::Char('e'));
    held(&mut app, now, KeyCode::Char('u'));
    write(&mut app, now, "stuff");
    let [renamed] = numbers(pressed(&mut app, now, KeyCode::Enter));
    pressed(&mut app, now, KeyCode::Esc);
    let [into] = numbers(pressed(&mut app, now, KeyCode::Enter));
    app.update(
        Message::Done {
            id: into,
            result: Ok(listed(
                "/docs",
                vec![entry("/docs/x.txt", EntryKind::File, 1)],
            )),
        },
        now,
    );
    let effects = app.update(
        Message::Done {
            id: renamed,
            result: Ok(Outcome::Renamed("/stuff".to_string())),
        },
        now,
    );
    assert!(effects.tasks.is_empty() && app.working.is_none());
    assert_eq!((app.tab, app.at.as_str()), (Tab::Files, "/docs"));
    assert_eq!(
        app.picked_entry().map(|entry| entry.name.as_str()),
        Some("x.txt")
    );

    // Another page is on when an upload ends: that page is left as it is, its pick too.
    pressed(&mut app, now, KeyCode::Char('2'));
    app.mounts = vec![mount("/quark", None), mount("/baidu", None)];
    app.update(Message::Redraw, now);
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(app.picked, 1);
    app.transfers = vec![going(4, Way::Up, "./x.txt", "/x.txt", false)];
    let effects = app.update(
        Message::Transfer {
            id: 4,
            told: Told::Ended(Ok(())),
        },
        now,
    );
    assert!(effects.tasks.is_empty() && app.working.is_none());
    assert_eq!((app.tab, app.picked), (Tab::Mounts, 1));

    // A directory made from the page of the files, come off while another page is on.
    let effects = pressed(&mut app, now, KeyCode::Char('3'));
    let [reading] = numbers(effects);
    app.update(
        Message::Done {
            id: reading,
            result: Ok(listed(
                "/docs",
                vec![entry("/docs/x.txt", EntryKind::File, 1)],
            )),
        },
        now,
    );
    pressed(&mut app, now, KeyCode::Char('n'));
    write(&mut app, now, "new");
    let [made] = numbers(pressed(&mut app, now, KeyCode::Enter));
    // The form that asked is closed, and another page is gone to.
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('2'));
    pressed(&mut app, now, KeyCode::Down);
    assert_eq!(app.picked, 1);
    let effects = app.update(
        Message::Done {
            id: made,
            result: Ok(Outcome::Made("/docs/new".to_string())),
        },
        now,
    );
    assert!(effects.tasks.is_empty() && app.working.is_none());
    assert_eq!((app.tab, app.picked), (Tab::Mounts, 1));
    assert_eq!(
        noted(&app),
        Some((String::new(), "已建目录 new".to_string(), false))
    );
    // The page of the files is opened again: its directory is read then.
    assert_eq!(
        asked(&pressed(&mut app, now, KeyCode::Char('3'))),
        [Task::List {
            at: "/docs".to_string(),
            refresh: false
        }]
    );
}

/// The mount on the host having been asked for, the form it was asked from closes and no
/// other: something else opened since is left as it is.
#[test]
fn what_became_of_asking_for_the_mount_on_the_host_closes_its_form_and_no_other() {
    let mut app = ready();
    let now = Instant::now();
    app.mounts = vec![mount("/a", None)];
    app.local = Some(local(LocalMountState::Unmounted));
    pressed(&mut app, now, KeyCode::Down);
    pressed(&mut app, now, KeyCode::Enter);
    let [start] = numbers(pressed(&mut app, now, KeyCode::Enter));
    // The form is closed before the server answers, and the help is opened since.
    pressed(&mut app, now, KeyCode::Esc);
    pressed(&mut app, now, KeyCode::Char('?'));
    assert!(app.help);
    app.update(
        Message::Done {
            id: start,
            result: Ok(Outcome::HostStarted(local(LocalMountState::Mounting))),
        },
        now,
    );
    assert!(app.help);
    assert_eq!(app.overlay, Overlay::Nothing);
}

/// What the gateway says no to, of a change made to what a drive holds, is said in words of
/// the console by the status it answered with (`vfs-semantics.md`, section 3); of a drive
/// that went wrong, with the first line of what the gateway said of it. What is said of a
/// status that is none of these is the gateway's own.
#[test]
fn what_the_gateway_refuses_of_a_change_to_a_drive_s_files_is_said_in_words_of_the_console() {
    let said = |status: StatusCode, message: &str| {
        files_refused(&Refused {
            status,
            code: None,
            message: message.to_string(),
        })
    };
    for (status, expected) in [
        (
            StatusCode::FORBIDDEN,
            "没有权限（挂载根目录不能动，或者存储源只读）",
        ),
        (
            StatusCode::NOT_FOUND,
            "路径不存在：它已经不在了，或者那个位置没有挂载",
        ),
        (StatusCode::CONFLICT, "目标已经存在，或者与已有的目录同名"),
        (StatusCode::PRECONDITION_FAILED, "目标已经存在"),
        (StatusCode::LOCKED, "目标正被别的 WebDAV 客户端锁着"),
        (StatusCode::NOT_IMPLEMENTED, "存储源不支持这个操作"),
    ] {
        assert_eq!(
            said(status, "whatever the gateway says").as_deref(),
            Some(expected)
        );
    }
    assert_eq!(
        said(StatusCode::BAD_GATEWAY, "drive is busy\nand more").as_deref(),
        Some("存储源出错（drive is busy）")
    );
    // A long account is cut, to its first line.
    assert_eq!(
        said(
            StatusCode::BAD_GATEWAY,
            &format!("{}{}", "x".repeat(300), "\nsecond line")
        ),
        Some("存储源出错（{}）".replace("{}", &"x".repeat(160)))
    );
    assert_eq!(
        said(StatusCode::BAD_GATEWAY, "").as_deref(),
        Some("存储源出错")
    );
    assert_eq!(said(StatusCode::INTERNAL_SERVER_ERROR, "boom"), None);
}

/// A reading of a directory that fails is said for a while and written down: of a directory
/// the gateway has not got, in the words of the console, for the gateway names it as the
/// drive does. `r` asks again.
#[test]
fn a_reading_of_a_directory_that_fails_is_said_for_a_while() {
    let mut app = on_files("/", Vec::new());
    let now = Instant::now();
    let [reading] = numbers(pressed(&mut app, now, KeyCode::Char('r')));
    app.update(
        Message::Done {
            id: reading,
            result: Err(ClientError::Refused(Refused {
                status: StatusCode::NOT_FOUND,
                code: Some("VFS_NOT_FOUND".to_string()),
                message: "entry not found: /nope".to_string(),
            })),
        },
        now,
    );
    assert_eq!(
        noted(&app),
        Some((
            "读取目录".to_string(),
            "没有这个目录：它已经不在了，或者它所在的挂载没有了".to_string(),
            true
        ))
    );
    assert!(app.note.as_ref().is_some_and(|note| note.until.is_some()));
    assert!(app.logs.read().contains(
        &"失败：读取目录：没有这个目录：它已经不在了，或者它所在的挂载没有了".to_string()
    ));
    // What is said of it goes away on its own; that it is not being read any more stays.
    assert!(app.unreadable);
    app.update(Message::Tick, now + FLASH);
    assert!(app.note.is_none());
    assert!(app.unreadable);
    // Still in the directory that could not be read: `r` asks for it again, and it is being
    // read once more.
    assert_eq!(
        asked(&app.update(Message::Redraw, now)).as_slice(),
        [].as_slice()
    );
    assert!(app.unreadable);
    let effects = pressed(&mut app, now, KeyCode::Char('r'));
    assert_eq!(
        asked(&effects),
        [Task::List {
            at: "/".to_string(),
            refresh: true
        }]
    );
    assert!(!app.unreadable);
}
