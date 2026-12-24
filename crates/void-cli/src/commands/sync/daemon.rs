use std::path::Path;
use std::time::{Duration, Instant};

use tracing::info;
use void_core::config::VoidConfig;
use void_core::sync::{daemon_pid, daemon_running};

/// How long `stop` waits for the daemon to exit after SIGTERM before it
/// sends SIGKILL. Longer than the daemon gives itself
/// ([`FORCE_EXIT_AFTER`](void_core::sync::FORCE_EXIT_AFTER)): a kill can
/// interrupt a write or a send.
const STOP_GRACE: Duration = Duration::from_secs(20);
/// How long `stop` looks for a daemon started by a supervisor.
const SUCCESSOR_NOTICE: Duration = Duration::from_secs(2);
/// How long `restart` leaves launchd or systemd to start the daemon again
/// before starting one itself: launchd waits up to 10 s when the previous
/// one ran for less than that.
const SUPERVISOR_RESTART: Duration = Duration::from_secs(15);
const STOP_POLL: Duration = Duration::from_millis(50);

/// Environment variable naming the file the daemon child writes once it is
/// up (lock taken, connections checked). Internal to `sync start --daemon`.
const READY_FILE_ENV: &str = "VOID_DAEMON_READY_FILE";
/// How long `sync start --daemon` waits for the child to come up: health checks
/// can involve several network round trips.
const READY_TIMEOUT: Duration = Duration::from_secs(90);
const READY_POLL: Duration = Duration::from_millis(100);
/// Lines of the daemon log shown when the child fails to start.
const LOG_TAIL_LINES: usize = 20;

/// Time limits of [`stop`].
struct Limits {
    /// Between SIGTERM and SIGKILL.
    grace: Duration,
    /// For a supervisor to start the daemon again.
    successor: Duration,
}

/// `void sync stop`.
pub fn stop_daemon() -> anyhow::Result<()> {
    let store_path = crate::context::config().store_path();
    let limits = Limits {
        grace: STOP_GRACE,
        successor: SUCCESSOR_NOTICE,
    };
    if let Some(successor) = stop(&store_path, &limits)?.successor {
        eprintln!("{}", successor.how_to_stop());
    }
    Ok(())
}

/// `void sync restart`: stop the running daemon so that a new one can take
/// the lock. Returns `true` when its supervisor (launchd, systemd) already
/// started that new one: there is nothing left to start.
pub(super) fn stop_for_restart(args: &super::SyncArgs, store_path: &Path) -> anyhow::Result<bool> {
    let supervised = daemon_pid(store_path)
        .and_then(supervisor_of)
        .is_some_and(|name| name != UNKNOWN_SUPERVISOR);
    let limits = Limits {
        grace: STOP_GRACE,
        successor: if supervised {
            SUPERVISOR_RESTART
        } else {
            SUCCESSOR_NOTICE
        },
    };
    let Some(successor) = stop(store_path, &limits)?.successor else {
        return Ok(false);
    };
    if args.clear || args.clear_connector.is_some() {
        anyhow::bail!(
            "Nothing was cleared: {} started the daemon again first. {}",
            successor.supervisor,
            successor.how_to_stop()
        );
    }
    if args.connectors.is_some() || args.allow_broken {
        eprintln!(
            "[warn] the options of this command were not used: {} runs its own command line",
            successor.supervisor
        );
    }
    Ok(true)
}

/// What [`stop`] did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Stopped {
    killed: bool,
    successor: Option<Successor>,
}

/// The daemon a supervisor started in place of the one that was stopped.
#[derive(Debug, PartialEq, Eq)]
struct Successor {
    pid: u32,
    supervisor: &'static str,
}

impl Successor {
    fn how_to_stop(&self) -> &'static str {
        match self.supervisor {
            LAUNCHD => "To stop it for good, unload its job: `launchctl bootout gui/$(id -u)/<label>`.",
            SYSTEMD => "To stop it for good, stop its unit: `systemctl --user stop <unit>` (without --user for a system unit).",
            _ => "To stop it for good, stop it from the program that supervises it.",
        }
    }
}

/// Stop the daemon that holds the store: SIGTERM, then SIGKILL after
/// `limits.grace`.
///
/// "Running" means "holds the store's advisory lock", so a `LOCK` file left
/// by a crashed daemon is ignored. Only the process found here is signalled,
/// and only while it holds the lock: neither one that got its PID later, nor
/// the daemon a supervisor starts in its place.
fn stop(store_path: &Path, limits: &Limits) -> anyhow::Result<Stopped> {
    let Some(pid) = daemon_pid(store_path) else {
        if daemon_running(store_path) {
            anyhow::bail!(
                "A sync daemon holds {} but its PID cannot be read; stop it by hand.",
                store_path.join(void_core::sync::LOCK_FILE).display()
            );
        }
        eprintln!("No sync daemon is running.");
        return Ok(Stopped::default());
    };
    let supervisor = supervisor_of(pid);
    let released = |limit| {
        wait_for(limit, || {
            (daemon_pid(store_path) != Some(pid)).then_some(())
        })
    };

    eprintln!("Stopping sync daemon (pid {pid})...");
    info!(pid, "sending termination signal to daemon");
    send_signal(pid, false)?;
    let mut killed = false;
    if released(limits.grace).is_none() {
        eprintln!(
            "Daemon did not exit within {:?}, killing it... Its log names what was still running.",
            limits.grace
        );
        send_signal(pid, true)?;
        killed = true;
        if released(Duration::from_secs(5)).is_none() {
            anyhow::bail!("Sync daemon (pid {pid}) is still running after SIGKILL");
        }
    }

    let successor = supervisor.and_then(|supervisor| {
        let other = || daemon_pid(store_path).filter(|other| *other != pid);
        wait_for(limits.successor, other).map(|pid| Successor { pid, supervisor })
    });
    match &successor {
        Some(new) => eprintln!(
            "Sync daemon (pid {pid}) stopped; restarted by {} (new pid {}).",
            new.supervisor, new.pid
        ),
        None => eprintln!("Sync daemon stopped."),
    }
    Ok(Stopped { killed, successor })
}

/// Poll `probe` until it returns a value; `None` after `limit`.
fn wait_for<T>(limit: Duration, probe: impl Fn() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    loop {
        let found = probe();
        if found.is_some() || start.elapsed() > limit {
            return found;
        }
        std::thread::sleep(STOP_POLL);
    }
}

const LAUNCHD: &str = "launchd";
const SYSTEMD: &str = "systemd";
const UNKNOWN_SUPERVISOR: &str = "its supervisor";

/// What may start the daemon `pid` again when it exits. `None` for the
/// detached child of `void sync start --daemon`, which nothing restarts.
fn supervisor_of(pid: u32) -> Option<&'static str> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let Ok(mut system) = System::new() else {
        return Some(UNKNOWN_SUPERVISOR);
    };
    let kind = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
    let pid = Pid::from_u32(pid);
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, kind);
    let Some(process) = system.process(pid) else {
        return Some(UNKNOWN_SUPERVISOR);
    };
    if process.cmd().iter().any(|arg| arg == "--daemon-inner") {
        return None;
    }
    let Some(parent) = process.parent() else {
        return Some(UNKNOWN_SUPERVISOR);
    };
    if parent.as_u32() == 1 && cfg!(target_os = "macos") {
        return Some(LAUNCHD);
    }
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[parent]), true, kind);
    let by_systemd = system
        .process(parent)
        .is_some_and(|p| p.name().to_string_lossy().starts_with("systemd"));
    Some(if by_systemd {
        SYSTEMD
    } else {
        UNKNOWN_SUPERVISOR
    })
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

    if args.restart {
        if daemon_running(&store_path) && stop_for_restart(args, &store_path)? {
            return Ok(());
        }
    } else if daemon_running(&store_path) {
        let pid = daemon_pid(&store_path)
            .map(|pid| format!("pid {pid}"))
            .unwrap_or_else(|| "unknown pid".into());
        anyhow::bail!(
            "Sync daemon already running ({pid}).\nUse `void sync restart --daemon` to stop it and start a new one, or `void sync stop` to stop it."
        );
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
        Ready::Exited(_) if args.restart && daemon_running(&store_path) => {
            // A supervisor slower than expected took the lock first.
            eprintln!("Sync daemon restarted by its supervisor.");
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
/// sync start --daemon` report success (CLI-08). No-op for a foreground sync.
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
    let connectors = args.connectors.clone();
    let clear = args.clear;
    let clear_connector = args.clear_connector.clone();
    let allow_broken = args.allow_broken;

    crate::cli::block_on(async move {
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

    /// Not a test: a process that holds the lock of a store, started by
    /// [`fake_daemon`] with this test's name as filter.
    #[cfg(unix)]
    #[test]
    fn fake_daemon_process() {
        let Some(store) = std::env::var_os("FAKE_DAEMON_STORE") else {
            return;
        };
        if std::env::var_os("FAKE_DAEMON_STUBBORN").is_some() {
            // SAFETY: SIG_IGN is a valid handler.
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
        }
        let lock = Path::new(&store).join(void_core::sync::LOCK_FILE);
        let _lock = void_core::sync::FileLock::acquire(&lock).unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    /// Only waited for in full when something is wrong: a busy machine can
    /// take more than 20 seconds to start a process.
    #[cfg(unix)]
    const SLOW_MACHINE: Duration = Duration::from_secs(60);

    #[cfg(unix)]
    fn fake_daemon(store: &Path, stubborn: bool) -> std::process::Child {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "commands::sync::daemon::tests::fake_daemon_process",
        ])
        .env("FAKE_DAEMON_STORE", store)
        .stdout(std::process::Stdio::null());
        if stubborn {
            cmd.env("FAKE_DAEMON_STUBBORN", "1");
        }
        let child = cmd.spawn().unwrap();
        let up = || (daemon_pid(store) == Some(child.id())).then_some(());
        wait_for(SLOW_MACHINE, up).expect("fake daemon up");
        child
    }

    #[cfg(unix)]
    fn limits(grace: Duration, successor: Duration) -> Limits {
        Limits { grace, successor }
    }

    /// #185: launchd starts another daemon as soon as the old one exits.
    #[cfg(unix)]
    #[test]
    fn stop_succeeds_when_a_supervisor_starts_another_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let mut old = fake_daemon(&store, false);
        let supervisor = {
            let store = store.clone();
            std::thread::spawn(move || {
                old.wait().unwrap();
                fake_daemon(&store, true)
            })
        };
        let stopped = stop(&store, &limits(SLOW_MACHINE, SLOW_MACHINE)).unwrap();
        let mut new = supervisor.join().unwrap();
        // The new daemon ignores SIGTERM: it was not signalled at all.
        assert_eq!(new.try_wait().unwrap(), None);
        assert_eq!(
            stopped,
            Stopped {
                killed: false,
                successor: Some(Successor {
                    pid: new.id(),
                    supervisor: UNKNOWN_SUPERVISOR
                }),
            }
        );
        new.kill().unwrap();
        new.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stop_kills_a_daemon_that_ignores_the_signal() {
        let dir = tempfile::tempdir().unwrap();
        let mut stubborn = fake_daemon(dir.path(), true);
        let short = Duration::from_millis(200);
        let stopped = stop(dir.path(), &limits(short, short)).unwrap();
        assert!(stopped.killed);
        assert_eq!(stopped.successor, None);
        assert!(!stubborn.wait().unwrap().success());
        // Nothing left to stop, although the LOCK file still names a PID.
        let again = stop(dir.path(), &limits(short, short)).unwrap();
        assert_eq!(again, Stopped::default());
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
