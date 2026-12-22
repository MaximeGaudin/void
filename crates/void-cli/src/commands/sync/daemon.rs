use std::time::{Duration, Instant};

use tracing::info;
use void_core::config::VoidConfig;
use void_core::sync::{daemon_pid, daemon_running};

/// How long `--stop` waits for the daemon to exit after SIGTERM before it
/// sends SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(50);

/// Stop the running sync daemon: SIGTERM, wait for it to release the store
/// lock, SIGKILL after [`STOP_GRACE`].
///
/// "Running" means "holds the store's advisory lock", so a `LOCK` file left
/// by a crashed daemon is ignored and no other process is ever signalled.
pub fn stop_daemon() -> anyhow::Result<()> {
    let cfg = crate::context::config();
    let store_path = cfg.store_path();

    let Some(pid) = daemon_pid(&store_path) else {
        if daemon_running(&store_path) {
            anyhow::bail!(
                "A sync daemon holds {} but its PID cannot be read; stop it by hand.",
                store_path.join(void_core::sync::LOCK_FILE).display()
            );
        }
        eprintln!("No sync daemon is running.");
        return Ok(());
    };

    eprintln!("Stopping sync daemon (pid {pid})...");
    info!(pid, "sending termination signal to daemon");
    send_signal(pid, false)?;

    if !wait_until_stopped(&store_path, STOP_GRACE) {
        eprintln!("Daemon did not exit within {STOP_GRACE:?}, killing it...");
        send_signal(pid, true)?;
        if !wait_until_stopped(&store_path, Duration::from_secs(5)) {
            anyhow::bail!("Sync daemon (pid {pid}) is still running after SIGKILL");
        }
    }

    eprintln!("Sync daemon stopped.");
    Ok(())
}

/// Wait until nobody holds the store lock. Returns `false` on timeout.
fn wait_until_stopped(store_path: &std::path::Path, limit: Duration) -> bool {
    let start = Instant::now();
    while daemon_running(store_path) {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(STOP_POLL);
    }
    true
}

#[cfg(unix)]
fn send_signal(pid: u32, kill: bool) -> anyhow::Result<()> {
    let signal = if kill { libc::SIGKILL } else { libc::SIGTERM };
    // SAFETY: kill(2) only sends a signal; `pid` is the lock holder's PID.
    if unsafe { libc::kill(pid as libc::pid_t, signal) } != 0 {
        let err = std::io::Error::last_os_error();
        // Already gone between the probe and the signal.
        if err.raw_os_error() != Some(libc::ESRCH) {
            anyhow::bail!("Failed to signal daemon (pid {pid}): {err}");
        }
    }
    Ok(())
}

#[cfg(windows)]
fn send_signal(pid: u32, _kill: bool) -> anyhow::Result<()> {
    use sysinfo::{Pid, System};
    let system =
        System::new_all().map_err(|e| anyhow::anyhow!("cannot read the process table: {e}"))?;
    if let Some(process) = system.process(Pid::from_u32(pid)) {
        process.kill();
    }
    Ok(())
}

/// `--restart`: stop the running daemon so a new one can take the lock.
pub(super) fn stop_for_restart() {
    if let Err(e) = stop_daemon() {
        eprintln!("[warn] Could not stop the running sync daemon cleanly: {e}");
    }
}

/// Spawn a detached child process that runs sync in daemon mode.
pub fn daemonize(args: &super::SyncArgs, verbose: bool) -> anyhow::Result<()> {
    use std::process::Stdio;

    // Honor the global `--config` (the child below runs from the store dir, so
    // the path must be absolute to survive the cwd change).
    let config_path = std::path::absolute(crate::context::client_config_path())?;
    let _cfg = VoidConfig::load(&config_path).map_err(|e| {
        anyhow::anyhow!(
            "Cannot load config from {}: {e}\nRun `void setup` first.",
            config_path.display()
        )
    })?;

    let store_path = std::path::absolute(crate::context::store_path())?;
    std::fs::create_dir_all(&store_path)?;

    let log_path = store_path.join("void-sync.log");
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| anyhow::anyhow!("Cannot open log file {}: {e}", log_path.display()))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| anyhow::anyhow!("Cannot clone log file handle: {e}"))?;

    if daemon_running(&store_path) {
        if args.restart {
            stop_for_restart();
        } else {
            let pid = daemon_pid(&store_path)
                .map(|pid| format!("pid {pid}"))
                .unwrap_or_else(|| "unknown pid".into());
            anyhow::bail!(
                "Sync daemon already running ({pid}).\nUse --restart to stop it and start a new one, or `void sync --stop` to stop it."
            );
        }
    }

    eprintln!("Starting sync daemon... logs at {}", log_path.display());

    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(daemon_child_args(args, verbose, &config_path, &store_path));

    cmd.current_dir(&store_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Detach from controlling terminal in child process.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let child = cmd.spawn()?;
    eprintln!("Sync daemon started (pid {}).", child.id());
    Ok(())
}

/// Command line of the detached `sync --daemon-inner` child. The config and
/// store are passed as absolute paths so the child (which runs from the
/// store directory) uses exactly the store the parent checked and logs to.
fn daemon_child_args(
    args: &super::SyncArgs,
    verbose: bool,
    config_path: &std::path::Path,
    store_path: &std::path::Path,
) -> Vec<std::ffi::OsString> {
    let mut out: Vec<std::ffi::OsString> = Vec::new();
    if verbose {
        out.push("--verbose".into());
    }
    out.push("--config".into());
    out.push(config_path.into());
    out.push("--store".into());
    out.push(store_path.into());
    out.push("sync".into());
    out.push("--daemon-inner".into());
    if let Some(ref connectors) = args.connectors {
        out.push("--connectors".into());
        out.push(connectors.into());
    }
    if args.clear {
        out.push("--clear".into());
    }
    if let Some(ref clear_connector) = args.clear_connector {
        out.push("--clear-connector".into());
        out.push(clear_connector.into());
    }
    if args.allow_broken {
        out.push("--allow-broken".into());
    }
    out
}

pub fn run_daemon_inner(args: &super::SyncArgs, verbose: bool) -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let connectors = args.connectors.clone();
    let clear = args.clear;
    let clear_connector = args.clear_connector.clone();
    let allow_broken = args.allow_broken;

    rt.block_on(async move {
        let log_level = if verbose { "debug" } else { "info" };
        let filter = format!("{log_level},html5ever=error");
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&filter)),
            )
            .with_writer(std::io::stderr)
            .try_init();

        let inner_args = super::SyncArgs {
            connectors,
            daemon: false,
            restart: false,
            clear,
            clear_connector,
            allow_broken,
            stop: false,
            status: false,
            daemon_inner: false,
        };
        info!("daemon child started");
        super::engine::run(&inner_args).await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        sync: super::super::SyncArgs,
    }

    fn sync_args(argv: &[&str]) -> super::super::SyncArgs {
        Wrap::parse_from(std::iter::once("sync").chain(argv.iter().copied())).sync
    }

    fn strings(v: Vec<std::ffi::OsString>) -> Vec<String> {
        v.into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn child_args_carry_store_and_config() {
        let args = sync_args(&["--daemon", "--connectors", "slack", "--allow-broken"]);
        let argv = strings(daemon_child_args(
            &args,
            true,
            std::path::Path::new("/c/config.toml"),
            std::path::Path::new("/data/alt"),
        ));
        assert_eq!(
            argv,
            [
                "--verbose",
                "--config",
                "/c/config.toml",
                "--store",
                "/data/alt",
                "sync",
                "--daemon-inner",
                "--connectors",
                "slack",
                "--allow-broken",
            ]
        );
    }

    #[test]
    fn child_args_forward_clear_flags() {
        let args = sync_args(&["--daemon", "--clear-connector", "gmail"]);
        let argv = strings(daemon_child_args(
            &args,
            false,
            std::path::Path::new("/c.toml"),
            std::path::Path::new("/s"),
        ));
        assert_eq!(
            argv,
            [
                "--config",
                "/c.toml",
                "--store",
                "/s",
                "sync",
                "--daemon-inner",
                "--clear-connector",
                "gmail"
            ]
        );
    }
}
