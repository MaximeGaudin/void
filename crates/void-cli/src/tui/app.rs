//! State of the interface and what each key does. No terminal and no I/O
//! here: keys and answers go in, [`Effect`]s come out.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::data::{Event, Item, Post, Reply, Request};
use super::editor::Editor;
use super::text::split_command;
use super::theme::Theme;

/// An archived conversation can be taken back during this time; only then is
/// the service told.
pub const UNDO_DELAY: Duration = Duration::from_secs(5);
const TOAST_TIME: Duration = Duration::from_secs(4);
const ERROR_TIME: Duration = Duration::from_secs(10);
/// A sent message is shown from here until the store has it.
const ECHO_TIME: Duration = Duration::from_secs(10 * 60);

/// Services that only bring messages in.
const READ_ONLY: [&str; 6] = [
    "calendar",
    "circleback",
    "github",
    "googlenews",
    "hackernews",
    "withings",
];
/// Services a new message can be written on.
pub const SENDABLE: [&str; 6] = [
    "slack", "gmail", "whatsapp", "imessage", "telegram", "linkedin",
];
/// Commands that need the terminal, or do not end.
const NOT_IN_CONSOLE: [&str; 5] = ["setup", "sync", "mcp", "tui", "update"];

pub const SNOOZES: [(&str, &str); 6] = [
    ("In 1 hour", "1h"),
    ("In 3 hours", "3h"),
    ("Tomorrow morning", "tomorrow"),
    ("In 2 days", "2d"),
    ("Monday", "monday"),
    ("In a week", "1w"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Load(LoadRequest),
    /// Run `void <args>`; the answer comes back through [`App::job_done`].
    Run(u64, Vec<String>),
    Open(String),
    Quit,
}

/// [`Request`], comparable for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadRequest {
    Inbox { muted: bool },
    Search(String),
    Thread(String),
}

impl From<LoadRequest> for Request {
    fn from(r: LoadRequest) -> Self {
        match r {
            LoadRequest::Inbox { muted } => Request::Inbox { muted },
            LoadRequest::Search(q) => Request::Search(q),
            LoadRequest::Thread(id) => Request::Thread(id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    List,
    Thread,
}

#[derive(Debug)]
pub struct Compose {
    pub via: usize,
    pub to: Editor,
    pub subject: Editor,
    pub body: Editor,
    /// 0 service, 1 recipient, 2 subject (Gmail), 3 text.
    pub field: usize,
}

#[derive(Debug)]
pub enum Mode {
    Normal,
    Search(Editor),
    Reply(Editor),
    Forward(Editor),
    Command(Editor),
    Compose(Box<Compose>),
    Snooze(usize),
    Output {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Error,
}

#[derive(Debug)]
pub struct Toast {
    pub text: String,
    pub tone: Tone,
    until: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Echo {
    Sending,
    Sent,
}

/// A reply not in the store yet.
#[derive(Debug, Clone)]
pub struct Outgoing {
    job: u64,
    pub conversation_id: String,
    pub body: String,
    pub at: i64,
    pub state: Echo,
    since: Instant,
}

#[derive(Debug)]
struct PendingArchive {
    ids: Vec<String>,
    due: Instant,
}

#[derive(Debug)]
enum Job {
    /// Messages hidden while the command runs, back if it fails.
    Hide(Vec<String>, &'static str),
    Reply(String, String),
    Send,
    Forward,
    Mute(String),
    Console(String),
}

pub struct App {
    pub theme: Theme,
    pub focus: Focus,
    pub mode: Mode,
    pub agenda: Vec<Event>,
    pub toast: Option<Toast>,
    pub outbox: Vec<Outgoing>,
    /// What the header shows on the right in remote mode.
    pub host: Option<String>,
    pub updated: Option<Instant>,
    pub show_muted: bool,
    /// Lines scrolled up from the end of the conversation.
    pub scroll: usize,
    pub search: Option<String>,
    inbox: Vec<Item>,
    found: Vec<Item>,
    /// Connector of the open tab; `None` for all.
    tab: Option<String>,
    selected: Option<String>,
    position: usize,
    thread: Option<(String, Vec<Post>)>,
    /// Messages archived or snoozed here, that the store may still list.
    gone: HashSet<String>,
    pending: Vec<PendingArchive>,
    jobs: Vec<(u64, Job)>,
    next_job: u64,
    effects: Vec<Effect>,
}

impl App {
    pub fn new(theme: Theme, host: Option<String>) -> Self {
        let mut app = Self {
            theme,
            host,
            focus: Focus::List,
            mode: Mode::Normal,
            agenda: Vec::new(),
            toast: None,
            outbox: Vec::new(),
            updated: None,
            show_muted: false,
            scroll: 0,
            search: None,
            inbox: Vec::new(),
            found: Vec::new(),
            tab: None,
            selected: None,
            position: 0,
            thread: None,
            gone: HashSet::new(),
            pending: Vec::new(),
            jobs: Vec::new(),
            next_job: 0,
            effects: Vec::new(),
        };
        app.refresh();
        app
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// Commands still running: quitting waits for them.
    pub fn busy(&self) -> usize {
        self.jobs.len()
    }

    // --- what is shown -------------------------------------------------

    fn waiting(&self) -> impl Iterator<Item = &Item> {
        self.inbox
            .iter()
            .filter(|i| !i.message_ids.iter().all(|id| self.gone.contains(id)))
    }

    /// Connectors with something in the inbox and how many conversations,
    /// the fullest first.
    pub fn tabs(&self) -> Vec<(Option<String>, usize)> {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for item in self.waiting() {
            match counts.iter_mut().find(|(c, _)| *c == item.connector) {
                Some((_, n)) => *n += 1,
                None => counts.push((item.connector.clone(), 1)),
            }
        }
        if let Some(open) = &self.tab {
            if !counts.iter().any(|(c, _)| c == open) {
                counts.push((open.clone(), 0));
            }
        }
        counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let all = (None, self.waiting().count());
        std::iter::once(all)
            .chain(counts.into_iter().map(|(c, n)| (Some(c), n)))
            .collect()
    }

    pub fn tab(&self) -> Option<&str> {
        self.tab.as_deref()
    }

    pub fn items(&self) -> Vec<&Item> {
        if self.search.is_some() {
            return self.found.iter().collect();
        }
        self.waiting()
            .filter(|i| self.tab.as_ref().is_none_or(|t| *t == i.connector))
            .collect()
    }

    pub fn position(&self) -> usize {
        self.position
    }

    pub fn current(&self) -> Option<&Item> {
        self.items().get(self.position).copied()
    }

    /// Messages of the selected conversation, once read.
    pub fn posts(&self) -> Option<&[Post]> {
        let (id, posts) = self.thread.as_ref()?;
        (self.selected.as_ref() == Some(id)).then_some(posts.as_slice())
    }

    // --- answers -------------------------------------------------------

    pub fn on_reply(&mut self, reply: Reply) {
        match reply {
            Reply::Inbox { items, agenda } => {
                let listed: HashSet<&String> =
                    items.iter().flat_map(|i| i.message_ids.iter()).collect();
                let held: HashSet<String> = self
                    .pending
                    .iter()
                    .flat_map(|p| p.ids.iter().cloned())
                    .collect();
                self.gone
                    .retain(|id| listed.contains(id) || held.contains(id));
                self.inbox = items;
                self.agenda = agenda;
                self.updated = Some(Instant::now());
                self.reselect();
            }
            Reply::Search { query, items } => {
                if self.search.as_ref() == Some(&query) {
                    self.found = items;
                    self.position = 0;
                    self.reselect();
                }
            }
            Reply::Thread { id, posts } => {
                self.outbox.retain(|o| {
                    o.conversation_id != id
                        || !posts
                            .iter()
                            .any(|p| p.mine && p.at >= o.at - 120 && p.body.trim() == o.body.trim())
                });
                if self.selected.as_ref() == Some(&id) {
                    self.thread = Some((id, posts));
                }
            }
            Reply::Failed(e) => self.say(Tone::Error, e),
        }
    }

    pub fn job_done(&mut self, id: u64, result: Result<String, String>) {
        let Some(at) = self.jobs.iter().position(|(j, _)| *j == id) else {
            return;
        };
        let (_, job) = self.jobs.remove(at);
        match (job, result) {
            (Job::Console(title), result) => {
                let (Ok(text) | Err(text)) = result;
                self.mode = Mode::Output {
                    title,
                    lines: super::text::sanitize(&text)
                        .lines()
                        .map(str::to_string)
                        .collect(),
                    scroll: 0,
                };
            }
            (Job::Hide(..), Ok(_)) => {}
            (Job::Hide(ids, what), Err(e)) => {
                for id in &ids {
                    self.gone.remove(id);
                }
                self.reselect();
                self.say(Tone::Error, format!("{what} failed: {e}"));
            }
            (Job::Reply(..), Ok(_)) => {
                if let Some(o) = self.outbox.iter_mut().find(|o| o.job == id) {
                    o.state = Echo::Sent;
                }
                self.say(Tone::Success, "Reply sent");
            }
            (Job::Reply(conversation, text), Err(e)) => {
                self.outbox.retain(|o| o.job != id);
                self.say(Tone::Error, format!("Not sent: {e}"));
                // Give the text back, unless something else is being typed.
                if self.selected.as_ref() == Some(&conversation)
                    && matches!(self.mode, Mode::Normal)
                {
                    self.mode = Mode::Reply(Editor::multiline(&text));
                }
            }
            (Job::Send, Ok(_)) => self.say(Tone::Success, "Message sent"),
            (Job::Forward, Ok(_)) => self.say(Tone::Success, "Forwarded"),
            (Job::Mute(name), Ok(_)) => self.say(Tone::Success, format!("Muted {name}")),
            (Job::Send | Job::Forward | Job::Mute(_), Err(e)) => self.say(Tone::Error, e),
        }
        self.refresh();
    }

    /// Called often: archives whose undo time is over are carried out.
    pub fn tick(&mut self, now: Instant) {
        let (due, waiting) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p: &PendingArchive| p.due <= now);
        self.pending = waiting;
        for archive in due {
            self.archive_now(archive.ids);
        }
        if self.toast.as_ref().is_some_and(|t| t.until <= now) {
            self.toast = None;
        }
        self.outbox
            .retain(|o| o.state == Echo::Sending || now.duration_since(o.since) < ECHO_TIME);
    }

    pub fn refresh(&mut self) {
        self.effects.push(Effect::Load(LoadRequest::Inbox {
            muted: self.show_muted,
        }));
        if let Some(id) = self.selected.clone() {
            self.effects.push(Effect::Load(LoadRequest::Thread(id)));
        }
    }

    // --- internals -----------------------------------------------------

    pub fn say(&mut self, tone: Tone, text: impl Into<String>) {
        let time = if tone == Tone::Error {
            ERROR_TIME
        } else {
            TOAST_TIME
        };
        self.toast = Some(Toast {
            text: super::text::one_line(&text.into()),
            tone,
            until: Instant::now() + time,
        });
    }

    fn run(&mut self, job: Job, args: Vec<String>) -> u64 {
        let id = self.next_job;
        self.next_job += 1;
        self.jobs.push((id, job));
        self.effects.push(Effect::Run(id, args));
        id
    }

    fn archive_now(&mut self, ids: Vec<String>) {
        let args = std::iter::once("archive".to_string())
            .chain(std::iter::once("--".into()))
            .chain(ids.iter().cloned())
            .collect();
        self.run(Job::Hide(ids, "Archiving"), args);
    }

    /// Keep the same conversation selected when the list changes; when it
    /// left, the next one takes its place.
    fn reselect(&mut self) {
        let items = self.items();
        let same = self
            .selected
            .as_ref()
            .and_then(|s| items.iter().position(|i| i.conversation_id == *s));
        let position = same.unwrap_or(self.position.min(items.len().saturating_sub(1)));
        self.select(position);
    }

    fn select(&mut self, position: usize) {
        let items = self.items();
        let position = position.min(items.len().saturating_sub(1));
        let id = items.get(position).map(|i| i.conversation_id.clone());
        self.position = position;
        if id != self.selected {
            self.scroll = 0;
            self.selected = id;
            match self.selected.clone() {
                Some(id) => self.effects.push(Effect::Load(LoadRequest::Thread(id))),
                None => self.focus = Focus::List,
            }
        }
    }

    fn switch_tab(&mut self, step: isize) {
        self.close_search();
        let tabs = self.tabs();
        let at = tabs.iter().position(|(t, _)| *t == self.tab).unwrap_or(0);
        let next = (at as isize + step).rem_euclid(tabs.len() as isize) as usize;
        self.open_tab(next);
    }

    fn open_tab(&mut self, index: usize) {
        if let Some((tab, _)) = self.tabs().into_iter().nth(index) {
            self.close_search();
            self.tab = tab;
            self.focus = Focus::List;
            self.select(0);
        }
    }

    fn close_search(&mut self) {
        if self.search.take().is_some() {
            self.found.clear();
            self.reselect();
        }
    }

    // --- keys ----------------------------------------------------------

    pub fn on_paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::Search(e) | Mode::Reply(e) | Mode::Forward(e) | Mode::Command(e) => {
                e.insert(text)
            }
            Mode::Compose(c) => {
                if let Some(e) = c.editor() {
                    e.insert(text);
                }
            }
            _ => {}
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            // Leaves a field first, so that a reflex does not lose a draft
            // and the session at once.
            if matches!(self.mode, Mode::Normal) {
                self.quit();
            } else {
                self.mode = Mode::Normal;
            }
            return;
        }
        if matches!(self.mode, Mode::Normal) {
            return self.normal_key(key);
        }
        if key.code == KeyCode::Esc {
            self.mode = Mode::Normal;
            return;
        }
        let submit = key.code == KeyCode::Enter && key.modifiers.is_empty();
        match &mut self.mode {
            Mode::Normal => {}
            Mode::Help => self.mode = Mode::Normal,
            Mode::Output { scroll, lines, .. } => match key.code {
                KeyCode::Char('q') => self.mode = Mode::Normal,
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = (*scroll + 1).min(lines.len().saturating_sub(1));
                }
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    *scroll = (*scroll + 15).min(lines.len().saturating_sub(1));
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(15),
                _ => {}
            },
            Mode::Snooze(choice) => match key.code {
                KeyCode::Down | KeyCode::Char('j') => *choice = (*choice + 1) % SNOOZES.len(),
                KeyCode::Up | KeyCode::Char('k') => {
                    *choice = (*choice + SNOOZES.len() - 1) % SNOOZES.len();
                }
                KeyCode::Enter => {
                    let choice = *choice;
                    self.mode = Mode::Normal;
                    self.snooze(choice);
                }
                KeyCode::Char(c @ '1'..='6') => {
                    self.mode = Mode::Normal;
                    self.snooze(c as usize - '1' as usize);
                }
                _ => {}
            },
            Mode::Compose(compose) => {
                if submit && compose.field == 3 {
                    self.submit_compose();
                } else {
                    compose.on_key(key);
                }
            }
            Mode::Search(e) | Mode::Reply(e) | Mode::Forward(e) | Mode::Command(e) => {
                if submit {
                    let text = e.text();
                    self.submit(text);
                } else {
                    e.on_key(key);
                }
            }
        }
    }

    fn submit(&mut self, text: String) {
        let blank = text.trim().is_empty();
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            _ if blank => {}
            Mode::Search(_) => {
                let query = text.trim().to_string();
                self.search = Some(query.clone());
                self.found.clear();
                self.focus = Focus::List;
                self.select(0);
                self.effects.push(Effect::Load(LoadRequest::Search(query)));
            }
            Mode::Reply(_) => self.reply(text),
            Mode::Forward(_) => {
                if let Some(id) = self.current().and_then(|i| i.message_ids.first().cloned()) {
                    let to = text.trim();
                    let args = vec!["forward".into(), format!("--to={to}"), "--".into(), id];
                    self.say(Tone::Info, format!("Forwarding to {to}…"));
                    self.run(Job::Forward, args);
                }
            }
            Mode::Command(_) => self.console(&text),
            _ => {}
        }
    }

    fn normal_key(&mut self, key: KeyEvent) {
        let reading = self.focus == Focus::Thread;
        match key.code {
            KeyCode::Char('q') => self.quit(),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('/') => self.mode = Mode::Search(Editor::line()),
            KeyCode::Char(':') => self.mode = Mode::Command(Editor::line()),
            KeyCode::Char('c') => {
                self.mode = Mode::Compose(Box::new(Compose::new(self.tab.as_deref())));
            }
            KeyCode::Char('R') => {
                self.say(Tone::Info, "Refreshing…");
                self.refresh();
            }
            KeyCode::Char('u') => self.undo(),
            KeyCode::Char('a') => {
                self.show_muted = !self.show_muted;
                let what = if self.show_muted { "shown" } else { "hidden" };
                self.say(Tone::Info, format!("Muted conversations {what}"));
                self.refresh();
            }
            KeyCode::Tab => self.switch_tab(1),
            KeyCode::BackTab => self.switch_tab(-1),
            KeyCode::Right if !reading => self.switch_tab(1),
            KeyCode::Left if !reading => self.switch_tab(-1),
            KeyCode::Char(c @ '1'..='9') => self.open_tab(c as usize - '1' as usize),
            KeyCode::Esc | KeyCode::Left if reading => self.focus = Focus::List,
            KeyCode::Esc => self.close_search(),
            KeyCode::Down | KeyCode::Char('j') if reading => self.scroll_by(-1),
            KeyCode::Up | KeyCode::Char('k') if reading => self.scroll_by(1),
            KeyCode::Down | KeyCode::Char('j') => self.select(self.position + 1),
            KeyCode::Up | KeyCode::Char('k') => self.select(self.position.saturating_sub(1)),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(-10),
            KeyCode::PageUp => self.scroll_by(10),
            KeyCode::Char('g') | KeyCode::Home if !reading => self.select(0),
            KeyCode::Char('G') | KeyCode::End if !reading => self.select(usize::MAX),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = usize::MAX,
            KeyCode::Char('G') | KeyCode::End => self.scroll = 0,
            KeyCode::Enter if !reading && self.current().is_some() => self.focus = Focus::Thread,
            _ if self.current().is_some() => self.item_key(key.code),
            _ => {}
        }
    }

    /// Keys acting on the selected conversation.
    fn item_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('r') | KeyCode::Enter => {
                let connector = self.current().map(|i| i.connector.clone());
                match connector {
                    Some(c) if READ_ONLY.contains(&c.as_str()) => {
                        self.say(Tone::Info, format!("{} is read-only", label(&c)));
                    }
                    _ => {
                        self.focus = Focus::Thread;
                        self.scroll = 0;
                        self.mode = Mode::Reply(Editor::multiline(""));
                    }
                }
            }
            KeyCode::Char('e') => self.archive(),
            KeyCode::Char('h') => self.mode = Mode::Snooze(2),
            KeyCode::Char('f') => self.mode = Mode::Forward(Editor::line()),
            KeyCode::Char('M') => {
                if let Some((id, name)) = self
                    .current()
                    .map(|i| (i.conversation_id.clone(), i.name.clone()))
                {
                    self.say(Tone::Info, format!("Muting {name}…"));
                    self.run(Job::Mute(name), vec!["mute".into(), "--".into(), id]);
                }
            }
            KeyCode::Char('o') => {
                let link = self
                    .posts()
                    .and_then(|posts| posts.iter().rev().find_map(|p| p.link.clone()));
                match link {
                    Some(link) => self.effects.push(Effect::Open(link)),
                    None => self.say(Tone::Info, "No link in this conversation"),
                }
            }
            _ => {}
        }
    }

    fn scroll_by(&mut self, lines: isize) {
        self.scroll = self.scroll.saturating_add_signed(lines);
    }

    fn hide_current(&mut self) -> Option<(Vec<String>, String)> {
        let (ids, name) = self
            .current()
            .map(|i| (i.message_ids.clone(), i.name.clone()))?;
        self.gone.extend(ids.iter().cloned());
        if self.search.is_some() {
            let id = self.selected.clone();
            self.found
                .retain(|i| Some(&i.conversation_id) != id.as_ref());
        }
        self.focus = Focus::List;
        self.reselect();
        Some((ids, name))
    }

    fn archive(&mut self) {
        if let Some((ids, name)) = self.hide_current() {
            self.pending.push(PendingArchive {
                ids,
                due: Instant::now() + UNDO_DELAY,
            });
            self.say(Tone::Success, format!("Archived {name} · u to undo"));
        }
    }

    fn undo(&mut self) {
        match self.pending.pop() {
            Some(archive) => {
                for id in &archive.ids {
                    self.gone.remove(id);
                }
                self.reselect();
                let back = self
                    .items()
                    .iter()
                    .position(|i| i.message_ids.iter().any(|id| archive.ids.contains(id)));
                if let Some(position) = back {
                    self.select(position);
                }
                self.say(Tone::Info, "Back in the inbox");
            }
            None => self.say(Tone::Info, "Nothing to undo"),
        }
    }

    fn snooze(&mut self, choice: usize) {
        let (when, until) = SNOOZES[choice];
        if let Some((ids, name)) = self.hide_current() {
            let args = [
                "snooze".to_string(),
                format!("--until={until}"),
                "--".into(),
            ]
            .into_iter()
            .chain(ids.iter().cloned())
            .collect();
            self.run(Job::Hide(ids, "Snoozing"), args);
            self.say(
                Tone::Success,
                format!("Snoozed {name} · back {}", when.to_lowercase()),
            );
        }
    }

    fn reply(&mut self, text: String) {
        // The last message of someone else when there is one: that is who an
        // email is answered to.
        let target = self
            .posts()
            .and_then(|p| p.iter().rev().find(|p| !p.mine).or(p.last()))
            .map(|p| p.id.clone())
            .or_else(|| self.current().and_then(|i| i.message_ids.first().cloned()));
        let (Some(target), Some(conversation)) = (target, self.selected.clone()) else {
            return self.say(Tone::Error, "No message to reply to");
        };
        let args = vec![
            "reply".into(),
            format!("--message={text}"),
            "--".into(),
            target,
        ];
        let job = self.run(Job::Reply(conversation.clone(), text.clone()), args);
        self.outbox.push(Outgoing {
            job,
            conversation_id: conversation,
            body: text,
            at: chrono::Utc::now().timestamp(),
            state: Echo::Sending,
            since: Instant::now(),
        });
        self.scroll = 0;
    }

    fn submit_compose(&mut self) {
        let Mode::Compose(c) = &mut self.mode else {
            return;
        };
        let via = SENDABLE[c.via];
        let missing = if c.to.is_blank() {
            Some((1, "Who is it for?"))
        } else if via == "gmail" && c.subject.is_blank() {
            Some((2, "An email needs a subject"))
        } else if c.body.is_blank() {
            Some((3, "The message is empty"))
        } else {
            None
        };
        if let Some((field, why)) = missing {
            c.field = field;
            return self.say(Tone::Error, why);
        }
        let to = c.to.text().trim().to_string();
        let mut args = vec!["send".into(), format!("--via={via}"), format!("--to={to}")];
        if via == "gmail" {
            args.push(format!("--subject={}", c.subject.text().trim()));
        }
        args.push(format!("--message={}", c.body.text()));
        self.mode = Mode::Normal;
        self.say(Tone::Info, format!("Sending to {to}…"));
        self.run(Job::Send, args);
    }

    fn console(&mut self, line: &str) {
        let mut args = match split_command(line) {
            Ok(args) => args,
            Err(e) => return self.say(Tone::Error, e),
        };
        if args.first().is_some_and(|a| a == "void") {
            args.remove(0);
        }
        let status_only = args.first().is_some_and(|a| a == "sync")
            && args.iter().any(|a| a == "status" || a == "--status");
        match args.first() {
            None => {}
            Some(c) if NOT_IN_CONSOLE.contains(&c.as_str()) && !status_only => {
                let text = format!("Run `void {c}` in a terminal");
                self.say(Tone::Info, text);
            }
            Some(_) => {
                self.say(Tone::Info, "Running…");
                self.run(Job::Console(format!("void {}", line.trim())), args);
            }
        }
    }

    fn quit(&mut self) {
        for archive in std::mem::take(&mut self.pending) {
            self.archive_now(archive.ids);
        }
        self.effects.push(Effect::Quit);
    }
}

impl Compose {
    fn new(tab: Option<&str>) -> Self {
        Self {
            via: tab
                .and_then(|t| SENDABLE.iter().position(|s| *s == t))
                .unwrap_or(0),
            to: Editor::line(),
            subject: Editor::line(),
            body: Editor::multiline(""),
            field: 1,
        }
    }

    pub fn has_subject(&self) -> bool {
        SENDABLE[self.via] == "gmail"
    }

    fn editor(&mut self) -> Option<&mut Editor> {
        match self.field {
            1 => Some(&mut self.to),
            2 => Some(&mut self.subject),
            3 => Some(&mut self.body),
            _ => None,
        }
    }

    fn step(&mut self, by: usize) {
        self.field = (self.field + by) % 4;
        if self.field == 2 && !self.has_subject() {
            self.field = (self.field + by) % 4;
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Tab => self.step(1),
            KeyCode::BackTab => self.step(3),
            KeyCode::Enter if self.field < 3 => self.step(1),
            KeyCode::Right | KeyCode::Char(' ') if self.field == 0 => {
                self.via = (self.via + 1) % SENDABLE.len();
            }
            KeyCode::Left if self.field == 0 => {
                self.via = (self.via + SENDABLE.len() - 1) % SENDABLE.len();
            }
            _ => {
                if let Some(e) = self.editor() {
                    e.on_key(key);
                }
            }
        }
    }
}

/// Name of a connector as people write it.
pub fn label(connector: &str) -> &'static str {
    match connector {
        "whatsapp" => "WhatsApp",
        "imessage" => "iMessage",
        "telegram" => "Telegram",
        "slack" => "Slack",
        "gmail" => "Gmail",
        "calendar" => "Calendar",
        "linkedin" => "LinkedIn",
        "github" => "GitHub",
        "hackernews" => "Hacker News",
        "googlenews" => "Google News",
        "reddit" => "Reddit",
        "circleback" => "Circleback",
        "withings" => "Withings",
        _ => "Other",
    }
}

#[cfg(test)]
#[path = "app_tests.rs"]
pub(crate) mod tests;
