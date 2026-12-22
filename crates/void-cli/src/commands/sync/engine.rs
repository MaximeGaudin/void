use std::sync::Arc;

use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::hooks::{self, HookRunner};
use void_core::sync::SyncEngine;
use void_whatsapp::rpc::Server as WhatsAppRpcServer;

use crate::commands::connector_factory;
use crate::connectors;
use crate::output::{resolve_connector_filter, resolve_connector_list};

use super::SyncArgs;

const MAX_CONSECUTIVE_FAILURES: u32 = 10;
const STABLE_THRESHOLD: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

pub async fn run(args: &SyncArgs) -> anyhow::Result<()> {
    let cfg = crate::context::config();

    if cfg.connections.is_empty() {
        anyhow::bail!("No connections configured. Add connections to your config.toml first.");
    }

    connectors::validate_all_connections(cfg)?;

    let connector_filter = resolve_connector_list(args.connectors.as_deref())?;

    let store_path = crate::context::store_path();
    std::fs::create_dir_all(&store_path)?;

    let lock_path = store_path.join("LOCK");
    if args.restart && lock_path.exists() {
        super::daemon::clear_lock_for_restart(&lock_path)?;
    }

    // Claim single-instance ownership before touching anything the running
    // daemon owns: the database (--clear) and, above all, the WhatsApp RPC
    // endpoint. A second `void sync` used to unlink the live daemon's socket
    // on its way to failing this very check, leaving the daemon listening on
    // an unlinked inode and `void send --via whatsapp` broken until restart.
    let lock = void_core::sync::FileLock::acquire(&lock_path)?;

    if args.clear {
        let db_path = crate::context::store_path().join("void.db");
        if db_path.exists() {
            std::fs::remove_file(&db_path)?;
            eprintln!("Database cleared: {}", db_path.display());
            info!(path = %db_path.display(), "database cleared");
        }
    }

    let db = Arc::new(crate::context::open_db_writable()?);

    if let Some(ref connector_type) = args.clear_connector {
        let ct = resolve_connector_filter(Some(connector_type))?.ok_or_else(|| {
            anyhow::anyhow!("internal error: connector type missing after successful parse")
        })?;
        let (msgs, convs, evts, sync_st) = db.clear_connector_data(&ct)?;
        eprintln!(
            "Cleared {ct} data: {msgs} messages, {convs} conversations, {evts} events, {sync_st} sync states"
        );
        info!(
            connector = %ct, msgs, convs, evts, sync_st,
            "connector data cleared"
        );

        for connection in &cfg.connections {
            if connection.connector_type.as_str() != ct {
                continue;
            }
            let plugin = connectors::by_id(&ct);
            if let Some(plugin) = plugin {
                for session_file in (plugin.session_files)(&store_path, &connection.id) {
                    if session_file.exists() {
                        std::fs::remove_file(&session_file)?;
                        eprintln!(
                            "Removed {} session: {} (will require re-pairing)",
                            plugin.menu_label,
                            session_file.display()
                        );
                    }
                }
            }
        }
    }

    let mut connectors: Vec<Arc<dyn void_core::connector::Connector>> = Vec::new();
    let mut broken: Vec<String> = Vec::new();
    let wa_rpc = WhatsAppRpcServer::new(&store_path);

    for connection in &cfg.connections {
        if let Some(ref filter) = connector_filter {
            let type_str = connection.connector_type.to_string();
            if !filter.iter().any(|f| type_str.contains(f)) {
                continue;
            }
        }

        let plugin = connectors::by_id(connection.connector_type.as_str());

        if plugin.is_some_and(|p| p.uses_daemon_rpc) {
            let wa = connector_factory::build_whatsapp_connector(connection, &store_path);
            wa_rpc.register(&connection.id, Arc::clone(&wa)).await;
            match wa.health_check().await {
                Ok(status) if status.ok => {
                    connectors.push(wa as Arc<dyn void_core::connector::Connector>)
                }
                Ok(status) => {
                    broken.push(format!(
                        "Connection '{}' ({}) is broken: {}. Run `void setup` to fix.",
                        connection.id, connection.connector_type, status.message
                    ));
                }
                Err(e) => {
                    broken.push(format!(
                        "Connection '{}' ({}) is broken: {e}. Run `void setup` to fix.",
                        connection.id, connection.connector_type
                    ));
                }
            }
            continue;
        }

        match connector_factory::build_connector(connection, &store_path) {
            Ok(conn) => match conn.health_check().await {
                Ok(status) if status.ok => connectors.push(conn),
                Ok(status) => {
                    let msg = format!(
                        "Connection '{}' ({}) is broken: {}. Run `void setup` to fix.",
                        connection.id, connection.connector_type, status.message
                    );
                    broken.push(msg);
                }
                Err(e) => {
                    let msg = format!(
                        "Connection '{}' ({}) is broken: {e}. Run `void setup` to fix.",
                        connection.id, connection.connector_type
                    );
                    broken.push(msg);
                }
            },
            Err(e) => {
                let msg = format!(
                    "Connection '{}' ({}) failed to build: {e}",
                    connection.id, connection.connector_type
                );
                broken.push(msg);
            }
        }
    }

    if !broken.is_empty() {
        for msg in &broken {
            eprintln!("[error] {msg}");
        }
        if !args.allow_broken {
            anyhow::bail!(
                "{} connector(s) failed health checks. Fix them with `void setup`, or pass --allow-broken to skip.",
                broken.len()
            );
        }
        eprintln!(
            "[warn] --allow-broken: skipping {} broken connector(s)",
            broken.len()
        );
    }

    if connectors.is_empty() {
        anyhow::bail!("No connectors to sync (check your config and --connectors filter).");
    }

    eprintln!(
        "Starting sync for {} connector(s)... (Ctrl+C to stop)",
        connectors.len()
    );

    let hooks_dir = crate::context::hooks_dir();
    let loaded_hooks = hooks::load_hooks(&hooks_dir);
    let hook_runner = if loaded_hooks.is_empty() {
        None
    } else {
        let enabled = loaded_hooks.iter().filter(|h| h.enabled).count();
        eprintln!("Loaded {enabled} hook(s) from {}", hooks_dir.display());
        Some(Arc::new(
            HookRunner::new(loaded_hooks).with_db(Arc::clone(&db)),
        ))
    };

    let cancel = CancellationToken::new();

    if wa_rpc.has_handlers().await {
        let cancel_rpc = cancel.clone();
        tokio::spawn(async move {
            supervise_rpc(&wa_rpc, cancel_rpc).await;
        });
    }

    apply_ignore_rules(&db, &ignore_rules_of(cfg));
    let config_path = crate::context::client_config_path();

    let retention_days = cfg.sync.retention_days();
    apply_retention(&db, retention_days, true);

    let db_retention = Arc::clone(&db);
    let cancel_retention = cancel.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel_retention.cancelled() => break,
                _ = interval.tick() => apply_retention(&db_retention, retention_days, false),
            }
        }
    });

    let db_bg = Arc::clone(&db);
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(120));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel_bg.cancelled() => break,
                _ = interval.tick() => reapply_ignore_rules(&db_bg, &config_path),
            }
        }
    });

    let engine = SyncEngine::new(connectors, db, &store_path, hook_runner);
    engine.run_supervised_with_lock(cancel, lock).await
}

async fn supervise_rpc(server: &WhatsAppRpcServer, cancel: CancellationToken) {
    let mut failures = 0u32;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let started = Instant::now();
        match server.run(cancel.clone()).await {
            Ok(()) => break,
            Err(e) => {
                if cancel.is_cancelled() {
                    break;
                }
                if started.elapsed() > STABLE_THRESHOLD {
                    failures = 0;
                }
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    error!("WhatsApp RPC server failed {failures} times, giving up: {e}");
                    break;
                }
                let delay = backoff_delay(failures);
                error!(
                    attempt = failures,
                    "WhatsApp RPC server crashed: {e} — restarting in {delay:?}"
                );
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {},
                }
            }
        }
    }
}

fn backoff_delay(attempt: u32) -> Duration {
    Duration::from_secs(5u64.saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1).min(6))))
        .min(MAX_BACKOFF)
}

fn apply_retention(db: &Database, retention_days: u64, vacuum: bool) {
    if retention_days == 0 {
        return;
    }
    let cutoff = chrono::Utc::now().timestamp() - (retention_days as i64) * 86_400;
    let pruned = match db.prune_messages_before(cutoff) {
        Ok(pruned) => pruned,
        Err(e) => {
            warn!(error = %e, "message retention prune failed");
            void_core::status!("retention prune failed: {e}");
            return;
        }
    };
    let mut files_removed = 0usize;
    for path in &pruned.file_paths {
        match std::fs::remove_file(path) {
            Ok(()) => files_removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(path, error = %e, "failed to delete cached file past retention"),
        }
    }
    if pruned.messages_deleted == 0 {
        return;
    }
    void_core::status!(
        "retention: dropped {} message(s) older than {retention_days}d ({} conversation(s), {files_removed} file(s))",
        pruned.messages_deleted,
        pruned.conversations_deleted,
    );
    info!(
        messages = pruned.messages_deleted,
        conversations = pruned.conversations_deleted,
        files = files_removed,
        retention_days,
        "pruned messages past retention"
    );
    if !vacuum {
        return;
    }
    if let Err(e) = db.vacuum() {
        warn!(error = %e, "vacuum after retention prune failed");
    }
}

/// Per-connection `ignore_conversations` patterns of `cfg`.
fn ignore_rules_of(cfg: &void_core::config::VoidConfig) -> Vec<(String, Vec<String>)> {
    cfg.connections
        .iter()
        .map(|c| (c.id.clone(), c.ignore_conversations.clone()))
        .collect()
}

/// Periodic mute sync: re-reads `config.toml` so a `void mute` / unmute made
/// after the daemon started is kept, not reverted to the startup list (issue
/// #159). When the config cannot be read, the tick is skipped rather than
/// applying a stale list.
fn reapply_ignore_rules(db: &Database, config_path: &std::path::Path) {
    match void_core::config::VoidConfig::load(config_path) {
        Ok(cfg) => apply_ignore_rules(db, &ignore_rules_of(&cfg)),
        Err(e) => warn!(
            config = %config_path.display(),
            error = %e,
            "cannot reload config, skipping mute sync"
        ),
    }
}

fn apply_ignore_rules(db: &Database, rules: &[(String, Vec<String>)]) {
    for (connection_id, patterns) in rules {
        match db.sync_ignore_conversations(connection_id, patterns) {
            Ok((muted, unmuted)) if muted > 0 || unmuted > 0 => {
                if muted > 0 && unmuted > 0 {
                    void_core::status!(
                        "[{connection_id}] synced mute list: {muted} muted, {unmuted} unmuted"
                    );
                } else if muted > 0 {
                    void_core::status!(
                        "[{connection_id}] synced mute list: {muted} conversation(s) muted"
                    );
                } else {
                    void_core::status!(
                        "[{connection_id}] synced mute list: {unmuted} conversation(s) unmuted"
                    );
                }
                info!(
                    connection_id,
                    muted, unmuted, "synced conversation mute flags from config"
                );
            }
            Err(e) => {
                void_core::status!("[{connection_id}] failed to apply ignore patterns: {e}");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::models::{Conversation, ConversationKind};

    fn write_config(path: &std::path::Path, ignore: &[&str]) {
        let list = ignore
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            path,
            format!(
                "[[connections]]\nid = \"wa\"\ntype = \"whatsapp\"\nignore_conversations = [{list}]\n"
            ),
        )
        .unwrap();
    }

    fn is_muted(db: &Database) -> bool {
        db.get_conversation("wa_chat").unwrap().unwrap().is_muted
    }

    /// Regression (issue #159): the periodic mute sync must follow the config
    /// as it is now, not the list loaded when the daemon started, or it
    /// reverts every `void mute` / unmute made since.
    #[test]
    fn periodic_mute_sync_keeps_changes_made_after_startup() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let db = Database::open_in_memory().unwrap();
        db.upsert_conversation(&Conversation {
            id: "wa_chat".into(),
            connection_id: "wa".into(),
            connector: "whatsapp".into(),
            external_id: "chat@g.us".into(),
            name: Some("Chat".into()),
            kind: ConversationKind::Group,
            last_message_at: None,
            unread_count: 0,
            is_muted: false,
            metadata: None,
        })
        .unwrap();

        // Daemon starts with nothing muted.
        write_config(&config_path, &[]);
        reapply_ignore_rules(&db, &config_path);
        assert!(!is_muted(&db));

        // `void mute` after startup: config + store updated.
        write_config(&config_path, &["chat@g.us"]);
        db.sync_ignore_conversations("wa", &["chat@g.us".to_string()])
            .unwrap();
        reapply_ignore_rules(&db, &config_path);
        assert!(is_muted(&db), "tick must not unmute a later mute");

        // Unmute after startup.
        write_config(&config_path, &[]);
        db.sync_ignore_conversations("wa", &[]).unwrap();
        reapply_ignore_rules(&db, &config_path);
        assert!(!is_muted(&db), "tick must not re-mute a later unmute");

        // Unreadable config: the tick changes nothing.
        db.sync_ignore_conversations("wa", &["chat@g.us".to_string()])
            .unwrap();
        std::fs::write(&config_path, "not = [valid").unwrap();
        reapply_ignore_rules(&db, &config_path);
        assert!(is_muted(&db));
    }
}
