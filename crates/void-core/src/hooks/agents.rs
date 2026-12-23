//! Per-agent command line and output parsing for hook agents.
//!
//! Every adapter keeps the prompt off the command line: it is written to the
//! agent's stdin (argv is visible to every local user and capped at 128 KiB
//! per argument on Linux). An agent whose documented headless mode cannot
//! take the prompt on stdin, or whose machine-readable output is not
//! documented, has no adapter and is refused by name (see
//! [`super::model::validate_agent`]).

use std::path::Path;

use super::execute::{extract_error_from_stream, extract_result_from_stream};

/// How void talks to one agent CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    /// Claude Code: `claude -p --verbose --output-format stream-json
    /// --max-turns N`, prompt on stdin, stream-json output. Also the contract
    /// for an absolute-path wrapper script.
    Claude,
    /// OpenAI Codex CLI: `codex exec --json --skip-git-repo-check -`, prompt
    /// on stdin (`-`), JSON Lines events.
    Codex,
    /// Google Gemini CLI: `gemini --output-format json`, prompt on stdin
    /// (headless because stdin is not a terminal), one JSON object.
    Gemini,
}

impl AgentKind {
    /// The adapter for a hook's `agent` value: the bare name, or the file
    /// name of an absolute path (`/opt/homebrew/bin/codex` is Codex). Any
    /// other executable is a wrapper script implementing Claude's contract.
    pub fn for_agent(agent: &str) -> Self {
        let name = Path::new(agent)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(agent);
        match name {
            "codex" => Self::Codex,
            "gemini" => Self::Gemini,
            _ => Self::Claude,
        }
    }

    /// The framework-managed arguments, before the hook's `extra_args`.
    ///
    /// `max_turns` is only enforced by Claude: Codex and Gemini have no
    /// documented turn-limit flag (bound their runs with `timeout_secs`).
    pub fn args(self, max_turns: usize) -> Vec<String> {
        match self {
            Self::Claude => vec![
                "-p".into(),
                "--verbose".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--max-turns".into(),
                max_turns.to_string(),
            ],
            // Hooks do not run inside a git repository; `-` reads the prompt
            // from stdin.
            Self::Codex => vec![
                "exec".into(),
                "--json".into(),
                "--skip-git-repo-check".into(),
                "-".into(),
            ],
            Self::Gemini => vec!["--output-format".into(), "json".into()],
        }
    }

    /// Where the hook's `extra_args` go. Codex's `-` (prompt on stdin) is a
    /// positional argument, so options must come before it.
    pub fn command_line(self, max_turns: usize, extra_args: &[String]) -> Vec<String> {
        let mut args = self.args(max_turns);
        match self {
            Self::Codex => {
                let stdin_marker = args.pop();
                args.extend(extra_args.iter().cloned());
                args.extend(stdin_marker);
            }
            _ => args.extend(extra_args.iter().cloned()),
        }
        args
    }

    /// The error the agent reported in its output, if any.
    pub fn extract_error(self, stdout: &str) -> Option<String> {
        match self {
            Self::Claude => extract_error_from_stream(stdout),
            Self::Codex => codex_error(stdout),
            Self::Gemini => gemini_error(stdout),
        }
    }

    /// The run's summary: the agent's final answer.
    pub fn extract_result(self, stdout: &str) -> String {
        match self {
            Self::Claude => extract_result_from_stream(stdout),
            Self::Codex => codex_result(stdout),
            Self::Gemini => gemini_json(stdout)
                .and_then(|v| v.get("response").and_then(|r| r.as_str()).map(String::from))
                .unwrap_or_default(),
        }
    }
}

fn json_lines(stdout: &str) -> impl DoubleEndedIterator<Item = serde_json::Value> + '_ {
    stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
}

fn event_type(v: &serde_json::Value) -> Option<&str> {
    v.get("type").and_then(|t| t.as_str())
}

/// A readable message from an error payload whose shape is not documented:
/// a string, or an object with `message`, else the JSON itself.
fn error_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => map
            .get("message")
            .and_then(|m| m.as_str())
            .map(String::from)
            .or_else(|| map.get("error").map(error_text))
            .unwrap_or_else(|| v.to_string()),
        other => other.to_string(),
    }
}

/// Codex: the text of the last `item.completed` event whose item is an
/// `agent_message`.
fn codex_result(stdout: &str) -> String {
    json_lines(stdout)
        .filter(|v| event_type(v) == Some("item.completed"))
        .filter_map(|v| {
            let item = v.get("item")?;
            (item.get("type").and_then(|t| t.as_str()) == Some("agent_message"))
                .then(|| item.get("text").and_then(|t| t.as_str()).map(String::from))
                .flatten()
        })
        .next_back()
        .unwrap_or_default()
}

/// Codex: a `turn.failed` or `error` event (payload shape not documented, so
/// read defensively).
fn codex_error(stdout: &str) -> Option<String> {
    json_lines(stdout)
        .filter(|v| matches!(event_type(v), Some("turn.failed") | Some("error")))
        .map(|v| {
            let detail = v
                .get("error")
                .map(error_text)
                .or_else(|| v.get("message").and_then(|m| m.as_str()).map(String::from))
                .unwrap_or_else(|| v.to_string());
            format!("{}: {detail}", event_type(&v).unwrap_or("error"))
        })
        .next_back()
}

/// Gemini `--output-format json` prints one JSON object, possibly
/// pretty-printed: parse the whole stdout, else its last JSON line.
fn gemini_json(stdout: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(stdout.trim())
        .ok()
        .or_else(|| json_lines(stdout).next_back())
}

fn gemini_error(stdout: &str) -> Option<String> {
    let v = gemini_json(stdout)?;
    let err = v.get("error")?;
    (!err.is_null()).then(|| error_text(err))
}
