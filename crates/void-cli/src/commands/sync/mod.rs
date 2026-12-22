//! The sync daemon: `void sync` (foreground), `--daemon` (detached),
//! `--stop` and `--status`. Both modes run the same supervised loop until
//! stopped; there is no one-shot sync.

mod args;
mod daemon;
mod engine;
mod reload;
mod status;

pub use args::{SyncArgs, SyncCli};
pub use daemon::{daemonize, run_daemon_inner, stop_daemon};
pub use engine::run;
pub use status::show_status;
