//! The page of the proxies the server keeps: the table of them, and what there is to know of
//! the one that is picked. Whether a password is kept is said; the password never is.

use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use x_disk_spec::ProxySummary;

use super::{counted, dim, keen, laid};
use crate::tui::app::App;

/// The rows the block of the proxy that is picked takes, its border counted.
const SAID: u16 = 7;

pub(super) fn draw(app: &App, frame: &mut Frame, body: Rect) {
    let inner = body.inner(Margin::new(1, 0));
    // Where the server keeps no proxies there is one thing to say, and the room to say it in.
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
    let all = app.proxies.as_ref().map_or(0, |kept| kept.proxies.len());
    let kept = app.proxies_listed();
    // What there is to say when there is nothing to list.
    let listed = match (app.keeps(), app.proxies.as_ref(), kept.is_empty()) {
        // The server keeps no proxies without a database (`vfs-semantics.md`, section 7).
        (Some(false), _, _) => Err("服务端以无库模式运行，不保存代理"),
        (_, None, _) => Err("正在读取代理列表…"),
        // Only what the filter lets through is listed: what there is, is said of it.
        (_, Some(proxies), true) if proxies.proxies.is_empty() => Err("没有代理，按 a 新增"),
        (_, Some(_), true) => Err("没有符合这个字的"),
        _ => Ok(kept.as_slice()),
    };
    let (rows, widths): (Vec<Row>, Vec<Constraint>) = match listed {
        // One thing to say, over the whole room the columns would take.
        Err(said) => (
            vec![Row::new(["", said]).style(dim())],
            vec![Constraint::Length(2), Constraint::Min(0)],
        ),
        Ok(proxies) => {
            let rows = proxies
                .iter()
                .enumerate()
                .map(|(at, proxy)| {
                    // The row that is picked stands out, and is marked where every row is
                    // alike.
                    let marked = at == app.picked;
                    Row::new(vec![
                        Cell::from(if marked { "›" } else { " " }),
                        Cell::from(proxy.id.clone()),
                        Cell::from(proxy.name.clone()),
                        Cell::from(proxy.protocol.scheme()),
                        Cell::from(format!("{}:{}", proxy.host, proxy.port)),
                        // That a password is kept is said; what it is never is.
                        Cell::from(if proxy.has_password {
                            "已保存"
                        } else {
                            "—"
                        }),
                    ])
                    .style(if marked {
                        Style::new().add_modifier(Modifier::BOLD)
                    } else {
                        Style::new()
                    })
                })
                .collect();
            let widths = vec![
                // The address is what has to be read whole, on the smallest screen too; the
                // name and the id are said again of the one that is picked.
                Constraint::Length(2),
                Constraint::Length(10),
                Constraint::Min(8),
                Constraint::Length(9),
                Constraint::Min(16),
                Constraint::Length(7),
            ];
            (rows, widths)
        }
    };
    let table = Table::new(rows, widths);
    // The names of the columns stand over what is listed, not over one thing to say.
    let table = match listed {
        Ok(_) => table.header(Row::new(["", "标识", "名称", "协议", "地址", "密码"]).style(dim())),
        Err(_) => table,
    };
    let box_ = Block::bordered().title(format!(" 代理 {} ", counted(app, kept.len(), all)));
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

/// Who the proxy lets in: a username, a password, both or neither.
fn lets_in(proxy: &ProxySummary) -> &'static str {
    match (proxy.username.is_some(), proxy.has_password) {
        (true, true) => "用户名和密码",
        (true, false) => "只有用户名",
        (false, true) => "只有密码",
        (false, false) => "无",
    }
}

/// What there is to know of the proxy that is picked, and what Enter does to it.
fn picked(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered().title(" 所选代理 ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let Some(proxy) = app.picked_proxy() else {
        frame.render_widget(Paragraph::new("按 a 新增一个代理").style(dim()), inner);
        return;
    };
    let known = |what: &str| Span::styled(format!("{} ", laid(what, 8)), dim());
    let or_dash = |said: &Option<String>| said.clone().unwrap_or_else(|| "—".to_string());
    let lines = vec![
        Line::from(vec![
            known("地址"),
            Span::raw(format!("{}:{}", proxy.host, proxy.port)),
        ]),
        Line::from(vec![
            known("认证"),
            Span::raw(lets_in(proxy)),
            Span::styled(
                if proxy.has_password {
                    "；密码已加密保存，留空保持不变"
                } else {
                    ""
                },
                dim(),
            ),
        ]),
        Line::from(vec![known("不走代理"), Span::raw(or_dash(&proxy.no_proxy))]),
        Line::from(vec![known("说明"), Span::raw(or_dash(&proxy.description))]),
        Line::from(Span::styled("按 Enter 编辑，按 d 删除", keen())),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
