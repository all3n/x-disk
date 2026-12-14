//! What the console draws: the frame every page sits in, and the screens that take the place
//! of a page.

mod files;
mod mounts;
mod overlay;
mod overview;
mod proxies;
mod secrets;

use ratatui::buffer::CellWidth;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::Frame;
use x_disk_spec::{CredentialState, CredentialStatus};

use super::app::{App, Note, Overlay, Screen, Tab, LEAST_HEIGHT, LEAST_WIDTH};
use super::input::TextField;

/// The color of what is only a remark.
fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// The color of what has the keys.
fn keen() -> Style {
    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
}

fn centred(area: Rect, width: u16, height: u16) -> Rect {
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width.min(area.width),
        height.min(area.height),
    )
}

/// A box over whatever was drawn, cleared from what was under it, and the room inside it.
pub(super) fn opened(
    frame: &mut Frame,
    area: Rect,
    width: u16,
    height: u16,
    title: &str,
    color: Color,
) -> Rect {
    let area = centred(area, width, height);
    frame.render_widget(Clear, area);
    let box_ = Block::bordered()
        .title(format!(" {title} "))
        .border_style(Style::new().fg(color));
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    inner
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
            Tab::Mounts => mounts::draw(app, frame, body),
            Tab::Files => files::draw(app, frame, body),
            Tab::Secrets => secrets::draw(app, frame, body),
            Tab::Proxies => proxies::draw(app, frame, body),
            Tab::Logs => logs(app, frame, body),
        },
    }
    frame.render_widget(footer_line(app, area.width), footer);
    // What is open over the page, and over that. The top row is left: how the stream stands
    // is to be seen whatever else is open.
    let over = Rect::new(
        area.x,
        area.y + 1,
        area.width,
        area.height.saturating_sub(1),
    );
    match &app.overlay {
        Overlay::Nothing => {}
        Overlay::Mount(form) => overlay::mount(frame, over, form, &app.schemas),
        Overlay::Kept(form) => overlay::kept(frame, over, form),
        Overlay::Ask(form) => overlay::ask(frame, over, form, &app.here),
        Overlay::Deleting(deleting) => overlay::deleting(frame, over, deleting),
        Overlay::Told { title, lines } => overlay::told(frame, over, title, lines),
        Overlay::Host(form) => overlay::host(frame, over, form, app.local.as_ref()),
        Overlay::StoppingHost => overlay::stopping_host(frame, over, app),
    }
    if let Some(picking) = &app.picking {
        overlay::picker(frame, over, app.secrets.as_ref(), picking.picked);
    }
    if app.help {
        help(frame, area, app.tab);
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
        (Screen::Ready, super::app::Stream::Open) => Color::Green,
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
        // The word of the filter is being written: every key goes to it, and that is said
        // before whatever else there is to say, which is said again once the word is written.
        _ if app.filter.as_ref().is_some_and(|filter| filter.writing) => (
            "  Enter 完成过滤   Esc 清除过滤   ↑↓ 选择".to_string(),
            dim(),
        ),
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
        // What the user asked for is on its way.
        None if app.working.is_some() => (
            format!(" {} ", app.working.as_ref().map_or("", |(_, said)| said)),
            dim(),
        ),
        // While something is open over the page, it says what there is to press itself, and
        // before the server is talked to nothing is to be pressed that the screen does not say.
        None if app.screen != Screen::Ready
            || app.overlay != Overlay::Nothing
            || app.picking.is_some() =>
        {
            return Line::from("")
        }
        None => (format!("  {}", hints_of(app.tab, width)), dim()),
    };
    Line::from(Span::styled(said, style))
}

/// What the page takes, as many of them as fit in `width` cells: what does not fit is left
/// out from the end, but for how to leave, which is the last.
fn hints_of(tab: Tab, width: u16) -> String {
    let hints = tab.hints();
    let room = (width as usize).saturating_sub(2);
    let said = |kept: &[&str]| kept.join("  ");
    let mut kept: Vec<&str> = Vec::new();
    for (at, hint) in hints.iter().enumerate() {
        kept.push(hint.as_str());
        while said(&kept).cell_width() as usize > room && kept.len() > 1 {
            // What is not the last is left out; before the last, what came before it gives way.
            if at + 1 < hints.len() {
                kept.pop();
            } else {
                kept.remove(kept.len() - 2);
            }
        }
    }
    said(&kept)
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

/// How much of what a page lists it shows, and the word looked for: `(3/12) 过滤 [ab]`, or
/// `(12)` where everything is shown.
pub(super) fn counted(app: &App, shown: usize, all: usize) -> String {
    match &app.filter {
        Some(filter) => format!("({shown}/{all}) 过滤 [{}] ", filter.word.value()),
        None => format!("({all})"),
    }
}

/// `text` followed by spaces until it is `cells` cells wide; as it is when it is wider.
pub(super) fn laid(text: &str, cells: usize) -> String {
    let taken = text.cell_width() as usize;
    if taken >= cells {
        return text.to_string();
    }
    format!("{text}{}", " ".repeat(cells - taken))
}

/// What is said of a mount's credentials, and how (`vfs-semantics.md`, section 15).
pub(super) fn credential(status: Option<&CredentialStatus>) -> (String, Style) {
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

/// The address and the token, while the console cannot talk to the server.
fn connect(app: &App, frame: &mut Frame, area: Rect) {
    let box_ = Block::bordered()
        .title(" 连接到服务端 ")
        .border_style(Style::new().fg(Color::Yellow));
    let inner = box_.inner(area);
    frame.render_widget(Clear, area);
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

/// The help says what there is to press, over whatever was drawn: everywhere, and on the page
/// that is open.
fn help(frame: &mut Frame, area: Rect, tab: Tab) {
    // Tall enough for the page with the most to say, under the general rows.
    let area = centred(area, 66.min(area.width), 18.min(area.height));
    frame.render_widget(Clear, area);
    let box_ = Block::bordered().title(" 帮助 ");
    let inner = box_.inner(area);
    frame.render_widget(box_, area);
    let pages = format!("{}, Tab, 左右键", Tab::page_keys());
    let mut rows: Vec<(&str, &str)> = vec![
        ("全局", ""),
        (pages.as_str(), "切换页签"),
        ("r", "刷新当前页"),
        ("Ctrl+R", "重新打开指标流"),
        ("?", "帮助"),
        ("Esc", "关闭浮层，清除提示"),
        ("q, Ctrl+C", "退出"),
    ];
    match tab {
        Tab::Overview => rows.extend([
            ("总览", ""),
            ("↑↓, j k", "选中一行：一个挂载，或宿主机本地挂载"),
            ("Enter", "查看或编辑挂载；本地挂载则启动或停止"),
        ]),
        Tab::Mounts => rows.extend([
            ("挂载页", ""),
            ("↑↓, j k", "选中一个挂载"),
            ("Enter", "查看或编辑；凭据失效的挂载由此重新授权"),
            ("a", "新增挂载"),
            ("d", "删除挂载，再按 Enter 确认"),
            // The page is a list too, and takes the keys of a list.
            ("g G", "选中第一项、最后一项"),
            ("/", "只留名字里有这个字的；Enter 写完，Esc 清除"),
        ]),
        Tab::Files => rows.extend([
            ("文件页", ""),
            ("↑↓, j k, g G", "选中；第一项、最后一项"),
            ("Enter", "进入目录"),
            ("Backspace, Esc", "回到上级目录"),
            ("n / e / c / d", "新建目录 / 改名 / 复制 / 删除"),
            ("u / s", "上传到这里 / 下载到本机"),
            ("Ctrl+X", "取消正在进行的传输"),
            ("/", "只留名字里有这个字的，Esc 清除"),
        ]),
        Tab::Secrets => rows.extend([
            ("密钥页", ""),
            ("↑↓, j k", "选中一个密钥"),
            ("Enter", "更新：值要重新输入，说明可改"),
            ("a", "新增密钥"),
            ("d", "删除密钥，再按 Enter 确认"),
            ("g G", "选中第一项、最后一项"),
            ("/", "只留键或说明里有这个字的；Enter 写完，Esc 清除"),
        ]),
        Tab::Proxies => rows.extend([
            ("代理页", ""),
            ("↑↓, j k", "选中一个代理"),
            ("Enter", "编辑；密码留空则保持不变"),
            ("a", "新增代理"),
            ("d", "删除代理，再按 Enter 确认；挂载在用的删不掉"),
            ("g G", "选中第一项、最后一项"),
            (
                "/",
                "只留标识、名称或地址里有这个字的；Enter 写完，Esc 清除",
            ),
        ]),
        Tab::Logs => {}
    }
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|(keys, does)| {
            if does.is_empty() {
                Line::from(Span::styled(
                    keys,
                    Style::new().add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::raw(format!("{keys:<14}")),
                    Span::styled(does, dim()),
                ])
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

#[cfg(test)]
mod tests;
