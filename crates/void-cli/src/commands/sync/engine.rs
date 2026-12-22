use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::hooks::HookRunner;
use void_core::sync::{supervise, Backoff, SyncEngine};
use void_whatsapp::rpc::Server as WhatsAppRpcServer;

use crate::commands::connector_factory;
use crate::connectors;
use crate::output::{resolve_connector_filter, resolve_connector_list};

use super::SyncArgs;

pub async fn run(args: &SyncArgs) -> anyhow::Result<()> {
    let cfg = crate::context::config();

    if cfg.connections.is_empty() {
        anyhow::bail!("No connections configured. Add connections to your config.toml first.");
    }

    connectors::validate_all_connections(cfg)?;

    let connector_filter = resolve_connector_list(args.connectors.as_deref())?;

    let store_path = crate::context::store_path();
    std::fs::create_dir_all(&store_path)?;

    let lock_path = store_path.join(void_core::sync::LOCK_FILE);
    if args.restart && void_core::sync::daemon_running(&store_path) {
        super::daemon::stop_for_restart();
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
            match wa.health_check().await {
                // Only a connection the daemon syncs is served over RPC; a
                // skipped one stays usable directly by `void send`.
                Ok(status) if status.ok => {
                    wa_rpc.register(&connection.id, Arc::clone(&wa)).await;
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

    // Always attach a runner: it follows the hooks directory, so hooks
    // created, edited or disabled later apply without a restart.
    let hooks_dir = crate::context::hooks_dir();
    let runner = HookRunner::from_dir(&hooks_dir).with_db(Arc::clone(&db));
    let enabled = runner.hooks().iter().filter(|h| h.enabled).count();
    eprintln!("Loaded {enabled} hook(s) from {}", hooks_dir.display());
    let hook_runner = Some(Arc::new(runner));

    let cancel = CancellationToken::new();

    if wa_rpc.has_handlers().await {
        let cancel_rpc = cancel.clone();
        let wa_rpc = Arc::new(wa_rpc);
        tokio::spawn(async move {
            let task = {
                let cancel = cancel_rpc.clone();
                move || {
                    let server = Arc::clone(&wa_rpc);
                    let cancel = cancel.clone();
                    async move { server.run(cancel).await }
                }
            };
            supervise("whatsapp-rpc", cancel_rpc, Backoff::default(), task, |_| {}).await;
        });
    }

    // Mute patterns are applied when a conversation is stored and whenever
    // config.toml changes; no periodic re-scan that could undo `void mute`.
    super::reload::apply_mute_rules(&db, cfg);
    {
        let db = Arc::clone(&db);
        let watch = super::reload::ConfigWatch::new(&crate::context::client_config_path());
        tokio::spawn(watch.run(cancel.clone(), move |new_cfg| {
            super::reload::apply_mute_rules(&db, &new_cfg);
        }));
    }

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

    super::daemon::signal_ready();
    let engine = SyncEngine::new(connectors, db, &store_path, hook_runner);
    engine.run_supervised_with_lock(cancel, lock).await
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
