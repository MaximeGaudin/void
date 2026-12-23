//! The sync daemon: `void sync start` (foreground, or detached with
//! `--daemon`), `stop`, `restart`, `status` and `clear`. Both modes run the same supervised loop until
//! stopped; there is no one-shot sync.

mod args;
mod daemon;
mod engine;
mod log_limit;
mod reload;
mod status;

pub use args::{SyncArgs, SyncCli, SyncMode};
pub use daemon::{daemonize, run_daemon_inner, stop_daemon};
pub use engine::run;
pub use status::show_status;
