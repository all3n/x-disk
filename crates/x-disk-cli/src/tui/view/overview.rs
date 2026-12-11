//! The overview: the mounts and what became of their credentials, what the block cache is
//! doing, what the server and its host are using, and the mount on the host.

use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, Wrap};
use ratatui::Frame;
use x_disk_spec::{CredentialState, CredentialStatus, LocalMountState, LocalMountStatus};

use super::{dim, wrapped};
use crate::tui::app::App;
use crate::tui::format;

/// The most mounts listed before the rest are only counted.
const LISTED: u16 = 6;

pub(super) fn draw(app: &App, frame: &mut Frame, body: Rect) {
    let inner = body.inner(Margin::new(1, 0));
    // Until the server has said whether its host can mount, the block says it is being asked:
    // that can take a while, and the page is not to jump when it is answered.
    let host = match app.local.as_ref() {
        Some(local) if local.supported => Some(host_lines(local, inner.width)),
        Some(_) => None,
        None => Some(vec![Line::styled("读取中…", dim())]),
    };
    // What each part at least takes: the mounts with a row of them, the lower row with four
    // lines, and the mount on the host with two. What is left goes to the rows of the mounts,
    // up to `LISTED`, and then to what the mount on the host has to say.
    let least = 3 + 6 + if host.is_some() { 4 } else { 0 };
    let spare = inner.height.saturating_sub(least);
    let listed = (app.mounts.len().max(1) as u16).min(LISTED).min(1 + spare);
    let host_height = host.as_ref().map_or(0, |lines| {
        (lines.len() as u16 + 2)
            .max(4)
            .min(4 + spare - (listed - 1))
    });
    let areas = Layout::vertical([
        Constraint::Length(3 + listed),
        Constraint::Min(6),
        Constraint::Length(host_height),
    ])
    .split(inner);
    mounts(app, frame, areas[0], listed);
    let lower = Layout::horizontal([Constraint::Min(20); 3]).split(areas[1]);
    cache(app, frame, lower[0]);
    resources(app, frame, lower[1]);
    rate(app, frame, lower[2]);
    if let Some(lines) = host {
        let box_ = Block::bordered().title(" 本地挂载 ");
        frame.render_widget(Paragraph::new(lines), box_.inner(areas[2]));
        frame.render_widget(box_, areas[2]);
    }
}

fn mounts(app: &App, frame: &mut Frame, area: Rect, listed: u16) {
    let order = app.mounts_to_see_to();
    let unlisted = order.len().saturating_sub(listed as usize);
    let server = app
        .health
        .as_ref()
        .map(|health| format!(" · 服务端 {}", health.version))
        .unwrap_or_default();
    let rest = if unlisted > 0 {
        format!(" · 另有 {unlisted} 个放不下")
    } else {
        String::new()
    };
    let title = format!(" 挂载 ({}){server}{rest} ", app.mounts.len());
    let header = Row::new(["路径", "驱动", "读写", "代理", "凭据"]).style(dim());
    let rows: Vec<Row> = if order.is_empty() {
        vec![Row::new(["没有挂载"])]
    } else {
        order
            .iter()
            .take(listed as usize)
            .map(|mount| {
                let (said, style) = credential(mount.credential.as_ref());
                Row::new(vec![
                    Cell::from(mount.mount_path.clone()),
                    Cell::from(format!("{:?}", mount.driver_kind).to_lowercase()),
                    Cell::from(if mount.capabilities.supports_write {
                        "读写"
                    } else {
                        "只读"
                    }),
                    Cell::from(mount.proxy_id.clone().unwrap_or_else(|| "-".to_string())),
                    Cell::from(said).style(style),
                ])
            })
            .collect()
    };
    let widths = [
        Constraint::Length(16),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Length(10),
        Constraint::Min(0),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .block(Block::bordered().title(title));
    frame.render_widget(table, area);
}

/// What is said of a mount's credentials, and how (`vfs-semantics.md`, section 15).
fn credential(status: Option<&CredentialStatus>) -> (String, Style) {
    let (said, color) = match status {
        None => return ("—".to_string(), dim()),
        Some(status) => match status.state {
            CredentialState::Valid => ("正常".to_string(), Color::Green),
            CredentialState::Expiring => ("即将过期".to_string(), Color::Yellow),
            CredentialState::Expired => (
                match &status.reason {
                    Some(reason) => format!("已失效: {reason}"),
                    None => "已失效".to_string(),
                },
                Color::Red,
            ),
            CredentialState::Unknown => ("未核对".to_string(), Color::DarkGray),
        },
    };
    (said, Style::new().fg(color))
}

fn cache(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered().title(" 块缓存 ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let lines: Vec<Line> = match app
        .metrics
        .latest
        .as_ref()
        .and_then(|snapshot| snapshot.block_cache.as_ref())
        .filter(|cache| cache.enabled)
    {
        None if app.metrics.latest.is_none() => vec![Line::from("读取中…")],
        None => vec![
            Line::from("未启用"),
            Line::styled("x-disk serve --cache-dir <DIR>", dim()),
        ],
        Some(cache) => {
            let filled = if cache.capacity_bytes > 0 {
                (cache.stored_bytes as f64 / cache.capacity_bytes as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            vec![
                Line::from(format!(
                    "命中率 {}",
                    app.metrics
                        .hit_share()
                        .map(format::percent)
                        .unwrap_or_else(|| "—".to_string())
                )),
                // As wide as the block.
                Line::from(bar(filled, inner.width.saturating_sub(2) as usize)),
                Line::from(format!(
                    "{} / {}",
                    format::bytes(cache.stored_bytes),
                    format::bytes(cache.capacity_bytes)
                )),
                Line::from(format!(
                    "命中 {}  未命中 {}",
                    format::grouped(cache.hits),
                    format::grouped(cache.misses)
                )),
                Line::from(format!(
                    "淘汰 {}  错误 {}",
                    format::grouped(cache.evicted_blocks),
                    format::grouped(cache.errors)
                )),
            ]
        }
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// `[#####.....]`, the `#` a `share` of the room in it.
fn bar(share: f64, room: usize) -> String {
    let room = room.max(2);
    let filled = ((share * (room - 2) as f64).round() as usize).clamp(0, room - 2);
    format!("[{}{}]", "#".repeat(filled), ".".repeat(room - 2 - filled))
}

fn resources(app: &App, frame: &mut Frame, area: Rect) {
    let database = app
        .health
        .as_ref()
        .and_then(|health| health.database_kind)
        .map(|kind| format!(" · 数据库 {}", format!("{kind:?}").to_lowercase()))
        .unwrap_or_default();
    let box_ = Block::bordered().title(format!(" 资源{database} "));
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let lines: Vec<Line> = match app.metrics.latest.as_ref() {
        None => vec![Line::from("读取中…")],
        Some(snapshot) => {
            let used = &snapshot.resources;
            vec![
                Line::from(format!(
                    "进程 CPU {}",
                    format::percent(used.cpu_percent / 100.0)
                )),
                Line::from(format!("内存 {}", format::bytes(used.memory_rss_bytes))),
                Line::from(format!(
                    "主机 CPU {}",
                    format::percent(used.host_cpu_percent / 100.0)
                )),
                memory(used.host_memory_used_bytes, used.host_memory_total_bytes),
                Line::from(format!("运行 {}", format::lasted(used.uptime_ms))),
            ]
        }
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// The memory of the host as `23 / 46 GiB`; each in its own unit while they differ.
fn memory(used: u64, total: u64) -> Line<'static> {
    let (used, used_unit) = format::parts(used);
    let (total, total_unit) = format::parts(total);
    let said = if used_unit == total_unit {
        format!("内存 {used} / {total} {used_unit}")
    } else {
        format!("内存 {used} {used_unit} / {total} {total_unit}")
    };
    Line::from(said)
}

fn rate(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered().title(" 速率 (5 分钟) ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let lines: Vec<Line> = match app.metrics.latest.as_ref() {
        None => vec![Line::from("读取中…")],
        Some(snapshot) => match snapshot.block_cache.as_ref().filter(|c| c.enabled) {
            // Only what goes through the block cache is counted, so only then is there a rate.
            None => vec![
                Line::from("没有可计的速率"),
                Line::styled("块缓存未启用", dim()),
            ],
            Some(cache) => vec![
                Line::styled(
                    app.metrics.spark(inner.width as usize),
                    Style::new().fg(Color::Cyan),
                ),
                Line::from(vec![
                    Span::raw("现在 "),
                    Span::styled(
                        app.metrics
                            .rate()
                            .map(format::per_second)
                            .unwrap_or_else(|| "—".to_string()),
                        Style::new().add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(format!("累计 {}", format::bytes(cache.bytes_served))),
            ],
        },
    };
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// What is said of the mount on the host: how it stands, and whether FUSE is there to mount
/// it with, each broken into rows of `width` cells.
fn host_lines(host: &LocalMountStatus, width: u16) -> Vec<Line<'static>> {
    let via = |how: Option<x_disk_spec::LocalMountVia>| {
        how.map(|how| format!("{how:?}").to_lowercase())
            .unwrap_or_default()
    };
    let (said, color) = match host.state {
        LocalMountState::Unmounted => (
            format!("未挂载，默认挂到 {}", host.default_target),
            Color::DarkGray,
        ),
        LocalMountState::Mounting => ("挂载中…".to_string(), Color::Yellow),
        LocalMountState::Mounted => (
            format!(
                "已挂载 {}，走 {}",
                host.target.clone().unwrap_or_default(),
                via(host.effective_via.or(host.configured_via))
            ),
            Color::Green,
        ),
        LocalMountState::Error => (
            format!("出错：{}", host.last_error.clone().unwrap_or_default()),
            Color::Red,
        ),
    };
    let fuse = if host.fuse_ready {
        format!(
            "FUSE 可用，可走的路线：{}",
            host.supported_vias
                .iter()
                .map(|how| format!("{how:?}").to_lowercase())
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        host.fuse_hint
            .clone()
            .unwrap_or_else(|| "FUSE 不可用".to_string())
    };
    let mut lines: Vec<Line> = wrapped(&said, width as usize)
        .into_iter()
        .map(|row| Line::styled(row, Style::new().fg(color)))
        .collect();
    lines.extend(
        wrapped(&fuse, width as usize)
            .into_iter()
            .map(|row| Line::styled(row, dim())),
    );
    lines
}
