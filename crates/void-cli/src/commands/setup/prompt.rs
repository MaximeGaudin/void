//! Line-based prompts on stderr/stdin.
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

/// Standard input reached end-of-file while a prompt was waiting.
#[derive(Debug)]
pub(crate) struct StdinClosed;

impl std::fmt::Display for StdinClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stdin closed while waiting for an answer; re-run in an interactive terminal")
    }
}

impl std::error::Error for StdinClosed {}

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
    eprint!("{label}");
    io::stderr().flush().ok();
    Ok(read_line()?.trim().to_string())
}

pub(crate) fn prompt_default(label: &str, default: &str) -> anyhow::Result<String> {
    let answer = prompt(&format!("{label} [{default}]: "))?;
    Ok(if answer.is_empty() {
        default.to_string()
    } else {
        answer
    })
}

pub(crate) fn confirm(label: &str) -> anyhow::Result<bool> {
    let answer = prompt(&format!("{label} [y/N]: "))?;
    Ok(matches!(answer.to_lowercase().as_str(), "y" | "yes"))
}

pub(crate) fn confirm_default_yes(label: &str) -> anyhow::Result<bool> {
    let answer = prompt(&format!("{label} [Y/n]: "))?;
    Ok(!matches!(answer.to_lowercase().as_str(), "n" | "no"))
}

pub(crate) fn select(label: &str, options: &[&str]) -> anyhow::Result<usize> {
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
    eprintln!("{label}");
    loop {
        let answer = prompt(&format!("  Type \"{expected_phrase}\" to continue: "))?;
        if answer.eq_ignore_ascii_case(expected_phrase) {
            return Ok(true);
        }
        if answer.eq_ignore_ascii_case("skip") || answer.is_empty() {
            return Ok(false);
        }
        eprintln!("  Please type exactly \"{expected_phrase}\" (or \"skip\" to skip).");
    }
}

pub(crate) fn separator() {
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
    fn confirm_typed_errors_on_eof() {
        script_input(&[]);
        assert!(confirm_typed("Sure?", "yes please").is_err());
    }
}
