//! The page of the secrets the server keeps: their keys, and what there is to know of the
//! one that is picked. A value is never here: the server does not say what one is.

use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;

use super::{counted, dim, keen, laid};
use crate::tui::app::App;
use crate::tui::format::lasted;

/// The rows the block of the secret that is picked takes, its border counted.
const SAID: u16 = 6;

pub(super) fn draw(app: &App, frame: &mut Frame, body: Rect) {
    let inner = body.inner(Margin::new(1, 0));
    // Where the server keeps no secrets there is one thing to say, and the room to say it in.
    if app.keeps() == Some(false) {
        return table(app, frame, inner);
    }
    // The block of what is picked keeps its rows; what is left goes to the table.
    let areas = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(SAID.min(inner.height)),
    ])
    .split(inner);
    table(app, frame, areas[0]);
    picked(app, frame, areas[1]);
}

fn table(app: &App, frame: &mut Frame, area: Rect) {
    let all = app.secrets.as_ref().map_or(0, |kept| kept.secrets.len());
    let kept = app.secrets_listed();
    // What there is to say when there is nothing to list.
    let listed = match (app.keeps(), app.secrets.as_ref(), kept.is_empty()) {
        // The server keeps no secrets without a database (`vfs-semantics.md`, section 7).
        (Some(false), _, _) => Err("服务端以无库模式运行，不保存密钥"),
        (_, None, _) => Err("正在读取密钥列表…"),
        // Only what the filter lets through is listed: what there is, is said of it.
        (_, Some(secrets), true) if secrets.secrets.is_empty() => Err("没有密钥，按 a 新增"),
        (_, Some(_), true) => Err("没有符合这个字的"),
        _ => Ok(kept.as_slice()),
    };
    let (rows, widths): (Vec<Row>, Vec<Constraint>) = match listed {
        // One thing to say, over the whole room the columns would take.
        Err(said) => (
            vec![Row::new(["", said]).style(dim())],
            vec![Constraint::Length(2), Constraint::Min(0)],
        ),
        Ok(secrets) => {
            let rows = secrets
                .iter()
                .enumerate()
                .map(|(at, secret)| {
                    // The row that is picked stands out, and is marked where every row is
                    // alike.
                    let marked = at == app.picked;
                    Row::new(vec![
                        Cell::from(if marked { "›" } else { " " }),
                        Cell::from(secret.key.clone()),
                        Cell::from(secret.description.clone().unwrap_or_default()),
                        Cell::from(when(app.secrets_read_at_ms, secret.updated_at_ms)),
                    ])
                    .style(if marked {
                        Style::new().add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                    })
                })
                .collect();
            let widths = vec![
                // The key is said again, whole, of the one that is picked: what is left
                // after the other columns goes to the description.
                Constraint::Length(2),
                Constraint::Length(20),
                Constraint::Min(12),
                Constraint::Length(17),
            ];
            (rows, widths)
        }
    };
    let table = Table::new(rows, widths);
    // The names of the columns stand over what is listed, not over one thing to say.
    let table = match listed {
        Ok(_) => table.header(Row::new(["", "键", "说明", "更新"]).style(dim())),
        Err(_) => table,
    };
    let box_ = Block::bordered().title(format!(" 密钥 {} ", counted(app, kept.len(), all)));
    // The row that is picked stays in the table as the table is scrolled to it.
    let room = area.height.saturating_sub(3) as usize;
    let first = app
        .picked
        .saturating_add(1)
        .saturating_sub(room)
        .min(kept.len().saturating_sub(room));
    frame.render_stateful_widget(
        table.block(box_),
        area,
        &mut TableState::default().with_offset(first),
    );
}

/// When the secret was last changed, as said against when the list was read: `3 分钟 前`.
fn when(read_at_ms: i64, changed_at_ms: i64) -> String {
    let age = read_at_ms.saturating_sub(changed_at_ms).max(0) as u64;
    // A hundred days and more are days, and only days: the column is so wide.
    if age >= 100 * 86_400_000 {
        format!("{} 天 前", age / 86_400_000)
    } else {
        format!("{} 前", lasted(age))
    }
}

/// What there is to know of the secret that is picked, and what Enter does to it.
fn picked(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered().title(" 所选密钥 ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let Some(secret) = app.picked_secret() else {
        frame.render_widget(Paragraph::new("按 a 新增一个密钥").style(dim()), inner);
        return;
    };
    let known = |what: &str| Span::styled(format!("{} ", laid(what, 4)), dim());
    let lines = vec![
        Line::from(vec![known("键"), Span::raw(secret.key.clone())]),
        Line::from(vec![
            known("说明"),
            Span::raw(
                secret
                    .description
                    .clone()
                    .unwrap_or_else(|| "—".to_string()),
            ),
        ]),
        Line::from(vec![
            known("更新"),
            Span::raw(when(app.secrets_read_at_ms, secret.updated_at_ms)),
        ]),
        // The value is never said back, so to change it is to write it again.
        Line::from(Span::styled(
            "按 Enter 更新，值要重新输入；按 d 删除",
            keen(),
        )),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
