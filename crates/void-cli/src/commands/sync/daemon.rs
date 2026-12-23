use std::path::Path;
use std::time::{Duration, Instant};

use tracing::info;
use void_core::config::VoidConfig;
use void_core::sync::{daemon_pid, daemon_running};

/// How long `--stop` waits for the daemon to exit after SIGTERM before it
/// sends SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(10);
const STOP_POLL: Duration = Duration::from_millis(50);

/// Environment variable naming the file the daemon child writes once it is
/// up (lock taken, connections checked). Internal to `sync --daemon`.
const READY_FILE_ENV: &str = "VOID_DAEMON_READY_FILE";
/// How long `sync --daemon` waits for the child to come up: health checks
/// can involve several network round trips.
const READY_TIMEOUT: Duration = Duration::from_secs(90);
const READY_POLL: Duration = Duration::from_millis(100);
/// Lines of the daemon log shown when the child fails to start.
const LOG_TAIL_LINES: usize = 20;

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

/// Whether `pid` is a running `void` process.
pub(super) fn is_void_process(pid: u32) -> bool {
    sysinfo::System::new_all().is_ok_and(|system| {
        system
            .process(sysinfo::Pid::from_u32(pid))
            .is_some_and(|p| p.name().to_string_lossy().starts_with("void"))
    })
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
    create_private_dir(&store_path)?;

    let log_path = store_path.join("void-sync.log");
    if let Ok(log) = open_private_log(&log_path) {
        super::log_limit::rotate_file(&log);
    }
    let log_file = open_private_log(&log_path)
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

    let ready_file = store_path.join(format!(".daemon-ready-{}", std::process::id()));
    let _ = std::fs::remove_file(&ready_file);
    cmd.env(READY_FILE_ENV, &ready_file);
    let log_start = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let outcome = wait_for_ready(&mut child, &ready_file, READY_TIMEOUT);
    let _ = std::fs::remove_file(&ready_file);
    match outcome {
        Ready::Up => {
            eprintln!("Sync daemon started (pid {pid}).");
            Ok(())
        }
        Ready::Exited(status) => {
            let tail = log_tail(&log_path, log_start, LOG_TAIL_LINES);
            if !tail.is_empty() {
                eprintln!("{tail}");
            }
            anyhow::bail!(
                "Sync daemon failed to start ({status}). Full log: {}",
                log_path.display()
            )
        }
        Ready::StillStarting => {
            eprintln!(
                "Sync daemon (pid {pid}) is still starting after {}s; follow {} for progress.",
                READY_TIMEOUT.as_secs(),
                log_path.display()
            );
            Ok(())
        }
    }
}

#[derive(Debug)]
enum Ready {
    Up,
    Exited(std::process::ExitStatus),
    StillStarting,
}

/// Wait until the child reports readiness through `ready_file`, exits, or
/// `timeout` passes.
fn wait_for_ready(child: &mut std::process::Child, ready_file: &Path, timeout: Duration) -> Ready {
    let start = Instant::now();
    loop {
        if ready_file.exists() {
            return Ready::Up;
        }
        if let Ok(Some(status)) = child.try_wait() {
            // It may have written the file just before exiting normally.
            return if ready_file.exists() {
                Ready::Up
            } else {
                Ready::Exited(status)
            };
        }
        if start.elapsed() >= timeout {
            return Ready::StillStarting;
        }
        std::thread::sleep(READY_POLL);
    }
}

/// Last `lines` lines written to the log after byte `from`.
fn log_tail(log_path: &Path, from: u64, lines: usize) -> String {
    let Ok(bytes) = std::fs::read(log_path) else {
        return String::new();
    };
    let start = usize::try_from(from).unwrap_or(0).min(bytes.len());
    let text = String::from_utf8_lossy(&bytes[start..]);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Called by the daemon child once it is running: lets the parent `void
/// sync --daemon` report success (CLI-08). No-op for a foreground sync.
pub(super) fn signal_ready() {
    if let Some(path) = std::env::var_os(READY_FILE_ENV) {
        if let Err(e) = std::fs::write(&path, std::process::id().to_string()) {
            tracing::warn!(error = %e, "cannot signal readiness to the parent process");
        }
    }
}

/// Create the store directory owner-only (`0700` on Unix): it holds the
/// message database, tokens and session files (SECURITY.md).
pub(super) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Open the daemon log for appending, owner-only (`0600` on Unix): it holds
/// connection names, message ids and error text. A log created by an older
/// version is tightened too.
fn open_private_log(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    void_core::config::restrict_file(path)?;
    Ok(file)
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
    let rt = crate::cli::runtime()?;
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
            .with_ansi(false)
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
    fn log_tail_shows_only_new_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("void-sync.log");
        std::fs::write(&log, "old run\n").unwrap();
        let from = std::fs::metadata(&log).unwrap().len();
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut f, b"a\nb\nError: No connections configured\n").unwrap();
        assert_eq!(
            log_tail(&log, from, 2),
            "b\nError: No connections configured"
        );
        assert!(!log_tail(&log, from, 10).contains("old run"));
    }

    #[cfg(unix)]
    #[test]
    fn wait_for_ready_reports_an_early_exit() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .spawn()
            .unwrap();
        assert!(matches!(
            wait_for_ready(&mut child, &ready, Duration::from_secs(10)),
            Ready::Exited(_)
        ));

        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("echo 1 > '{}'; sleep 5", ready.display()))
            .spawn()
            .unwrap();
        assert!(matches!(
            wait_for_ready(&mut child, &ready, Duration::from_secs(10)),
            Ready::Up
        ));
        let _ = child.kill();
    }

    #[cfg(unix)]
    #[test]
    fn store_dir_and_log_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        create_private_dir(&store).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store), 0o700);

        // An existing world-readable log is tightened.
        let log = store.join("void-sync.log");
        std::fs::write(&log, "old").unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        open_private_log(&log).unwrap();
        assert_eq!(mode(&log), 0o600);

        let fresh = store.join("new.log");
        open_private_log(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o600);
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
