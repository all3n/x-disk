//! What the console draws: the frame every page sits in, and the screens that take the place
//! of a page.

mod overview;

use ratatui::buffer::CellWidth;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::Frame;

use super::app::{App, Note, Screen, Stream, Tab, LEAST_HEIGHT, LEAST_WIDTH};
use super::input::TextField;

/// The color of what is only a remark.
fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn centred(area: Rect, width: u16, height: u16) -> Rect {
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width.min(area.width),
        height.min(area.height),
    )
}

pub(crate) fn draw(app: &App, frame: &mut Frame) {
    let area = frame.area();
    // Whatever was drawn here before is gone: a page may have less to say this time.
    frame.render_widget(Clear, area);
    if area.width < LEAST_WIDTH || area.height < LEAST_HEIGHT {
        let said = format!(
            "终端太小：至少 {LEAST_WIDTH}×{LEAST_HEIGHT}，当前 {}×{}",
            area.width, area.height
        );
        let outer = centred(area, area.width, 3.min(area.height));
        let inner = Block::bordered().inner(outer);
        frame.render_widget(Block::bordered(), outer);
        frame.render_widget(Paragraph::new(said).centered(), inner);
        return;
    }
    let [header, tabs, body, footer] = rows(area);
    frame.render_widget(header_line(app, area.width), header);
    frame.render_widget(tabs_line(app), tabs);
    match app.screen {
        Screen::Connecting => {
            let said = format!("正在连接 {} …", app.opts.server);
            frame.render_widget(
                Paragraph::new(said).centered(),
                centred(body, body.width, 1),
            );
        }
        Screen::Connect => connect(app, frame, centred(body, 64.min(body.width), 10)),
        Screen::Ready => match app.tab {
            Tab::Overview => overview::draw(app, frame, body),
            Tab::Logs => logs(app, frame, body),
        },
    }
    frame.render_widget(footer_line(app, area.width), footer);
    if app.help {
        help(frame, area);
    }
}

/// The screen from top to bottom: what the console is, the pages, the page, and what to press.
fn rows(area: Rect) -> [Rect; 4] {
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(area);
    [rows[0], rows[1], rows[2], rows[3]]
}

fn header_line(app: &App, width: u16) -> Line<'static> {
    let said = match app.screen {
        Screen::Connecting => "正在连接".to_string(),
        Screen::Connect => "未连接".to_string(),
        Screen::Ready => format!("已连接 · {}", app.stream_said()),
    };
    let mood = match (app.screen, app.stream) {
        (Screen::Ready, Stream::Open) => Color::Green,
        (Screen::Ready, _) => Color::Yellow,
        _ => Color::Red,
    };
    // How the stream stands matters most. For room, the version gives up what it says of the
    // build, then the address its scheme, then its start: the port is at its end.
    let status = format!(" │ {said}");
    let (mut version, mut server) = (app.version.clone(), app.opts.server.clone());
    let fits = |version: &str, server: &str| {
        let taken = format!(" x-disk {version} ").cell_width()
            + server.cell_width()
            + status.cell_width()
            + 1;
        taken <= width
    };
    if !fits(&version, &server) {
        version = version.split('-').next().unwrap_or_default().to_string();
    }
    if !fits(&version, &server) {
        server = server.trim_start_matches("http://").to_string();
    }
    if !fits(&version, &server) {
        // The address keeps its end, behind an ellipsis that says it was cut.
        let room = width
            .saturating_sub(format!(" x-disk {version} ").cell_width())
            .saturating_sub(status.cell_width())
            .saturating_sub(2);
        server = format!("…{}", tail(&server, room as usize));
    }
    Line::from(vec![
        Span::styled(
            format!(" x-disk {version} "),
            Style::new()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(server, Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(" │ "),
        Span::styled(said, Style::new().fg(mood)),
    ])
}

fn tabs_line(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    for tab in Tab::ALL {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        let said = format!("{} {}", tab.key(), tab.title());
        let style = if tab == app.tab {
            Style::new()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::Gray)
        };
        spans.push(Span::styled(format!(" {said} "), style));
    }
    Line::from(spans)
}

fn footer_line(app: &App, width: u16) -> Line<'static> {
    let (said, style) = match &app.note {
        Some(note) => {
            let color = if note.failed {
                Color::Red
            } else {
                Color::Yellow
            };
            (
                format!(" {} ", said(note, width)),
                Style::new().fg(color).add_modifier(Modifier::BOLD),
            )
        }
        // Before the server is talked to, nothing is to be pressed that the screen does not say.
        None if app.screen != Screen::Ready => return Line::from(""),
        None => (format!("  {}", app.tab.hints().join("   ")), dim()),
    };
    Line::from(Span::styled(said, style))
}

/// What the note says in one row of `width` cells: all of it while it fits, and otherwise what
/// it is about and the end of what it says, which is where the cause is. The log has it whole.
fn said(note: &Note, width: u16) -> String {
    let whole = if note.head.is_empty() {
        note.text.clone()
    } else {
        format!("{}：{}", note.head, note.text)
    };
    let room = (width as usize).saturating_sub(2);
    if whole.cell_width() as usize <= room {
        return whole;
    }
    let head = if note.head.is_empty() {
        String::new()
    } else {
        format!("{}：…", note.head)
    };
    format!(
        "{head}{}",
        tail(&note.text, room.saturating_sub(head.cell_width() as usize))
    )
}

/// The end of `text`, in at most `cells` cells.
fn tail(text: &str, cells: usize) -> String {
    let mut kept = Vec::new();
    let mut used = 0;
    for typed in text.chars().rev() {
        let wide = typed.encode_utf8(&mut [0; 4]).cell_width() as usize;
        if used + wide > cells {
            break;
        }
        used += wide;
        kept.push(typed);
    }
    kept.into_iter().rev().collect()
}

/// The address and the token, while the console cannot talk to the server.
fn connect(app: &App, frame: &mut Frame, area: Rect) {
    frame.render_widget(Clear, area);
    let box_ = Block::bordered()
        .title(" 连接到服务端 ")
        .border_style(Style::new().fg(Color::Yellow));
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    // What is wrong takes two rows; then the address and the token, what to do about it, and
    // what to press.
    let [why, _, server, token, _, about, keys] = {
        let rows = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);
        [
            rows[0], rows[1], rows[2], rows[3], rows[4], rows[5], rows[6],
        ]
    };
    frame.render_widget(
        Paragraph::new(app.connect.why.clone())
            .style(Style::new().fg(Color::Yellow))
            .wrap(Wrap { trim: false }),
        why,
    );
    field(
        frame,
        server,
        "地址",
        &app.connect.server,
        !app.connect.on_token,
    );
    field(
        frame,
        token,
        "令牌",
        &app.connect.token,
        app.connect.on_token,
    );
    // What there is to be done about it, and then what to press.
    frame.render_widget(Paragraph::new(app.connect.hint).style(dim()), about);
    frame.render_widget(
        Paragraph::new("Tab 切换   Enter 连接   Ctrl+C 退出").style(dim()),
        keys,
    );
}

/// A line of text the user types into, with the cursor where the next character goes.
fn field(frame: &mut Frame, area: Rect, label: &str, text: &TextField, focused: bool) {
    let [label_, input] = {
        let halves = Layout::horizontal([Constraint::Length(8), Constraint::Min(0)]).split(area);
        [halves[0], halves[1]]
    };
    frame.render_widget(Paragraph::new(label).style(dim()), label_);
    let (shown, cursor) = text.shown(input.width.saturating_sub(2));
    let style = if focused {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new()
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("[", style),
            Span::styled(shown, style),
            Span::styled("]", style),
        ])),
        input,
    );
    if focused {
        let at = Position::new(input.x + 1 + cursor, input.y);
        if let Some(cell) = frame.buffer_mut().cell_mut(at) {
            cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
        }
    }
}

fn logs(app: &App, frame: &mut Frame, area: Rect) {
    let lines = app.logs.read();
    let box_ = Block::bordered().title(format!(" 日志 ({}) ", lines.len()));
    let inner = box_.inner(area);
    // Broken into rows here rather than by the paragraph: the end of the log is scrolled to
    // by counting rows, and these are the rows there are.
    let rows: Vec<Line> = lines
        .iter()
        .flat_map(|line| wrapped(line, inner.width as usize))
        .map(Line::from)
        .collect();
    // The end of the log is what is being said now.
    let scrolled = rows.len().saturating_sub(inner.height as usize) as u16;
    frame.render_widget(Paragraph::new(rows).scroll((scrolled, 0)), inner);
    frame.render_widget(box_, area);
}

/// `text` as rows of at most `width` cells: broken at a space where there is one to break at,
/// and wherever the room runs out otherwise.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    if width == 0 {
        rows.push(String::new());
        return rows;
    }
    // What stands on the row so far, and the word being read, which only stands on a row once
    // it is whole: a word moves to the next row rather than being broken, as long as it fits.
    let mut row = String::new();
    let mut used = 0;
    let mut word = String::new();
    let mut word_width = 0;
    for symbol in Line::raw(text).styled_graphemes(Style::new()) {
        let cells = symbol.symbol.cell_width() as usize;
        if symbol.symbol == " " {
            if used + word_width > width {
                ended(&mut rows, &mut row);
                used = 0;
            }
            row.push_str(&word);
            used += word_width;
            word.clear();
            word_width = 0;
            // A space with no room left on the row is where the row ends.
            if used < width {
                row.push(' ');
                used += 1;
            } else {
                ended(&mut rows, &mut row);
                used = 0;
            }
        } else {
            if word_width + cells > width {
                // The word alone is wider than a row: what is read of it is a row.
                if !row.is_empty() {
                    ended(&mut rows, &mut row);
                }
                row = std::mem::take(&mut word);
                used = word_width;
                word_width = 0;
            }
            word.push_str(symbol.symbol);
            word_width += cells;
        }
    }
    if used + word_width > width {
        ended(&mut rows, &mut row);
    }
    row.push_str(&word);
    ended(&mut rows, &mut row);
    rows
}

/// The row is over: what it ends with is not shown, and is not counted.
fn ended(rows: &mut Vec<String>, row: &mut String) {
    rows.push(std::mem::take(row).trim_end().to_string());
}

fn help(frame: &mut Frame, area: Rect) {
    let area = centred(area, 62.min(area.width), 12.min(area.height));
    frame.render_widget(Clear, area);
    let box_ = Block::bordered().title(" 帮助 ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let pages = format!("{}, Tab, 左右键", Tab::page_keys());
    let said = [
        ("全局", ""),
        (pages.as_str(), "切换页签"),
        ("r", "刷新当前页"),
        ("Ctrl+R", "重新打开指标流"),
        ("?", "帮助"),
        ("Esc", "关闭浮层，清除提示"),
        ("q, Ctrl+C", "退出"),
        ("连接画面", ""),
        ("Tab", "在地址与令牌之间切换"),
        ("Enter", "以画面上的地址与令牌连接"),
    ];
    let lines: Vec<Line> = said
        .iter()
        .map(|(keys, does)| {
            if does.is_empty() {
                Line::from(Span::styled(
                    *keys,
                    Style::new().add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::raw(format!("{keys:<14}")),
                    Span::styled(*does, dim()),
                ])
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use x_disk_spec::{
        BlockCacheStats, LocalMountState, LocalMountStatus, MetricsSnapshot, ResourceUsage,
    };

    use super::*;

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
        app.health = Some(x_disk_spec::HealthResponse {
            status: "ok".to_string(),
            version: "0.1.0".to_string(),
            mount_count: 2,
            database_kind: Some(x_disk_spec::DatabaseKind::Sqlite),
        });
        app.mounts = vec![
            x_disk_spec::MountInfo {
                mount_path: "/quark".to_string(),
                driver_kind: x_disk_spec::DriverKind::Quark,
                driver_id: "quark-quark".to_string(),
                proxy_id: None,
                capabilities: Default::default(),
                credential: Some(x_disk_spec::CredentialStatus {
                    state: x_disk_spec::CredentialState::Expired,
                    reason: Some("Cookie 已失效".to_string()),
                    expires_at_ms: None,
                }),
            },
            x_disk_spec::MountInfo {
                mount_path: "/r2".to_string(),
                driver_kind: x_disk_spec::DriverKind::S3,
                driver_id: "s3-r2".to_string(),
                proxy_id: Some("corp".to_string()),
                capabilities: Default::default(),
                credential: None,
            },
        ];
        app
    }

    /// Every screen draws on a small terminal and on an ordinary one, and says on it what it
    /// is there to say.
    #[test]
    fn every_screen_draws_on_a_small_terminal_and_on_an_ordinary_one() {
        let mut app = ready();
        for (width, height) in [(80, 24), (60, 20)] {
            for tab in [Tab::Overview, Tab::Logs] {
                app.tab = tab;
                let lines = drawn(&app, width, height);
                assert_eq!(lines.len(), height as usize);
                let said = joined(&lines);
                assert!(said.contains("x-disk v0.1.0"), "{width}x{height}:\n{said}");
                assert!(said.contains("指标流正常"), "{width}x{height}:\n{said}");
                assert!(said.contains("日志"), "{width}x{height}:\n{said}");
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
            format!(
                " x-disk v0.1.0-5-g0b4d9a9-dirty  http://x-disk.example.internal:18099{status}"
            )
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

    /// The help says what there is to press, over whatever was drawn.
    #[test]
    fn the_help_says_what_there_is_to_press() {
        let mut app = ready();
        app.help = true;
        let said = joined(&drawn(&app, 80, 24));
        assert!(said.contains("帮助"), "{said}");
        assert!(said.contains("Ctrl+R"), "{said}");
        assert!(said.contains("退出"), "{said}");
        // Only the pages there are said, not the keys of those still to come.
        assert!(said.contains("1/6, Tab, 左右键"), "{said}");
    }
}
