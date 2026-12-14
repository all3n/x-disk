//! The page of the mounts: the table of them, and what there is to know of the one that is
//! picked.

use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use x_disk_spec::CredentialState;

use super::{counted, credential, dim, keen};
use crate::tui::app::{tag, App};

/// The rows the block of the mount that is picked takes, its border counted.
const SAID: u16 = 7;

pub(super) fn draw(app: &App, frame: &mut Frame, body: Rect) {
    let inner = body.inner(Margin::new(1, 0));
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
    let order = app.mounts_listed();
    let header = Row::new(["", "路径", "驱动", "读写", "代理", "凭据"]).style(dim());
    let mut widths = [
        Constraint::Length(2),
        Constraint::Length(16),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Length(10),
        Constraint::Min(0),
    ];
    let rows: Vec<Row> = if order.is_empty() {
        // One thing to say, over the room the columns would take.
        widths[1] = Constraint::Min(0);
        let said = if app.mounts.is_empty() {
            "没有挂载，按 a 新增"
        } else {
            "没有符合这个字的"
        };
        vec![Row::new(["", said]).style(dim())]
    } else {
        order
            .iter()
            .enumerate()
            .map(|(at, mount)| {
                let (said, mood) = credential(mount.credential.as_ref());
                // The row that is picked stands out, and is marked where every row is alike.
                let marked = at == app.picked;
                Row::new(vec![
                    Cell::from(if marked { "›" } else { " " }),
                    Cell::from(mount.mount_path.clone()),
                    Cell::from(tag(mount.driver_kind)),
                    Cell::from(if mount.capabilities.supports_write {
                        "读写"
                    } else {
                        "只读"
                    }),
                    Cell::from(mount.proxy_id.clone().unwrap_or_else(|| "-".to_string())),
                    Cell::from(said).style(mood),
                ])
                .style(if marked {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                })
            })
            .collect()
    };
    let table = Table::new(rows, widths)
        .header(header)
        .block(Block::bordered().title(format!(
            " 挂载 {} ",
            counted(app, order.len(), app.mounts.len())
        )));
    // The row that is picked stays in the table as the table is scrolled to it.
    let room = area.height.saturating_sub(3) as usize;
    let first = app
        .picked
        .saturating_add(1)
        .saturating_sub(room)
        .min(order.len().saturating_sub(room));
    frame.render_stateful_widget(table, area, &mut TableState::default().with_offset(first));
}

/// What there is to know of the mount that is picked, and what Enter does to it.
fn picked(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered().title(" 所选挂载 ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let Some(mount) = app.picked_mount() else {
        frame.render_widget(Paragraph::new("按 a 新增一个挂载").style(dim()), inner);
        return;
    };
    let known = |what: &str| Span::styled(format!("{what:<5}"), dim());
    let mut lines = vec![
        Line::from(vec![
            known("驱动"),
            Span::raw(format!("{} ({})", mount.driver_id, tag(mount.driver_kind))),
        ]),
        Line::from(vec![
            known("代理"),
            Span::raw(mount.proxy_id.clone().unwrap_or_else(|| "无".to_string())),
        ]),
        Line::from(vec![known("路径"), Span::raw(mount.mount_path.clone())]),
    ];
    // The credentials say how they stand; the reason is said once, here, whole.
    let expired = mount
        .credential
        .as_ref()
        .is_some_and(|status| status.state == CredentialState::Expired);
    let (said, mood) = credential(mount.credential.as_ref());
    let mut spans = vec![known("凭据"), Span::styled(said, mood)];
    if !expired {
        if let Some(reason) = mount
            .credential
            .as_ref()
            .and_then(|status| status.reason.as_ref())
        {
            spans.push(Span::styled(format!("：{reason}"), dim()));
        }
    }
    lines.push(Line::from(spans));
    lines.push(Line::from(Span::styled(
        if expired {
            "按 Enter 重新授权，按 d 删除"
        } else {
            "按 Enter 查看或编辑，按 d 删除"
        },
        keen(),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
