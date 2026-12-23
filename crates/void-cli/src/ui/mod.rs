//! How the interactive commands (`setup`, `doctor`, `update`) look on a
//! terminal: coloured status lines, pages, spinners, and the questions of
//! [`ask`].
//!
//! Everything is written to stderr, in the normal screen, so a QR code or a
//! sign-in link fits in the flow and stays in the scrollback. When stderr is
//! not a terminal the text is written as is, without any styling: scripts read
//! the same output as ever.

pub(crate) mod ask;
mod logo;
mod text;
mod theme;

use std::future::Future;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub(crate) use text::{sanitize, truncate, width, wrap};
pub(crate) use theme::{paint, Role};

/// Left margin of every line.
pub(crate) const MARGIN: &str = "  ";
const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const FRAME_TIME: Duration = Duration::from_millis(80);
/// Labels of checks are padded to this many columns, to line up the values.
const LABEL: usize = 26;

/// Shared by the commands that ask questions.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct UiArgs {
    /// Plain text and line-based questions, without colours or live fields
    /// (always so when VOID_NO_TUI is set)
    #[arg(long)]
    pub(crate) no_tui: bool,
}

static PLAIN: AtomicBool = AtomicBool::new(false);

impl UiArgs {
    pub(crate) fn is_plain(&self) -> bool {
        self.no_tui || std::env::var_os("VOID_NO_TUI").is_some_and(|v| !v.is_empty() && v != "0")
    }
}

/// To call before anything is written.
pub(crate) fn use_plain_text() {
    PLAIN.store(true, Ordering::Relaxed);
}

/// Whether stderr is a terminal that understands styling.
pub(crate) fn styled() -> bool {
    static STYLED: OnceLock<bool> = OnceLock::new();
    if PLAIN.load(Ordering::Relaxed) {
        return false;
    }
    *STYLED.get_or_init(|| {
        if cfg!(test) || !std::io::stderr().is_terminal() {
            return false;
        }
        #[cfg(windows)]
        if !crossterm::ansi_support::supports_ansi() {
            return false;
        }
        std::env::var("TERM").map_or(cfg!(windows), |t| t != "dumb")
    })
}

/// Whether log lines may be coloured: on a terminal, not in a log file, and
/// not with `NO_COLOR`.
pub(crate) fn log_colours() -> bool {
    std::io::stderr().is_terminal() && theme::has_colours()
}

/// Whether questions can be asked with arrow keys and live fields.
pub(crate) fn interactive() -> bool {
    styled() && std::io::stdin().is_terminal()
}

fn columns() -> usize {
    crossterm::terminal::size().map_or(80, |(c, _)| usize::from(c).max(20))
}

/// `eprintln!` for the interactive commands: styled on a terminal.
macro_rules! say {
    () => { $crate::ui::line("") };
    ($($arg:tt)*) => { $crate::ui::line(&format!($($arg)*)) };
}
pub(crate) use say;

pub(crate) fn line(text: &str) {
    if !styled() {
        eprintln!("{text}");
        return;
    }
    for l in text.split('\n') {
        let blank = l.trim().is_empty();
        if blank && (BLANK.load(Ordering::Relaxed) || LAST.load(Ordering::Relaxed) == FRESH) {
            continue;
        }
        BLANK.store(blank, Ordering::Relaxed);
        if !blank {
            LAST.store(SAID, Ordering::Relaxed);
        }
        eprintln!("{}", decorate(&sanitize(l), columns()));
    }
}

/// Status prefixes of the plain output, with what a terminal shows instead.
const MARKS: [(&str, &str, Role); 9] = [
    ("[OK] ", "✓", Role::Success),
    ("✓ ", "✓", Role::Success),
    ("[!!] ", "✗", Role::Error),
    ("✗ ", "✗", Role::Error),
    ("[--] ", "○", Role::Dim),
    ("[WARN] ", "!", Role::Warning),
    ("[warn] ", "!", Role::Warning),
    ("⚠️  ", "!", Role::Warning),
    ("[note] ", "→", Role::Accent),
];

fn decorate(line: &str, columns: usize) -> String {
    let body = line.trim_start();
    let indent = line.len() - body.len();
    if body.is_empty() {
        return String::new();
    }
    for (prefix, glyph, role) in MARKS {
        let Some(rest) = body.strip_prefix(prefix) else {
            continue;
        };
        let start = format!("{MARGIN}{}", " ".repeat(indent.saturating_sub(2)));
        let is_check = prefix == "[OK] " || prefix == "[--] ";
        let parts = rest.split_once(": ").or_else(|| rest.split_once(" — "));
        let rest = match parts {
            Some((label, value)) if is_check && width(label) <= 40 => check(label, value),
            _ => {
                let hang = start.len() + 2;
                let lines = wrap(rest, columns.saturating_sub(hang + 1).max(20));
                let lines: Vec<String> = lines.iter().map(|l| inline(l)).collect();
                lines.join(&format!("\n{}", " ".repeat(hang)))
            }
        };
        return format!("{start}{} {rest}", paint(role, glyph));
    }
    let pad = " ".repeat(indent);
    if body.starts_with("Skipped") || body.starts_with("Nothing removed") {
        return format!("{MARGIN}{pad}{}", paint(Role::Dim, body));
    }
    if let Some(rest) = body.strip_prefix("• ") {
        return format!("{MARGIN}{pad}{} {}", paint(Role::Dim, "•"), inline(rest));
    }
    if let Some((number, rest)) = body.split_once(". ") {
        if number.len() <= 2 && number.bytes().all(|b| b.is_ascii_digit()) {
            return format!(
                "{MARGIN}{pad}{}  {}",
                paint(Role::Accent, number),
                inline(rest)
            );
        }
    }
    // Lists of names with their meaning: `chat:write     — Send messages`.
    if let Some((name, meaning)) = body.split_once("  — ") {
        return format!("{MARGIN}{pad}{name}  {}", paint(Role::Dim, meaning));
    }
    format!("{MARGIN}{pad}{}", inline(body))
}

/// A line that explains the one above it, `indent` columns in the plain output.
pub(crate) fn detail(indent: usize, text: &str) {
    if !styled() {
        eprintln!("{}{text}", " ".repeat(indent));
        return;
    }
    for l in wrap(&sanitize(text), room(2).max(20)) {
        eprintln!("{MARGIN}  {}", paint(Role::Dim, &l));
    }
}

/// A finished action, marked as such on a terminal only.
pub(crate) fn done(text: &str) {
    if styled() {
        line(&format!("✓ {text}"));
    } else {
        eprintln!("{text}");
    }
}

fn check(label: &str, value: &str) -> String {
    let gap = " ".repeat(LABEL.saturating_sub(width(label)).max(2));
    format!("{label}{gap}{}", paint(Role::Dim, value))
}

/// Web addresses, `code` and "names of buttons" stand out in a sentence.
fn inline(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['`', '"', 'h']) {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let quote = &from[..1];
        if quote == "h" {
            if from.starts_with("https://") || from.starts_with("http://") {
                let end = from
                    .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '`' | '>'))
                    .unwrap_or(from.len());
                let url = from[..end].trim_end_matches(['.', ',', ';', ':']);
                out.push_str(&paint(Role::Link, url));
                rest = &from[url.len()..];
            } else {
                out.push('h');
                rest = &from[1..];
            }
        } else if let Some(end) = from[1..].find(quote) {
            let inner = &from[1..=end];
            out.push_str(&paint(Role::Bold, inner));
            rest = &from[end + 2..];
        } else {
            out.push_str(quote);
            rest = &from[1..];
        }
    }
    out.push_str(rest);
    out
}

// What happened since the page started, to know whether it can be replaced.
const FRESH: u8 = 0;
const ANSWERED: u8 = 1;
const SAID: u8 = 2;
static LAST: AtomicU8 = AtomicU8::new(FRESH);
/// The last line written is empty.
static BLANK: AtomicBool = AtomicBool::new(false);
static PAGED: AtomicBool = AtomicBool::new(false);
static PLACE: Mutex<String> = Mutex::new(String::new());

/// Whether text was written since the last answer.
fn said() -> bool {
    LAST.load(Ordering::Relaxed) == SAID
}

pub(crate) fn answered() {
    LAST.store(ANSWERED, Ordering::Relaxed);
    BLANK.store(false, Ordering::Relaxed);
}

/// From now on, [`page`], [`service`] and [`step`] start on an empty screen.
pub(crate) fn use_pages() {
    PAGED.store(interactive(), Ordering::Relaxed);
}

/// Scroll what is on screen out of sight (it stays in the scrollback) and put
/// the title at the top.
fn new_page(title: &str) {
    empty_screen();
    header(title);
}

fn empty_screen() {
    let rows = crossterm::terminal::size().map_or(24, |(_, r)| r);
    eprint!("{}\x1b[H\x1b[J", "\n".repeat(rows.saturating_sub(1).into()));
    LAST.store(FRESH, Ordering::Relaxed);
}

/// The first page of a [`use_pages`] command: the logo, `lines` and a list.
pub(crate) fn home(
    title: &str,
    lines: Vec<String>,
    label: &str,
    options: &[&str],
) -> anyhow::Result<usize> {
    if said() {
        ask::pause()?;
    }
    empty_screen();
    ask::home(title, lines, label, options)
}

/// Title of a command that runs on one page, below the logo appearing.
pub(crate) async fn opening(title_text: &str) {
    let columns = logo_columns(0);
    if !styled() || columns.is_none() || !theme::has_colours() {
        return title(title_text);
    }
    let start = std::time::Instant::now();
    let mut live = Live::default();
    let mut frames = frames();
    loop {
        frames.tick().await;
        let time = start.elapsed().as_secs_f32().min(logo::INTRO);
        live.draw(&logo_lines(time, columns.unwrap_or_default()));
        if time >= logo::INTRO {
            break;
        }
    }
    header(title_text);
}

fn logo_lines(time: f32, columns: usize) -> Vec<String> {
    let frame = logo::frame(time, columns);
    frame.into_iter().map(|l| format!("{MARGIN}{l}")).collect()
}

/// Width of the logo, if it fits with `below` more lines under it.
fn logo_columns(below: usize) -> Option<usize> {
    let (columns, rows) = crossterm::terminal::size().ok()?;
    let columns = usize::from(columns).saturating_sub(4).min(76);
    let fits = usize::from(rows) > logo::ROWS + below + 1;
    (fits && columns >= logo::MIN_COLUMNS).then_some(columns)
}

fn header(title: &str) {
    for l in header_lines(title) {
        eprintln!("{l}");
    }
    LAST.store(FRESH, Ordering::Relaxed);
    BLANK.store(true, Ordering::Relaxed);
}

fn header_lines(title: &str) -> [String; 4] {
    let mut words = title.split(" › ");
    let first = words.next().unwrap_or_default();
    let mut shown = format!(
        "{} {}",
        paint(Role::Brand, "void"),
        paint(Role::Bold, first)
    );
    for w in words {
        shown.push_str(&format!(
            " {} {}",
            paint(Role::Faint, "›"),
            paint(Role::Bold, w)
        ));
    }
    let rule = "─".repeat(columns().saturating_sub(4).min(76));
    [
        String::new(),
        format!("{MARGIN}{shown}"),
        format!("{MARGIN}{}", paint(Role::Faint, &rule)),
        String::new(),
    ]
}

/// Title of a command that runs on one page.
pub(crate) fn title(title: &str) {
    if styled() {
        header(title);
    }
}

/// Start a page of a [`use_pages`] command. What was written since the last
/// answer is left on screen until the user has read it.
pub(crate) fn page(title: &str) -> anyhow::Result<()> {
    if !PAGED.load(Ordering::Relaxed) {
        return Ok(());
    }
    if said() {
        ask::pause()?;
    }
    new_page(title);
    Ok(())
}

/// Start the setup of one service. `plain` is its heading without styling.
pub(crate) fn service(connector: &str, plain: &str) -> anyhow::Result<()> {
    if !styled() {
        eprintln!("{plain}");
        return Ok(());
    }
    let place = format!("setup › {}", label_of(connector));
    page(&place)?;
    *PLACE.lock().unwrap_or_else(|e| e.into_inner()) = place;
    Ok(())
}

/// Heading of step `n` of `total`; `plain` is the heading without styling.
pub(crate) fn step(n: usize, total: usize, title: &str, plain: &str) {
    if !styled() {
        eprintln!("{plain}");
        return;
    }
    if PAGED.load(Ordering::Relaxed) && LAST.load(Ordering::Relaxed) == ANSWERED {
        let place = PLACE.lock().unwrap_or_else(|e| e.into_inner()).clone();
        new_page(&place);
    } else {
        eprintln!();
    }
    let dots = format!(
        "{}{}",
        paint(Role::Accent, &"●".repeat(n)),
        paint(Role::Faint, &"○".repeat(total.saturating_sub(n)))
    );
    eprintln!(
        "{MARGIN}{dots}  {}",
        paint(Role::Dim, &format!("step {n} of {total}"))
    );
    eprintln!("{MARGIN}{}\n", paint(Role::Bold, title));
    LAST.store(SAID, Ordering::Relaxed);
    BLANK.store(true, Ordering::Relaxed);
}

/// Heading of a group of checks; the plain output has none.
pub(crate) fn section(title: &str) {
    if styled() {
        if LAST.load(Ordering::Relaxed) != FRESH {
            eprintln!();
        }
        eprintln!("{MARGIN}{}", paint(Role::Bold, title));
    }
}

/// A block the user must not miss.
pub(crate) fn note(title: &str, lines: &[&str]) {
    if !styled() {
        eprintln!("\n{title}");
        for l in lines {
            eprintln!("  {l}");
        }
        eprintln!();
        return;
    }
    let bar = paint(Role::Warning, "┃");
    eprintln!();
    eprintln!("{MARGIN}{bar} {}", paint(Role::Warning, title));
    for l in lines {
        eprintln!(
            "{MARGIN}{bar} {}",
            decorate(l, columns()).trim_start_matches(MARGIN)
        );
    }
    eprintln!();
    LAST.store(SAID, Ordering::Relaxed);
}

/// Name of a service as people know it.
pub(crate) fn label_of(connector: &str) -> &str {
    crate::connectors::by_id(connector).map_or(connector, |p| p.menu_label)
}

/// `● name        Service`, in the colour of the service.
pub(crate) fn connection_line(id: &str, connector: &str, name_width: usize) -> String {
    format!(
        "{MARGIN}{} {id}{}{}",
        paint(Role::Connector(connector), "●"),
        " ".repeat(name_width.saturating_sub(width(id)) + 3),
        paint(Role::Dim, label_of(connector))
    )
}

/// Lines that are redrawn in place while something is running.
#[derive(Default)]
pub(crate) struct Live {
    drawn: Vec<String>,
    frame: usize,
}

impl Live {
    pub(crate) fn spinner(&self) -> String {
        paint(Role::Accent, FRAMES[self.frame % FRAMES.len()])
    }

    /// Replace the lines drawn before. Each must fit the terminal's width.
    pub(crate) fn draw(&mut self, lines: &[String]) {
        // Lines scrolled off the top could not be redrawn.
        let rows = crossterm::terminal::size().map_or(24, |(_, r)| usize::from(r));
        let lines = &lines[..lines.len().min(rows.saturating_sub(1))];
        let mut out = String::new();
        if !self.drawn.is_empty() {
            out = format!("\x1b[{}A\r", self.drawn.len());
        }
        for (i, l) in lines.iter().enumerate() {
            // Only what changed is written, which neither flickers nor floods
            // a remote terminal.
            if self.drawn.get(i) != Some(l) {
                out.push_str(l);
                out.push_str("\x1b[K");
            }
            // Raw mode does not return to the margin by itself.
            out.push_str("\r\n");
        }
        out.push_str("\x1b[J");
        eprint!("{out}");
        std::io::stderr().flush().ok();
        self.drawn = lines.to_vec();
        self.frame += 1;
    }

    pub(crate) fn clear(&mut self) {
        if !self.drawn.is_empty() {
            eprint!("\x1b[{}A\r\x1b[J", self.drawn.len());
            std::io::stderr().flush().ok();
            self.drawn.clear();
        }
    }
}

/// Columns left for text after the margin and `used` columns.
pub(crate) fn room(used: usize) -> usize {
    columns().saturating_sub(MARGIN.len() + used + 1)
}

pub(crate) fn frames() -> tokio::time::Interval {
    tokio::time::interval(FRAME_TIME)
}

/// Await `work` behind a spinner. Not for work that writes to the terminal.
pub(crate) async fn busy<T>(label: &str, work: impl Future<Output = T>) -> T {
    if !styled() {
        return work.await;
    }
    let mut work = std::pin::pin!(work);
    let mut live = Live::default();
    let mut frames = frames();
    let label = truncate(label, room(2));
    loop {
        tokio::select! {
            done = &mut work => {
                live.clear();
                return done;
            }
            _ = frames.tick() => {
                let l = format!("{MARGIN}{} {}", live.spinner(), paint(Role::Dim, &label));
                live.draw(&[l]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` without colour codes.
    fn bare(text: &str) -> String {
        let mut out = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                chars.by_ref().find(|c| c.is_ascii_alphabetic());
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn status_prefixes_become_aligned_marks() {
        let show = |l: &str| bare(&decorate(l, 80));
        assert_eq!(
            show("[OK] Database: /x/void.db"),
            "  ✓ Database                  /x/void.db"
        );
        assert_eq!(show("  ✗ It failed: why"), "  ✗ It failed: why");
        assert_eq!(show("  ✓ Done"), "  ✓ Done");
        assert_eq!(show("    more"), "      more");
        assert_eq!(show(""), "");
    }

    #[test]
    fn long_problems_wrap_under_their_mark() {
        let shown = bare(&decorate("[!!] one two three four five six seven", 30));
        assert_eq!(shown, "  ✗ one two three four five\n    six seven");
    }

    #[test]
    fn sentences_keep_their_words() {
        assert_eq!(
            bare(&inline(
                "Open https://a.b/c, then \"Add\" or `void x`. h \""
            )),
            "Open https://a.b/c, then Add or void x. h \""
        );
        assert_eq!(bare(&inline("é`à`ü")), "éàü");
    }
}
