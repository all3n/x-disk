//! What the console draws, read back from a terminal of a given size.

use ratatui::backend::TestBackend;
use ratatui::buffer::CellWidth;
use ratatui::Terminal;
use serde_json::json;
use x_disk_drivers::builtin_driver_schema_descriptors;
use x_disk_spec::{
    BlockCacheStats, CredentialState, CredentialStatus, DatabaseKind, DriverKind, HealthResponse,
    LocalMountState, LocalMountStatus, LocalMountVia, MetricsSnapshot, MountInfo,
    ProxyListResponse, ProxyProtocol, ProxySummary, ResourceUsage, SecretListResponse,
    SecretSummary,
};

use super::*;
use crate::tui::app::{
    tag, Deleting, Existing, HostForm, KeptForm, MountForm, Picking, Sheet, Stream,
};
use crate::tui::form::Form;

/// What the console draws on a terminal of the given size, a string a line.
fn drawn(app: &App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| draw(app, frame)).unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content()
        .chunks(width as usize)
        .map(|row| {
            let mut line = String::new();
            // The cells a character two cells wide covers say nothing of their own.
            let mut covered = 0u16;
            for cell in row {
                if covered == 0 {
                    line.push_str(cell.symbol());
                }
                covered = covered.max(cell.cell_width()).saturating_sub(1);
            }
            line.trim_end().to_string()
        })
        .collect()
}

fn joined(lines: &[String]) -> String {
    lines.join("\n")
}

fn ready() -> App {
    let mut app = App::new(
        crate::ClientOpts {
            server: "http://127.0.0.1:8080".to_string(),
            token: None,
        },
        // What a build says of itself, which is more than its version.
        "v0.1.0-5-g0b4d9a9-dirty".to_string(),
        Default::default(),
    );
    app.screen = Screen::Ready;
    app.stream = Stream::Open;
    app.tab = Tab::Overview;
    app.health = Some(HealthResponse {
        status: "ok".to_string(),
        version: "0.1.0".to_string(),
        mount_count: 2,
        database_kind: Some(DatabaseKind::Sqlite),
    });
    app.mounts = vec![
        MountInfo {
            mount_path: "/quark".to_string(),
            driver_kind: DriverKind::Quark,
            driver_id: "quark-quark".to_string(),
            proxy_id: None,
            capabilities: Default::default(),
            credential: Some(CredentialStatus {
                state: CredentialState::Expired,
                reason: Some("Cookie 已失效".to_string()),
                expires_at_ms: None,
            }),
        },
        MountInfo {
            mount_path: "/r2".to_string(),
            driver_kind: DriverKind::S3,
            driver_id: "s3-r2".to_string(),
            proxy_id: Some("corp".to_string()),
            capabilities: Default::default(),
            credential: None,
        },
    ];
    app.schemas = builtin_driver_schema_descriptors();
    app
}

/// The form of a new mount of the drive, on the page of the mounts.
fn new_form(kind: DriverKind) -> MountForm {
    let app = ready();
    let at = app
        .schemas
        .iter()
        .position(|schema| schema.kind == kind)
        .expect("the drive is listed");
    let schema = &app.schemas[at];
    MountForm {
        kind: Some(at),
        picked: 0,
        path: TextField::new("/docs", false),
        driver_id: TextField::default(),
        proxy: schema.supports_proxy.then(TextField::default),
        config: Form::of(&schema.config_schema),
        existing: None,
        focus: 0,
        wrong: None,
    }
}

/// Where in the form of a mount the field of a configuration key is, as a key goes to it.
fn stop_of(form: &MountForm, name: &str) -> usize {
    let at = form
        .config
        .fields
        .iter()
        .position(|field| field.name == name)
        .unwrap_or_else(|| panic!("{name} is a field"));
    form.stops()[form.stops().len() - form.config.len() + at]
}

/// The row that starts with `name`, past the edges of the boxes it is in and the mark of the
/// row that is picked.
fn row_of<'a>(lines: &'a [String], name: &str) -> &'a str {
    let starts = |line: &str| {
        let rest = line.trim_start_matches(['│', '┌', '└', '›', ' ']);
        rest.starts_with(name) && rest[name.len()..].starts_with(' ')
    };
    lines
        .iter()
        .find(|line| starts(line))
        .unwrap_or_else(|| panic!("{name} has a row:\n{}", joined(lines)))
        .as_str()
}

/// Every screen draws on a small terminal and on an ordinary one, and says on it what it
/// is there to say.
#[test]
fn every_screen_draws_on_a_small_terminal_and_on_an_ordinary_one() {
    let mut app = ready();
    for (width, height) in [(80, 24), (60, 20)] {
        for tab in Tab::ALL {
            app.tab = tab;
            let lines = drawn(&app, width, height);
            assert_eq!(lines.len(), height as usize);
            let said = joined(&lines);
            assert!(said.contains("x-disk v0.1.0"), "{width}x{height}:\n{said}");
            assert!(said.contains("指标流正常"), "{width}x{height}:\n{said}");
            assert!(said.contains("日志"), "{width}x{height}:\n{said}");
            // The pages there are, each behind its key.
            for (key, page) in [
                ("1 总览", Tab::Overview),
                ("2 挂载", Tab::Mounts),
                ("4 密钥", Tab::Secrets),
                ("5 代理", Tab::Proxies),
                ("6 日志", Tab::Logs),
            ] {
                assert!(said.contains(key), "{page:?} at {width}x{height}:\n{said}");
            }
        }
        app.tab = Tab::Overview;
        let overview = joined(&drawn(&app, width, height));
        assert!(overview.contains("/quark"), "{width}x{height}:\n{overview}");
        assert!(overview.contains("/r2"), "{width}x{height}:\n{overview}");
        assert!(overview.contains("已失效"), "{width}x{height}:\n{overview}");
        // The one to see to first is said first.
        assert!(
            overview.find("/quark") < overview.find("/r2"),
            "{width}x{height}:\n{overview}"
        );
    }
}

/// A terminal too small says so instead of drawing half a console.
#[test]
fn a_terminal_too_small_says_so() {
    let app = ready();
    let lines = drawn(&app, 40, 10);
    assert_eq!(lines.len(), 10);
    assert!(joined(&lines).contains("终端太小"), "{lines:?}");
}

/// The address and the token are asked for on a screen of their own, with what is wrong
/// and what to do about it, and the token is not shown as it was typed.
#[test]
fn the_address_and_the_token_are_asked_for_without_showing_the_token() {
    let mut app = ready();
    app.screen = Screen::Connect;
    app.connect.why = "无法连接到服务端：连接被拒绝".to_string();
    app.connect.hint = "确认服务端已经启动（x-disk serve），地址与端口写对了";
    app.connect.token = TextField::new("SENTINEL-TOKEN", true);
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(
            said.contains("无法连接到服务端"),
            "{width}x{height}:\n{said}"
        );
        assert!(said.contains("地址"), "{width}x{height}:\n{said}");
        assert!(said.contains("*******"), "{width}x{height}:\n{said}");
        assert!(
            said.contains("确认服务端已经启动"),
            "{width}x{height}:\n{said}"
        );
        assert!(!said.contains("SENTINEL"), "{width}x{height}:\n{said}");
        // The box is no taller than what it has to say: what to press is its last row.
        let keys = lines
            .iter()
            .position(|line| line.contains("Ctrl+C 退出"))
            .expect("the keys are said");
        let bottom = lines
            .iter()
            .position(|line| line.trim_start().starts_with('└'))
            .expect("the box is closed");
        assert_eq!(keys + 1, bottom, "{width}x{height}:\n{lines:#?}");
    }

    app.screen = Screen::Connecting;
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("正在连接 http://127.0.0.1:8080"), "{said}");
}

/// The top row says how the stream stands whatever the version and the address have to
/// say: the version gives up the build first, then the address its scheme, then its start.
#[test]
fn the_top_row_keeps_saying_how_the_stream_stands() {
    let mut app = ready();
    app.opts.server = "http://x-disk.example.internal:18099".to_string();
    let top = |app: &App, width: u16| drawn(app, width, 20).remove(0);
    let status = " │ 已连接 · 指标流正常";
    // An ordinary terminal has room for all of it.
    assert_eq!(
        top(&app, 100),
        format!(" x-disk v0.1.0-5-g0b4d9a9-dirty  http://x-disk.example.internal:18099{status}")
    );
    assert_eq!(
        top(&app, 80),
        format!(" x-disk v0.1.0  http://x-disk.example.internal:18099{status}")
    );
    assert_eq!(
        top(&app, 72),
        format!(" x-disk v0.1.0  x-disk.example.internal:18099{status}")
    );
    // The address keeps its end, behind an ellipsis that says it was cut: the port stays.
    assert_eq!(
        top(&app, 60),
        format!(" x-disk v0.1.0  …xample.internal:18099{status}")
    );
}

/// What failed is said at the bottom: all of it while it fits, and otherwise what failed
/// and the end of why, which is where the cause is.
#[test]
fn what_failed_is_said_at_the_bottom_with_its_cause() {
    let mut app = ready();
    app.note = Some(Note {
        head: "读取挂载".to_string(),
        text: "服务端离开了".to_string(),
        until: None,
        failed: true,
    });
    let lines = drawn(&app, 80, 24);
    assert_eq!(lines[23], " 读取挂载：服务端离开了", "{lines:#?}");

    app.note = Some(Note {
        head: "读取挂载".to_string(),
        text: "failed to connect to x-disk server: error sending request: client error (Connect): tcp connect error: Connection refused (os error 61)".to_string(),
        until: None,
        failed: true,
    });
    for width in [60, 80] {
        let last = drawn(&app, width, 24).remove(23).trim().to_string();
        assert!(last.starts_with("读取挂载：…"), "{width}: {last}");
        assert!(
            last.ends_with("connect error: Connection refused (os error 61)"),
            "{width}: {last}"
        );
    }
}

/// The status of the mount on the host of a server that can mount, or one that cannot.
fn host(supported: bool) -> LocalMountStatus {
    LocalMountStatus {
        supported,
        state: LocalMountState::Unmounted,
        default_target: "/tmp/x-disk-tui-scratch/host".to_string(),
        target: None,
        configured_via: None,
        effective_via: None,
        read_only: false,
        allow_other: false,
        supported_vias: Vec::new(),
        fuse_ready: false,
        fuse_summary: None,
        fuse_hint: Some(
            "on Apple Silicon Macs the extension needs the startup security set to allow third-party kernel extensions (Recovery Mode > Startup Security Utility), followed by a restart"
                .to_string(),
        ),
        mounted_at_ms: None,
        last_error: None,
    }
}

/// Until the server has said whether its host can mount, the block says it is being asked,
/// where it will be once it is answered; a server that cannot mount has no block.
#[test]
fn the_mount_on_the_host_is_asked_about_where_it_will_be_shown() {
    let mut app = ready();
    // The row under the block's title is where whatever it has to say is written.
    let said_under = |app: &App| {
        let lines = drawn(app, 80, 24);
        let at = lines
            .iter()
            .position(|line| line.contains("本地挂载"))
            .expect("the block is there");
        lines[at + 1].clone()
    };
    assert!(said_under(&app).contains("读取中…"), "{}", said_under(&app));
    app.local = Some(host(true));
    assert!(said_under(&app).contains("未挂载"), "{}", said_under(&app));
    app.local = Some(host(false));
    let said = joined(&drawn(&app, 80, 24));
    assert!(!said.contains("本地挂载"), "{said}");
}

/// The blocks below the mounts, and the block of the mount on the host, each say what they
/// have to in the room the smallest terminal leaves them.
#[test]
fn everything_fits_the_smallest_terminal() {
    let mut app = ready();
    app.local = Some(host(true));
    app.metrics.latest = Some(MetricsSnapshot {
        timestamp_ms: 0,
        active_mounts: 2,
        cache_entry_count: 0,
        block_cache: Some(BlockCacheStats {
            enabled: true,
            hits: 3,
            misses: 1,
            bytes_served: 512 << 20,
            stored_bytes: 512 << 20,
            capacity_bytes: 1 << 30,
            ..Default::default()
        }),
        resources: ResourceUsage {
            uptime_ms: 11_000,
            memory_rss_bytes: 37_613_659,
            cpu_percent: 0.9,
            host_memory_used_bytes: 23 << 30,
            host_memory_total_bytes: 46 << 30,
            host_cpu_percent: 11.3,
        },
    });
    let lines = drawn(&app, 60, 20);
    let said = joined(&lines);
    assert!(said.contains("命中率 75.0%"), "{said}");
    assert!(said.contains("512 MiB / 1 GiB"), "{said}");
    assert!(said.contains("进程 CPU 0.9%"), "{said}");
    assert!(said.contains("内存 35.9 MiB"), "{said}");
    assert!(said.contains("主机 CPU 11.3%"), "{said}");
    assert!(said.contains("内存 23 / 46 GiB"), "{said}");
    // The mount on the host gets what is left for what FUSE has to say of itself.
    assert!(
        said.contains("未挂载，默认挂到 /tmp/x-disk-tui-scratch/host"),
        "{said}"
    );
    assert!(said.contains("Startup Security Utility"), "{said}");
    // Every row inside a block ends with the block's edge: nothing ran past it.
    for (at, line) in lines.iter().enumerate() {
        if line.is_empty() || at < 2 || at == 19 {
            continue;
        }
        assert!(
            line.ends_with('│') || line.ends_with('┘') || line.ends_with('┐'),
            "row {at} runs past its block: {lines:#?}"
        );
    }
}

/// A line is broken at a space where there is one to break at, and wherever the room runs
/// out otherwise; a character two cells wide takes two.
#[test]
fn a_line_is_broken_where_a_space_is_and_where_the_room_runs_out() {
    assert_eq!(wrapped("", 10), [""]);
    assert_eq!(wrapped("one two three", 9), ["one two", "three"]);
    // The space at the end of a row is not carried to the next one.
    assert_eq!(wrapped("one two three", 7), ["one two", "three"]);
    assert_eq!(wrapped("abcdefghij", 4), ["abcd", "efgh", "ij"]);
    assert_eq!(wrapped("a bcd efgh", 4), ["a", "bcd", "efgh"]);
    assert_eq!(wrapped("中文日志", 6), ["中文日", "志"]);
    assert_eq!(wrapped("x 中文 y", 5), ["x", "中文", "y"]);
    assert_eq!(wrapped(" a ", 4), [" a"]);
    assert_eq!(wrapped("  ", 4), [""]);
}

/// However long the lines of the log are, its end is what is shown.
#[test]
fn the_end_of_the_log_is_shown_however_long_its_lines_are() {
    let mut app = ready();
    app.tab = Tab::Logs;
    let long = "much too long to fit on a row of the log, and so it goes on and on. ".repeat(3);
    for at in 0..200 {
        app.logs.note(format!("{at} {long}"));
    }
    app.logs.note("the last of it");
    let lines = drawn(&app, 60, 20);
    let said = joined(&lines);
    assert!(said.contains("日志 (201)"), "{said}");
    // The block of the log ends one row above the row of the keys.
    assert!(lines[17].contains("the last of it"), "{lines:#?}");
    assert!(lines[17].trim_end().ends_with('│'), "{lines:#?}");
    // The line before it, broken over four rows, each as wide as the room.
    assert!(lines[13].contains("199 much too long"), "{lines:#?}");
    assert!(lines[14].starts_with("│goes on and on."), "{lines:#?}");
    assert!(lines[18].starts_with('└'), "{lines:#?}");
}

/// The help says what there is to press, over whatever was drawn: everywhere, and on the page
/// that is open.
#[test]
fn the_help_says_what_there_is_to_press() {
    let mut app = ready();
    app.help = true;
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("帮助"), "{said}");
    assert!(said.contains("Ctrl+R"), "{said}");
    assert!(said.contains("退出"), "{said}");
    // The pages there are said to be opened by digits; which digit opens what, the row of
    // the pages says, for a key is still missing in between.
    assert!(said.contains("数字, Tab, 左右键"), "{said}");

    app.tab = Tab::Mounts;
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("新增挂载"), "{said}");
    assert!(said.contains("删除挂载"), "{said}");
    assert!(said.contains("重新授权"), "{said}");

    // Each of the pages where things are written says what it takes.
    app.tab = Tab::Secrets;
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("更新：值要重新输入"), "{said}");
    assert!(said.contains("新增密钥"), "{said}");
    assert!(said.contains("删除密钥"), "{said}");
    app.tab = Tab::Proxies;
    let said = joined(&drawn(&app, 60, 20));
    assert!(said.contains("密码留空则保持不变"), "{said}");
    assert!(said.contains("新增代理"), "{said}");
    assert!(said.contains("挂载在用的删不掉"), "{said}");
}

/// The page of the mounts lists them all, marks the one that is picked, and says of it what
/// the table has no room for, and what Enter does to it.
#[test]
fn the_page_of_the_mounts_lists_them_and_says_what_is_picked() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    for (width, height) in [(80, 24), (60, 20)] {
        app.picked = 0;
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        let row = lines
            .iter()
            .find(|line| line.contains("/quark"))
            .unwrap_or_else(|| panic!("{width}x{height}:\n{said}"));
        // The one that is picked is marked; the other is not.
        assert!(row.contains('›'), "{width}x{height}:\n{lines:#?}");
        assert!(!row_of(&lines, "/r2").contains('›'), "{lines:#?}");
        assert!(said.contains("所选挂载"), "{said}");
        // What the table says of the credentials is their state; why is said under it.
        assert!(said.contains("Cookie 已失效"), "{said}");
        assert!(said.contains("按 Enter 重新授权"), "{said}");

        app.picked = 1;
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(row_of(&lines, "/r2").contains('›'), "{lines:#?}");
        assert!(!row_of(&lines, "/quark").contains('›'), "{lines:#?}");
        assert!(said.contains("s3-r2"), "{said}");
        // Once in the table, and once as what there is to know of it.
        assert_eq!(said.matches("corp").count(), 2, "{said}");
        assert!(said.contains("按 Enter 查看或编辑"), "{said}");
        assert!(!said.contains("按 Enter 重新授权"), "{said}");
    }
}

/// A table with more mounts than rows keeps the one that is picked in it.
#[test]
fn a_table_of_mounts_scrolls_to_the_one_that_is_picked() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    app.mounts = (0..30)
        .map(|at| MountInfo {
            mount_path: format!("/mount-{at:02}"),
            driver_kind: DriverKind::Local,
            driver_id: format!("local-{at:02}"),
            proxy_id: None,
            capabilities: Default::default(),
            credential: None,
        })
        .collect();
    for picked in [0, 12, 29] {
        app.picked = picked;
        let lines = drawn(&app, 60, 20);
        let said = joined(&lines);
        let marked = lines
            .iter()
            .filter(|line| line.contains('›'))
            .collect::<Vec<_>>();
        assert_eq!(marked.len(), 1, "{picked}:\n{lines:#?}");
        assert!(
            marked[0].contains(&format!("/mount-{picked:02}")),
            "{picked}: {lines:#?}"
        );
        assert!(said.contains(&format!("local-{picked:02}")), "{said}");
    }
}

/// Without a mount the page says how one is added.
#[test]
fn without_mounts_the_page_says_how_to_add_one() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    app.mounts.clear();
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("没有挂载，按 a 新增"), "{said}");
    assert!(said.contains("按 a 新增一个挂载"), "{said}");
}

/// A new mount starts with which drive it is of: the drives the server can build, one to be
/// picked; until they are read, that they are being read.
#[test]
fn a_new_mount_starts_with_the_drive_to_pick() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let listed = app.schemas.clone();
    let mut form = new_form(DriverKind::Local);
    form.kind = None;
    app.overlay = Overlay::Mount(form);
    let lines = drawn(&app, 80, 24);
    let said = joined(&lines);
    assert!(said.contains("新增哪一种驱动的挂载？"), "{said}");
    assert!(said.contains("Enter 下一步"), "{said}");
    for (at, schema) in listed.iter().enumerate() {
        let row = lines
            .iter()
            .find(|line| line.contains(&schema.display_name))
            .unwrap_or_else(|| panic!("{} has a row:\n{said}", schema.display_name));
        assert_eq!(row.contains('›'), at == 0, "{said}\n{:?}", row.to_string());
        assert!(row.contains(&tag(schema.kind)), "{row:?}");
    }

    // Another row picked, as the keys move.
    let Overlay::Mount(form) = &mut app.overlay else {
        unreachable!("it was just put there");
    };
    form.picked = listed.len() - 1;
    let lines = drawn(&app, 80, 24);
    let last = lines
        .iter()
        .find(|line| line.contains(&listed[listed.len() - 1].display_name))
        .expect("the last drive is listed");
    assert!(last.contains('›'), "{lines:#?}");

    // Until the drives are read, that they are being.
    app.schemas.clear();
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("正在读取服务端的驱动列表…"), "{said}");
}

/// The form of a new mount has its path, the name of its drive, and a field for each of the
/// drive's properties, and says what the field that has the keys is for.
#[test]
fn the_form_of_a_new_mount_has_its_fields_and_says_what_each_is_for() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    app.overlay = Overlay::Mount(new_form(DriverKind::Local));
    let lines = drawn(&app, 80, 24);
    let said = joined(&lines);
    assert!(said.contains("新增挂载 · Local Directory"), "{said}");
    assert!(said.contains("挂载路径"), "{said}");
    assert!(said.contains("[/docs]"), "{said}");
    assert!(said.contains("以 / 开头的挂载路径，例如 /docs"), "{said}");
    assert!(said.contains("驱动标识"), "{said}");
    // The drive takes no proxy: there is no field for one. (The row of the pages names the
    // page of the proxies, whatever drive it is.)
    assert!(
        !lines.iter().any(|line| line.contains("││代理")),
        "{lines:#?}"
    );
    // A drive that goes through a proxy has the field.
    assert!(row_of(&lines, "root_dir").contains("必填"), "{lines:#?}");
    assert!(row_of(&lines, "readonly").contains("[ ]"), "{lines:#?}");
    assert!(said.contains("Ctrl+Y 引用密钥"), "{said}");
    assert!(said.contains("Enter 保存"), "{said}");

    // The field that has the keys is said for.
    let Overlay::Mount(form) = &mut app.overlay else {
        unreachable!("it was just put there");
    };
    form.focus = stop_of(form, "root_dir");
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("宿主机本地目录绝对路径或相对路径"), "{said}");

    let mut form = new_form(DriverKind::S3);
    form.focus = stop_of(&form, "endpoint");
    app.overlay = Overlay::Mount(form);
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("新增挂载 · Cloudflare R2 / S3"), "{said}");
    assert!(said.contains("代理"), "{said}");
    assert!(said.contains("S3 兼容服务端点"), "{said}");
}

/// The form of a mount that is there keeps its path, and says of the fields the server keeps
/// that leaving them empty keeps what they have. What they have is not shown.
#[test]
fn the_form_of_a_mount_that_is_there_says_what_the_server_keeps() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let mut form = new_form(DriverKind::Quark);
    form.config.fill(&json!({
        "cookie": "SENTINEL-OLD-COOKIE",
        "root_fid": "0",
    }));
    form.config.kept(&["cookie".to_string()]);
    form.path = TextField::new("/quark", false);
    form.existing = Some(Existing {
        mount_path: "/quark".to_string(),
        refused: None,
    });
    form.focus = 1;
    app.overlay = Overlay::Mount(form);
    let lines = drawn(&app, 80, 24);
    let said = joined(&lines);
    assert!(said.contains("编辑挂载 /quark"), "{said}");
    // The path is the mount's, and is not written again.
    assert!(!said.contains("挂载路径"), "{said}");
    let cookie = row_of(&lines, "cookie");
    assert!(cookie.contains("[]"), "{cookie}");
    assert!(cookie.contains("已保存，留空不变"), "{cookie}");
    assert!(!said.contains("SENTINEL-OLD-COOKIE"), "{said}");
    // What is not kept is shown as the server has it.
    assert!(row_of(&lines, "root_fid").contains("[0]"), "{lines:#?}");

    // The field that has the keys is said for, and that leaving it empty keeps what it has.
    let Overlay::Mount(form) = &mut app.overlay else {
        unreachable!("it was just put there");
    };
    form.focus = stop_of(form, "cookie");
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("已加密保存，留空保持不变"), "{said}");
    assert!(said.contains("夸克网盘网页端完整 Cookie"), "{said}");
}

/// A mount whose drive refused its credentials is opened to be authorized again, and says why.
#[test]
fn a_mount_whose_drive_refused_its_credentials_says_why() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let mut form = new_form(DriverKind::Quark);
    form.existing = Some(Existing {
        mount_path: "/quark".to_string(),
        refused: Some("Cookie 已失效".to_string()),
    });
    form.focus = stop_of(&form, "cookie");
    app.overlay = Overlay::Mount(form);
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("重新授权 /quark"), "{said}");
    assert!(said.contains("网盘拒绝了凭据：Cookie 已失效"), "{said}");
    assert!(row_of(&drawn(&app, 80, 24), "cookie").contains("[]"));
}

/// What is wrong with what was written is said in the form, under its fields.
#[test]
fn what_is_wrong_with_the_form_is_said_in_it() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let mut form = new_form(DriverKind::Local);
    form.wrong = Some("root_dir 还没有填".to_string());
    app.overlay = Overlay::Mount(form);
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("root_dir 还没有填"), "{said}");
}

/// A form with more fields than rows keeps the field that has the keys in view.
#[test]
fn a_form_with_more_fields_than_rows_keeps_the_picked_field_in_view() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let properties: serde_json::Map<String, serde_json::Value> = (0..30)
        .map(|at| {
            (
                format!("field_{at:02}"),
                json!({"description": "what there is to say of it", "type": "string"}),
            )
        })
        .collect();
    let config = Form::of(&json!({
        "type": "object",
        "properties": properties,
        "required": [],
    }));
    let last = config.len() - 1;
    let mut form = MountForm {
        kind: Some(0),
        picked: 0,
        path: TextField::new("/docs", false),
        driver_id: TextField::default(),
        proxy: None,
        config,
        existing: None,
        // The field before the last.
        focus: 3 + last - 1,
        wrong: None,
    };
    app.overlay = Overlay::Mount(form.clone());
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(
            said.contains(&format!("field_{:02}", last - 1)),
            "{width}x{height}:\n{lines:#?}"
        );
        // The form starts further down than its first field.
        assert!(!said.contains("field_00"), "{width}x{height}:\n{lines:#?}");
        assert!(said.contains("Esc 取消"), "{lines:#?}");
    }
    // The first field has the keys: the form starts at its start.
    form.focus = 3;
    app.overlay = Overlay::Mount(form);
    let said = joined(&drawn(&app, 60, 20));
    assert!(said.contains("field_00"), "{said}");
}

/// A credential is shown as stars in a form, as on the screen the address is asked for.
#[test]
fn a_credential_is_shown_as_stars_in_a_form() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let mut form = new_form(DriverKind::S3);
    let at = stop_of(&form, "secret_access_key") - 3;
    form.config
        .fill(&json!({"secret_access_key": "SENTINEL-KEY", "access_key_id": "AKIA-DEMO"}));
    form.focus = at + 3;
    app.overlay = Overlay::Mount(form);
    let lines = drawn(&app, 80, 24);
    let said = joined(&lines);
    assert!(!said.contains("SENTINEL-KEY"), "{said}");
    assert!(
        row_of(&lines, "secret_access_key").contains("[***"),
        "{lines:#?}"
    );
    // What is no credential is shown as it is.
    assert!(
        row_of(&lines, "access_key_id").contains("[AKIA-DEMO]"),
        "{lines:#?}"
    );
    // A field that takes a credential says how to refer to a secret of the server's.
    assert!(said.contains("secret://<key>"), "{said}");
}

/// A mount is not taken away by `d` alone: Enter is asked for again, over the page.
#[test]
fn deleting_a_mount_takes_enter() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    app.overlay = Overlay::Deleting(Deleting::Mount("/quark".to_string()));
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("删除挂载"), "{said}");
    assert!(said.contains("确定删除挂载 /quark？"), "{said}");
    assert!(said.contains("Enter 确认删除"), "{said}");
    assert!(said.contains("Esc 取消"), "{said}");
}

/// The form of the mount on the host has the directory, the way and whether it is read-only;
/// it says what the server said of FUSE, and asks whether others may come in only where that
/// is asked for.
#[test]
fn the_form_of_the_mount_on_the_host_says_what_the_server_said_of_fuse() {
    let mut app = ready();
    let mut form = HostForm {
        target: TextField::new("/tmp/x-disk-tui-scratch/host", false),
        vias: vec![LocalMountVia::Fuse, LocalMountVia::Webdav],
        via: 0,
        read_only: false,
        allow_other: false,
        fuse_ready: false,
        focus: 0,
        wrong: None,
    };
    app.overlay = Overlay::Host(form.clone());
    // The server has not said yet whether its host has FUSE.
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("挂载到本地目录"), "{said}");
    assert!(said.contains("目标目录"), "{said}");
    assert!(said.contains("[/tmp/x-disk-tui-scratch/host]"), "{said}");
    assert!(said.contains("路线"), "{said}");
    assert!(said.contains("<fuse>"), "{said}");
    assert!(said.contains("只读"), "{said}");
    assert!(said.contains("[ ]"), "{said}");
    // Through FUSE other users can be let in.
    assert!(said.contains("允许其他用户"), "{said}");
    assert!(said.contains("Enter 挂载"), "{said}");

    // The host has no FUSE: the server's hint of what is to be done is said.
    let mut without = host(true);
    without.supported_vias = form.vias.clone();
    app.local = Some(without);
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("Startup Security Utility"), "{said}");

    // The host has FUSE: what the server says of it is said, and on the smallest terminal too.
    let mut with = host(true);
    with.fuse_ready = true;
    with.fuse_hint = None;
    with.fuse_summary = Some("macFUSE 5.6 on macOS 13".to_string());
    app.local = Some(with);
    for (width, height) in [(80, 24), (60, 20)] {
        let said = joined(&drawn(&app, width, height));
        assert!(
            said.contains("macFUSE 5.6 on macOS 13"),
            "{width}x{height}:\n{said}"
        );
        assert!(said.contains("Esc 取消"), "{said}");
    }

    // A way that does not take other users in does not ask for them.
    form.via = 1;
    app.overlay = Overlay::Host(form);
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("<webdav>"), "{said}");
    assert!(!said.contains("允许其他用户"), "{said}");
}

/// What is wrong with the form of the mount on the host is said in it.
#[test]
fn what_is_wrong_with_the_form_of_the_mount_on_the_host_is_said() {
    let mut app = ready();
    let mut form = HostForm {
        target: TextField::default(),
        vias: vec![LocalMountVia::Webdav],
        via: 0,
        read_only: false,
        allow_other: false,
        fuse_ready: false,
        focus: 0,
        wrong: None,
    };
    form.wrong = Some("这个目录里有东西".to_string());
    app.overlay = Overlay::Host(form);
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("这个目录里有东西"), "{said}");
}

/// The mount on the host is not stopped without Enter, over the page.
#[test]
fn stopping_the_mount_on_the_host_takes_enter() {
    let mut app = ready();
    let mut local = host(true);
    local.state = LocalMountState::Mounted;
    local.target = Some("/tmp/x-disk-tui-scratch/host".to_string());
    app.local = Some(local);
    app.overlay = Overlay::StoppingHost;
    let lines = drawn(&app, 80, 24);
    let said = joined(&lines);
    assert!(said.contains("停止本地挂载"), "{said}");
    // What it asks is broken where the room of the box runs out, and the top row is left.
    let asked = lines
        .iter()
        .position(|line| line.contains("确定停止挂载在 /tmp/x-disk-tui-scratch/host"))
        .expect("it says what it asks");
    assert!(lines[asked + 1].contains("的本地挂载？"), "{lines:#?}");
    assert!(lines[0].contains("指标流正常"), "{lines:#?}");
    assert!(said.contains("Enter 确认"), "{said}");
}

/// The secrets the server keeps are offered by their keys and what they are for, never by
/// what they hold; until they are read, that they are being.
#[test]
fn the_secrets_are_offered_by_their_keys() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    app.picking = Some(Picking { stop: 4, picked: 0 });
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("正在读取密钥列表…"), "{said}");

    app.secrets = Some(SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets: vec![
            SecretSummary {
                key: "corp-cookie".to_string(),
                description: Some("夸克网盘的 Cookie".to_string()),
                updated_at_ms: 0,
            },
            SecretSummary {
                key: "r2-secret".to_string(),
                description: None,
                updated_at_ms: 0,
            },
        ],
    });
    let lines = drawn(&app, 80, 24);
    let said = joined(&lines);
    assert!(said.contains("引用服务端的密钥"), "{said}");
    assert!(said.contains("secret://corp-cookie"), "{said}");
    assert!(said.contains("夸克网盘的 Cookie"), "{said}");
    assert!(said.contains("secret://r2-secret"), "{said}");
    assert!(said.contains("Enter 填入引用"), "{said}");
    // The first is picked.
    let first = lines
        .iter()
        .find(|line| line.contains("secret://corp-cookie"))
        .expect("it is listed");
    assert!(first.contains('›'), "{lines:#?}");

    // The other picked, as the keys move: the pick among the secrets is its own.
    app.picked = 0;
    app.picking = Some(Picking { stop: 4, picked: 1 });
    let lines = drawn(&app, 80, 24);
    let second = lines
        .iter()
        .find(|line| line.contains("secret://r2-secret"))
        .expect("it is listed");
    assert!(second.contains('›'), "{lines:#?}");
}

/// What is open over the page fits the smallest terminal there is: it says how to leave it.
#[test]
fn everything_open_over_the_page_fits_the_smallest_terminal() {
    let mut app = ready();
    app.tab = Tab::Mounts;
    let over: Vec<Overlay> = vec![
        Overlay::Mount(new_form(DriverKind::Local)),
        Overlay::Mount({
            let mut form = new_form(DriverKind::Baidu);
            form.existing = Some(Existing {
                mount_path: "/baidu".to_string(),
                refused: Some("refresh token 已失效，很久没有用它".to_string()),
            });
            form.wrong = Some("refresh_token 还没有填".to_string());
            form
        }),
        Overlay::Mount({
            let mut form = new_form(DriverKind::Memory);
            form.kind = None;
            form
        }),
        Overlay::Deleting(Deleting::Mount(
            "/a-mount-with-a-rather-long-path/and-more/of-it".to_string(),
        )),
        Overlay::Kept(KeptForm::proxy(Some(proxy("corp", "公司出口", true)))),
        Overlay::Kept({
            let mut form = KeptForm::secret(None);
            form.wrong = Some("值 还没有填".to_string());
            form
        }),
        Overlay::Host(HostForm {
            target: TextField::new(
                "/a/target/directory/that/is/as/long/as/a/row/of/the/form/itself/and/then/some",
                false,
            ),
            vias: vec![LocalMountVia::Fuse, LocalMountVia::Webdav],
            via: 0,
            read_only: false,
            allow_other: false,
            fuse_ready: false,
            focus: 0,
            wrong: Some("目录里有东西".to_string()),
        }),
        Overlay::StoppingHost,
    ];
    app.local = Some(host(true));
    for over in over {
        app.overlay = over;
        for (width, height) in [(60, 20), (80, 24), (100, 30)] {
            let lines = drawn(&app, width, height);
            assert_eq!(lines.len(), height as usize);
            let said = joined(&lines);
            assert!(said.contains("Esc 取消"), "{width}x{height}:\n{lines:#?}");
            // What to press is inside the box: its keys are above its last row. The page
            // under it has edges of its own; the last of them all is the box's.
            let keys = lines
                .iter()
                .position(|line| line.contains("Esc 取消"))
                .expect("the keys are said");
            let bottom = lines
                .iter()
                .rposition(|line| line.trim_start().starts_with('└'))
                .expect("the box is closed");
            assert!(keys < bottom, "{width}x{height}:\n{lines:#?}");
            // The top row says how the stream stands over whatever is open.
            assert!(
                lines[0].contains("指标流正常"),
                "{width}x{height}:\n{lines:#?}"
            );
        }
    }
}

/// On the overview the row that is picked is marked: a mount, or the mount on the host.
#[test]
fn the_overview_marks_the_row_that_is_picked() {
    let mut app = ready();
    app.local = Some(host(true));
    let marked = |app: &App| {
        drawn(app, 80, 24)
            .iter()
            .filter(|line| line.contains('›'))
            .cloned()
            .collect::<Vec<_>>()
    };
    let rows = marked(&app);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert!(rows[0].contains("/quark"), "{rows:#?}");

    // Past the mounts is the mount on the host: its block says that it is picked.
    app.picked = 2;
    let lines = drawn(&app, 80, 24);
    assert!(joined(&lines).contains("本地挂载 ›"), "{lines:#?}");
    assert!(
        lines[2..7].iter().all(|line| !line.contains('›')),
        "{lines:#?}"
    );

    // A server that cannot mount has no such row.
    app.local = Some(host(false));
    assert_eq!(marked(&app).len(), 0, "{:?}", marked(&app));
}

/// What the bottom row says of each page fits the smallest terminal, how to leave at its end.
/// On an ordinary one all of it is there; where it does not fit, what is the page's own stays
/// and the general gives way.
#[test]
fn what_the_bottom_row_says_fits_the_smallest_terminal() {
    let mut app = ready();
    app.local = Some(host(true));
    for tab in Tab::ALL {
        app.tab = tab;
        let last = drawn(&app, 60, 20).pop().expect("a row");
        assert!(last.ends_with("q 退出"), "{tab:?}: {last}");
        let last = drawn(&app, 80, 24).pop().expect("a row");
        for hint in tab.hints() {
            assert!(last.contains(&hint), "{tab:?} at 80: {last}");
        }
    }
    app.tab = Tab::Mounts;
    let last = drawn(&app, 60, 20).pop().expect("a row");
    assert!(last.contains("a 新增") && last.contains("d 删除"), "{last}");
    assert!(!last.contains("页签") && !last.contains("帮助"), "{last}");
}

// The pages of the secrets and the proxies, and what is open over them.

/// A secret as the server lists it, changed at `updated_at_ms`.
fn secret(key: &str, description: Option<&str>, updated_at_ms: i64) -> SecretSummary {
    SecretSummary {
        key: key.to_string(),
        description: description.map(str::to_string),
        updated_at_ms,
    }
}

/// A proxy as the server lists it.
fn proxy(id: &str, name: &str, has_password: bool) -> ProxySummary {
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

/// What is on the screen without the edges of the boxes and the whitespace, so that what is
/// said on one row on a wide screen is found again where it is broken over two.
fn bare(lines: &[String]) -> String {
    joined(lines)
        .chars()
        .filter(|&typed| !typed.is_whitespace() && typed != '│')
        .collect()
}

/// The page of the secrets lists their keys, and says of the one that is picked what the
/// table has no room for. A value is never anywhere on it.
#[test]
fn the_page_of_the_secrets_lists_their_keys_and_never_a_value() {
    let mut app = ready();
    app.tab = Tab::Secrets;
    // The epoch of these secrets, in milliseconds.
    let epoch = 1_700_000_000_000;
    app.secrets = Some(SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets: vec![
            secret(
                "r2-secret",
                Some("R2 的访问密钥"),
                epoch + 2 * 86_400_000 + 3_600_000,
            ),
            secret("quark-cookie", None, epoch),
            secret("old", Some("很久以前的"), epoch - 100 * 86_400_000),
        ],
    });
    // The list was read three minutes and five seconds after the first was changed.
    app.secrets_read_at_ms = epoch + 2 * 86_400_000 + 3_600_000 + 185_000;
    for (width, height) in [(80, 24), (60, 20)] {
        app.picked = 0;
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(said.contains("密钥 (3)"), "{width}x{height}:\n{said}");
        // How long ago each was changed, as said against when the list was read; what was
        // changed a hundred days ago or more is said in days alone.
        let row = row_of(&lines, "r2-secret");
        assert!(
            row.contains("3 分钟 5 秒 前"),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(row.contains("R2 的访问密钥"), "{width}x{height}:\n{row}");
        assert!(
            row_of(&lines, "quark-cookie").contains("2 天 1 小时 前"),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            row_of(&lines, "old").contains("102 天 前"),
            "{width}x{height}:\n{lines:#?}"
        );
        // What the table says once is said again of the one that is picked.
        assert!(said.contains("所选密钥"), "{width}x{height}:\n{said}");
        assert!(
            said.contains(&format!("{}r2-secret", laid("键", 5))),
            "{width}x{height}:\n{said}"
        );
        assert!(
            said.contains(&format!("{}R2 的访问密钥", laid("说明", 5))),
            "{width}x{height}:\n{said}"
        );
        assert!(
            said.contains(&format!("{}3 分钟 5 秒 前", laid("更新", 5))),
            "{width}x{height}:\n{said}"
        );
        assert!(
            said.contains("按 Enter 更新，值要重新输入"),
            "{width}x{height}:\n{said}"
        );
        // Only the one that is picked is marked.
        assert!(!row_of(&lines, "quark-cookie").contains('›'), "{lines:#?}");

        app.picked = 1;
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(row_of(&lines, "quark-cookie").contains('›'), "{lines:#?}");
        assert!(!row_of(&lines, "r2-secret").contains('›'), "{lines:#?}");
        // Nothing is said of it, and that is said.
        assert!(
            said.contains(&format!("{}—", laid("说明", 5))),
            "{width}x{height}:\n{said}"
        );
    }
}

/// Until what the server keeps is read the pages say that it is being; with none there,
/// they say how one is added.
#[test]
fn while_what_the_server_keeps_is_being_read_or_there_is_none_the_pages_say_so() {
    let mut app = ready();
    app.tab = Tab::Secrets;
    let said = joined(&drawn(&app, 80, 24));
    assert!(
        said.contains("正在读取密钥列表…") && said.contains("按 a 新增一个密钥"),
        "{said}"
    );
    app.secrets = Some(SecretListResponse {
        database_kind: DatabaseKind::Sqlite,
        secrets: Vec::new(),
    });
    let said = joined(&drawn(&app, 60, 20));
    assert!(
        said.contains("没有密钥，按 a 新增") && said.contains("密钥 (0)"),
        "{said}"
    );

    app.tab = Tab::Proxies;
    let said = joined(&drawn(&app, 80, 24));
    assert!(
        said.contains("正在读取代理列表…") && said.contains("按 a 新增一个代理"),
        "{said}"
    );
    app.proxies = Some(ProxyListResponse {
        database_kind: DatabaseKind::Sqlite,
        proxies: Vec::new(),
    });
    let said = joined(&drawn(&app, 60, 20));
    assert!(
        said.contains("没有代理，按 a 新增") && said.contains("代理 (0)"),
        "{said}"
    );
}

/// Where the server keeps no secrets and no proxies, the pages say so, and nothing else.
#[test]
fn where_the_server_keeps_nothing_the_pages_say_so() {
    let mut app = ready();
    app.health
        .as_mut()
        .expect("the server said of itself")
        .database_kind = None;
    for (width, height) in [(80, 24), (60, 20)] {
        app.tab = Tab::Secrets;
        let said = joined(&drawn(&app, width, height));
        assert!(
            said.contains("服务端以无库模式运行，不保存密钥"),
            "{width}x{height}:\n{said}"
        );
        assert!(
            !said.contains("所选") && !said.contains("正在读取"),
            "{width}x{height}:\n{said}"
        );
        app.tab = Tab::Proxies;
        let said = joined(&drawn(&app, width, height));
        assert!(
            said.contains("服务端以无库模式运行，不保存代理"),
            "{width}x{height}:\n{said}"
        );
        assert!(
            !said.contains("所选") && !said.contains("正在读取"),
            "{width}x{height}:\n{said}"
        );
    }
}

/// The page of the proxies lists them, saying whether each keeps a password, and says of
/// the one that is picked what the table has no room for. The password itself is never said.
#[test]
fn the_page_of_the_proxies_lists_them_and_says_whether_a_password_is_kept() {
    let mut app = ready();
    app.tab = Tab::Proxies;
    app.proxies = Some(ProxyListResponse {
        database_kind: DatabaseKind::Sqlite,
        proxies: vec![
            proxy("corp", "公司出口", true),
            proxy("lab", "实验室", false),
        ],
    });
    for (width, height) in [(80, 24), (60, 20)] {
        app.picked = 0;
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(said.contains("代理 (2)"), "{width}x{height}:\n{said}");
        let row = row_of(&lines, "corp");
        for what in ["›", "公司出口", "socks5", "127.0.0.1:1080", "已保存"] {
            assert!(row.contains(what), "{what} at {width}x{height}:\n{row}");
        }
        // The other keeps no password, and that is said too.
        let other = row_of(&lines, "lab");
        assert!(
            !other.contains('›') && other.contains("实验室") && other.contains("—"),
            "{width}x{height}:\n{other}"
        );
        assert!(said.contains("所选代理"), "{width}x{height}:\n{said}");
        assert!(
            said.contains(&format!(
                "{}用户名和密码；密码已加密保存，留空保持不变",
                laid("认证", 9)
            )),
            "{width}x{height}:\n{said}"
        );
        assert!(
            said.contains(&format!("{}localhost,127.0.0.1", laid("不走代理", 9))),
            "{width}x{height}:\n{said}"
        );
        assert!(
            said.contains(&format!("{}公司出口", laid("说明", 9))),
            "{width}x{height}:\n{said}"
        );
        assert!(said.contains("按 Enter 编辑"), "{width}x{height}:\n{said}");

        app.picked = 1;
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(row_of(&lines, "lab").contains('›'), "{lines:#?}");
        assert!(!row_of(&lines, "corp").contains('›'), "{lines:#?}");
        assert!(
            said.contains(&format!("{}只有用户名", laid("认证", 9))),
            "{width}x{height}:\n{said}"
        );
        assert!(
            !said.contains("密码已加密保存"),
            "{width}x{height}:\n{said}"
        );
    }
}

/// A table with more proxies than rows keeps the one that is picked in it.
#[test]
fn a_table_of_proxies_scrolls_to_the_one_that_is_picked() {
    let mut app = ready();
    app.tab = Tab::Proxies;
    app.proxies = Some(ProxyListResponse {
        database_kind: DatabaseKind::Sqlite,
        proxies: (0..30)
            .map(|at| proxy(&format!("proxy-{at:02}"), &format!("出口 {at:02}"), true))
            .collect(),
    });
    for picked in [0, 5, 29] {
        app.picked = picked;
        let lines = drawn(&app, 60, 20);
        let marked = lines
            .iter()
            .filter(|line| line.contains('›'))
            .collect::<Vec<_>>();
        assert_eq!(marked.len(), 1, "{picked}:\n{lines:#?}");
        assert!(
            marked[0].contains(&format!("proxy-{picked:02}")),
            "{picked}: {lines:#?}"
        );
    }
}

/// The form of a new secret has its key, its value and its description; the value is shown
/// as stars. Of a secret that is there the key is kept, and the value is written anew.
#[test]
fn the_form_of_a_secret_has_its_fields_and_shows_its_value_as_stars() {
    let mut app = ready();
    app.tab = Tab::Secrets;
    app.overlay = Overlay::Kept(KeptForm::secret(None));
    {
        let Overlay::Kept(form) = &mut app.overlay else {
            unreachable!("it was just put there");
        };
        form.fields
            .fill(&json!({ "value": "SENTINEL-SECRET-VALUE" }));
    }
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(said.contains("新增密钥"), "{width}x{height}:\n{said}");
        // The key and the value have to be filled; the description does not.
        for (name, mark) in [("键", "必填"), ("值", "必填"), ("说明", "可留空")] {
            let row = row_of(&lines, name);
            assert!(row.contains(mark), "{name} at {width}x{height}:\n{row}");
        }
        // As many stars as the value is long, and never the value.
        let stars = format!("[{}]", "*".repeat("SENTINEL-SECRET-VALUE".len()));
        assert!(
            row_of(&lines, "值").contains(&stars),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            !said.contains("SENTINEL-SECRET-VALUE"),
            "{width}x{height}:\n{said}"
        );
        assert!(said.contains("Enter 保存"), "{width}x{height}:\n{said}");
        // A value is written, not referred to: no list of secrets is offered here.
        assert!(!said.contains("Ctrl+Y"), "{width}x{height}:\n{said}");
    }
    // What the field that has the keys is for is said.
    {
        let Overlay::Kept(form) = &mut app.overlay else {
            unreachable!("it was just put there");
        };
        form.focus = 1;
    }
    let said = joined(&drawn(&app, 80, 24));
    assert!(said.contains("服务端加密保存，界面上不回显"), "{said}");

    app.overlay = Overlay::Kept(KeptForm::secret(Some(secret(
        "r2-secret",
        Some("R2 的访问密钥"),
        0,
    ))));
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(
            said.contains("更新密钥 r2-secret"),
            "{width}x{height}:\n{said}"
        );
        // The key is the one that is there, and is not written again.
        assert!(
            !lines.iter().any(|line| line.contains("│键")),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            row_of(&lines, "值").contains("[]"),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            row_of(&lines, "说明").contains("[R2 的访问密钥]"),
            "{width}x{height}:\n{lines:#?}"
        );
        // A form half filled out is not wrong: nothing is said until Enter was pressed.
        let Overlay::Kept(form) = &app.overlay else {
            unreachable!("it was just put there");
        };
        assert!(
            form.what_is_wrong().is_some() && form.said_wrong().is_none(),
            "it will not do as it stands, and that is not said yet"
        );
        assert!(!said.contains("还没有填"), "{width}x{height}:\n{said}");
    }
}

/// The form of a proxy has its fields, and starts on the common way of speaking to one. Of
/// a proxy that is there it says that the server keeps a password, never what it is; one
/// that is written is shown as stars.
#[test]
fn the_form_of_a_proxy_has_its_fields_and_keeps_its_password_unsaid() {
    let mut app = ready();
    app.tab = Tab::Proxies;
    app.overlay = Overlay::Kept(KeptForm::proxy(None));
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(said.contains("新增代理"), "{width}x{height}:\n{said}");
        for (name, mark) in [
            ("标识", "必填"),
            ("名称", "必填"),
            ("协议", "必填"),
            ("主机", "必填"),
            ("端口", "必填"),
            ("用户名", "可留空"),
            ("密码", "可留空"),
            ("不走代理", "可留空"),
            ("说明", "可留空"),
        ] {
            let row = row_of(&lines, name);
            assert!(row.contains(mark), "{name} at {width}x{height}:\n{row}");
        }
        assert!(
            row_of(&lines, "协议").contains("http"),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            row_of(&lines, "密码").contains("[]"),
            "{width}x{height}:\n{lines:#?}"
        );
    }

    app.overlay = Overlay::Kept(KeptForm::proxy(Some(proxy("corp", "公司出口", true))));
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(said.contains("编辑代理 corp"), "{width}x{height}:\n{said}");
        // The id is the one that is there, and is not written again.
        assert!(
            !lines.iter().any(|line| line.contains("│标识")),
            "{width}x{height}:\n{lines:#?}"
        );
        // That a password is kept is said; what it is, never.
        let row = row_of(&lines, "密码");
        assert!(
            row.contains("[]") && row.contains("已保存，留空不变"),
            "{width}x{height}:\n{row}"
        );
        assert!(
            row_of(&lines, "协议").contains("socks5"),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            row_of(&lines, "端口").contains("[1080]"),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            !said.contains("sentinel-user") || said.contains("[sentinel-user]"),
            "{said}"
        );
    }

    // A password written is shown as stars.
    {
        let Overlay::Kept(form) = &mut app.overlay else {
            unreachable!("it was just put there");
        };
        form.fields
            .fill(&json!({ "password": "SENTINEL-PROXY-PASSWORD" }));
    }
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        let stars = format!("[{}]", "*".repeat("SENTINEL-PROXY-PASSWORD".len()));
        assert!(
            row_of(&lines, "密码").contains(&stars),
            "{width}x{height}:\n{lines:#?}"
        );
        assert!(
            !said.contains("SENTINEL-PROXY-PASSWORD"),
            "{width}x{height}:\n{said}"
        );
    }
}

/// What came of saving a secret is told line by line, and takes Enter or Esc to close.
#[test]
fn what_came_of_saving_a_secret_is_told_line_by_line() {
    let mut app = ready();
    app.tab = Tab::Secrets;
    let told = [
        "/quark 已以新值重建".to_string(),
        "/quark-b 保留原值：drive is busy, and the reason goes on for longer than a row of the smallest terminal has room for".to_string(),
    ];
    app.overlay = Overlay::Told {
        title: "已保存密钥 quark-cookie".to_string(),
        lines: told.to_vec(),
    };
    for (width, height) in [(80, 24), (60, 20)] {
        let lines = drawn(&app, width, height);
        let said = joined(&lines);
        assert!(
            said.contains("已保存密钥 quark-cookie"),
            "{width}x{height}:\n{said}"
        );
        // A line longer than the box is wide goes on on the next row.
        let on_screen = bare(&lines);
        for line in &told {
            let line: String = line
                .chars()
                .filter(|&typed| !typed.is_whitespace())
                .collect();
            assert!(on_screen.contains(&line), "{width}x{height}:\n{lines:#?}");
        }
        assert!(
            said.contains("Enter 或 Esc 关闭"),
            "{width}x{height}:\n{said}"
        );
    }
}

/// Taking away a secret or a proxy is asked about first, by name.
#[test]
fn taking_away_a_secret_or_a_proxy_is_asked_about_by_name() {
    let mut app = ready();
    app.tab = Tab::Secrets;
    let asked_about = [
        (
            Deleting::Secret("quark-cookie".to_string()),
            "删除密钥",
            "确定删除密钥 quark-cookie？",
        ),
        (
            Deleting::Proxy("corp".to_string()),
            "删除代理",
            "确定删除代理 corp？",
        ),
    ];
    for (deleting, title, asked) in asked_about {
        app.overlay = Overlay::Deleting(deleting);
        for (width, height) in [(80, 24), (60, 20)] {
            let lines = drawn(&app, width, height);
            let said = joined(&lines);
            assert!(said.contains(title), "{width}x{height}:\n{said}");
            assert!(
                bare(&lines).contains(&asked.replace(' ', "")),
                "{width}x{height}:\n{lines:#?}"
            );
            assert!(
                said.contains("Enter 确认删除") && said.contains("Esc 取消"),
                "{width}x{height}:\n{said}"
            );
        }
    }
}
