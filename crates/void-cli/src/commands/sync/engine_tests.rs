//! Daemon engine driven with mock connectors (no network): start-up checks,
//! `--connectors` filtering, and reacting to `config.toml` edits.

use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant, SystemTime};

use void_core::models::{ConnectorType, HealthStatus, MessageContent};

use super::*;

type Events = Arc<StdMutex<Vec<String>>>;

/// Records `start:<id>` / `stop:<id>` and blocks until cancelled.
struct MockConnector {
    id: String,
    events: Events,
}

#[async_trait::async_trait]
impl Connector for MockConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static("hackernews")
    }
    fn connection_id(&self) -> &str {
        &self.id
    }
    async fn authenticate(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn start_sync(
        &self,
        _db: Arc<Database>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("start:{}", self.id));
        cancel.cancelled().await;
        self.events
            .lock()
            .unwrap()
            .push(format!("stop:{}", self.id));
        Ok(())
    }
    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        Ok(HealthStatus::new(
            &self.id,
            self.connector_type(),
            true,
            "ok",
        ))
    }
    async fn send_message(&self, _to: &str, _content: MessageContent) -> anyhow::Result<String> {
        anyhow::bail!("not used")
    }
    async fn reply(
        &self,
        _message_id: &str,
        _content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        anyhow::bail!("not used")
    }
}

/// Connections whose id starts with `broken` cannot be built, those starting
/// with `late` fail their first health check; the check of those starting with
/// `slow` never ends.
struct MockFactory {
    events: Events,
}

impl ConnectorFactory for MockFactory {
    fn build<'a>(
        &'a self,
        connection: &'a ConnectionConfig,
        _cfg: &'a VoidConfig,
        _store: &'a Path,
    ) -> BuildFuture<'a> {
        Box::pin(async move {
            if connection.id.starts_with("slow") {
                self.events.lock().unwrap().push("checking".into());
                std::future::pending::<()>().await;
            }
            if connection.id.starts_with("broken") {
                return Built::Broken(format!("Connection '{}' is broken", connection.id));
            }
            let conn = Synced::Any(Arc::new(MockConnector {
                id: connection.id.clone(),
                events: Arc::clone(&self.events),
            }));
            if connection.id.starts_with("late") {
                return Built::Unhealthy(conn, format!("Connection '{}' is down", connection.id));
            }
            Built::Ready(conn)
        })
    }
}

fn config_text(ids: &[(&str, &str)], ignore: &str) -> String {
    ids.iter()
        .map(|(id, ty)| {
            format!("[[connections]]\nid = \"{id}\"\ntype = \"{ty}\"\nignore_conversations = [{ignore}]\n\n")
        })
        .collect()
}

fn write_config(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    // Distinct modification time even on file systems with coarse mtimes.
    static BUMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let bump = BUMP.fetch_add(1, Ordering::SeqCst);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(bump * 10))
        .unwrap();
}

struct Harness {
    _dir: tempfile::TempDir,
    config: PathBuf,
    events: Events,
    db: Arc<Database>,
    shutdown: CancellationToken,
    ready: Arc<AtomicBool>,
}

impl Harness {
    fn new(text: &str) -> (Self, DaemonParams) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        write_config(&config, text);
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let events: Events = Arc::default();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let shutdown = CancellationToken::new();
        let ready = Arc::new(AtomicBool::new(false));
        let ready_flag = Arc::clone(&ready);
        let params = DaemonParams {
            initial: VoidConfig::load(&config).unwrap(),
            watch: ConfigWatch::new(&config),
            store_path: store.clone(),
            connector_filter: None,
            allow_broken: false,
            db: Arc::clone(&db),
            lock: FileLock::acquire(&store.join("LOCK")).unwrap(),
            hook_runner: None,
            factory: Arc::new(MockFactory {
                events: Arc::clone(&events),
            }),
            shutdown: shutdown.clone(),
            on_ready: Box::new(move || ready_flag.store(true, Ordering::SeqCst)),
        };
        (
            Self {
                _dir: dir,
                config,
                events,
                db,
                shutdown,
                ready,
            },
            params,
        )
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    async fn wait_for(&self, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !self.events().iter().any(|e| e == what) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {:?}",
                self.events()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test]
async fn broken_connection_fails_start_unless_allowed() {
    let text = config_text(&[("hn", "hackernews"), ("broken-gh", "github")], "");
    let (h, params) = Harness::new(&text);
    let err = run_daemon(params).await.unwrap_err().to_string();
    assert!(err.contains("1 connector(s) failed health checks"), "{err}");
    assert!(!h.ready.load(Ordering::SeqCst), "no readiness on failure");
    assert!(h.events().is_empty());

    let (h, mut params) = Harness::new(&text);
    params.allow_broken = true;
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:hn").await;
    assert!(h.ready.load(Ordering::SeqCst));
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();
    assert!(h.events().contains(&"stop:hn".to_string()));
}

/// The health checks of a start take a while: a connection added meanwhile
/// counted as already seen, and was not synced until the next edit.
#[tokio::test]
async fn an_edit_made_during_the_start_applies() {
    let (h, params) = Harness::new(&config_text(&[("hn", "hackernews")], ""));
    let edited = config_text(&[("hn", "hackernews"), ("gh", "github")], "");
    write_config(&h.config, &edited);
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:gh").await;
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();
}

/// A check that fails while connectors restart (Wi-Fi flapping) does not take
/// the connection out of the sync until the next edit.
#[tokio::test]
async fn a_connection_down_at_a_restart_is_synced_later() {
    let (h, params) = Harness::new(&config_text(&[("hn", "hackernews")], ""));
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:hn").await;
    let ids = [("late", "hackernews"), ("broken-gh", "github")];
    write_config(&h.config, &config_text(&ids, ""));
    h.wait_for("start:late").await;
    let status =
        h.db.get_sync_state("broken-gh", void_core::sync::SUPERVISOR_STATUS_KEY);
    let status = status.unwrap().unwrap();
    assert!(status.starts_with("not started at"), "{status}");
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();
}

/// A config left without a usable connection does not hold back the snoozes of
/// the one it had.
#[tokio::test]
async fn snoozes_end_while_no_connection_is_usable() {
    use void_core::test_fixtures::{make_conversation, make_message};
    let (h, params) = Harness::new(&config_text(&[("hn", "hackernews")], ""));
    h.db.upsert_conversation(&make_conversation("c1", "hn", "c1"))
        .unwrap();
    let message = make_message("m1", "c1", "hn", "x", chrono::Utc::now().timestamp());
    h.db.upsert_message(&message).unwrap();
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:hn").await;
    // Due once the connection is gone.
    let now = chrono::Utc::now().timestamp();
    h.db.archive_until(&message, now, now + 5).unwrap();
    write_config(&h.config, &config_text(&[("broken-gh", "github")], ""));
    h.wait_for("stop:hn").await;

    let deadline = Instant::now() + Duration::from_secs(15);
    while h.db.get_message("m1").unwrap().unwrap().is_archived {
        assert!(Instant::now() < deadline, "the snooze did not end");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();
}

/// At start, it is an error without --allow-broken.
#[tokio::test]
async fn a_connection_down_at_start_needs_allow_broken() {
    let text = config_text(&[("hn", "hackernews"), ("late", "hackernews")], "");
    let (h, params) = Harness::new(&text);
    let err = run_daemon(params).await.unwrap_err().to_string();
    assert!(err.contains("1 connector(s) failed health checks"), "{err}");
    assert!(h.events().is_empty());

    let (h, mut params) = Harness::new(&text);
    params.allow_broken = true;
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:late").await;
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();

    // Also when it is the only one, such as at a boot without network.
    let (h, mut params) = Harness::new(&config_text(&[("late", "hackernews")], ""));
    params.allow_broken = true;
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:late").await;
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();

    // Nothing to sync at all is an error anyway.
    let (_h, mut params) = Harness::new(&config_text(&[("broken-gh", "github")], ""));
    params.allow_broken = true;
    let err = run_daemon(params).await.unwrap_err().to_string();
    assert!(err.contains("No connectors to sync"), "{err}");
}

#[tokio::test]
async fn connector_filter_selects_by_type() {
    let text = config_text(&[("hn", "hackernews"), ("gh", "github")], "");
    let (h, mut params) = Harness::new(&text);
    params.connector_filter = Some(vec!["github".into()]);
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:gh").await;
    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();
    assert!(
        !h.events().iter().any(|e| e == "start:hn"),
        "{:?}",
        h.events()
    );
}

#[tokio::test]
async fn no_connector_after_filter_is_an_error() {
    let text = config_text(&[("hn", "hackernews")], "");
    let (_h, mut params) = Harness::new(&text);
    params.connector_filter = Some(vec!["slack".into()]);
    let err = run_daemon(params).await.unwrap_err().to_string();
    assert!(err.contains("No connectors to sync"), "{err}");
}

/// SURF-16: a connection added to config.toml starts without a manual
/// restart; a mute-only edit applies in place without restarting anything.
#[tokio::test]
async fn config_edits_apply_while_running() {
    let (h, params) = Harness::new(&config_text(&[("hn", "hackernews")], ""));
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:hn").await;

    // Mute-only change: the conversation is muted, connectors keep running.
    h.db.upsert_conversation(&void_core::models::Conversation {
        id: "c1".into(),
        connection_id: "hn".into(),
        connector: "hackernews".into(),
        external_id: "feed".into(),
        name: Some("noise".into()),
        kind: void_core::models::ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: None,
    })
    .unwrap();
    write_config(
        &h.config,
        &config_text(&[("hn", "hackernews")], "\"noise\""),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !h.db.get_conversation("c1").unwrap().unwrap().is_muted {
        assert!(Instant::now() < deadline, "mute not applied");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.events(), ["start:hn"], "no restart for a mute change");

    // A new connection: connectors restart with it.
    write_config(
        &h.config,
        &config_text(&[("hn", "hackernews"), ("gh", "github")], "\"noise\""),
    );
    h.wait_for("start:gh").await;
    let events = h.events();
    assert!(events.contains(&"stop:hn".to_string()), "{events:?}");
    assert_eq!(events.iter().filter(|e| *e == "start:hn").count(), 2);

    // A broken edit keeps the running set.
    write_config(&h.config, "[[connections]\nbroken");
    tokio::time::sleep(super::super::reload::CONFIG_CHECK_INTERVAL * 2).await;
    assert!(!h.events().iter().any(|e| e == "stop:gh"));

    h.shutdown.cancel();
    daemon.await.unwrap().unwrap();
}

#[test]
fn selected_connections_match_type_substrings() {
    let cfg = VoidConfig::parse(&config_text(
        &[("hn", "hackernews"), ("gn", "googlenews"), ("gh", "github")],
        "",
    ))
    .unwrap();
    let ids = |f: Option<&[String]>| {
        selected_connections(&cfg, f)
            .into_iter()
            .map(|c| c.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(None), ["hn", "gn", "gh"]);
    assert_eq!(ids(Some(&["news".to_string()])), ["hn", "gn"]);
    assert!(ids(Some(&["slack".to_string()])).is_empty());
}

#[test]
fn fingerprint_ignores_mute_patterns_only() {
    let a = VoidConfig::parse(&config_text(&[("hn", "hackernews")], "")).unwrap();
    let b = VoidConfig::parse(&config_text(&[("hn", "hackernews")], "\"x\"")).unwrap();
    assert_eq!(sync_fingerprint(&a), sync_fingerprint(&b));
    let c = VoidConfig::parse(&format!(
        "{}[sync]\nhackernews_poll_interval_secs = 600\n",
        config_text(&[("hn", "hackernews")], "")
    ))
    .unwrap();
    assert_ne!(sync_fingerprint(&a), sync_fingerprint(&c));

    // Slack's own token rotation must not restart the connectors.
    let slack = |refresh: &str| {
        VoidConfig::parse(&format!(
            "[[connections]]\nid = \"s\"\ntype = \"slack\"\napp_token = \"xapp\"\nuser_token = \"xoxp\"\n{refresh}"
        ))
        .unwrap()
    };
    assert_eq!(
        sync_fingerprint(&slack("")),
        sync_fingerprint(&slack("config_refresh_token = \"xoxe-2\"\n"))
    );
    assert_ne!(
        sync_fingerprint(&slack("")),
        sync_fingerprint(&VoidConfig::parse("[[connections]]\nid = \"s\"\ntype = \"slack\"\napp_token = \"xapp\"\nuser_token = \"other\"\n").unwrap())
    );
}

/// TG-09 / WA-16: every running connection is served over the daemon's
/// RPC endpoint, so CLI writes go through the daemon's connection; a
/// connection that cannot be built is not served and the CLI sends directly.
#[tokio::test]
async fn running_connections_are_served_over_rpc() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = VoidConfig::parse(&config_text(
        &[("hn", "hackernews"), ("broken-hn", "hackernews")],
        "",
    ))
    .unwrap();
    let factory = MockFactory {
        events: Events::default(),
    };
    let db = Arc::new(Database::open_in_memory().unwrap());
    let gen = build_generation(&cfg, None, &factory, dir.path(), &db).await;
    let listening = gen.rpc.listening();
    let cancel = CancellationToken::new();
    let task = spawn_rpc(gen.rpc, cancel.clone())
        .await
        .expect("rpc served");
    listening.await;

    let served =
        void_whatsapp::rpc::send_message(dir.path(), "hn", "x", MessageContent::from_text("hi"))
            .await
            .unwrap_err();
    assert!(served.to_string().contains("not used"), "{served}");
    let skipped = void_whatsapp::rpc::send_message(
        dir.path(),
        "broken-hn",
        "x",
        MessageContent::from_text("hi"),
    )
    .await
    .unwrap_err();
    assert!(
        skipped.to_string().contains("connection registered for"),
        "{skipped}"
    );

    cancel.cancel();
    task.await.unwrap();
}

/// Files left by messages deleted in Slack go, after a day; files in use, and
/// anything outside the Slack folders, stay.
#[test]
fn orphan_slack_files_are_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path().join("files/slack-sl");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::create_dir_all(dir.path().join("files/other")).unwrap();
    let two_days_ago =
        std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60);
    let create = |name: &str, old: bool| {
        let file = std::fs::File::create(dir.path().join("files").join(name)).unwrap();
        if old {
            file.set_modified(two_days_ago).unwrap();
        }
    };
    create("slack-sl/used.png", true);
    create("slack-sl/orphan.png", true);
    create("slack-sl/recent.png", false);
    create("other/file.png", true);

    let db = Database::open(&dir.path().join("void.db")).unwrap();
    db.upsert_conversation(&void_core::models::Conversation {
        id: "c".into(),
        connection_id: "sl".into(),
        connector: "slack".into(),
        external_id: "C1".into(),
        name: None,
        kind: void_core::models::ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: None,
    })
    .unwrap();
    db.upsert_message(&void_core::models::Message {
        // The store was moved since the download: another folder, same name.
        metadata: Some(serde_json::json!({
            "files": [{ "local_path": "/old/store/files/slack-sl/used.png" }]
        })),
        ..void_core::models::Message::new("slack", "sl", "c", "m", "m")
    })
    .unwrap();

    assert_eq!(remove_orphan_files(&db, dir.path()).unwrap(), 1);
    let exists = |name: &str| dir.path().join("files").join(name).exists();
    assert!(exists("slack-sl/used.png") && exists("slack-sl/recent.png"));
    assert!(exists("other/file.png") && !exists("slack-sl/orphan.png"));
}

#[tokio::test]
async fn unreachable_ntfy_server_does_not_stop_the_daemon() {
    let cfg = VoidConfig::parse(
        "[[connections]]\nid = \"alerts\"\ntype = \"ntfy\"\nserver = \"http://127.0.0.1:1\"\ntopic = \"t\"\n",
    )
    .unwrap();
    let built = RealFactory
        .build(&cfg.connections[0], &cfg, Path::new("/nonexistent"))
        .await;
    assert!(matches!(built, Built::Ready(_)));
}

/// #185: connectors being rebuilt after a change of config.toml do not
/// delay a stop.
#[tokio::test]
async fn stop_while_connectors_are_rebuilt() {
    let (h, params) = Harness::new(&config_text(&[("hn", "hackernews")], ""));
    let daemon = tokio::spawn(run_daemon(params));
    h.wait_for("start:hn").await;
    write_config(&h.config, &config_text(&[("slow", "hackernews")], ""));
    h.wait_for("checking").await;
    h.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), daemon)
        .await
        .expect("the daemon stops")
        .unwrap()
        .unwrap();
}

#[test]
fn clear_refuses_to_lose_a_message_void_has_to_send() {
    use void_core::db::{HeldBy, NewScheduled};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    assert!(ensure_nothing_scheduled(&path).is_ok());
    let new = NewScheduled {
        id: "sch_1".into(),
        connection_id: "wa".into(),
        connector: "whatsapp".into(),
        conversation_id: None,
        target: "x".into(),
        reply_to: None,
        in_thread: false,
        reply_address: None,
        names: Vec::new(),
        content: void_core::scheduled::ScheduledContent::text_only("hello"),
        held_by: HeldBy::Void,
        service_id: None,
        unless_reply: false,
        send_at: 2_000,
    };
    db.insert_scheduled(&new, 1_000).unwrap();
    let error = ensure_nothing_scheduled(&path).unwrap_err().to_string();
    assert!(error.contains("would be lost"), "{error}");
    db.cancel_scheduled("sch_1", 1_001).unwrap();
    assert!(ensure_nothing_scheduled(&path).is_ok());
}
