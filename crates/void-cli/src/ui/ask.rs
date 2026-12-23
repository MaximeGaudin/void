//! Questions answered with live fields: a list, a text field, yes or no.
//! Once answered, a question shrinks to one line with its answer.
//!
//! Only for [`super::interactive`] terminals; `setup::prompt` picks between
//! these and line-based questions.

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::text::tail;
use super::{paint, room, truncate, width, Live, Role, MARGIN};
use crate::commands::setup::prompt::{Back, StdinClosed};

enum Step<T> {
    Stay,
    Back,
    Done(T),
}

trait Question {
    type Answer;
    /// Lines to draw, each at most `columns` wide after the margin.
    fn lines(&self, columns: usize, rows: usize) -> Vec<String>;
    fn on_key(&mut self, key: KeyEvent) -> Step<Self::Answer>;
    fn on_paste(&mut self, _text: &str) {}
    /// Whether to draw again without waiting for a key.
    fn moves(&self) -> bool {
        false
    }
    /// What stays on screen after the answer.
    fn answered(&self) -> (String, String);
}

/// Raw mode for its lifetime.
struct Raw;

impl Raw {
    fn new() -> anyhow::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        // Cursor hidden, pastes told apart from typing.
        eprint!("\x1b[?25l\x1b[?2004h");
        Ok(Self)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        eprint!("\x1b[?2004l\x1b[?25h");
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Whether Ctrl is held. Windows reports AltGr, which types `@` or `#` on many
/// keyboards, as Ctrl and Alt together.
fn is_ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT)
}

fn ask<Q: Question>(mut question: Q) -> anyhow::Result<Q::Answer> {
    let mut live = Live::default();
    let after_blank = super::BLANK.load(std::sync::atomic::Ordering::Relaxed);
    let raw = Raw::new()?;
    let answer = loop {
        let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let mut lines = question.lines(room(0).min(columns.into()), rows.into());
        if after_blank && lines.first().is_some_and(String::is_empty) {
            lines.remove(0);
        }
        live.draw(&lines);
        if question.moves() && !event::poll(super::FRAME_TIME)? {
            continue;
        }
        let step = match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if is_ctrl(&key) {
                    match key.code {
                        KeyCode::Char('c') => {
                            drop(raw);
                            eprintln!();
                            std::process::exit(130);
                        }
                        KeyCode::Char('d') => return Err(StdinClosed.into()),
                        _ => {}
                    }
                }
                question.on_key(key)
            }
            Event::Paste(text) => {
                question.on_paste(&text);
                Step::Stay
            }
            Event::Resize(..) => {
                live.clear();
                Step::Stay
            }
            _ => Step::Stay,
        };
        match step {
            Step::Stay => {}
            Step::Back => {
                live.clear();
                super::answered();
                return Err(Back.into());
            }
            Step::Done(answer) => break answer,
        }
    };
    live.clear();
    drop(raw);
    let (label, value) = question.answered();
    if !label.is_empty() {
        if super::said() && !after_blank {
            eprintln!();
        }
        let label = truncate(&label, room(4));
        let value = truncate(&value, room(width(&label) + 4));
        eprintln!(
            "{MARGIN}{} {}  {value}",
            paint(Role::Success, "✓"),
            paint(Role::Dim, &label)
        );
    }
    super::answered();
    Ok(answer)
}

fn heading(label: &str, columns: usize) -> Vec<String> {
    let lines = super::wrap(label, columns.saturating_sub(2));
    let mut out = vec![String::new()];
    for (i, l) in lines.iter().enumerate() {
        let mark = if i == 0 { "?" } else { " " };
        out.push(format!(
            "{MARGIN}{} {}",
            paint(Role::Accent, mark),
            paint(Role::Bold, &truncate(l, columns.saturating_sub(2)))
        ));
    }
    out
}

/// `keys` alternates a key and what it does.
fn footer(keys: &[(&str, &str)], columns: usize) -> [String; 2] {
    let mut used = 0;
    let mut out = MARGIN.to_string();
    for (key, action) in keys {
        used += width(key) + width(action) + 4;
        if used > columns {
            break;
        }
        out.push_str(&format!("{key} {}   ", paint(Role::Dim, action)));
    }
    [String::new(), out]
}

/// One choice of a list.
#[derive(Debug, Clone, Default)]
pub(crate) struct Item {
    pub(crate) text: String,
    pub(crate) hint: String,
    /// Shows a dot in the colour of this service.
    pub(crate) connector: Option<String>,
}

impl From<&str> for Item {
    fn from(text: &str) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

struct List {
    label: String,
    items: Vec<Item>,
    cursor: usize,
    /// Number being typed, to reach the item of that number.
    typed: usize,
    /// What Esc does.
    escape: &'static str,
}

impl Question for List {
    type Answer = usize;

    fn lines(&self, columns: usize, rows: usize) -> Vec<String> {
        let mut out = heading(&self.label, columns);
        out.push(String::new());
        // The rest of the terminal, scrolled so that the cursor is visible.
        let fit = rows.saturating_sub(out.len() + 4).clamp(3, usize::MAX);
        let first = (self.cursor + 1).saturating_sub(fit);
        let names = self.items.iter().map(|i| width(&i.text)).max().unwrap_or(0);
        for (i, item) in self.items.iter().enumerate().skip(first).take(fit) {
            let here = i == self.cursor;
            let dot = item
                .connector
                .as_deref()
                .map(|c| format!("{} ", paint(Role::Connector(c), "●")))
                .unwrap_or_default();
            let left = columns.saturating_sub(4 + if dot.is_empty() { 0 } else { 2 });
            let text = truncate(&item.text, left);
            let gap = names.saturating_sub(width(&text)) + 3;
            let hint = truncate(&item.hint, left.saturating_sub(width(&text) + gap));
            let shown = if here {
                paint(Role::Bold, &text)
            } else {
                text.clone()
            };
            let mark = if here {
                paint(Role::Accent, "❯")
            } else {
                " ".into()
            };
            let mut line = format!("{MARGIN}{mark} {dot}{shown}");
            if !hint.is_empty() {
                line.push_str(&" ".repeat(gap));
                line.push_str(&paint(Role::Dim, &hint));
            }
            out.push(line);
        }
        out.extend(footer(
            &[("↑↓", "move"), ("↵", "choose"), ("esc", self.escape)],
            columns,
        ));
        out
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<usize> {
        let last = self.items.len().saturating_sub(1);
        if let KeyCode::Char(c @ '0'..='9') = key.code {
            let digit = c as usize - '0' as usize;
            let both = self.typed * 10 + digit;
            self.typed = if both <= self.items.len() {
                both
            } else {
                digit
            };
            if (1..=self.items.len()).contains(&self.typed) {
                self.cursor = self.typed - 1;
            }
            return Step::Stay;
        }
        self.typed = 0;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                self.cursor = self.cursor.checked_sub(1).unwrap_or(last);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                self.cursor = if self.cursor == last {
                    0
                } else {
                    self.cursor + 1
                };
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = last,
            KeyCode::Enter => return Step::Done(self.cursor),
            KeyCode::Esc => return Step::Back,
            _ => {}
        }
        Step::Stay
    }

    fn answered(&self) -> (String, String) {
        (self.label.clone(), self.items[self.cursor].text.clone())
    }
}

pub(crate) fn list(label: &str, items: Vec<Item>) -> anyhow::Result<usize> {
    ask(List {
        label: clean(label),
        items,
        cursor: 0,
        typed: 0,
        escape: "back",
    })
}

/// A list below the animated logo.
struct Home {
    title: String,
    above: Vec<String>,
    list: List,
    start: std::time::Instant,
}

impl Question for Home {
    type Answer = usize;

    fn lines(&self, columns: usize, rows: usize) -> Vec<String> {
        // The logo gives way to the choices in a short terminal.
        let list_height = self.list.items.len() + 5;
        let mut out = match super::logo_columns(self.above.len() + list_height) {
            Some(width) => {
                let time = if self.moves() {
                    self.start.elapsed().as_secs_f32()
                } else {
                    super::logo::INTRO
                };
                super::logo_lines(time, width)
            }
            None => super::header_lines(&self.title).into(),
        };
        out.extend(self.above.iter().cloned());
        let left = rows.saturating_sub(out.len());
        out.extend(self.list.lines(columns, left));
        out
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<usize> {
        self.list.on_key(key)
    }

    fn moves(&self) -> bool {
        super::theme::has_colours()
    }

    fn answered(&self) -> (String, String) {
        self.list.answered()
    }
}

pub(crate) fn home(
    title: &str,
    above: Vec<String>,
    label: &str,
    options: &[&str],
) -> anyhow::Result<usize> {
    ask(Home {
        title: title.into(),
        above,
        list: List {
            label: clean(label),
            items: options.iter().map(|o| Item::from(*o)).collect(),
            cursor: 0,
            typed: 0,
            escape: "quit",
        },
        start: std::time::Instant::now(),
    })
}

struct YesNo {
    label: String,
    yes: bool,
}

impl Question for YesNo {
    type Answer = bool;

    fn lines(&self, columns: usize, _rows: usize) -> Vec<String> {
        let mut out = heading(&self.label, columns);
        let choice = |text: &str, on: bool| {
            if on {
                format!("{} {}", paint(Role::Accent, "❯"), paint(Role::Bold, text))
            } else {
                format!("  {}", paint(Role::Dim, text))
            }
        };
        out.push(String::new());
        out.push(format!(
            "{MARGIN}{}    {}",
            choice("Yes", self.yes),
            choice("No", !self.yes)
        ));
        out.extend(footer(
            &[
                ("←→", "move"),
                ("y/n", "answer"),
                ("↵", "confirm"),
                ("esc", "back"),
            ],
            columns,
        ));
        out
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<bool> {
        match key.code {
            KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                self.yes = !self.yes;
            }
            // Enter confirms, so that `y` then Enter does not answer twice.
            KeyCode::Char('y' | 'Y') => self.yes = true,
            KeyCode::Char('n' | 'N') => self.yes = false,
            KeyCode::Enter => return Step::Done(self.yes),
            KeyCode::Esc => return Step::Back,
            _ => {}
        }
        Step::Stay
    }

    fn answered(&self) -> (String, String) {
        let answer = if self.yes { "Yes" } else { "No" };
        (self.label.clone(), answer.into())
    }
}

pub(crate) fn yes_no(label: &str, default: bool) -> anyhow::Result<bool> {
    ask(YesNo {
        label: clean(label),
        yes: default,
    })
}

struct Field {
    label: String,
    /// Shown while the field is empty.
    placeholder: String,
    secret: bool,
    before: String,
    after: String,
}

impl Field {
    fn text(&self) -> String {
        format!("{}{}", self.before, self.after)
    }

    fn shown(&self, text: &str) -> String {
        if self.secret {
            "•".repeat(text.chars().count())
        } else {
            text.to_string()
        }
    }
}

impl Question for Field {
    type Answer = String;

    fn lines(&self, columns: usize, _rows: usize) -> Vec<String> {
        let mut out = heading(&self.label, columns);
        let columns_left = columns.saturating_sub(4);
        let content = if self.text().is_empty() {
            let hint = truncate(&self.placeholder, columns_left);
            format!("{}{}", paint(Role::Cursor, " "), paint(Role::Dim, &hint))
        } else {
            let before = self.shown(&self.before);
            let before = tail(&before, columns_left);
            let after = self.shown(&self.after);
            let mut rest = after.chars();
            let under = rest.next().map_or(" ".into(), String::from);
            let left = columns_left.saturating_sub(width(before) + width(&under));
            format!(
                "{before}{}{}",
                paint(Role::Cursor, &under),
                truncate(rest.as_str(), left)
            )
        };
        out.push(format!("{MARGIN}{} {content}", paint(Role::Accent, "❯")));
        let enter = if self.text().is_empty() && self.placeholder.is_empty() {
            "leave empty"
        } else if self.text().is_empty() {
            "keep"
        } else {
            "confirm"
        };
        out.extend(footer(&[("↵", enter), ("esc", "back")], columns));
        out
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<String> {
        let ctrl = is_ctrl(&key);
        match key.code {
            KeyCode::Enter => return Step::Done(self.text().trim().to_string()),
            KeyCode::Esc => return Step::Back,
            KeyCode::Char('u') if ctrl => self.before.clear(),
            KeyCode::Char('a') if ctrl => {
                self.after = std::mem::take(&mut self.before) + &self.after
            }
            KeyCode::Home => self.after = std::mem::take(&mut self.before) + &self.after,
            KeyCode::Char('e') if ctrl => self.before += &std::mem::take(&mut self.after),
            KeyCode::End => self.before += &std::mem::take(&mut self.after),
            KeyCode::Char('w') if ctrl => {
                let kept = self.before.trim_end();
                let start = kept
                    .char_indices()
                    .rev()
                    .find(|(_, c)| c.is_whitespace())
                    .map_or(0, |(i, c)| i + c.len_utf8());
                self.before.truncate(start);
            }
            KeyCode::Char(c) if !ctrl => self.before.push(c),
            KeyCode::Backspace => {
                self.before.pop();
            }
            KeyCode::Delete if !self.after.is_empty() => {
                self.after.remove(0);
            }
            KeyCode::Left => {
                if let Some(c) = self.before.pop() {
                    self.after.insert(0, c);
                }
            }
            KeyCode::Right if !self.after.is_empty() => {
                let c = self.after.remove(0);
                self.before.push(c);
            }
            _ => {}
        }
        Step::Stay
    }

    fn on_paste(&mut self, text: &str) {
        let text = text.trim().replace(['\r', '\n'], " ");
        self.before.push_str(&super::sanitize(&text));
    }

    fn answered(&self) -> (String, String) {
        let text = self.text();
        let value = match (text.trim(), self.secret) {
            ("", _) if self.placeholder.is_empty() => paint(Role::Dim, "(empty)"),
            ("", _) => self.placeholder.clone(),
            (_, true) => "••••••••".into(),
            (text, false) => text.into(),
        };
        (self.label.clone(), value)
    }
}

/// A text field; an empty answer means `placeholder` to the caller.
pub(crate) fn field(label: &str, placeholder: &str, secret: bool) -> anyhow::Result<String> {
    ask(Field {
        label: clean(label),
        placeholder: placeholder.into(),
        secret,
        before: String::new(),
        after: String::new(),
    })
}

struct Pause;

impl Question for Pause {
    type Answer = ();

    fn lines(&self, columns: usize, _rows: usize) -> Vec<String> {
        footer(&[("↵", "continue")], columns).into()
    }

    fn on_key(&mut self, key: KeyEvent) -> Step<()> {
        match key.code {
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char(' ') => Step::Done(()),
            _ => Step::Stay,
        }
    }

    fn answered(&self) -> (String, String) {
        Default::default()
    }
}

/// Wait until the user has read what is on screen.
pub(crate) fn pause() -> anyhow::Result<()> {
    ask(Pause)
}

/// The labels of line-based questions, without their `: ` and line breaks.
fn clean(label: &str) -> String {
    label.trim().trim_end_matches(':').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press<Q: Question>(q: &mut Q, code: KeyCode) -> Step<Q::Answer> {
        q.on_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn list_of(n: usize) -> List {
        List {
            label: "Pick".into(),
            items: (1..=n)
                .map(|i| format!("item {i}").as_str().into())
                .collect(),
            cursor: 0,
            typed: 0,
            escape: "back",
        }
    }

    #[test]
    fn a_list_moves_wraps_and_takes_numbers() {
        let mut l = list_of(13);
        press(&mut l, KeyCode::Up);
        assert_eq!(l.cursor, 12);
        press(&mut l, KeyCode::Down);
        assert_eq!(l.cursor, 0);
        press(&mut l, KeyCode::Char('1'));
        press(&mut l, KeyCode::Char('3'));
        assert_eq!(l.cursor, 12);
        press(&mut l, KeyCode::Char('4'));
        assert!(matches!(press(&mut l, KeyCode::Enter), Step::Done(3)));
        assert!(matches!(press(&mut l, KeyCode::Esc), Step::Back));
    }

    #[test]
    fn a_long_list_scrolls_in_a_short_terminal() {
        let mut l = list_of(30);
        l.cursor = 29;
        let lines = l.lines(60, 12);
        assert!(lines.len() < 12, "{}", lines.len());
        assert!(lines.iter().any(|x| x.contains("item 30")));
    }

    #[test]
    fn yes_or_no_waits_for_enter() {
        let mut q = YesNo {
            label: String::new(),
            yes: true,
        };
        assert!(matches!(press(&mut q, KeyCode::Char('n')), Step::Stay));
        assert!(matches!(press(&mut q, KeyCode::Enter), Step::Done(false)));
    }

    #[test]
    fn alt_gr_types_and_ctrl_does_not() {
        let mut f = Field {
            label: String::new(),
            placeholder: String::new(),
            secret: false,
            before: "me".into(),
            after: String::new(),
        };
        let alt_gr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        f.on_key(KeyEvent::new(KeyCode::Char('@'), alt_gr));
        f.on_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        assert_eq!(f.text(), "me@");
    }

    #[test]
    fn a_field_edits_and_never_shows_a_secret() {
        let mut f = Field {
            label: "Token".into(),
            placeholder: String::new(),
            secret: true,
            before: String::new(),
            after: String::new(),
        };
        f.on_paste("  xoxp-é1\r\n");
        press(&mut f, KeyCode::Left);
        press(&mut f, KeyCode::Backspace);
        press(&mut f, KeyCode::Char('Z'));
        assert_eq!(f.text(), "xoxp-Z1");
        let screen = f.lines(60, 24).join("\n") + &f.answered().1;
        assert!(!screen.contains("xoxp") && screen.contains('•'));
        assert!(matches!(press(&mut f, KeyCode::Enter), Step::Done(t) if t == "xoxp-Z1"));
    }
}
