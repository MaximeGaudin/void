//! Drawing. Whitespace and weight do the layout; the only boxes are the
//! windows opened on top.

use chrono::{DateTime, Datelike, Local, TimeZone};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use ratatui::Frame;
use void_core::models::ConversationKind;

use super::app::{label, App, Compose, Echo, Focus, Mode, Tone, SENDABLE, SNOOZES};
use super::data::{Event, Item, Post};
use super::editor::Editor;
use super::text::{truncate, width, wrap};
use super::theme::Theme;

/// Below this width the list and the conversation take turns.
const TWO_PANES: u16 = 88;
/// From this width the agenda has room too.
const THREE_PANES: u16 = 150;
/// Consecutive messages of one person closer than this share a heading.
const SAME_BLOCK_SECS: i64 = 5 * 60;

pub fn draw(frame: &mut Frame, app: &mut App, now: DateTime<Local>) {
    let [header, _, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(2),
    ])
    .areas(frame.area());
    draw_header(frame, app, header);

    let wide = body.width >= TWO_PANES;
    let (list, thread, agenda) = if !wide {
        match app.focus {
            Focus::List => (Some(body), None, None),
            Focus::Thread => (None, Some(body), None),
        }
    } else {
        let list_width = (body.width * 36 / 100).clamp(34, 54);
        let agenda_width = if body.width >= THREE_PANES { 32 } else { 0 };
        let [l, t, a] = Layout::horizontal([
            Constraint::Length(list_width),
            Constraint::Min(20),
            Constraint::Length(agenda_width),
        ])
        .spacing(1)
        .areas(body);
        (Some(l), Some(t), (agenda_width > 0).then_some(a))
    };
    if let Some(area) = list {
        draw_list(frame, app, area, now);
    }
    if let Some(area) = thread {
        if wide {
            draw_rule(frame, app.theme, Rect { width: 1, ..area });
        }
        let inset = 1 + u16::from(wide);
        draw_thread(frame, app, shrink_left(area, inset), now);
    }
    if let Some(area) = agenda {
        draw_rule(frame, app.theme, Rect { width: 1, ..area });
        draw_agenda(frame, app, shrink_left(area, 2), now);
    }
    draw_window(frame, app);
    draw_footer(frame, app, footer);
}

fn shrink_left(area: Rect, by: u16) -> Rect {
    Rect {
        x: area.x + by.min(area.width),
        width: area.width.saturating_sub(by),
        ..area
    }
}

fn draw_rule(frame: &mut Frame, theme: Theme, area: Rect) {
    let lines: Vec<Line> = (0..area.height)
        .map(|_| Line::styled("│", theme.faint()))
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let theme = app.theme;
    let mut spans = vec![
        Span::styled(" ◉ ", theme.accent()),
        Span::styled("void", theme.bold()),
        Span::raw("   "),
    ];
    let right = match (app.updated, &app.host) {
        (None, _) => "loading… ".to_string(),
        (Some(at), host) => {
            let secs = at.elapsed().as_secs();
            let age = if secs < 60 {
                "up to date".to_string()
            } else {
                format!("{} min old", secs / 60)
            };
            match host {
                Some(host) => format!("{age} · {host} "),
                None => format!("{age} "),
            }
        }
    };
    let room = (area.width as usize).saturating_sub(width(&right) + 1);
    if let Some(query) = &app.search {
        spans.push(Span::styled("Search ", theme.dim()));
        spans.push(Span::styled(query.clone(), theme.bold()));
        spans.push(Span::styled(
            format!("  {} found", app.items().len()),
            theme.dim(),
        ));
    } else {
        for (tab, count) in app.tabs() {
            let open = tab.as_deref() == app.tab();
            let name = tab.as_deref().map_or("Inbox", label);
            let color = tab
                .as_deref()
                .map_or(theme.accent(), |t| theme.connector(t));
            let text = if open {
                Span::styled(
                    name,
                    color.add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                )
            } else {
                Span::styled(name, theme.dim())
            };
            let count = Span::styled(format!(" {count}"), theme.faint());
            let used: usize = spans.iter().map(Span::width).sum();
            if used + text.width() + count.width() + 3 > room {
                spans.push(Span::styled("…", theme.dim()));
                break;
            }
            spans.extend([text, count, Span::raw("   ")]);
        }
    }
    let used: usize = spans.iter().map(Span::width).sum();
    if used < room {
        spans.push(Span::raw(" ".repeat(room - used + 1)));
        spans.push(Span::styled(right, theme.faint()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_footer(frame: &mut Frame, app: &App, area: Rect) {
    let theme = app.theme;
    let keys: &[(&str, &str)] = match (&app.mode, app.focus) {
        (Mode::Reply(_), _) => &[("↵", "send"), ("⌥↵", "new line"), ("esc", "cancel")],
        (Mode::Compose(c), _) if c.field == 3 => &[
            ("↵", "send"),
            ("⌥↵", "new line"),
            ("⇥", "next field"),
            ("esc", "cancel"),
        ],
        (Mode::Compose(_), _) => &[("↵", "next field"), ("esc", "cancel")],
        (Mode::Search(_), _) => &[("↵", "search"), ("esc", "cancel")],
        (Mode::Forward(_), _) => &[("↵", "forward"), ("esc", "cancel")],
        (Mode::Command(_), _) => &[("↵", "run"), ("esc", "cancel")],
        (Mode::Snooze(_), _) => &[("↑↓", "choose"), ("↵", "snooze"), ("esc", "cancel")],
        (Mode::Output { .. }, _) => &[("↑↓", "scroll"), ("esc", "close")],
        (Mode::Help, _) => &[("esc", "close")],
        (Mode::Normal, Focus::Thread) => &[
            ("↵", "reply"),
            ("e", "archive"),
            ("h", "snooze"),
            ("o", "open link"),
            ("↑↓", "scroll"),
            ("esc", "back"),
            ("?", "help"),
        ],
        (Mode::Normal, Focus::List) => &[
            ("↵", "open"),
            ("r", "reply"),
            ("e", "archive"),
            ("h", "snooze"),
            ("/", "search"),
            ("c", "write"),
            ("⇥", "service"),
            ("?", "help"),
        ],
    };
    let mut spans = vec![Span::raw(" ")];
    // The last key is the one to keep: it leads to all the others.
    let size = |(key, what): &(&str, &str)| width(key) + 1 + width(what);
    let mut room = (area.width as usize).saturating_sub(1 + keys.last().map_or(0, size));
    for (i, entry) in keys.iter().enumerate() {
        if i + 1 < keys.len() {
            if size(entry) + 3 > room {
                room = 0;
                continue;
            }
            room -= size(entry) + 3;
        }
        spans.push(Span::styled(entry.0, theme.accent()));
        spans.push(Span::styled(format!(" {}   ", entry.1), theme.dim()));
    }
    let toast = match &app.toast {
        Some(t) => {
            let (icon, style) = match t.tone {
                Tone::Info => ("·", theme.dim()),
                Tone::Success => ("✓", theme.success()),
                Tone::Error => ("✕", theme.error()),
            };
            let text = truncate(&t.text, (area.width as usize).saturating_sub(4));
            Line::styled(format!(" {icon} {text}"), style)
        }
        None => Line::default(),
    };
    frame.render_widget(Paragraph::new(vec![toast, Line::from(spans)]), area);
}

/// Time of a message, as short as it stays clear.
fn when(at: i64, now: DateTime<Local>) -> String {
    let Some(t) = Local.timestamp_opt(at, 0).single() else {
        return String::new();
    };
    let days = (now.date_naive() - t.date_naive()).num_days();
    match days {
        i64::MIN..=0 => t.format("%H:%M").to_string(),
        1 => "yesterday".to_string(),
        2..=6 => t.format("%a").to_string(),
        _ if t.year() == now.year() => t.format("%-d %b").to_string(),
        _ => t.format("%b %Y").to_string(),
    }
}

/// Lines a row of the list takes, blank line included.
const ROW: usize = 3;

fn draw_list(frame: &mut Frame, app: &App, area: Rect, now: DateTime<Local>) {
    let theme = app.theme;
    let items = app.items();
    if items.is_empty() {
        let (title, hint) = if app.updated.is_none() {
            ("Reading your inbox…", "")
        } else if app.search.is_some() {
            ("Nothing found", "esc to go back")
        } else {
            ("Inbox zero", "Nothing is waiting for you.")
        };
        return draw_empty(frame, theme, area, title, hint);
    }
    let rows = (area.height as usize / ROW).max(1);
    let first = app
        .position()
        .saturating_sub(rows / 2)
        .min(items.len().saturating_sub(rows));
    let columns = area.width as usize;
    let mut lines = Vec::with_capacity(rows * ROW);
    for (i, item) in items.iter().enumerate().skip(first).take(rows) {
        lines.extend(row(
            theme,
            item,
            i == app.position(),
            app.focus,
            columns,
            now,
        ));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn row<'a>(
    theme: Theme,
    item: &Item,
    selected: bool,
    focus: Focus,
    columns: usize,
    now: DateTime<Local>,
) -> [Line<'a>; ROW] {
    let color = theme.connector(&item.connector);
    let bar = match (selected, focus) {
        (true, Focus::List) => Span::styled(" ┃ ", color),
        (true, Focus::Thread) => Span::styled(" │ ", color),
        (false, _) => Span::raw("   "),
    };
    let time = when(item.at, now);
    let count = match item.message_ids.len() {
        0 | 1 => String::new(),
        n => format!("  {n}"),
    };
    let room = columns.saturating_sub(3 + 2 + width(&time) + 2 + width(&count));
    let name = truncate(&item.name, room);
    let gap = columns.saturating_sub(3 + 2 + width(&name) + width(&count) + width(&time) + 1);
    let name_style = if selected { theme.bold() } else { Style::new() };
    let title = Line::from(vec![
        bar.clone(),
        Span::styled("● ", color),
        Span::styled(name, name_style),
        Span::styled(count, theme.accent()),
        Span::raw(" ".repeat(gap)),
        Span::styled(time, theme.dim()),
    ]);
    let who = match item.kind {
        ConversationKind::Dm | ConversationKind::SelfChat => String::new(),
        _ if item.author == item.name || item.author.is_empty() => String::new(),
        _ => format!("{}: ", truncate(&item.author, 18)),
    };
    let room = columns.saturating_sub(3 + 2 + width(&who) + 1);
    let snippet = Line::from(vec![
        bar,
        Span::raw("  "),
        Span::styled(who, theme.dim().add_modifier(Modifier::ITALIC)),
        Span::styled(truncate(&item.snippet, room), theme.dim()),
    ]);
    [title, snippet, Line::default()]
}

fn draw_empty(frame: &mut Frame, theme: Theme, area: Rect, title: &str, hint: &str) {
    let top = area.height / 3;
    let area = Rect {
        y: area.y + top,
        height: area.height - top,
        ..area
    };
    let lines = vec![
        Line::styled("◉", theme.accent()),
        Line::default(),
        Line::styled(title.to_string(), theme.bold()),
        Line::styled(hint.to_string(), theme.dim()),
    ];
    frame.render_widget(Paragraph::new(lines).centered(), area);
}

fn draw_thread(frame: &mut Frame, app: &mut App, area: Rect, now: DateTime<Local>) {
    let theme = app.theme;
    let Some(item) = app.current().cloned() else {
        return;
    };
    let editor_lines = match &app.mode {
        Mode::Reply(e) => {
            let (before, after) = e.split();
            let lines = editor_rows(&before, &after, (area.width as usize).saturating_sub(2))
                .0
                .len();
            // The prompt, a blank line, and the text, at most a third.
            (lines as u16).clamp(1, (area.height / 3).max(1)) + 2
        }
        _ => 0,
    };
    let [head, _, body, reply] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(editor_lines),
    ])
    .areas(area);

    let columns = area.width as usize;
    let kind = match item.kind {
        ConversationKind::Dm => "direct message",
        ConversationKind::Group => "group",
        ConversationKind::Channel => "channel",
        ConversationKind::Thread => "thread",
        ConversationKind::SelfChat => "notes to self",
    };
    let about = truncate(
        &format!(" · {kind} · {}", item.connection_id),
        columns.saturating_sub(width(label(&item.connector))),
    );
    let title = vec![
        Line::styled(truncate(&item.name, columns), theme.bold()),
        Line::from(vec![
            Span::styled(label(&item.connector), theme.connector(&item.connector)),
            Span::styled(about, theme.dim()),
        ]),
    ];
    frame.render_widget(Paragraph::new(title), head);

    let Some(posts) = app.posts() else {
        frame.render_widget(Paragraph::new("…").style(theme.dim()), body);
        return;
    };
    let mut lines = thread_lines(theme, posts, columns, now);
    let mut previous_mine = posts.last().is_some_and(|p| p.mine);
    for out in app
        .outbox
        .iter()
        .filter(|o| o.conversation_id == item.conversation_id)
    {
        if !previous_mine {
            lines.push(Line::default());
        }
        previous_mine = true;
        lines.extend(own_lines(theme, &out.body, columns, true));
        let state = match out.state {
            Echo::Sending => "sending…",
            Echo::Sent => "sent",
        };
        lines.push(Line::styled(format!("{state}  "), theme.dim()).right_aligned());
    }
    let height = body.height as usize;
    let most = lines.len().saturating_sub(height);
    app.scroll = app.scroll.min(most);
    let start = most - app.scroll;
    let visible: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
    // A short conversation starts at the top, like a page.
    frame.render_widget(Paragraph::new(visible), body);
    if app.scroll > 0 && height > 1 {
        let hint = format!("↓ {} more ", app.scroll);
        let w = (width(&hint) as u16).min(body.width);
        let at = Rect::new(body.right() - w, body.bottom() - 1, w, 1);
        frame.render_widget(Clear, at);
        frame.render_widget(Paragraph::new(hint).style(theme.accent()), at);
    }

    if let Mode::Reply(editor) = &app.mode {
        let [label_row, text] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(reply);
        let to = Line::from(vec![
            Span::styled("Reply to ", theme.dim()),
            Span::styled(
                truncate(&item.name, columns.saturating_sub(10)),
                theme.connector(&item.connector),
            ),
        ]);
        frame.render_widget(Paragraph::new(vec![Line::default(), to]), label_row);
        draw_editor(frame, theme, editor, text, "Write a message…");
    }
}

/// The conversation as lines: people on the left under their name, own
/// messages on the right, a rule when the day changes.
fn thread_lines<'a>(
    theme: Theme,
    posts: &[Post],
    columns: usize,
    now: DateTime<Local>,
) -> Vec<Line<'a>> {
    let mut lines: Vec<Line> = Vec::new();
    let mut previous: Option<(&Post, chrono::NaiveDate)> = None;
    for post in posts {
        let Some(at) = Local.timestamp_opt(post.at, 0).single() else {
            continue;
        };
        let day = at.date_naive();
        let new_day = previous.is_none_or(|(_, d)| d != day);
        if new_day {
            if previous.is_some() {
                lines.push(Line::default());
            }
            lines.push(day_line(theme, day, now, columns));
        }
        let same_block = !new_day
            && previous.is_some_and(|(p, _)| {
                p.mine == post.mine && p.author == post.author && post.at - p.at < SAME_BLOCK_SECS
            });
        if !same_block {
            lines.push(Line::default());
            let time = at.format("%H:%M").to_string();
            lines.push(if post.mine {
                Line::styled(format!("{time}  "), theme.dim()).right_aligned()
            } else {
                Line::from(vec![
                    Span::styled(
                        truncate(&post.author, columns.saturating_sub(8)),
                        theme.person(&post.author).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {time}"), theme.dim()),
                ])
            });
        }
        if post.mine {
            lines.extend(own_lines(theme, &post.body, columns, false));
        } else {
            // Long lines tire the eye: a column of text, not a wall.
            let measure = columns.saturating_sub(4).clamp(10, 92);
            lines.extend(wrap(&post.body, measure).into_iter().map(Line::from));
        }
        previous = Some((post, day));
    }
    lines
}

/// Own messages: a block against the right edge, closed by a bar.
fn own_lines<'a>(theme: Theme, body: &str, columns: usize, pending: bool) -> Vec<Line<'a>> {
    let wrapped = wrap(body, (columns * 7 / 10).clamp(10, 80));
    let block = wrapped.iter().map(|l| width(l)).max().unwrap_or(0);
    let style = if pending { theme.dim() } else { Style::new() };
    wrapped
        .into_iter()
        .map(|l| {
            let pad = block - width(&l);
            Line::from(vec![
                Span::styled(l, style),
                Span::raw(" ".repeat(pad)),
                Span::styled(" ┃", theme.accent()),
            ])
            .right_aligned()
        })
        .collect()
}

fn day_name(day: chrono::NaiveDate, now: DateTime<Local>) -> String {
    match (now.date_naive() - day).num_days() {
        0 => "Today".to_string(),
        1 => "Yesterday".to_string(),
        -1 => "Tomorrow".to_string(),
        _ if day.year() == now.year() => day.format("%A %-d %B").to_string(),
        _ => day.format("%-d %B %Y").to_string(),
    }
}

fn day_line<'a>(
    theme: Theme,
    day: chrono::NaiveDate,
    now: DateTime<Local>,
    columns: usize,
) -> Line<'a> {
    let name = format!(" {} ", day_name(day, now));
    let rest = columns.saturating_sub(width(&name) + 1);
    let left = rest / 2;
    Line::from(vec![
        Span::styled("─".repeat(left), theme.faint()),
        Span::styled(name, theme.dim()),
        Span::styled("─".repeat(rest - left), theme.faint()),
    ])
}

fn draw_agenda(frame: &mut Frame, app: &App, area: Rect, now: DateTime<Local>) {
    let theme = app.theme;
    let columns = area.width as usize;
    let mut lines = vec![Line::styled("Agenda", theme.bold()), Line::default()];
    let mut day = None;
    let ts = now.timestamp();
    let upcoming = |e: &&Event| e.all_day || e.end > ts;
    for event in app.agenda.iter().filter(upcoming) {
        let Some(start) = Local.timestamp_opt(event.start, 0).single() else {
            continue;
        };
        // An event begun before today is still today's.
        let date = start.date_naive().max(now.date_naive());
        if day != Some(date) {
            if day.is_some() {
                lines.push(Line::default());
            }
            lines.push(Line::styled(day_name(date, now), theme.dim()));
            day = Some(date);
        }
        let current = !event.all_day && event.start <= ts;
        let time = if event.all_day {
            "all day".to_string()
        } else {
            start.format("%H:%M").to_string()
        };
        let mark = if current { "▸ " } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(mark, theme.accent()),
            Span::styled(format!("{time:<8}"), theme.connector("calendar")),
            Span::styled(
                truncate(&event.title, columns.saturating_sub(11)),
                if current { theme.bold() } else { Style::new() },
            ),
        ]));
    }
    if day.is_none() {
        lines.push(Line::styled("Nothing planned this week.", theme.dim()));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

// --- windows -------------------------------------------------------------

/// A titled window in the middle of the screen; returns its inside.
fn window(frame: &mut Frame, theme: Theme, title: &str, columns: u16, rows: u16) -> Rect {
    let screen = frame.area();
    let columns = columns.min(screen.width.saturating_sub(2));
    let rows = rows.min(screen.height.saturating_sub(2));
    let area = Rect {
        x: (screen.width - columns) / 2,
        y: (screen.height - rows) / 3,
        width: columns,
        height: rows,
    };
    // What is behind steps back.
    let buffer = frame.buffer_mut();
    for cell in &mut buffer.content {
        cell.set_style(Style::reset().patch(theme.faint()));
    }
    let title = truncate(title, columns.saturating_sub(6) as usize);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.faint())
        .title(Span::styled(
            format!(" {title} "),
            theme.bold().fg(ratatui::style::Color::Reset),
        ))
        .padding(Padding::new(2, 2, 1, 1));
    let inside = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    inside
}

fn draw_window(frame: &mut Frame, app: &App) {
    let theme = app.theme;
    match &app.mode {
        Mode::Normal | Mode::Reply(_) => {}
        Mode::Search(e) => {
            let area = window(frame, theme, "Search", 64, 5);
            draw_editor(frame, theme, e, area, "Words, a name…");
        }
        Mode::Forward(e) => {
            let area = window(frame, theme, "Forward to", 64, 5);
            draw_editor(frame, theme, e, area, "An address, a channel, a name…");
        }
        Mode::Command(e) => {
            let area = window(frame, theme, "Run a void command", 76, 5);
            draw_editor(frame, theme, e, area, "contacts --search alice");
        }
        Mode::Snooze(choice) => {
            let area = window(frame, theme, "Snooze until", 34, SNOOZES.len() as u16 + 4);
            let lines: Vec<Line> = SNOOZES
                .iter()
                .enumerate()
                .map(|(i, (name, _))| {
                    let (mark, style) = if i == *choice {
                        ("› ", theme.bold())
                    } else {
                        ("  ", Style::new())
                    };
                    Line::from(vec![
                        Span::styled(mark, theme.accent()),
                        Span::styled(format!("{name:<20}"), style),
                        Span::styled((i + 1).to_string(), theme.dim()),
                    ])
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), area);
        }
        Mode::Compose(c) => draw_compose(frame, theme, c),
        Mode::Output {
            title,
            lines,
            scroll,
        } => {
            let screen = frame.area();
            let area = window(
                frame,
                theme,
                title,
                screen.width.saturating_sub(8),
                screen.height.saturating_sub(4),
            );
            let columns = area.width as usize;
            let text: Vec<Line> = lines
                .iter()
                .skip(*scroll)
                .take(area.height as usize)
                .map(|l| Line::from(truncate(l, columns)))
                .collect();
            frame.render_widget(Paragraph::new(text), area);
        }
        Mode::Help => draw_help(frame, theme),
    }
}

fn draw_compose(frame: &mut Frame, theme: Theme, c: &Compose) {
    let area = window(frame, theme, "New message", 76, 18);
    let subject = u16::from(c.has_subject());
    let [via, to, subj, _, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(subject),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .areas(area);
    let name = |text: &'static str, field: usize| {
        let style = if c.field == field {
            theme.accent()
        } else {
            theme.dim()
        };
        Span::styled(format!("{text:<9}"), style)
    };
    let service = SENDABLE[c.via];
    let mut spans = vec![
        name("Via", 0),
        Span::styled(label(service), theme.connector(service)),
    ];
    if c.field == 0 {
        spans.push(Span::styled("   ← → to change", theme.dim()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), via);
    for (area, text, field, editor) in [(to, "To", 1, &c.to), (subj, "Subject", 2, &c.subject)] {
        if area.height == 0 {
            continue;
        }
        frame.render_widget(Paragraph::new(Line::from(name(text, field))), area);
        let area = shrink_left(area, 9);
        if c.field == field {
            draw_editor(frame, theme, editor, area, "");
        } else {
            frame.render_widget(Paragraph::new(editor.text()), area);
        }
    }
    if c.field == 3 {
        draw_editor(frame, theme, &c.body, body, "Write a message…");
    } else if c.body.is_blank() {
        let hint = Line::styled("  Write a message…", theme.faint());
        frame.render_widget(Paragraph::new(hint), body);
    } else {
        let lines: Vec<Line> = wrap(&c.body.text(), body.width as usize)
            .into_iter()
            .map(Line::from)
            .collect();
        frame.render_widget(Paragraph::new(lines), body);
    }
}

fn draw_help(frame: &mut Frame, theme: Theme) {
    const KEYS: [(&str, &str); 19] = [
        ("↑ ↓  j k", "move, or scroll the conversation"),
        ("↵", "open the conversation, then reply"),
        ("⇥  ← →  1-9", "change service"),
        ("esc", "go back"),
        ("", ""),
        ("r", "reply"),
        ("e", "archive"),
        ("u", "undo the last archive (5 s)"),
        ("h", "snooze"),
        ("f", "forward the last message"),
        ("M", "mute the conversation"),
        ("o", "open the last link"),
        ("c", "write a new message"),
        ("", ""),
        ("/", "search everything"),
        ("a", "show or hide muted conversations"),
        (":", "run any void command"),
        ("R", "refresh now"),
        ("q", "quit"),
    ];
    let area = window(frame, theme, "Keys", 58, KEYS.len() as u16 + 4);
    let lines: Vec<Line> = KEYS
        .iter()
        .map(|(key, what)| {
            let pad = 14usize.saturating_sub(width(key));
            Line::from(vec![
                Span::styled(*key, theme.accent()),
                Span::raw(" ".repeat(pad)),
                Span::raw(*what),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// Rows of an edited text and the row and column of the cursor. Broken at the
/// column, not at words, so that the cursor never jumps while typing.
fn editor_rows(before: &str, after: &str, columns: usize) -> (Vec<String>, (usize, usize)) {
    let columns = columns.max(2);
    let mut rows = vec![String::new()];
    let mut used = 0;
    let mut cursor = (0, 0);
    let mut put = |c: char, rows: &mut Vec<String>| {
        if c == '\n' {
            rows.push(String::new());
            used = 0;
        } else {
            let w = width(c.encode_utf8(&mut [0; 4]));
            if used + w > columns {
                rows.push(String::new());
                used = 0;
            }
            if let Some(row) = rows.last_mut() {
                row.push(c);
            }
            used += w;
        }
        (rows.len() - 1, used)
    };
    for c in before.chars() {
        cursor = put(c, &mut rows);
    }
    for c in after.chars() {
        put(c, &mut rows);
    }
    if cursor.1 >= columns {
        cursor = (cursor.0 + 1, 0);
        if rows.len() == cursor.0 {
            rows.push(String::new());
        }
    }
    (rows, cursor)
}

fn draw_editor(frame: &mut Frame, theme: Theme, editor: &Editor, area: Rect, hint: &str) {
    if area.width < 3 || area.height == 0 {
        return;
    }
    let (before, after) = editor.split();
    let (rows, (row, column)) =
        editor_rows(&before, &after, (area.width as usize).saturating_sub(2));
    let first = (row + 1).saturating_sub(area.height as usize);
    let empty = before.is_empty() && after.is_empty();
    let lines: Vec<Line> = if empty && !hint.is_empty() {
        vec![Line::from(vec![
            Span::styled("› ", theme.accent()),
            Span::styled(hint.to_string(), theme.faint()),
        ])]
    } else {
        rows.into_iter()
            .enumerate()
            .skip(first)
            .take(area.height as usize)
            .map(|(i, text)| {
                let mark = if i == 0 { "› " } else { "  " };
                Line::from(vec![Span::styled(mark, theme.accent()), Span::raw(text)])
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines), area);
    frame.set_cursor_position(Position::new(
        (area.x + 2 + column as u16).min(area.right() - 1),
        area.y + (row - first) as u16,
    ));
}

#[cfg(test)]
#[path = "ui_tests.rs"]
mod tests;
