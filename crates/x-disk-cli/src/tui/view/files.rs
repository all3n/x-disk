//! The page of the files: what is in the directory, what the list is filtered by, and what is
//! on its way between this host and the server.

use std::time::{SystemTime, UNIX_EPOCH};

use ratatui::buffer::CellWidth;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use x_disk_spec::{EntryKind, EntryMeta};

use super::{counted, dim, keen};
use crate::tui::app::{App, Entries};
use crate::tui::format;
use crate::tui::transfer::{Came, Stand, Transfer, Way};

/// The rows the panel of the transfers takes while there are any, its border counted: what
/// goes now, and what waits.
const PANEL: u16 = 4;

/// How wide the bar of how far a transfer has got is, its brackets counted.
const BAR: usize = 14;

pub(super) fn draw(app: &App, frame: &mut Frame, body: Rect) {
    let inner = body.inner(Margin::new(1, 0));
    // The panel is there once anything was ever carried, and says what came of the last.
    let panel = if app.transfers.is_empty() {
        0
    } else {
        PANEL.min(inner.height)
    };
    let areas = Layout::vertical([Constraint::Min(0), Constraint::Length(panel)]).split(inner);
    // What the page lists is found the once for the frame, and when it is now is read the
    // once: a directory may hold a great deal more than the screen has rows.
    let (listed, now_ms) = (app.entries_listed(), now_ms());
    list(app, frame, areas[0], &listed, now_ms);
    if panel > 0 {
        transfers(app, frame, areas[1]);
    }
}

/// The title of the list: where it is, how much is listed of how much is there, and the word
/// looked for.
fn titled(app: &App, listed: usize) -> String {
    let all = app.entries.as_ref().map_or(0, Entries::len);
    format!(" {} {} ", app.at, counted(app, listed, all))
}

fn list(app: &App, frame: &mut Frame, area: Rect, listed: &[&EntryMeta], now_ms: i64) {
    // What there is to say when there is nothing to list.
    let said = match app.entries.as_ref() {
        None if app.unreadable => Some("没能读取，按 r 再试".to_string()),
        None => Some("正在读取…".to_string()),
        Some(entries) if listed.is_empty() => Some(if entries.is_empty() {
            "目录是空的".to_string()
        } else {
            "没有符合这个字的".to_string()
        }),
        Some(_) => None,
    };
    // What a name has: the row, less the mark, the size, when it was changed, the lines
    // between the columns and the edges of the box. A longer name gives way to an ellipsis.
    let named = area.width.saturating_sub(32);
    let (rows, widths): (Vec<Row>, Vec<Constraint>) = match &said {
        // One thing to say, over the whole room the columns would take.
        Some(said) => (
            vec![Row::new(["", said.as_str()]).style(dim())],
            vec![Constraint::Length(2), Constraint::Min(0)],
        ),
        None => {
            // The row that is picked stays in the table as the table is scrolled to it. Only
            // the rows that are on the screen are made: a directory may hold thirty thousand
            // files, and the screen has twenty rows.
            let room = area.height.saturating_sub(3) as usize;
            let first = app
                .picked
                .saturating_add(1)
                .saturating_sub(room)
                .min(listed.len().saturating_sub(room));
            let rows = listed
                .iter()
                .enumerate()
                .skip(first)
                .take(room)
                .map(|(at, entry)| {
                    // The row that is picked stands out, and is marked where every row is
                    // alike. A directory is said to be one by the slash behind its name.
                    let marked = at == app.picked;
                    let (name, mood) = match entry.kind {
                        EntryKind::Directory => (
                            // The slash behind the name takes a cell of its own.
                            format!("{}/", cut(&entry.name, named.saturating_sub(1))),
                            Style::new().add_modifier(Modifier::BOLD),
                        ),
                        EntryKind::File => (cut(&entry.name, named), Style::new()),
                    };
                    Row::new(vec![
                        Cell::from(if marked { "›" } else { " " }),
                        Cell::from(name).style(mood),
                        Cell::from(if entry.kind == EntryKind::File {
                            format::bytes(entry.size)
                        } else {
                            "—".to_string()
                        }),
                        Cell::from(
                            entry
                                .modified_at_ms
                                .map(|changed_at_ms| ago(changed_at_ms, now_ms))
                                .unwrap_or_else(|| "—".to_string()),
                        ),
                    ])
                    .style(if marked {
                        Style::new().add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                    })
                })
                .collect();
            let widths = vec![
                Constraint::Length(2),
                Constraint::Min(20),
                Constraint::Length(11),
                Constraint::Length(14),
            ];
            (rows, widths)
        }
    };
    let mut table =
        Table::new(rows, widths).block(Block::bordered().title(titled(app, listed.len())));
    if said.is_none() {
        table = table.header(Row::new(["", "名称", "大小", "修改"]).style(dim()));
    }
    // The rows are the window on the list, and it starts at the top of the table.
    frame.render_stateful_widget(table, area, &mut TableState::default());
}

/// Now, in milliseconds since the epoch.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

/// When something was changed, as said from `now_ms`: `3 分钟 前`; a day and more in days
/// alone.
fn ago(changed_at_ms: i64, now_ms: i64) -> String {
    let age = (now_ms - changed_at_ms).max(0) as u64;
    if age < 1000 {
        "刚刚".to_string()
    } else if age >= 100 * 86_400_000 {
        format!("{} 天 前", age / 86_400_000)
    } else {
        format!("{} 前", format::lasted(age))
    }
}

/// The panel of the transfers: the one that goes now, with how far it is, and what waits.
fn transfers(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered().title(format!(" 传输 ({}) ", app.transfers.len()));
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let going = app
        .transfers
        .iter()
        .find(|transfer| transfer.how == Stand::Going);
    let waiting: Vec<&Transfer> = app
        .transfers
        .iter()
        .filter(|transfer| transfer.how == Stand::Waiting)
        .collect();
    let mut lines = Vec::new();
    // What goes now; and once nothing does, what came of what went last.
    if let Some(transfer) = going.or_else(|| app.transfers.last()) {
        lines.push(said_of(transfer, inner.width));
    }
    if !waiting.is_empty() {
        let names: Vec<String> = waiting
            .iter()
            .map(|transfer| {
                format!(
                    "{} {}",
                    match transfer.way {
                        Way::Up => "上传",
                        Way::Down => "下载",
                    },
                    transfer.name()
                )
            })
            .collect();
        lines.push(Line::styled(
            cut(
                &format!("排队 {} 个：{}", waiting.len(), names.join("、")),
                inner.width,
            ),
            dim(),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// What is said of one transfer on a row `width` cells wide.
fn said_of(transfer: &Transfer, width: u16) -> Line<'static> {
    let way = match transfer.way {
        Way::Up => "上传",
        Way::Down => "下载",
    };
    match &transfer.how {
        Stand::Going => {
            let filled = transfer
                .percent()
                .map_or(0, |percent| (percent as usize * (BAR - 2)) / 100)
                .min(BAR - 2);
            let bar = format!("[{}{}]", "#".repeat(filled), ".".repeat(BAR - 2 - filled));
            let how_far = match transfer.total {
                Some(total) => format!("{}/{}", format::bytes(transfer.done), format::bytes(total)),
                None => format::bytes(transfer.done),
            };
            // What is said besides the name: the mark, the way, the bar, and how far.
            let besides = 2 + way.cell_width() + 1 + 2 + BAR as u16 + 1 + how_far.cell_width();
            Line::from(vec![
                Span::raw("› "),
                Span::styled(way, keen()),
                Span::raw(" "),
                Span::raw(cut(transfer.name(), width.saturating_sub(besides))),
                Span::raw("  "),
                Span::styled(bar, keen()),
                Span::raw(" "),
                Span::raw(how_far),
            ])
        }
        Stand::Waiting => Line::styled(
            format!(
                "  排队{way} {}",
                cut(transfer.name(), width.saturating_sub(12))
            ),
            dim(),
        ),
        // What came of it; why it did not, the note at the bottom and the log say.
        Stand::Ended(came) => {
            let (said, mood) = match came {
                Came::Well => (format!("  已{way} "), Style::new()),
                Came::Stopped => (format!("  已取消{way} "), dim()),
                Came::Badly(_) => (format!("  没能{way} "), Style::new().fg(Color::Red)),
            };
            Line::styled(
                format!("{said}{}", cut(transfer.name(), width.saturating_sub(12))),
                mood,
            )
        }
    }
}

/// `text` from its start, in at most `cells` cells; where it does not fit, what does not
/// gives way to an ellipsis.
fn cut(text: &str, cells: u16) -> String {
    if cells == 0 {
        return String::new();
    }
    let mut kept = String::new();
    let mut used = 0;
    for typed in text.chars() {
        let wide = typed.encode_utf8(&mut [0; 4]).cell_width();
        if used + wide > cells {
            break;
        }
        kept.push(typed);
        used += wide;
    }
    if kept.chars().count() == text.chars().count() {
        return kept;
    }
    // The ellipsis takes a cell of its own.
    while kept.cell_width() + 1 > cells {
        kept.pop();
    }
    format!("{kept}…")
}
