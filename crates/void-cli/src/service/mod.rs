//! Shared business logic for CLI commands and the upcoming MCP server.

pub mod attach;
pub mod container;
pub mod describe;
pub mod exec;
pub mod guard;
pub mod health;
pub mod journal;
pub mod members;
pub mod mentions;
pub mod read_state;
pub mod reads;
pub mod scheduled;
pub mod threads;
pub mod writes;

use serde_json::Value;

/// Render a JSON envelope the same way CLI commands print to stdout.
pub fn render(value: &Value) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(value)?)
}

/// Print a JSON envelope on stdout and turn a non-null top-level `error`
/// into a failure, so the command exits non-zero (a batch where some items
/// failed, CLI-21).
pub fn emit(value: &Value) -> anyhow::Result<()> {
    println!("{}", render(value)?);
    match value.get("error") {
        Some(Value::String(e)) => anyhow::bail!("{e}"),
        Some(Value::Null) | None => Ok(()),
        Some(other) => anyhow::bail!("{other}"),
    }
}
