use clap::Args;

use crate::commands::connector_factory;
use crate::commands::mute::run_one_time_legacy_mute_migration;
use crate::commands::setup::prompt::confirm_default_yes;
use crate::connectors;
use void_core::config::VoidConfig;
use void_core::db::Database;

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Report issues and exit with status 1 (skip interactive re-auth prompts)
    #[arg(long)]
    pub non_interactive: bool,
}

pub async fn run(args: &DoctorArgs) -> anyhow::Result<()> {
    eprintln!("void doctor: checking system health...\n");

    let mut issues = 0usize;
    let config_path = crate::context::client_config_path();

    if config_path.exists() {
        eprintln!("[OK] Config file: {}", config_path.display());
    } else {
        eprintln!("[!!] No config file found at {}", config_path.display());
        eprintln!("     Run `void setup` to create one.");
        issues += 1;
        return finish(args.non_interactive, issues);
    }

    if crate::context::is_remote() {
        return run_remote_doctor(args, &mut issues).await;
    }

    eprintln!("[OK] Version: void {}", env!("CARGO_PKG_VERSION"));

    let cfg = match VoidConfig::load(&config_path) {
        Ok(c) => {
            eprintln!("[OK] Config file parses correctly");
            c
        }
        Err(e) => {
            eprintln!("[!!] Config parse error: {e}");
            issues += 1;
            return finish(args.non_interactive, issues);
        }
    };

    let mut cfg = cfg;

    if let Err(e) = connectors::validate_all_connections(&cfg) {
        eprintln!("[!!] Connection settings invalid: {e}");
        issues += 1;
    }
    for problem in crate::commands::setup::connection_ops::connection_id_problems(&cfg) {
        eprintln!("[!!] {problem}");
        issues += 1;
    }

    // The store selected by `--store`/config, the same one the daemon and
    // every other command use. A missing database is reported, not created:
    // a health check must not materialise files.
    let db_path = crate::context::get().db_path();
    let db = match open_existing_db(&db_path) {
        Ok(Some(db)) => {
            eprintln!("[OK] Database: {}", db_path.display());
            match run_one_time_legacy_mute_migration(&mut cfg, &db, &config_path) {
                Ok(0) => {}
                Ok(count) => {
                    eprintln!(
                        "[OK] Migrated {count} muted conversation(s) from database into config.toml"
                    );
                }
                Err(e) => {
                    eprintln!("[!!] Failed to migrate legacy mutes to config: {e}");
                    issues += 1;
                }
            }
            Some(db)
        }
        Ok(None) => {
            eprintln!(
                "[--] Database not created yet: {} (run `void sync`)",
                db_path.display()
            );
            None
        }
        Err(e) => {
            eprintln!("[!!] Database error: {e}");
            issues += 1;
            None
        }
    };

    let store_path = crate::context::store_path();
    let lock_path = store_path.join("LOCK");
    if lock_path.exists() {
        let pid = std::fs::read_to_string(&lock_path).unwrap_or_default();
        eprintln!("[OK] Sync daemon appears running ({})", pid.trim());
    } else {
        eprintln!("[--] Sync daemon not running");
    }

    eprintln!();
    if cfg.connections.is_empty() {
        eprintln!("[!!] No connections configured");
        issues += 1;
    } else {
        eprintln!("[OK] {} connection(s) configured:", cfg.connections.len());

        let mut failed_connections = Vec::new();

        for conn_config in &cfg.connections {
            eprint!(
                "     - {} ({}): checking... ",
                conn_config.id, conn_config.connector_type
            );

            // Flush stderr to ensure checking message appears immediately
            std::io::Write::flush(&mut std::io::stderr()).ok();

            match connector_factory::build_connector(conn_config, &store_path) {
                Ok(connector) => match connector.health_check().await {
                    Ok(status) => {
                        if status.ok {
                            eprintln!("OK ({})", status.message);
                        } else {
                            eprintln!("FAILED ({})", status.message);
                            failed_connections.push(conn_config.clone());
                        }
                    }
                    Err(e) => {
                        eprintln!("ERROR ({})", e);
                        failed_connections.push(conn_config.clone());
                    }
                },
                Err(e) => {
                    eprintln!("ERROR BUILDING ({})", e);
                    failed_connections.push(conn_config.clone());
                }
            }
        }

        if !failed_connections.is_empty() {
            eprintln!("\n[!!] Some connections failed health checks.");
            issues += failed_connections.len();
            let interactive =
                !args.non_interactive && std::io::IsTerminal::is_terminal(&std::io::stdin());
            if !interactive && !args.non_interactive {
                eprintln!("     stdin is not a terminal; re-authenticate with `void setup`.");
            }
            if interactive {
                let mut cfg_mut = cfg.clone();
                for conn_config in failed_connections {
                    if confirm_default_yes(&format!(
                        "Would you like to re-authenticate connection '{}'?",
                        conn_config.id
                    ))? {
                        eprintln!("Re-authenticating {}...", conn_config.id);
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
                                eprintln!("  ✗ Error during re-authentication: {}", e);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(ref db) = db {
        eprintln!();
        let conv_count = db
            .list_conversations(None, None, 10000, true)
            .map(|c| c.len())
            .unwrap_or(0);
        let msg_count = db
            .recent_messages(None, None, 1, true, true)
            .map(|m| m.len())
            .unwrap_or(0);
        let event_count = db
            .list_events(Some(0), Some(i64::MAX), None, None, 10000)
            .map(|e| e.len())
            .unwrap_or(0);

        eprintln!("Database stats:");
        eprintln!("  Conversations: {conv_count}");
        eprintln!(
            "  Messages:      {}",
            if msg_count > 0 { "yes" } else { "empty" }
        );
        eprintln!(
            "  Events:        {}",
            if event_count > 0 { "yes" } else { "empty" }
        );
    }

    let hooks_dir = crate::context::hooks_dir();
    issues += super::doctor_hooks::report(
        Ok(void_core::hooks::load_hooks(&hooks_dir)),
        &hooks_dir.display().to_string(),
        db.as_ref(),
    );

    if let Some(latest) = crate::commands::update::check_for_update().await {
        let cmd = if crate::commands::update::current_exe_is_homebrew_managed() {
            "brew upgrade void"
        } else {
            "void update"
        };
        eprintln!(
            "\n[note] void {latest} is available (you have {}). Run `{cmd}`.",
            env!("CARGO_PKG_VERSION")
        );
    }

    finish(args.non_interactive, issues)
}

async fn run_remote_doctor(args: &DoctorArgs, issues: &mut usize) -> anyhow::Result<()> {
    eprintln!("[OK] Store mode: remote");
    eprintln!(
        "[OK] Local client version: void {}",
        env!("CARGO_PKG_VERSION")
    );
    eprintln!(
        "[OK] Local client profile: {} (no [[connections]] here is expected)",
        crate::context::client_config_path().display()
    );

    let mut remote_host = "remote host".to_string();
    let mut remote_version: Option<String> = None;
    match crate::context::get().remote_status() {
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
                eprintln!("[OK] SSH connection to remote host");
            } else {
                eprintln!("[!!] Cannot reach remote host via SSH");
                *issues += 1;
            }

            match &remote_version {
                Some(v) => eprintln!("[OK] Remote host version: void {v}"),
                None => eprintln!("[--] Remote host version: unknown (could not resolve `void --version` over SSH)"),
            }

            let daemon = status
                .get("remote_daemon_running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if daemon {
                eprintln!("[OK] Remote sync daemon appears running");
            } else {
                eprintln!("[!!] Remote sync daemon not running");
                *issues += 1;
            }

            if let Some(age) = status.get("database_age_secs").and_then(|v| v.as_u64()) {
                eprintln!("[OK] Local database snapshot age: {age}s");
            }
        }
        Err(e) => {
            eprintln!("[!!] Remote status error: {e}");
            *issues += 1;
        }
    }

    let mut conv_count = 0usize;
    let snapshot = match crate::context::open_db() {
        Ok(db) => {
            eprintln!(
                "[OK] Local database snapshot: {}",
                crate::context::get().db_path().display()
            );
            conv_count = db
                .list_conversations(None, None, 10000, true)
                .map(|c| c.len())
                .unwrap_or(0);
            eprintln!("  Conversations: {conv_count}");
            Some(db)
        }
        Err(e) => {
            eprintln!("[!!] Database snapshot error: {e}");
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
    );
    super::hook::warn_local_hooks_ignored(&crate::context::hooks_dir());

    let cache_config = crate::context::store_path().join("config.toml");
    eprintln!("[--] Cached server config: {}", cache_config.display());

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
        eprintln!(
            "[WARN] Server config on {remote_host} is the Mac remote profile, not a full void config"
        );
        eprintln!(
            "       Put [[connections]] on the server at ~/.config/void/config.toml (tokens, accounts)."
        );
        eprintln!(
            "       Keep only [store.remote] on this Mac at {}.",
            crate::context::client_config_path().display()
        );
        if conv_count > 0 {
            eprintln!(
                "       Snapshot has {conv_count} conversations (daemon is using older in-memory config)."
            );
        } else {
            *issues += 1;
        }
    } else if cfg.connections.is_empty() {
        eprintln!("[!!] Cached server config has no [[connections]]");
        *issues += 1;
    } else {
        eprintln!(
            "[OK] {} connection(s) in cached server config (connector checks run on server)",
            cfg.connections.len()
        );
    }

    if let Some(remote_version) = remote_version {
        if let Some(latest) = crate::commands::update::check_newer_than(&remote_version).await {
            eprintln!(
                "\n[note] void {latest} is available (remote host has {remote_version}). Run `void remote update`."
            );
        }
    }

    finish(args.non_interactive, *issues)
}

/// Open the database at `path` only if it already exists.
fn open_existing_db(path: &std::path::Path) -> anyhow::Result<Option<Database>> {
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(Database::open(path)?))
}

fn finish(non_interactive: bool, issues: usize) -> anyhow::Result<()> {
    eprintln!("\nDoctor check complete.");
    if non_interactive && issues > 0 {
        anyhow::bail!("doctor found {issues} issue(s)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_database_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store").join("void.db");
        assert!(open_existing_db(&path).unwrap().is_none());
        assert!(!path.exists());
        assert!(!dir.path().join("store").exists());
    }

    #[test]
    fn existing_database_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("void.db");
        drop(Database::open(&path).unwrap());
        assert!(open_existing_db(&path).unwrap().is_some());
    }
}
