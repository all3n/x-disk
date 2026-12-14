//! What is drawn over the page: the forms, the confirmations, and the list of the secrets
//! the server keeps.

use ratatui::buffer::CellWidth;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::Frame;
use x_disk_spec::{DriverSchemaDescriptor, EntryKind, LocalMountStatus, SecretListResponse};

use super::super::app::{tag, App, Ask, Deleting, HostForm, Kept, KeptForm, MountForm, Sheet};
use super::{dim, keen, laid, opened, wrapped};

/// The form of a mount: what is wrong with the one that is there, when the drive refused its
/// credentials; then the fields, what the one that has the keys is for, and what to press.
pub(super) fn mount(
    frame: &mut Frame,
    area: Rect,
    form: &MountForm,
    schemas: &[DriverSchemaDescriptor],
) {
    let Some(kind) = form.kind else {
        return drives(frame, area, form, schemas);
    };
    let (title, color) = match &form.existing {
        Some(existing) if existing.refused.is_some() => {
            (format!("重新授权 {}", existing.mount_path), Color::Yellow)
        }
        Some(existing) => (format!("编辑挂载 {}", existing.mount_path), Color::Cyan),
        None => (
            format!("新增挂载 · {}", schemas[kind].display_name),
            Color::Cyan,
        ),
    };
    // The drive refused the credentials: what is written is a new authorization.
    let refused = form
        .existing
        .as_ref()
        .and_then(|existing| existing.refused.as_ref())
        .map(|why| format!("网盘拒绝了凭据：{why}"));
    sheet(frame, area, &title, color, refused.as_deref(), form, true);
}

/// The form of a secret or a proxy of the server's.
pub(super) fn kept(frame: &mut Frame, area: Rect, form: &KeptForm) {
    let title = match &form.existing {
        Some(named) => {
            let verb = match form.kept {
                // A value is never said back: to change a secret is to write it again.
                Kept::Secret => "更新密钥",
                Kept::Proxy => "编辑代理",
            };
            format!("{verb} {named}")
        }
        None => format!("新增{}", form.kept.called()),
    };
    sheet(frame, area, &title, Color::Cyan, None, form, false);
}

/// A form, whoever's fields they are: what is the matter, then the fields, what the one that
/// has the keys is for, and what to press. Where secrets of the server's can be referred to,
/// that key is said.
fn sheet(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    color: Color,
    the_matter: Option<&str>,
    form: &impl Sheet,
    refers: bool,
) {
    let inner = opened(frame, area, 76, 20, title, color);
    let rows = Layout::vertical([
        Constraint::Length(u16::from(the_matter.is_some()) * 2),
        Constraint::Min(1),
        Constraint::Length(2),
        Constraint::Length(u16::from(form.said_wrong().is_some()) * 2),
        // Two rows, for all there is to press fits in one only on a wide screen.
        Constraint::Length(2),
    ])
    .split(inner);
    if let Some(why) = the_matter {
        frame.render_widget(
            Paragraph::new(why)
                .style(Style::new().fg(Color::Yellow))
                .wrap(Wrap { trim: false }),
            rows[0],
        );
    }
    fields(frame, rows[1], form);
    // What the field that has the keys is for.
    frame.render_widget(
        Paragraph::new(
            form.stops()
                .iter()
                .find(|stop| **stop == form.focused())
                .and_then(|stop| form.said(*stop))
                .unwrap_or_default(),
        )
        .style(dim())
        .wrap(Wrap { trim: false }),
        rows[2],
    );
    if let Some(wrong) = form.said_wrong() {
        frame.render_widget(
            Paragraph::new(wrong)
                .style(Style::new().fg(Color::Red))
                .wrap(Wrap { trim: false }),
            rows[3],
        );
    }
    let keys = if refers {
        "Tab 下一字段   Space 勾选或切换   Ctrl+Y 引用密钥"
    } else {
        "Tab 下一字段   Space 勾选或切换"
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(keys, dim()),
            Line::styled("Enter 保存   Esc 取消", dim()),
        ]),
        rows[4],
    );
}

/// The fields of the form, with the one that has the keys in the middle of the room as far as
/// the ends of the form allow.
fn fields(frame: &mut Frame, area: Rect, form: &impl Sheet) {
    let stops = form.stops();
    // The names of the fields stand in a column as wide as the longest of them, as long as
    // that leaves a field room to be written in.
    let named = stops
        .iter()
        .map(|stop| form.label(*stop).cell_width())
        .max()
        .unwrap_or(0)
        + 2;
    let named = named.min(area.width.saturating_sub(LEAST_WRITTEN + SAID_OF));
    let at = stops.iter().position(|stop| *stop == form.focused());
    let room = area.height as usize;
    let first = at
        .unwrap_or(0)
        .saturating_sub(room / 2)
        .min(stops.len().saturating_sub(room));
    for (index, stop) in stops.iter().enumerate().skip(first).take(room) {
        let row = Rect::new(area.x, area.y + (index - first) as u16, area.width, 1);
        let label = form.label(*stop);
        // What is written takes the bracket; a flag or a choice shows as it stands.
        let filled = match form.mark_shown(*stop) {
            Some(shown) => Some(Filled::Shown(shown)),
            None => form
                .shown(*stop, 34)
                .map(|(text, cursor)| Filled::Written(text, cursor)),
        };
        one(
            frame,
            row,
            named,
            &label,
            filled,
            form.mark(*stop),
            *stop == form.focused(),
        );
    }
}

/// What stands in a field: what is written into it, as it shows and the column the cursor is
/// at in it, or what it shows as it stands, a flag or a choice.
enum Filled {
    Written(String, u16),
    Shown(String),
}

/// The least room a field is left to be written in, past the name of the longest one.
const LEAST_WRITTEN: u16 = 10;

/// The room what is to be known of a field takes: "已保存，留空不变".
const SAID_OF: u16 = 16;

/// One field on a row: its name, what stands in it, and what is to be known of it.
fn one(
    frame: &mut Frame,
    area: Rect,
    name_width: u16,
    label: &str,
    filled: Option<Filled>,
    known: &str,
    focused: bool,
) {
    // What is written takes what the name leaves.
    let [name, input, mark] = {
        let columns = Layout::horizontal([
            Constraint::Length(name_width),
            Constraint::Min(LEAST_WRITTEN),
            Constraint::Length(SAID_OF),
        ])
        .split(area);
        [columns[0], columns[1], columns[2]]
    };
    frame.render_widget(
        Paragraph::new(label).style(if focused { keen() } else { dim() }),
        name,
    );
    let style = if focused { keen() } else { Style::new() };
    match filled {
        Some(Filled::Written(text, cursor)) => {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled("[", style),
                    Span::styled(text, style),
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
        Some(Filled::Shown(shown)) => {
            frame.render_widget(Paragraph::new(shown).style(style), input);
        }
        None => {}
    }
    frame.render_widget(Paragraph::new(known).style(dim()), mark);
}

/// The drives the server can build, for one of them to be picked for a new mount.
fn drives(frame: &mut Frame, area: Rect, form: &MountForm, schemas: &[DriverSchemaDescriptor]) {
    let inner = opened(frame, area, 60, 14, "新增挂载", Color::Cyan);
    if schemas.is_empty() {
        frame.render_widget(
            Paragraph::new("正在读取服务端的驱动列表…").style(dim()),
            inner,
        );
        return;
    }
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);
    frame.render_widget(
        Paragraph::new("新增哪一种驱动的挂载？").style(dim()),
        rows[0],
    );
    let names = schemas
        .iter()
        .map(|schema| schema.display_name.cell_width() as usize)
        .max()
        .unwrap_or(0)
        + 2;
    let listed: Vec<Line> = schemas
        .iter()
        .enumerate()
        .map(|(at, schema)| {
            // The name takes as many cells as the widest one, so the tags stand in a column.
            let name = laid(&schema.display_name, names);
            let said = format!("{name}{}", tag(schema.kind));
            let (mark, style) = if at == form.picked {
                ("› ", keen())
            } else {
                ("  ", Style::new())
            };
            Line::styled(format!("{mark}{said}"), style)
        })
        .collect();
    // The row that is picked stays in the room as the list is scrolled to its end.
    let scrolled = listed
        .len()
        .saturating_sub(rows[1].height as usize)
        .min(form.picked) as u16;
    frame.render_widget(Paragraph::new(listed).scroll((scrolled, 0)), rows[1]);
    frame.render_widget(
        Paragraph::new("↑↓ 选择   Enter 下一步   Esc 取消").style(dim()),
        rows[2],
    );
}

/// A mount, a secret or a proxy is about to be deleted: it takes Enter, after the `d` that
/// opened this.
pub(super) fn deleting(frame: &mut Frame, area: Rect, deleting: &Deleting) {
    let inner = opened(
        frame,
        area,
        60,
        6,
        &format!("删除{}", deleting.called()),
        Color::Red,
    );
    let rows = Layout::vertical([Constraint::Length(3), Constraint::Length(1)]).split(inner);
    // What is asked, with the name in it, and then what comes of it: so the name is not
    // carried off the row it is asked on.
    let comes_of_it = match deleting {
        Deleting::Mount(_) => "正在它上面读写的会就此中断。",
        // The server takes a secret away whatever refers to it; a mount that does finds out
        // when it reads it.
        Deleting::Secret(_) => "引用它的挂载不会跟着改，再读到它时才会知道它没有了。",
        Deleting::Proxy(_) => "走它的挂载会连不上，直到改走别的。",
        // The gateway takes a directory away with what is in it (`vfs-semantics.md`,
        // section 3).
        Deleting::Entry(entry) => match entry.kind {
            EntryKind::Directory => "连同里面的东西一起，删掉就找不回来了。",
            EntryKind::File => "删掉就找不回来了。",
        },
    };
    let asked = Line::styled(
        format!("确定删除{} {}？", deleting.called(), deleting.named()),
        Style::new().fg(Color::Yellow),
    );
    let comes = Line::styled(comes_of_it, Style::new().fg(Color::Yellow));
    frame.render_widget(
        Paragraph::new(vec![asked, comes]).wrap(Wrap { trim: false }),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new("Enter 确认删除   Esc 取消").style(dim()),
        rows[1],
    );
}

/// What came of a change, told line by line: it takes any key to close.
pub(super) fn told(frame: &mut Frame, area: Rect, title: &str, lines: &[String]) {
    // A line wider than the box goes on on the next row: the box is as tall as they all take.
    let inner_width = 76.min(area.width).saturating_sub(2) as usize;
    let rows: usize = lines
        .iter()
        .map(|line| wrapped(line, inner_width).len())
        .sum();
    let inner = opened(
        frame,
        area,
        76,
        (rows + 4).max(5) as u16,
        title,
        Color::Cyan,
    );
    let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let shown: Vec<Line> = lines.iter().cloned().map(Line::raw).collect();
    frame.render_widget(Paragraph::new(shown).wrap(Wrap { trim: false }), rows[0]);
    frame.render_widget(Paragraph::new("Enter 或 Esc 关闭").style(dim()), rows[1]);
}

/// A form of one line: what is asked for, what is to be known of it, what was said of what
/// was written, and what to press.
pub(super) fn ask(frame: &mut Frame, area: Rect, form: &Ask, here: &str) {
    let inner = opened(frame, area, 72, 9, form.called(), Color::Cyan);
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Length(u16::from(form.wrong.is_some()) * 2),
        Constraint::Length(1),
    ])
    .split(inner);
    // The line, under its name.
    let named = (form.label().cell_width() + 2).min(inner.width.saturating_sub(LEAST_WRITTEN));
    let [name, line] = {
        let columns =
            Layout::horizontal([Constraint::Length(named), Constraint::Min(0)]).split(rows[0]);
        [columns[0], columns[1]]
    };
    let keen_ = keen();
    frame.render_widget(Paragraph::new(form.label()).style(keen_), name);
    let (shown, cursor) = form.text.shown(line.width.saturating_sub(2));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("[", keen_),
            Span::styled(shown, keen_),
            Span::styled("]", keen_),
        ])),
        line,
    );
    let at = Position::new(line.x + 1 + cursor, line.y);
    if let Some(cell) = frame.buffer_mut().cell_mut(at) {
        cell.set_style(Style::new().add_modifier(Modifier::REVERSED));
    }
    frame.render_widget(
        Paragraph::new(form.said(here))
            .style(dim())
            .wrap(Wrap { trim: false }),
        rows[1],
    );
    if let Some(said) = &form.wrong {
        // That a file is to be written over is a warning, not an error: it is said again.
        let mood = if form.over { Color::Yellow } else { Color::Red };
        frame.render_widget(
            Paragraph::new(said.as_str())
                .style(Style::new().fg(mood))
                .wrap(Wrap { trim: false }),
            rows[2],
        );
    }
    frame.render_widget(
        Paragraph::new(if form.sent {
            "服务端正在办…   Esc 关闭"
        } else {
            "Enter 确定   Esc 取消"
        })
        .style(dim()),
        rows[3],
    );
}

/// The server's namespace on a directory of the server's host, as it is being asked for.
pub(super) fn host(
    frame: &mut Frame,
    area: Rect,
    form: &HostForm,
    local: Option<&LocalMountStatus>,
) {
    let inner = opened(frame, area, 68, 14, "挂载到本地目录", Color::Cyan);
    // What is wrong takes two rows: the server says why in a sentence.
    let rows = Layout::vertical([
        Constraint::Length(form.stops().len() as u16),
        Constraint::Length(1),
        Constraint::Min(2),
        Constraint::Length(u16::from(form.wrong.is_some()) * 2),
        Constraint::Length(1),
    ])
    .split(inner);
    for (index, stop) in form.stops().into_iter().enumerate() {
        let row = Rect::new(rows[0].x, rows[0].y + index as u16, rows[0].width, 1);
        // The target is the one field that is written into.
        let (text, cursor) = form.target.shown(32);
        let filled = match form.mark_shown(stop) {
            Some(shown) => Filled::Shown(shown),
            None => Filled::Written(text, cursor),
        };
        one(
            frame,
            row,
            // The longest of their names: "允许其他用户".
            14,
            form.label(stop),
            Some(filled),
            "",
            stop == form.focus,
        );
    }
    // What the field that has the keys is for.
    let said = form
        .stops()
        .iter()
        .find(|stop| **stop == form.focus)
        .and_then(|stop| form.said(*stop))
        .unwrap_or_default();
    frame.render_widget(Paragraph::new(said).style(dim()), rows[1]);
    // What the server says of FUSE on its host: whether it is there, and if not, why.
    let fuse = local
        .map(|local| {
            if local.fuse_ready {
                local.fuse_summary.clone().unwrap_or_default()
            } else {
                local
                    .fuse_hint
                    .clone()
                    .unwrap_or_else(|| "FUSE 不可用".to_string())
            }
        })
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(fuse).style(dim()).wrap(Wrap { trim: false }),
        rows[2],
    );
    if let Some(wrong) = &form.wrong {
        frame.render_widget(
            Paragraph::new(wrong.as_str())
                .style(Style::new().fg(Color::Red))
                .wrap(Wrap { trim: false }),
            rows[3],
        );
    }
    frame.render_widget(
        Paragraph::new("Tab 下一字段   Space 切换   Enter 挂载   Esc 取消").style(dim()),
        rows[4],
    );
}

/// The mount on the host is about to be stopped.
pub(super) fn stopping_host(frame: &mut Frame, area: Rect, app: &App) {
    let inner = opened(frame, area, 60, 7, "停止本地挂载", Color::Yellow);
    let target = app
        .local
        .as_ref()
        .and_then(|local| local.target.clone())
        .unwrap_or_default();
    let rows = Layout::vertical([Constraint::Length(3), Constraint::Length(1)]).split(inner);
    frame.render_widget(
        Paragraph::new(format!(
            "确定停止挂载在 {target} 的本地挂载？正在读它的程序会看到它断开。"
        ))
        .style(Style::new().fg(Color::Yellow))
        .wrap(Wrap { trim: false }),
        rows[0],
    );
    frame.render_widget(
        Paragraph::new("Enter 确认   Esc 取消").style(dim()),
        rows[1],
    );
}

/// The secrets the server keeps, for one of them to be referred to: their keys, never what
/// they hold.
pub(super) fn picker(
    frame: &mut Frame,
    area: Rect,
    secrets: Option<&SecretListResponse>,
    picked: usize,
) {
    let inner = opened(frame, area, 64, 12, "引用服务端的密钥", Color::Cyan);
    let Some(secrets) = secrets else {
        frame.render_widget(Paragraph::new("正在读取密钥列表…").style(dim()), inner);
        return;
    };
    let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    // The keys take as many cells as the longest one, so what they are for stands in a column.
    let keys = secrets
        .secrets
        .iter()
        .map(|secret| secret.key.cell_width() as usize)
        .max()
        .unwrap_or(0)
        + 2;
    let listed: Vec<Line> = secrets
        .secrets
        .iter()
        .enumerate()
        .map(|(at, secret)| {
            let key = laid(&secret.key, keys);
            let said = format!(
                "secret://{key}{}",
                secret.description.clone().unwrap_or_default()
            );
            Line::styled(
                format!("{}{said}", if at == picked { "› " } else { "  " }),
                if at == picked { keen() } else { Style::new() },
            )
        })
        .collect();
    // The row that is picked stays in the room as the list is scrolled to its end.
    let scrolled = listed
        .len()
        .saturating_sub(rows[0].height as usize)
        .min(picked) as u16;
    frame.render_widget(Paragraph::new(listed).scroll((scrolled, 0)), rows[0]);
    frame.render_widget(
        Paragraph::new("↑↓ 选择   Enter 填入引用   Esc 取消").style(dim()),
        rows[1],
    );
}
