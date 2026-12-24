//! The sync daemon body: build connectors from `config.toml`, keep them
//! running, and follow the file while running.
//!
//! [`run`] does the one-off start-up work (lock, `--clear`,
//! `--clear-connector`, hooks) and hands over to [`run_daemon`], which does
//! not depend on the process-global context nor on real connectors, so tests
//! drive it with a [`ConnectorFactory`] of mock connectors.
//!
//! A change to `config.toml` is applied without a restart: mute patterns at
//! once, retention at the next prune, and a change to the connections or to
//! `[sync]` restarts the connectors in-process (the store lock stays held).

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::config::{ConnectionConfig, VoidConfig};
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::hooks::HookRunner;
use void_core::models::HealthStatus;
use void_core::sync::{supervise, Backoff, FileLock, RunningTask, ShutdownHandler, SyncEngine};
use void_whatsapp::connector::WhatsAppConnector;
use void_whatsapp::rpc::Server as WhatsAppRpcServer;

use crate::commands::connector_factory;
use crate::connectors;
use crate::output::{resolve_connector_filter, resolve_connector_list};

use super::reload::{apply_mute_rules, ConfigWatch};
use super::SyncArgs;

/// How long shutdown waits for killed hook agents to be logged.
const HOOK_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

pub async fn run(args: &SyncArgs) -> anyhow::Result<()> {
    // Read again, after the watch took note of the file: starting can take a
    // while, and an edit made meanwhile must not be missed.
    let config_path = crate::context::client_config_path();
    let watch = ConfigWatch::new(&config_path);
    let cfg = &VoidConfig::load(&config_path)?;

    if cfg.connections.is_empty() {
        anyhow::bail!("No connections configured. Add connections to your config.toml first.");
    }

    connectors::validate_all_connections(cfg)?;
    connectors::log_config_diagnostics(&config_path);

    let connector_filter = resolve_connector_list(args.connectors.as_deref())?;

    let store_path = crate::context::store_path();
    super::daemon::create_private_dir(&store_path)?;

    let lock_path = store_path.join(void_core::sync::LOCK_FILE);
    if args.restart && super::daemon::stop_for_restart(args, &store_path)? {
        return Ok(());
    }

    // Claim single-instance ownership before touching anything the running
    // daemon owns: the database (--clear) and, above all, the WhatsApp RPC
    // endpoint. A second `void sync` used to unlink the live daemon's socket
    // on its way to failing this very check, leaving the daemon listening on
    // an unlinked inode and `void send --via whatsapp` broken until restart.
    let lock = FileLock::acquire(&lock_path)?;

    if args.clear {
        let db_path = store_path.join("void.db");
        if db_path.exists() {
            ensure_nothing_scheduled(&db_path)?;
            std::fs::remove_file(&db_path)?;
            eprintln!("Database cleared: {}", db_path.display());
            info!(path = %db_path.display(), "database cleared");
        }
    }

    let db = Arc::new(crate::context::open_db_writable()?);

    // This daemon holds the lock: runs still "in progress" are leftovers.
    match db.interrupt_stale_hook_runs(super::daemon::is_void_process) {
        Ok(0) => {}
        Ok(runs) => info!(runs, "marked unfinished hook runs as interrupted"),
        Err(e) => warn!(error = %e, "could not mark unfinished hook runs"),
    }

    if let Some(ref connector_type) = args.clear_connector {
        clear_connector(&db, cfg, &store_path, connector_type)?;
    }

    // Always attach a runner: it follows the hooks directory, so hooks
    // created, edited or disabled later apply without a restart.
    let hooks_dir = crate::context::hooks_dir();
    let runner = HookRunner::from_dir(&hooks_dir)
        .with_db(Arc::clone(&db))
        .with_executor(Arc::new(crate::service::container::agent_executor()));
    let enabled = runner.hooks().iter().filter(|h| h.enabled).count();
    eprintln!("Loaded {enabled} hook(s) from {}", hooks_dir.display());
    let hooks = runner.hooks();
    tokio::spawn(async move {
        let is_alive = super::daemon::is_void_process;
        void_core::hooks::remove_leftover_containers(&hooks, is_alive).await
    });

    run_daemon(DaemonParams {
        initial: cfg.clone(),
        watch,
        store_path,
        connector_filter,
        allow_broken: args.allow_broken,
        db,
        lock,
        hook_runner: Some(Arc::new(runner)),
        factory: Arc::new(RealFactory),
        shutdown: CancellationToken::new(),
        on_ready: Box::new(super::daemon::signal_ready),
    })
    .await
}

/// The messages void keeps are only in the store: with it gone, they would
/// never leave, and nobody would know. A store that cannot be read may be
/// cleared, that is what `--clear` is for.
fn ensure_nothing_scheduled(db_path: &Path) -> anyhow::Result<()> {
    let rows = Database::open(db_path).and_then(|db| db.list_scheduled(false));
    let waiting = rows
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.held_by == void_core::db::HeldBy::Void && !row.status.is_problem());
    let waiting = waiting.count();
    anyhow::ensure!(
        waiting == 0,
        "{waiting} scheduled message(s) would be lost and never leave. Send or cancel them first: \
         see `void scheduled list`"
    );
    Ok(())
}

fn clear_connector(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    connector_type: &str,
) -> anyhow::Result<()> {
    let ct = resolve_connector_filter(Some(connector_type))?.ok_or_else(|| {
        anyhow::anyhow!("internal error: connector type missing after successful parse")
    })?;
    let of_type = |c: &&ConnectionConfig| c.connector_type.as_str() == ct;
    let ids: Vec<&str> = cfg
        .connections
        .iter()
        .filter(of_type)
        .map(|c| c.id.as_str())
        .collect();
    let (msgs, convs, evts, sync_st) = db.clear_connector_data(&ct, &ids)?;
    eprintln!(
        "Cleared {ct} data: {msgs} messages, {convs} conversations, {evts} events, {sync_st} sync states"
    );
    info!(
        connector = %ct, msgs, convs, evts, sync_st,
        "connector data cleared"
    );

    for connection in cfg.connections.iter().filter(of_type) {
        if let Some(plugin) = connectors::by_id(&ct) {
            for session_file in (plugin.session_files)(store_path, &connection.id) {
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
    Ok(())
}

/// A connector to sync, and to serve over the daemon's RPC endpoint for
/// `void send`.
pub(super) enum Synced {
    Any(Arc<dyn Connector>),
    WhatsApp(Arc<WhatsAppConnector>),
}

/// One connection after it was built and health-checked.
pub(super) enum Built {
    Ready(Synced),
    /// Built, but its health check failed; the message says why. The network
    /// may be down: it can be checked again.
    Unhealthy(Synced, String),
    /// Not usable; the message says why.
    Broken(String),
}

pub(super) type BuildFuture<'a> = Pin<Box<dyn Future<Output = Built> + Send + 'a>>;

/// Builds and health-checks the connector of a connection.
pub(super) trait ConnectorFactory: Send + Sync {
    fn build<'a>(
        &'a self,
        connection: &'a ConnectionConfig,
        cfg: &'a VoidConfig,
        store: &'a Path,
    ) -> BuildFuture<'a>;
}

struct RealFactory;

impl ConnectorFactory for RealFactory {
    fn build<'a>(
        &'a self,
        connection: &'a ConnectionConfig,
        cfg: &'a VoidConfig,
        store: &'a Path,
    ) -> BuildFuture<'a> {
        Box::pin(async move {
            let checked = |conn: Synced, health: anyhow::Result<HealthStatus>| {
                let why = match health {
                    Ok(status) if status.ok => return Built::Ready(conn),
                    Ok(status) => status.message,
                    Err(e) => e.to_string(),
                };
                let why = format!(
                    "Connection '{}' ({}) is broken: {why}. Run `void setup` to fix.",
                    connection.id, connection.connector_type
                );
                Built::Unhealthy(conn, why)
            };
            let plugin = connectors::by_id(connection.connector_type.as_str());
            if connection.connector_type.as_str() == void_whatsapp::CONNECTOR_ID {
                let wa = connector_factory::build_whatsapp_connector(connection, store);
                let health = wa.health_check().await;
                return checked(Synced::WhatsApp(wa), health);
            }
            let Some(plugin) = plugin else {
                return Built::Broken(format!(
                    "Connection '{}': unknown connector type {}",
                    connection.id, connection.connector_type
                ));
            };
            match (plugin.build)(connection, store, &cfg.sync) {
                // Send only: it syncs nothing, so an unreachable
                // notification server must not keep the inbox from syncing.
                Ok(conn) if plugin.id == void_ntfy::CONNECTOR_ID => Built::Ready(Synced::Any(conn)),
                Ok(conn) => {
                    let health = conn.health_check().await;
                    checked(Synced::Any(conn), health)
                }
                Err(e) => Built::Broken(format!(
                    "Connection '{}' ({}) failed to build: {e}",
                    connection.id, connection.connector_type
                )),
            }
        })
    }
}

/// Connections of `cfg` selected by `--connectors` (substring of the type).
pub(super) fn selected_connections<'c>(
    cfg: &'c VoidConfig,
    filter: Option<&[String]>,
) -> Vec<&'c ConnectionConfig> {
    cfg.connections
        .iter()
        .filter(|c| {
            filter.is_none_or(|f| {
                let type_str = c.connector_type.to_string();
                f.iter().any(|x| type_str.contains(x.as_str()))
            })
        })
        .collect()
}

/// Settings the running connectors write back to `config.toml` themselves
/// (Slack rotates its configuration refresh token on every start and reads
/// the current value from the file when it needs it). A change to them must
/// not restart the connectors, or each start would trigger the next.
const SELF_MANAGED_SETTINGS: &[&str] = &["config_refresh_token"];

/// What decides which connectors run and how: the connections (without
/// their mute patterns, which apply in place, and the settings connectors
/// manage themselves) and `[sync]`. The connectors are restarted when this
/// changes.
pub(super) fn sync_fingerprint(cfg: &VoidConfig) -> serde_json::Value {
    let connections: Vec<_> = cfg
        .connections
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.ignore_conversations.clear();
            for key in SELF_MANAGED_SETTINGS {
                c.settings.remove(*key);
            }
            c
        })
        .collect();
    serde_json::json!({ "connections": connections, "sync": cfg.sync })
}

/// Connectors of one configuration, ready to sync.
struct Generation {
    connectors: Vec<Arc<dyn Connector>>,
    /// Those of `connectors` that failed their health check: checked again
    /// until it passes, then synced.
    unhealthy: HashSet<String>,
    /// Why each unhealthy or missing connector is.
    problems: Vec<String>,
    rpc: WhatsAppRpcServer,
}

async fn build_generation(
    cfg: &VoidConfig,
    filter: Option<&[String]>,
    factory: &dyn ConnectorFactory,
    store_path: &Path,
    db: &Arc<Database>,
) -> Generation {
    let max_late = crate::service::scheduled::max_late(cfg);
    let rpc = WhatsAppRpcServer::new(store_path).with_scheduled(Arc::clone(db), max_late);
    let mut connectors: Vec<Arc<dyn Connector>> = Vec::new();
    let mut unhealthy = HashSet::new();
    let mut problems = Vec::new();
    for connection in selected_connections(cfg, filter) {
        let conn = match factory.build(connection, cfg, store_path).await {
            Built::Ready(conn) => conn,
            Built::Unhealthy(conn, why) => {
                unhealthy.insert(connection.id.clone());
                problems.push(why);
                conn
            }
            Built::Broken(why) => {
                let status = format!("not started at {}: {why}", chrono::Utc::now().to_rfc3339());
                let key = void_core::sync::SUPERVISOR_STATUS_KEY;
                if let Err(e) = db.set_sync_state(&connection.id, key, &status) {
                    warn!(connection_id = %connection.id, error = %e, "cannot record connector status");
                }
                problems.push(why);
                continue;
            }
        };
        match conn {
            // Every running connection is served over RPC, so CLI writes
            // (send, reply, forward) go through the daemon's single
            // connection. One that could not be built stays usable directly
            // by `void send`.
            Synced::Any(conn) => {
                rpc.register_connector(&connection.id, Arc::clone(&conn))
                    .await;
                connectors.push(conn);
            }
            Synced::WhatsApp(wa) => {
                rpc.register(&connection.id, Arc::clone(&wa)).await;
                connectors.push(wa);
            }
        }
    }
    Generation {
        connectors,
        unhealthy,
        problems,
        rpc,
    }
}

pub(super) struct DaemonParams {
    pub initial: VoidConfig,
    /// On the file `initial` was read from, started before.
    pub watch: ConfigWatch,
    pub store_path: PathBuf,
    pub connector_filter: Option<Vec<String>>,
    pub allow_broken: bool,
    pub db: Arc<Database>,
    pub lock: FileLock,
    pub hook_runner: Option<Arc<HookRunner>>,
    pub factory: Arc<dyn ConnectorFactory>,
    /// Stops the daemon: cancelled on SIGINT/SIGTERM, or by tests.
    pub shutdown: CancellationToken,
    /// Called once the first set of connectors is about to start.
    pub on_ready: Box<dyn FnOnce() + Send>,
}

/// State shared with the config watcher.
struct Live {
    /// Latest good configuration.
    current: Mutex<VoidConfig>,
    /// Set when the running connectors no longer match `current`.
    restart: AtomicBool,
    /// Cancels the running connectors.
    generation: Mutex<CancellationToken>,
}

pub(super) async fn run_daemon(p: DaemonParams) -> anyhow::Result<()> {
    let DaemonParams {
        initial,
        watch,
        store_path,
        connector_filter,
        allow_broken,
        db,
        lock,
        hook_runner,
        factory,
        shutdown,
        on_ready,
    } = p;
    let filter = connector_filter.as_deref();

    // First start: any problem is fatal, so `void sync start --daemon` reports it.
    let first = build_generation(&initial, filter, factory.as_ref(), &store_path, &db).await;
    if !first.problems.is_empty() {
        for msg in &first.problems {
            eprintln!("[error] {msg}");
        }
        if !allow_broken {
            anyhow::bail!(
                "{} connector(s) failed health checks. Fix them with `void setup`, or pass --allow-broken to start without them.",
                first.problems.len()
            );
        }
        eprintln!(
            "[warn] --allow-broken: starting without {} broken connector(s), checked again from time to time",
            first.problems.len()
        );
    }
    if first.connectors.is_empty() {
        anyhow::bail!("No connectors to sync (check your config and --connectors filter).");
    }

    // Mute patterns are applied when a conversation is stored and whenever
    // config.toml changes; no periodic re-scan that could undo `void mute`.
    apply_mute_rules(&db, &initial);
    apply_retention(&db, &store_path, &initial, true);

    // From here to the end, also while connectors are rebuilt after a change
    // of config.toml. Before, a signal ends the process at once.
    let _signals = ShutdownHandler::install(shutdown.clone());

    if let Some(runner) = &hook_runner {
        db.set_hook_runner(Arc::clone(runner));
        runner.start_schedules(shutdown.clone());
    }

    let live = Arc::new(Live {
        current: Mutex::new(initial.clone()),
        restart: AtomicBool::new(false),
        generation: Mutex::new(shutdown.child_token()),
    });
    spawn_config_watch(watch, Arc::clone(&live), Arc::clone(&db), &shutdown);
    spawn_retention(
        Arc::clone(&live),
        Arc::clone(&db),
        store_path.clone(),
        shutdown.clone(),
    );
    spawn_log_limit(shutdown.clone());

    on_ready();

    let mut running_cfg = initial;
    let mut generation = Some(first);
    loop {
        let gen = match generation.take() {
            Some(gen) => gen,
            None => {
                // The health checks wait for the network.
                let build =
                    build_generation(&running_cfg, filter, factory.as_ref(), &store_path, &db);
                let Some(gen) = shutdown.run_until_cancelled(build).await else {
                    break;
                };
                for msg in &gen.problems {
                    eprintln!("[error] {msg}");
                }
                gen
            }
        };
        let gen_cancel = live
            .generation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        eprintln!(
            "Starting sync for {} connector(s)... (Ctrl+C to stop)",
            gen.connectors.len()
        );
        let rpc_task = spawn_rpc(gen.rpc, gen_cancel.clone()).await;

        if gen.connectors.is_empty() {
            // Nothing usable in this configuration: wait for the next edit.
            warn!("no usable connector in config.toml, waiting for a change");
        }
        let ids = running_cfg.connections.iter().map(|c| c.id.clone());
        let max_late = running_cfg
            .sync
            .scheduled_max_late_minutes()
            .saturating_mul(60);
        let engine = SyncEngine::new(gen.connectors, Arc::clone(&db), &store_path)
            .with_configured(ids.collect())
            .with_unhealthy(gen.unhealthy)
            .with_scheduled_max_late(std::time::Duration::from_secs(max_late));
        engine.run_supervised(gen_cancel.clone(), &lock).await;
        gen_cancel.cancel();
        if let Some(task) = rpc_task {
            let _ = task.await;
        }

        // Stopped by a signal or by `shutdown`, not by a config change.
        if shutdown.is_cancelled() || !live.restart.swap(false, Ordering::SeqCst) {
            break;
        }
        // The token first: a change made before `current` is read is in it,
        // and one made after cancels the token that is about to be used.
        *live.generation.lock().unwrap_or_else(|e| e.into_inner()) = shutdown.child_token();
        running_cfg = live
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        void_core::status!("config.toml changed: restarting connectors");
        info!("connections or [sync] changed, restarting connectors");
    }

    shutdown.cancel();
    // Kill running hook agents and wait for their log rows, so a stopped
    // daemon leaves no orphan agent behind.
    if let Some(runner) = &hook_runner {
        let _running = RunningTask::new("hooks");
        if !runner.shutdown(HOOK_SHUTDOWN_GRACE).await {
            warn!("hook tasks still running after {HOOK_SHUTDOWN_GRACE:?}, exiting anyway");
        }
    }
    drop(lock);
    Ok(())
}

/// Serve CLI writes (every running connection; WhatsApp media too) over
/// RPC while this generation runs.
async fn spawn_rpc(
    rpc: WhatsAppRpcServer,
    cancel: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    if !rpc.has_handlers().await {
        return None;
    }
    let rpc = Arc::new(rpc);
    Some(tokio::spawn(async move {
        let task = {
            let cancel = cancel.clone();
            move || {
                let server = Arc::clone(&rpc);
                let cancel = cancel.clone();
                async move { server.run(cancel).await }
            }
        };
        supervise("whatsapp-rpc", cancel, Backoff::default(), task, |_| {}).await;
    }))
}

fn spawn_config_watch(
    watch: ConfigWatch,
    live: Arc<Live>,
    db: Arc<Database>,
    shutdown: &CancellationToken,
) {
    tokio::spawn(watch.run(shutdown.clone(), move |new_cfg| {
        apply_mute_rules(&db, &new_cfg);
        let mut current = live.current.lock().unwrap_or_else(|e| e.into_inner());
        let restart = sync_fingerprint(&new_cfg) != sync_fingerprint(&current);
        *current = new_cfg;
        drop(current);
        if restart {
            live.restart.store(true, Ordering::SeqCst);
            live.generation
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel();
        }
    }));
}

/// Prune past `retention_days` once a day, with the value currently in
/// `config.toml`.
fn spawn_retention(
    live: Arc<Live>,
    db: Arc<Database>,
    store_path: PathBuf,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let cfg = live
                        .current
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    apply_retention(&db, &store_path, &cfg, false);
                }
            }
        }
    });
}

/// Check the size of the log every hour.
fn spawn_log_limit(cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
        while cancel.run_until_cancelled(interval.tick()).await.is_some() {
            super::log_limit::rotate_stderr();
        }
    });
}

/// Past calendar events are kept this long: they are not messages, so
/// `retention_days` does not apply to them.
const EVENT_RETENTION_DAYS: i64 = 365;

/// Delete what is past retention or no longer used, then give the space back.
/// `vacuum` rewrites the database file, at start only.
fn apply_retention(db: &Database, store_path: &Path, cfg: &VoidConfig, vacuum: bool) {
    let retention_days = cfg.sync.retention_days();
    if let Some((outputs, runs)) = cfg.hooks.log_retention(retention_days) {
        let now = chrono::Utc::now().timestamp();
        let before = |days: u64| now.saturating_sub_unsigned(days.saturating_mul(86_400));
        if let Err(e) = db.prune_hook_logs(before(outputs), before(runs)) {
            warn!(error = %e, "could not clean up the hook log");
        }
    }
    prune_messages(db, retention_days, vacuum);
    match remove_orphan_files(db, store_path) {
        Ok(0) => {}
        Ok(files) => info!(files, "deleted downloaded files no message uses any more"),
        Err(e) => warn!(error = %e, "could not clean up downloaded files"),
    }
    let events_cutoff = chrono::Utc::now().timestamp() - EVENT_RETENTION_DAYS * 86_400;
    if let Err(e) = db.prune_events_before(events_cutoff) {
        warn!(error = %e, "could not delete old calendar events");
    }
    if let Err(e) = db.prune_changes(chrono::Utc::now().timestamp()) {
        warn!(error = %e, "could not delete old changes");
    }
    if let Err(e) = db.prune_avatars() {
        warn!(error = %e, "could not delete unused avatars");
    }
    if let Err(e) = db.checkpoint() {
        warn!(error = %e, "could not checkpoint the database");
    }
}

/// A file younger than this may belong to a message about to be stored.
const ORPHAN_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Delete the Slack files (`files/slack-<connection>/`) no stored message
/// refers to: its message was deleted or edited in Slack, or the download was
/// interrupted. Files are compared by name, so that a store that was moved
/// keeps them.
fn remove_orphan_files(db: &Database, store_path: &Path) -> anyhow::Result<usize> {
    let used: std::collections::HashSet<std::ffi::OsString> = db
        .referenced_files()?
        .iter()
        .filter_map(|p| Path::new(p).file_name().map(ToOwned::to_owned))
        .collect();
    let mut removed = 0;
    let Ok(dirs) = std::fs::read_dir(store_path.join("files")) else {
        return Ok(0);
    };
    for dir in dirs.flatten() {
        if !dir.file_name().to_string_lossy().starts_with("slack-") {
            continue;
        }
        for file in std::fs::read_dir(dir.path())?.flatten() {
            let meta = file.metadata()?;
            let old = meta
                .modified()?
                .elapsed()
                .is_ok_and(|age| age > ORPHAN_MIN_AGE);
            if meta.is_file() && old && !used.contains(&file.file_name()) {
                std::fs::remove_file(file.path())?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

fn prune_messages(db: &Database, retention_days: u64, vacuum: bool) {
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

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
