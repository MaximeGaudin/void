use clap::Args;

use crate::commands::connector_factory;
use crate::commands::mute::run_one_time_legacy_mute_migration;
use crate::commands::setup::prompt::{back_is_no, confirm_default_yes};
use crate::connectors;
use crate::ui::{self, say, UiArgs};
use void_core::config::{ConnectionConfig, VoidConfig};
use void_core::db::Database;

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Report issues and exit with status 1 (skip interactive re-auth prompts)
    #[arg(long)]
    pub non_interactive: bool,
    #[command(flatten)]
    pub(crate) ui: UiArgs,
}

pub async fn run(args: &DoctorArgs) -> anyhow::Result<()> {
    if ui::styled() {
        if args.non_interactive {
            ui::title("doctor");
        } else {
            ui::opening("doctor").await;
        }
        ui::section("System");
    } else {
        eprintln!("void doctor: checking system health...\n");
    }

    let mut issues = 0usize;
    let config_path = crate::context::client_config_path();

    if config_path.exists() {
        say!("[OK] Config file: {}", config_path.display());
    } else {
        say!("[!!] No config file found at {}", config_path.display());
        ui::detail(5, "Run `void setup` to create one.");
        issues += 1;
        return finish(args.non_interactive, issues);
    }

    if crate::context::is_remote() {
        return run_remote_doctor(args, &mut issues).await;
    }

    say!("[OK] Version: void {}", env!("CARGO_PKG_VERSION"));

    let cfg = match VoidConfig::load(&config_path) {
        Ok(c) => {
            say!("[OK] Config file parses correctly");
            // Typos and wrong types parse, then silently fall back to defaults.
            if let Ok(diagnostics) = connectors::config_diagnostics(&config_path) {
                for d in diagnostics {
                    say!("[!!] Config: {d}");
                    issues += 1;
                }
            }
            c
        }
        Err(e) => {
            say!("[!!] Config parse error: {e}");
            issues += 1;
            return finish(args.non_interactive, issues);
        }
    };

    let mut cfg = cfg;

    if let Err(e) = connectors::validate_all_connections(&cfg) {
        say!("[!!] Connection settings invalid: {e}");
        issues += 1;
    }
    for problem in crate::commands::setup::connection_ops::connection_id_problems(&cfg) {
        say!("[!!] {problem}");
        issues += 1;
    }

    // The store selected by `--store`/config, the same one the daemon and
    // every other command use. A missing database is reported, not created:
    // a health check must not materialise files.
    let db_path = crate::context::get().db_path();
    let db = match open_existing_db(&db_path) {
        Ok(Some(db)) => {
            say!("[OK] Database: {}", db_path.display());
            match run_one_time_legacy_mute_migration(&mut cfg, &db, &config_path) {
                Ok(0) => {}
                Ok(count) => {
                    say!(
                        "[OK] Migrated {count} muted conversation(s) from database into config.toml"
                    );
                }
                Err(e) => {
                    say!("[!!] Failed to migrate legacy mutes to config: {e}");
                    issues += 1;
                }
            }
            Some(db)
        }
        Ok(None) => {
            say!(
                "[--] Database not created yet: {} (run `void sync`)",
                db_path.display()
            );
            None
        }
        Err(e) => {
            say!("[!!] Database error: {e}");
            issues += 1;
            None
        }
    };

    let store_path = crate::context::store_path();
    if let Some(pid) = void_core::sync::daemon_pid(&store_path) {
        say!("[OK] Sync daemon running (pid {pid})");
    } else if void_core::sync::daemon_running(&store_path) {
        say!("[OK] Sync daemon running");
    } else {
        say!("[--] Sync daemon not running");
    }

    if ui::styled() {
        ui::section("Connections");
    } else {
        eprintln!();
    }
    if cfg.connections.is_empty() {
        say!("[!!] No connections configured");
        issues += 1;
    } else {
        if !ui::styled() {
            say!("[OK] {} connection(s) configured:", cfg.connections.len());
        }

        // All checks run at once (each with its own timeout), so one slow or
        // unreachable service no longer adds up with the others; results are
        // printed in config order.
        let mut checks = tokio::task::JoinSet::new();
        for (idx, conn_config) in cfg.connections.iter().enumerate() {
            let built = connector_factory::build_connector(conn_config, &store_path);
            checks.spawn(async move {
                let outcome = match built {
                    Err(e) => Outcome::bad("ERROR BUILDING", e),
                    Ok(connector) => {
                        match tokio::time::timeout(HEALTH_CHECK_TIMEOUT, connector.health_check())
                            .await
                        {
                            Err(_) => Outcome::bad(
                                "ERROR",
                                format!("no answer within {}s", HEALTH_CHECK_TIMEOUT.as_secs()),
                            ),
                            Ok(Err(e)) => Outcome::bad("ERROR", e),
                            Ok(Ok(status)) => Outcome {
                                ok: status.ok,
                                word: if status.ok { "OK" } else { "FAILED" },
                                message: status.message,
                                warning: status.warning,
                            },
                        }
                    }
                };
                (idx, outcome)
            });
        }
        let mut outcomes: Vec<Option<Outcome>> = cfg.connections.iter().map(|_| None).collect();
        let mut live = ui::styled().then(ui::Live::default);
        let mut frames = ui::frames();
        loop {
            tokio::select! {
                joined = checks.join_next() => match joined {
                    None => break,
                    Some(Ok((idx, outcome))) => outcomes[idx] = Some(outcome),
                    Some(Err(_)) => {}
                },
                _ = frames.tick(), if live.is_some() => {
                    if let Some(live) = &mut live {
                        let spinner = live.spinner();
                        let rows: Vec<String> = cfg
                            .connections
                            .iter()
                            .zip(&outcomes)
                            .map(|(c, o)| connection_row(&cfg, c, o.as_ref(), &spinner).0)
                            .collect();
                        live.draw(&rows);
                    }
                }
            }
        }
        if let Some(live) = &mut live {
            live.clear();
        }

        let mut failed_connections = Vec::new();
        let daemon_running = void_core::sync::daemon_running(&store_path);
        for (conn_config, outcome) in cfg.connections.iter().zip(outcomes) {
            let outcome = outcome.unwrap_or_else(|| Outcome::bad("ERROR", "check panicked"));
            if ui::styled() {
                let (row, cut) = connection_row(&cfg, conn_config, Some(&outcome), "");
                eprintln!("{row}");
                if cut {
                    ui::detail(0, &outcome.message);
                }
            } else {
                eprintln!(
                    "     - {} ({}): {} ({})",
                    conn_config.id, conn_config.connector_type, outcome.word, outcome.message
                );
            }
            if let Some(warning) = &outcome.warning {
                say!("         [WARN] {warning}");
            }
            if !outcome.ok {
                failed_connections.push(conn_config.clone());
            }
            // Gmail IMAP IDLE / Calendar channels, as the daemon saved them.
            if let Some(push) = crate::service::health::push_health(
                conn_config,
                db.as_ref(),
                daemon_running,
                chrono::Utc::now().timestamp(),
            ) {
                let mark = if push.problem { "[!!] " } else { "" };
                if !ui::styled() {
                    eprintln!("         {mark}push: {}", push.text);
                } else if push.problem {
                    say!("    [!!] push {}", push.text);
                } else if push.text != "off" {
                    ui::detail(0, &format!("push {}", push.text));
                }
                issues += usize::from(push.problem);
            }
            if let Some(db) = &db {
                report_waiting_changes(db, &conn_config.id);
                report_scheduled(db, &cfg, &conn_config.id, daemon_running);
                report_slack(db, &conn_config.id);
            }
        }

        if !failed_connections.is_empty() {
            say!("\n[!!] Some connections failed health checks.");
            issues += failed_connections.len();
            let interactive =
                !args.non_interactive && std::io::IsTerminal::is_terminal(&std::io::stdin());
            if !interactive && !args.non_interactive {
                ui::detail(
                    5,
                    "stdin is not a terminal; re-authenticate with `void setup`.",
                );
            }
            if interactive {
                let mut cfg_mut = cfg.clone();
                for conn_config in failed_connections {
                    let answer = confirm_default_yes(&format!(
                        "Would you like to re-authenticate connection '{}'?",
                        conn_config.id
                    ));
                    if back_is_no(answer)? {
                        say!("Re-authenticating {}...", conn_config.id);
                        if let Some(idx) = cfg_mut
                            .connections
                            .iter()
                            .position(|c| c.id == conn_config.id)
                        {
                            if let Err(e) = crate::commands::setup::connection_menu::reauthenticate_specific_connection(
                                &mut cfg_mut,
                                &config_path,
                                &store_path,
                                idx,
                            )
                            .await
                            {
                                say!("  ✗ Error during re-authentication: {}", e);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(ref db) = db {
        let conv_count = db.count_conversations().unwrap_or(0);
        let msg_count = db
            .recent_messages(None, None, 1, true, true)
            .map(|m| m.len())
            .unwrap_or(0);
        let event_count = db.count_events().unwrap_or(0);
        let filled = |n: i64| if n > 0 { "yes" } else { "empty" };

        if ui::styled() {
            ui::section("Database");
            say!("[OK] Conversations: {conv_count}");
            say!("[OK] Messages: {}", filled(msg_count as i64));
            say!("[OK] Events: {}", filled(event_count));
        } else {
            eprintln!("\nDatabase stats:");
            eprintln!("  Conversations: {conv_count}");
            eprintln!("  Messages:      {}", filled(msg_count as i64));
            eprintln!("  Events:        {}", filled(event_count));
        }
    }

    let hooks_dir = crate::context::hooks_dir();
    let created = hook_file_times(&hooks_dir);
    issues += super::doctor_hooks::report(
        Ok(void_core::hooks::load_hooks(&hooks_dir)),
        &hooks_dir.display().to_string(),
        db.as_ref(),
        &|name| created.get(name).copied(),
    );

    if let Some(latest) = ui::busy(
        "Looking for a newer version…",
        crate::commands::update::check_for_update(),
    )
    .await
    {
        let cmd = if crate::commands::update::current_exe_is_homebrew_managed() {
            "brew upgrade void"
        } else {
            "void update"
        };
        say!(
            "\n[note] void {latest} is available (you have {}). Run `{cmd}`.",
            env!("CARGO_PKG_VERSION")
        );
    }

    finish(args.non_interactive, issues)
}

/// Archives and answers that a service has not made: not an issue, void did
/// what it could.
fn report_waiting_changes(db: &Database, connection_id: &str) {
    let changes = crate::service::health::waiting_changes(db, connection_id);
    for line in changes.iter().flat_map(|c| c.lines(connection_id)) {
        say!("         {line}");
    }
}

/// Scheduled messages, and those that did not leave.
fn report_scheduled(db: &Database, cfg: &VoidConfig, connection_id: &str, daemon_running: bool) {
    use crate::service::scheduled;
    let summary = scheduled::summary(&scheduled::current(db, cfg), connection_id);
    for line in summary
        .iter()
        .flat_map(|s| s.lines(connection_id, daemon_running))
    {
        say!("         {line}");
    }
}

/// Not an issue either: the rest of the connection works.
fn report_slack(db: &Database, connection_id: &str) {
    for warning in crate::service::health::slack_warnings(db, connection_id) {
        say!("         [WARN] {warning}");
    }
}

async fn run_remote_doctor(args: &DoctorArgs, issues: &mut usize) -> anyhow::Result<()> {
    say!("[OK] Store mode: remote");
    say!(
        "[OK] Local client version: void {}",
        env!("CARGO_PKG_VERSION")
    );
    say!(
        "[OK] Local client profile: {} (no [[connections]] here is expected)",
        crate::context::client_config_path().display()
    );

    let mut remote_host = "remote host".to_string();
    let mut remote_version: Option<String> = None;
    // Over SSH, so off this thread for the spinner to turn.
    let status = tokio::task::spawn_blocking(|| crate::context::get().remote_status());
    match ui::busy("Asking the remote host…", status).await? {
        Ok(status) => {
            if let Some(host) = status.get("host").and_then(|v| v.as_str()) {
                remote_host = host.to_string();
            }
            remote_version = status
                .get("remote_version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let ssh_ok = status
                .get("ssh_reachable")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if ssh_ok {
                say!("[OK] SSH connection to remote host");
            } else {
                say!("[!!] Cannot reach remote host via SSH");
                *issues += 1;
            }

            match &remote_version {
                Some(v) => say!("[OK] Remote host version: void {v}"),
                None => say!("[--] Remote host version: unknown (could not resolve `void --version` over SSH)"),
            }

            let daemon = status
                .get("remote_daemon_running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if daemon {
                say!("[OK] Remote sync daemon appears running");
            } else {
                say!("[!!] Remote sync daemon not running");
                *issues += 1;
            }

            if let Some(age) = status.get("database_age_secs").and_then(|v| v.as_u64()) {
                say!("[OK] Local database snapshot age: {age}s");
            }
        }
        Err(e) => {
            say!("[!!] Remote status error: {e}");
            *issues += 1;
        }
    }

    let mut conv_count = 0i64;
    let snapshot = match crate::context::open_db() {
        Ok(db) => {
            say!(
                "[OK] Local database snapshot: {}",
                crate::context::get().db_path().display()
            );
            conv_count = db.count_conversations().unwrap_or(0);
            if ui::styled() {
                say!("[OK] Conversations: {conv_count}");
            } else {
                eprintln!("  Conversations: {conv_count}");
            }
            for connection in &crate::context::config().connections {
                report_waiting_changes(&db, &connection.id);
                report_scheduled(&db, crate::context::config(), &connection.id, true);
                report_slack(&db, &connection.id);
            }
            Some(db)
        }
        Err(e) => {
            say!("[!!] Database snapshot error: {e}");
            *issues += 1;
            None
        }
    };

    // Hooks run in the remote daemon: list them on the remote host and read
    // their executions from the snapshot of the remote database.
    let ctx = crate::context::get();
    let remote_hooks_source = ctx
        .remote_hooks_dir()
        .map(|dir| format!("{remote_host}:{dir}"))
        .unwrap_or_else(|_| format!("{remote_host} hooks directory"));
    *issues += super::doctor_hooks::report(
        ctx.remote_hook_list().map_err(|e| e.to_string()),
        &remote_hooks_source,
        snapshot.as_ref(),
        &|_| None,
    );
    super::hook::warn_local_hooks_ignored(&crate::context::hooks_dir());

    ui::section("Server configuration");
    let cache_config = crate::context::store_path().join("config.toml");
    say!("[--] Cached server config: {}", cache_config.display());

    // Read the raw cached config to detect if the server file is actually a Mac remote stub.
    // The context normalizes store.mode to Local after loading, so we must check the raw file.
    let raw_is_client_stub = cache_config
        .exists()
        .then(|| std::fs::read_to_string(&cache_config).ok())
        .flatten()
        .and_then(|content| VoidConfig::parse(&content).ok())
        .map(|raw| raw.is_remote_client_profile())
        .unwrap_or(false);

    let cfg = crate::context::config();

    if raw_is_client_stub {
        say!(
            "[WARN] Server config on {remote_host} is the Mac remote profile, not a full void config"
        );
        ui::detail(
            7,
            "Put [[connections]] on the server at ~/.config/void/config.toml (tokens, accounts).",
        );
        ui::detail(
            7,
            &format!(
                "Keep only [store.remote] on this Mac at {}.",
                crate::context::client_config_path().display()
            ),
        );
        if conv_count > 0 {
            ui::detail(7, &format!("Snapshot has {conv_count} conversations (daemon is using older in-memory config)."));
        } else {
            *issues += 1;
        }
    } else if cfg.connections.is_empty() {
        say!("[!!] Cached server config has no [[connections]]");
        *issues += 1;
    } else {
        say!(
            "[OK] {} connection(s) in cached server config (connector checks run on server)",
            cfg.connections.len()
        );
    }

    if let Some(remote_version) = remote_version {
        if let Some(latest) = crate::commands::update::check_newer_than(&remote_version).await {
            say!(
                "\n[note] void {latest} is available (remote host has {remote_version}). Run `void remote update`."
            );
        }
    }

    finish(args.non_interactive, *issues)
}

/// Upper bound for one connection's health check.
const HEALTH_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Hook name -> modification time of its file, used as the hook's creation
/// time (a hook created today has not missed yesterday's cron slot).
fn hook_file_times(dir: &std::path::Path) -> std::collections::HashMap<String, i64> {
    let mut times = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return times;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let name = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .and_then(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_string));
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        if let (Some(name), Some(mtime)) = (name, mtime) {
            times.insert(name, mtime);
        }
    }
    times
}

/// Open the database at `path` only if it already exists.
fn open_existing_db(path: &std::path::Path) -> anyhow::Result<Option<Database>> {
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(Database::open(path)?))
}

/// Result of one connection's check.
struct Outcome {
    ok: bool,
    /// How the plain output says it.
    word: &'static str,
    message: String,
    /// Shown below, not counted as a problem.
    warning: Option<String>,
}

impl Outcome {
    fn bad(word: &'static str, message: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            word,
            message: message.to_string(),
            warning: None,
        }
    }
}

/// `✓ name  Service  message` on one line, and whether the message was cut.
/// Without an outcome yet, `spinner` stands for the mark.
fn connection_row(
    cfg: &VoidConfig,
    conn: &ConnectionConfig,
    outcome: Option<&Outcome>,
    spinner: &str,
) -> (String, bool) {
    use ui::{paint, room, truncate, width, Role};
    let connector = conn.connector_type.as_str();
    let service = |c: &ConnectionConfig| width(ui::label_of(c.connector_type.as_str()));
    let widest = |f: &dyn Fn(&ConnectionConfig) -> usize| {
        cfg.connections.iter().map(f).max().unwrap_or(0).min(32)
    };
    let id = truncate(&conn.id, 32);
    let id_gap = widest(&|c| width(&c.id)) - width(&id) + 3;
    let service_gap = widest(&service) - service(conn) + 3;
    let mark = match outcome {
        None => spinner.to_string(),
        Some(o) if o.ok => paint(Role::Success, "✓"),
        Some(_) => paint(Role::Error, "✗"),
    };
    let message = outcome.map_or(String::new(), |o| ui::sanitize(&o.message));
    let used = 2 + width(&id) + id_gap + service(conn) + service_gap;
    let mut left = room(used);
    let cut = width(&message) > left;
    if cut && outcome.is_some_and(|o| !o.ok) {
        // Shown in full below the row.
        left = 0;
    }
    (
        format!(
            "{}{mark} {id}{}{}{}{}",
            ui::MARGIN,
            " ".repeat(id_gap),
            paint(Role::Connector(connector), ui::label_of(connector)),
            " ".repeat(service_gap),
            paint(Role::Dim, &truncate(&message, left)),
        ),
        cut && left == 0,
    )
}

fn finish(non_interactive: bool, issues: usize) -> anyhow::Result<()> {
    if ui::styled() {
        match issues {
            0 => say!("\n✓ No problem found."),
            1 => say!("\n✗ 1 problem found."),
            n => say!("\n✗ {n} problems found."),
        }
        eprintln!();
    } else {
        eprintln!("\nDoctor check complete.");
    }
    if non_interactive && issues > 0 {
        anyhow::bail!("doctor found {issues} issue(s)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_interactive_exit_code_contract() {
        assert!(finish(true, 0).is_ok());
        assert!(finish(true, 2).is_err());
        // Interactive mode always exits 0 by design.
        assert!(finish(false, 3).is_ok());
    }

    #[test]
    fn missing_database_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store").join("void.db");
        assert!(open_existing_db(&path).unwrap().is_none());
        assert!(!path.exists());
        assert!(!dir.path().join("store").exists());
    }

    #[test]
    fn hook_file_times_maps_names_to_mtimes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("whatever.toml"),
            "name = \"Morning brief\"\nagent = \"claude\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "name = \"x\"").unwrap();
        let times = hook_file_times(dir.path());
        let now = chrono::Utc::now().timestamp();
        assert_eq!(times.len(), 1);
        assert!((now - times["Morning brief"]).abs() < 60);
    }

    #[test]
    fn stats_count_rows_without_a_cap() {
        let db = Database::open_in_memory().unwrap();
        for i in 0..3 {
            db.upsert_conversation(&void_core::test_fixtures::make_conversation(
                &format!("c{i}"),
                "slack",
                &format!("C{i}"),
            ))
            .unwrap();
        }
        assert_eq!(db.count_conversations().unwrap(), 3);
        assert_eq!(db.count_events().unwrap(), 0);
    }

    #[test]
    fn existing_database_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("void.db");
        drop(Database::open(&path).unwrap());
        assert!(open_existing_db(&path).unwrap().is_some());
    }
}
