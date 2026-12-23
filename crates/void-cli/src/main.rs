mod cli;
mod commands;
pub mod connectors;
pub mod context;
mod mcp;
pub mod output;
mod service;
mod ui;

pub(crate) use cli::Command;

/// Windows gives the main thread 1 MiB of stack, 8 times less than macOS and
/// Linux: building the command tree of clap from inside a command overflows
/// it in a debug build.
#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(cli::run)?
        .join()
        // The panic was already printed.
        .unwrap_or_else(|_| std::process::exit(101))
}

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    cli::run()
}
