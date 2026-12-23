mod cli;
mod commands;
pub mod connectors;
pub mod context;
mod mcp;
pub mod output;
mod service;
mod tui;

pub(crate) use cli::Command;

fn main() -> anyhow::Result<()> {
    cli::run()
}
