//! The questions `void` asks: live fields ([`crate::ui::ask`]) on a terminal,
//! line-based prompts on stderr/stdin otherwise.
//!
//! End of input is never an answer: every helper returns [`StdinClosed`] on
//! EOF instead of looping forever (`select`) or taking the default
//! (`confirm_default_yes`), so `void setup < /dev/null`, a closed pipe or
//! Ctrl-D stops cleanly instead of spinning or confirming on the user's
//! behalf.
//!
//! Tests feed answers with [`script_input`]; the scripted queue running dry
//! behaves like EOF.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};

use crate::ui::ask::{self, Item};
use crate::ui::{self, say};

/// Standard input reached end-of-file while a prompt was waiting.
#[derive(Debug)]
pub(crate) struct StdinClosed;

impl std::fmt::Display for StdinClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stdin closed while waiting for an answer; re-run in an interactive terminal")
    }
}

impl std::error::Error for StdinClosed {}

/// The user pressed Esc: leave this task, change nothing.
#[derive(Debug)]
pub(crate) struct Back;

impl std::fmt::Display for Back {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Back {}

/// Esc answers "no" to a question that is not part of a larger task.
pub(crate) fn back_is_no(answer: anyhow::Result<bool>) -> anyhow::Result<bool> {
    match answer {
        Err(e) if e.is::<Back>() => Ok(false),
        other => other,
    }
}

fn live() -> bool {
    SCRIPT.with(|s| s.borrow().is_none()) && ui::interactive()
}

thread_local! {
    static SCRIPT: RefCell<Option<VecDeque<String>>> = const { RefCell::new(None) };
}

/// Answer the next prompts on this thread with `lines` (tests only).
#[cfg(test)]
pub(crate) fn script_input(lines: &[&str]) {
    SCRIPT.with(|s| *s.borrow_mut() = Some(lines.iter().map(|l| l.to_string()).collect()));
}

fn read_line() -> anyhow::Result<String> {
    if let Some(scripted) = SCRIPT.with(|s| s.borrow_mut().as_mut().map(VecDeque::pop_front)) {
        return scripted.ok_or_else(|| StdinClosed.into());
    }
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line)? == 0 {
        return Err(StdinClosed.into());
    }
    Ok(line)
}

pub(crate) fn prompt(label: &str) -> anyhow::Result<String> {
    if live() {
        return ask::field(label, "", false);
    }
    eprint!("{label}");
    io::stderr().flush().ok();
    Ok(read_line()?.trim().to_string())
}

/// Read a secret (token, API key, client secret) without echoing it, so it
/// does not land in terminal scrollback, screen shares or session logs.
/// Echo is only disabled when stdin is a terminal (Unix); piped input is read
/// as is.
pub(crate) fn prompt_secret(label: &str) -> anyhow::Result<String> {
    if live() {
        return ask::field(label, "", true);
    }
    eprint!("{label}");
    io::stderr().flush().ok();
    let scripted = SCRIPT.with(|s| s.borrow().is_some());
    let line = if scripted {
        read_line()
    } else {
        let echo_off = EchoOff::new();
        let line = if echo_off.is_on() {
            read_hidden_line(&mut io::stdin().lock())
        } else {
            read_line()
        };
        if std::io::IsTerminal::is_terminal(&io::stdin()) {
            eprintln!();
        }
        line
    };
    Ok(line?.trim().to_string())
}

/// What Ctrl-C types while [`EchoOff`] is on.
const CTRL_C: u8 = 3;

/// A line, or [`StdinClosed`] at Ctrl-C.
fn read_hidden_line(input: &mut impl BufRead) -> anyhow::Result<String> {
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        if input.read(&mut byte)? == 0 {
            if line.is_empty() {
                return Err(StdinClosed.into());
            }
            break;
        }
        match byte[0] {
            CTRL_C => return Err(StdinClosed.into()),
            b'\n' => break,
            b => line.push(b),
        }
    }
    Ok(String::from_utf8(line)?)
}

/// Like [`prompt_secret`], for re-entering a secret that already has a
/// value: shows a masked hint, and Enter keeps `current`.
pub(crate) fn prompt_secret_keep(label: &str, current: &str) -> anyhow::Result<String> {
    if live() {
        let hint = match current {
            "" => String::new(),
            _ => mask_secret(current),
        };
        let answer = ask::field(label, &hint, true)?;
        return Ok(if answer.is_empty() {
            current.to_string()
        } else {
            answer
        });
    }
    let hint = if current.is_empty() {
        String::new()
    } else {
        format!(" [Enter keeps {}]", mask_secret(current))
    };
    let answer = prompt_secret(&format!("{label}{hint}: "))?;
    Ok(if answer.is_empty() {
        current.to_string()
    } else {
        answer
    })
}

/// `xoxp-…ab12`: enough to recognise which token is stored, not to use it.
pub(crate) fn mask_secret(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 12 {
        return "****".to_string();
    }
    let head: String = chars[..5].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// Read a pasted text of any length and number of lines, without echo.
///
/// Reading a terminal line by line cuts lines over 1024 bytes on macOS, which
/// a copied request exceeds, so bytes are read as they come. The paste ends
/// where the terminal says so (bracketed paste); in a terminal that does not,
/// at the first line end where `is_complete`, or at an empty line. Enter
/// alone returns an empty text.
pub(crate) fn prompt_paste(
    label: &str,
    is_complete: impl Fn(&str) -> bool,
) -> anyhow::Result<String> {
    if live() {
        use ui::{paint, Role};
        let label = label.trim().trim_end_matches(':');
        eprint!(
            "\n  {} {} ",
            paint(Role::Accent, "?"),
            paint(Role::Bold, label)
        );
        ui::answered();
    } else {
        eprint!("{label}");
    }
    io::stderr().flush().ok();
    #[cfg(unix)]
    if SCRIPT.with(|s| s.borrow().is_none()) {
        if let Some(_raw) = PasteMode::new() {
            let mut stdin = io::stdin().lock();
            let text = read_paste(&mut stdin, is_complete);
            eprintln!();
            return text;
        }
    }
    let mut text = String::new();
    loop {
        let line = match read_line() {
            Err(e) if text.is_empty() => return Err(e),
            Err(_) => return Ok(text),
            Ok(line) => line,
        };
        if line.trim().is_empty() {
            return Ok(text);
        }
        text.push_str(line.trim_end_matches(['\r', '\n']));
        text.push('\n');
        if is_complete(&text) {
            return Ok(text);
        }
    }
}

#[cfg(any(unix, test))]
fn read_paste(
    input: &mut impl io::Read,
    is_complete: impl Fn(&str) -> bool,
) -> anyhow::Result<String> {
    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";
    const MAX: usize = 1024 * 1024;
    let mut bytes: Vec<u8> = Vec::new();
    let mut bracketed = false;
    let mut byte = [0u8; 1];
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    loop {
        if input.read(&mut byte)? == 0 {
            if bytes.is_empty() {
                return Err(StdinClosed.into());
            }
            return Ok(text(&bytes));
        }
        match byte[0] {
            // Ctrl-C, Ctrl-D: typed, since a paste is bracketed or has none.
            3 | 4 if !bracketed => return Err(StdinClosed.into()),
            b'\r' => bytes.push(b'\n'),
            b => bytes.push(b),
        }
        if bytes.len() > MAX {
            anyhow::bail!("the pasted text is too long");
        }
        if bytes.ends_with(START) {
            bytes.clear();
            bracketed = true;
        } else if bracketed {
            if bytes.ends_with(END) {
                bytes.truncate(bytes.len() - END.len());
                return Ok(text(&bytes));
            }
        } else if bytes.ends_with(b"\n") {
            let so_far = text(&bytes);
            let last_line = so_far.trim_end_matches('\n').len() + 1 < so_far.len();
            if so_far.trim().is_empty() || last_line || is_complete(&so_far) {
                return Ok(so_far.trim().to_string());
            }
        }
    }
}

/// Unbuffered input without echo or signals, with bracketed paste, for its
/// lifetime. Signals are off so that Ctrl-C cannot leave the terminal so.
#[cfg(unix)]
struct PasteMode {
    saved: libc::termios,
}

#[cfg(unix)]
impl PasteMode {
    /// `None` when stdin is not a terminal.
    fn new() -> Option<Self> {
        if !std::io::IsTerminal::is_terminal(&io::stdin()) {
            return None;
        }
        // SAFETY: tcgetattr/tcsetattr on fd 0 with a zeroed, then filled,
        // termios struct; failure leaves the terminal unchanged.
        let saved = unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut term) != 0 {
                return None;
            }
            let mut raw = term;
            raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            term
        };
        eprint!("\x1b[?2004h");
        io::stderr().flush().ok();
        Some(Self { saved })
    }
}

#[cfg(unix)]
impl Drop for PasteMode {
    fn drop(&mut self) {
        eprint!("\x1b[?2004l");
        io::stderr().flush().ok();
        // SAFETY: restores the attributes read in `new`.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.saved);
        }
    }
}

/// Turns terminal echo off for its lifetime (Unix, terminal stdin only).
/// Signals are off too, so that Ctrl-C cannot leave the terminal without
/// echo: it ends the line instead (see [`read_hidden_line`]).
struct EchoOff {
    #[cfg(unix)]
    saved: Option<libc::termios>,
}

impl EchoOff {
    fn new() -> Self {
        #[cfg(unix)]
        {
            let mut saved = None;
            if std::io::IsTerminal::is_terminal(&io::stdin()) {
                // SAFETY: tcgetattr/tcsetattr on fd 0 with a zeroed, then
                // filled, termios struct; failure leaves echo unchanged.
                unsafe {
                    let mut term: libc::termios = std::mem::zeroed();
                    if libc::tcgetattr(libc::STDIN_FILENO, &mut term) == 0 {
                        let mut quiet = term;
                        quiet.c_lflag &= !(libc::ECHO | libc::ISIG);
                        quiet.c_cc[libc::VEOL] = CTRL_C;
                        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &quiet) == 0 {
                            saved = Some(term);
                        }
                    }
                }
            }
            Self { saved }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

impl EchoOff {
    fn is_on(&self) -> bool {
        #[cfg(unix)]
        return self.saved.is_some();
        #[cfg(not(unix))]
        false
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            if let Some(term) = self.saved {
                // SAFETY: restores the attributes read in `new`.
                unsafe {
                    libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &term);
                }
            }
        }
    }
}

pub(crate) fn prompt_default(label: &str, default: &str) -> anyhow::Result<String> {
    if live() {
        let answer = ask::field(label, default, false)?;
        return Ok(if answer.is_empty() {
            default.to_string()
        } else {
            answer
        });
    }
    let answer = prompt(&format!("{label} [{default}]: "))?;
    Ok(if answer.is_empty() {
        default.to_string()
    } else {
        answer
    })
}

/// A whole number, asked again until it is one.
pub(crate) fn prompt_number(label: &str, default: u32) -> anyhow::Result<u32> {
    loop {
        let answer = prompt_default(label, &default.to_string())?;
        match answer.parse() {
            Ok(n) => return Ok(n),
            Err(_) => say!("  ✗ \"{answer}\" is not a whole number"),
        }
    }
}

pub(crate) fn confirm(label: &str) -> anyhow::Result<bool> {
    if live() {
        return ask::yes_no(label, false);
    }
    let answer = prompt(&format!("{label} [y/N]: "))?;
    Ok(matches!(answer.to_lowercase().as_str(), "y" | "yes"))
}

pub(crate) fn confirm_default_yes(label: &str) -> anyhow::Result<bool> {
    if live() {
        return ask::yes_no(label, true);
    }
    let answer = prompt(&format!("{label} [Y/n]: "))?;
    Ok(!matches!(answer.to_lowercase().as_str(), "n" | "no"))
}

/// [`select`] with a second column and the colour of a service.
pub(crate) fn select_items(label: &str, items: Vec<Item>) -> anyhow::Result<usize> {
    if live() {
        return ask::list(label, items);
    }
    let texts: Vec<String> = items
        .into_iter()
        .map(|i| match i.hint.as_str() {
            "" => i.text,
            hint => format!("{} ({hint})", i.text),
        })
        .collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    select(label, &texts)
}

pub(crate) fn select(label: &str, options: &[&str]) -> anyhow::Result<usize> {
    if live() {
        return ask::list(label, options.iter().map(|o| Item::from(*o)).collect());
    }
    eprintln!("\n{label}");
    for (i, opt) in options.iter().enumerate() {
        eprintln!("  {}) {opt}", i + 1);
    }
    loop {
        let answer = prompt("Choice: ")?;
        if let Ok(n) = answer.parse::<usize>() {
            if n >= 1 && n <= options.len() {
                return Ok(n - 1);
            }
        }
        eprintln!("  Please enter a number between 1 and {}", options.len());
    }
}

pub(crate) fn confirm_typed(label: &str, expected_phrase: &str) -> anyhow::Result<bool> {
    say!("{label}");
    loop {
        let answer = prompt(&format!("  Type \"{expected_phrase}\" to continue: "))?;
        if answer.eq_ignore_ascii_case(expected_phrase) {
            return Ok(true);
        }
        if answer.eq_ignore_ascii_case("skip") || answer.is_empty() {
            return Ok(false);
        }
        say!("  Please type exactly \"{expected_phrase}\" (or \"skip\" to skip).");
    }
}

/// A rule between two parts; on a terminal, pages and headings do that.
pub(crate) fn separator() {
    if ui::styled() {
        return;
    }
    eprintln!("\n{}\n", "─".repeat(60));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_errors_on_eof_instead_of_looping() {
        script_input(&[]);
        let err = select("Pick", &["a", "b"]).unwrap_err();
        assert!(err.is::<StdinClosed>());
    }

    #[test]
    fn select_retries_invalid_then_accepts() {
        script_input(&["0", "x", "2"]);
        assert_eq!(select("Pick", &["a", "b"]).unwrap(), 1);
    }

    #[test]
    fn default_yes_confirmation_is_not_given_by_eof() {
        script_input(&[]);
        assert!(confirm_default_yes("Proceed?").is_err());
        script_input(&[""]);
        assert!(confirm_default_yes("Proceed?").unwrap());
        script_input(&["n"]);
        assert!(!confirm_default_yes("Proceed?").unwrap());
    }

    #[test]
    fn prompt_default_uses_default_for_empty_line_only() {
        script_input(&["", "custom"]);
        assert_eq!(prompt_default("Name", "gmail").unwrap(), "gmail");
        assert_eq!(prompt_default("Name", "gmail").unwrap(), "custom");
        assert!(prompt_default("Name", "gmail").is_err());
    }

    #[test]
    fn a_number_is_asked_again_until_it_is_one() {
        script_input(&["5O", "-1", "50", ""]);
        assert_eq!(prompt_number("Minimum score", 100).unwrap(), 50);
        assert_eq!(prompt_number("Minimum score", 100).unwrap(), 100);
    }

    #[test]
    fn secrets_are_masked_and_kept_on_enter() {
        assert_eq!(mask_secret("xoxp-1234567890-abcd"), "xoxp-…abcd");
        assert_eq!(mask_secret("short"), "****");
        script_input(&["", "new-token"]);
        assert_eq!(
            prompt_secret_keep("Token", "xoxp-old-token-1234").unwrap(),
            "xoxp-old-token-1234"
        );
        assert_eq!(
            prompt_secret_keep("Token", "xoxp-old-token-1234").unwrap(),
            "new-token"
        );
        script_input(&[]);
        assert!(prompt_secret("Token: ").is_err());
    }

    #[test]
    fn ctrl_c_ends_a_hidden_line() {
        let read = |mut input: &[u8]| read_hidden_line(&mut input);
        assert_eq!(read(b"tok\xc3\xa9n\nnext").unwrap(), "tok\u{e9}n");
        assert_eq!(read(b"tok").unwrap(), "tok");
        for closed in [&b""[..], b"\x03", b"tok\x03"] {
            assert!(read(closed).unwrap_err().is::<StdinClosed>());
        }
    }

    #[test]
    fn confirm_typed_errors_on_eof() {
        script_input(&[]);
        assert!(confirm_typed("Sure?", "yes please").is_err());
    }

    #[test]
    fn a_bracketed_paste_ends_with_its_marker() {
        let long = "x".repeat(5000);
        let input = format!("\x1b[200~curl \\\r  -b '{long}'\r\n\n\x1b[201~next");
        let mut input = input.as_bytes();
        let text = read_paste(&mut input, |_| false).unwrap();
        assert_eq!(text, format!("curl \\\n  -b '{long}'\n\n\n"));
        assert_eq!(input, b"next");
    }

    #[test]
    fn a_plain_paste_ends_when_complete_or_at_an_empty_line() {
        let read = |mut input: &[u8]| read_paste(&mut input, |t| t.contains("end"));
        assert_eq!(read(b"a\nb end\nrest").unwrap(), "a\nb end");
        assert_eq!(read(b"a\nb\n\nrest").unwrap(), "a\nb");
        assert_eq!(read(b"\n").unwrap(), "");
        assert_eq!(read(b"a").unwrap(), "a");
        for closed in [&b""[..], b"\x03", b"\x04"] {
            assert!(read(closed).unwrap_err().is::<StdinClosed>());
        }
    }

    #[test]
    fn a_scripted_paste_takes_several_lines() {
        script_input(&["curl \\", "end", "next"]);
        assert_eq!(
            prompt_paste("", |t| t.contains("end")).unwrap(),
            "curl \\\nend\n"
        );
        assert_eq!(prompt("").unwrap(), "next");
    }
}
