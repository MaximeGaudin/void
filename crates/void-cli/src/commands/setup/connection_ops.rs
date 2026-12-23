//! Pure connection operations behind the setup menu (no prompts), so they can
//! be tested on a temporary store.

use std::path::{Path, PathBuf};

use void_core::config::VoidConfig;

use crate::connectors;
use crate::ui::say;

/// SQLite keeps side files next to a database; a session database (WhatsApp)
/// must move with them or the renamed copy loses its last writes.
const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Check that `id` can be used as a connection id.
///
/// Ids end up in file names (`whatsapp-{id}.db`, `{id}-token.json`) and in
/// every synced row id, so they are restricted to a safe character set and
/// must be unique across all connections, whatever their type: a Gmail and a
/// Calendar connection with the same id would share one token file.
/// `ignore_index` skips one connection (the one being renamed).
pub(crate) fn validate_connection_id(
    cfg: &VoidConfig,
    id: &str,
    ignore_index: Option<usize>,
) -> anyhow::Result<()> {
    check_id_syntax(id)?;
    let taken = cfg
        .connections
        .iter()
        .enumerate()
        .any(|(i, c)| Some(i) != ignore_index && c.id == id);
    if taken {
        anyhow::bail!("a connection named '{id}' already exists");
    }
    Ok(())
}

/// Syntax half of [`validate_connection_id`]: non-empty, at most 64
/// characters of `[A-Za-z0-9._@+-]`, and not starting with `.` (no hidden
/// files, no `..`).
pub(crate) fn check_id_syntax(id: &str) -> anyhow::Result<()> {
    if id.is_empty() {
        anyhow::bail!("connection name cannot be empty");
    }
    if id.len() > 64 {
        anyhow::bail!("connection name is longer than 64 characters");
    }
    if id.starts_with('.') {
        anyhow::bail!("connection name cannot start with '.'");
    }
    if let Some(bad) = id
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '+' | '-')))
    {
        anyhow::bail!(
            "connection name '{id}' contains '{bad}'; use letters, digits and . _ @ + - only"
        );
    }
    Ok(())
}

/// Problems with the ids of an existing (possibly hand-edited) config:
/// duplicates (whatever the connector type) and ids unsafe in file names.
pub(crate) fn connection_id_problems(cfg: &VoidConfig) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for conn in &cfg.connections {
        if let Err(e) = check_id_syntax(&conn.id) {
            problems.push(e.to_string());
        }
        if !seen.insert(conn.id.as_str()) {
            problems.push(format!(
                "connection id '{}' is used more than once; each connection needs its own id \
                 (they share token files and sync state otherwise)",
                conn.id
            ));
        }
    }
    problems
}

/// Session/token files of a connection, paired old -> new, including SQLite
/// side files. Destinations come from the plugin's own naming, never from a
/// string replace on the old file name.
fn session_file_moves(
    connector_type: &str,
    store_path: &Path,
    old_id: &str,
    new_id: &str,
) -> Vec<(PathBuf, PathBuf)> {
    let Some(plugin) = connectors::by_id(connector_type) else {
        return Vec::new();
    };
    let old_files = (plugin.session_files)(store_path, old_id);
    let new_files = (plugin.session_files)(store_path, new_id);
    let mut moves = Vec::new();
    for (old, new) in old_files.into_iter().zip(new_files) {
        for suffix in SQLITE_SIDECARS {
            let (o, n) = (with_suffix(&old, suffix), with_suffix(&new, suffix));
            if o.exists() {
                moves.push((o, n));
            }
        }
        if old.exists() {
            moves.push((old, new));
        }
    }
    moves
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Rename connection `index` to `new_id`: database rows, then session files,
/// then the in-memory config. The caller saves the config.
///
/// Nothing is changed unless every step can succeed: the id is validated, a
/// running daemon is refused (it holds the database and session files open),
/// existing destination files are refused, and a failed file move undoes the
/// earlier moves and the database rename.
pub(crate) fn rename_connection_in(
    cfg: &mut VoidConfig,
    store_path: &Path,
    index: usize,
    new_id: &str,
) -> anyhow::Result<()> {
    let conn = cfg
        .connections
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("no connection at index {index}"))?;
    let old_id = conn.id.clone();
    if old_id == new_id {
        return Ok(());
    }
    validate_connection_id(cfg, new_id, Some(index))?;
    if void_core::sync::is_daemon_running(store_path) {
        anyhow::bail!(
            "the sync daemon is running; stop it with `void sync --stop` before renaming a connection"
        );
    }

    if conn.connector_type.as_str() == void_calendar::CONNECTOR_ID {
        // A Calendar token still under the former shared `{id}-token.json`
        // name (maybe Gmail's, so it is copied, not moved) is copied to the
        // Calendar file first, so the rename carries it to the new id.
        void_calendar::connector::migrate_legacy_token(store_path, &old_id);
    }
    let moves = session_file_moves(conn.connector_type.as_str(), store_path, &old_id, new_id);
    if let Some((_, dest)) = moves.iter().find(|(_, dest)| dest.exists()) {
        anyhow::bail!(
            "{} already exists; refusing to overwrite another connection's files",
            dest.display()
        );
    }

    let db_path = store_path.join("void.db");
    let db = if db_path.exists() {
        let db = void_core::db::Database::open(&db_path)?;
        db.rename_connection(&old_id, new_id)?;
        say!("  Updated database references.");
        Some(db)
    } else {
        None
    };

    let mut done: Vec<&(PathBuf, PathBuf)> = Vec::new();
    for mv in &moves {
        if let Err(e) = std::fs::rename(&mv.0, &mv.1) {
            for (from, to) in done.iter().rev() {
                let _ = std::fs::rename(to, from);
            }
            if let Some(db) = &db {
                let _ = db.rename_connection(new_id, &old_id);
            }
            return Err(anyhow::anyhow!(
                "could not rename {} to {}: {e}; nothing was changed",
                mv.0.display(),
                mv.1.display()
            ));
        }
        say!("  Renamed {} → {}", mv.0.display(), mv.1.display());
        done.push(mv);
    }

    cfg.connections[index].id = new_id.to_string();
    Ok(())
}

/// Remove connection `index` from the config. With `delete_data`, also
/// delete its session/token files (with SQLite side files) and all its rows
/// in the message database, so a removed account leaves no live credential
/// or mailbox copy behind and a later connection with the same id starts
/// clean. Refused while the sync daemon runs, since it holds both open.
/// The caller saves the config.
pub(crate) fn remove_connection_in(
    cfg: &mut VoidConfig,
    store_path: &Path,
    index: usize,
    delete_data: bool,
) -> anyhow::Result<()> {
    let conn = cfg
        .connections
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("no connection at index {index}"))?;
    let held = held_messages(store_path, &conn.id);
    if held > 0 {
        say!("  Warning: {held} scheduled message(s) of this connection will not be sent.");
    }
    if delete_data {
        if void_core::sync::is_daemon_running(store_path) {
            anyhow::bail!(
                "the sync daemon is running; stop it with `void sync --stop` before deleting a connection's data"
            );
        }
        if let Some(plugin) = connectors::by_id(conn.connector_type.as_str()) {
            for file in (plugin.session_files)(store_path, &conn.id) {
                for path in SQLITE_SIDECARS
                    .iter()
                    .map(|sfx| with_suffix(&file, sfx))
                    .chain(std::iter::once(file.clone()))
                {
                    if path.exists() {
                        std::fs::remove_file(&path)?;
                        say!("  Deleted {}", path.display());
                    }
                }
            }
        }
        let db_path = store_path.join("void.db");
        if db_path.exists() {
            let db = void_core::db::Database::open(&db_path)?;
            let rows = db.clear_connection_data(&conn.id)?;
            say!("  Deleted {rows} synced row(s) from the database.");
        }
    }
    cfg.connections.remove(index);
    Ok(())
}

/// How many messages void has to send for a connection.
fn held_messages(store_path: &Path, connection_id: &str) -> usize {
    use void_core::db::{Database, HeldBy, ScheduledStatus};
    let db_path = store_path.join("void.db");
    if !db_path.exists() {
        return 0;
    }
    let rows = Database::open(&db_path).and_then(|db| db.list_scheduled(false));
    rows.unwrap_or_default()
        .iter()
        .filter(|r| r.connection_id == connection_id)
        .filter(|r| r.held_by == HeldBy::Void && r.status == ScheduledStatus::Waiting)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::config::{empty_settings, ConnectionConfig};
    use void_core::models::ConnectorType;

    pub(crate) fn conn(id: &str, ty: &'static str) -> ConnectionConfig {
        ConnectionConfig {
            id: id.to_string(),
            connector_type: ConnectorType::from_static(ty),
            ignore_conversations: vec![],
            settings: empty_settings(),
        }
    }

    fn cfg_with(conns: Vec<ConnectionConfig>) -> VoidConfig {
        VoidConfig {
            connections: conns,
            ..Default::default()
        }
    }

    #[test]
    fn id_syntax_rejects_paths_and_empty() {
        assert!(check_id_syntax("").is_err());
        assert!(check_id_syntax("../x").is_err());
        assert!(check_id_syntax("a/b").is_err());
        assert!(check_id_syntax(".hidden").is_err());
        assert!(check_id_syntax("has space").is_err());
        assert!(check_id_syntax("me@example.com").is_ok());
        assert!(check_id_syntax("work-2").is_ok());
    }

    #[test]
    fn duplicate_id_rejected_across_types() {
        let cfg = cfg_with(vec![
            conn("work", void_gmail::CONNECTOR_ID),
            conn("slack", void_slack::CONNECTOR_ID),
        ]);
        let err = validate_connection_id(&cfg, "work", None).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        // Renaming a connection to its own id is not a duplicate.
        assert!(validate_connection_id(&cfg, "work", Some(0)).is_ok());
    }

    #[test]
    fn id_problems_report_duplicates_and_bad_ids() {
        let cfg = cfg_with(vec![
            conn("work", void_gmail::CONNECTOR_ID),
            conn("work", void_calendar::CONNECTOR_ID),
            conn("../x", void_slack::CONNECTOR_ID),
        ]);
        let problems = connection_id_problems(&cfg);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("more than once")));
    }

    #[test]
    fn rename_whatsapp_default_name_moves_session_to_plugin_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        std::fs::write(store.join("whatsapp-whatsapp.db"), b"session").unwrap();
        std::fs::write(store.join("whatsapp-whatsapp.db-wal"), b"wal").unwrap();
        let mut cfg = cfg_with(vec![conn("whatsapp", void_whatsapp::CONNECTOR_ID)]);

        rename_connection_in(&mut cfg, store, 0, "perso").unwrap();

        assert_eq!(cfg.connections[0].id, "perso");
        assert_eq!(
            std::fs::read(store.join("whatsapp-perso.db")).unwrap(),
            b"session"
        );
        assert!(store.join("whatsapp-perso.db-wal").exists());
        assert!(!store.join("whatsapp-whatsapp.db").exists());
        assert!(!store.join("perso-perso.db").exists());
    }

    #[test]
    fn rename_telegram_and_withings_default_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        std::fs::write(store.join("telegram-telegram.json"), b"tg").unwrap();
        std::fs::write(store.join("withings-withings-token.json"), b"wt").unwrap();
        let mut cfg = cfg_with(vec![
            conn("telegram", void_telegram::CONNECTOR_ID),
            conn("withings", void_withings::CONNECTOR_ID),
        ]);

        rename_connection_in(&mut cfg, store, 0, "on").unwrap();
        rename_connection_in(&mut cfg, store, 1, "health").unwrap();

        assert!(store.join("telegram-on.json").exists());
        assert!(store.join("health-withings-token.json").exists());
    }

    // CMD-15: a Calendar connection renamed before its first use after the
    // token-file split keeps its token; the Gmail-named file stays put.
    #[test]
    fn rename_calendar_carries_token_from_former_shared_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let legacy = void_gmail::auth::token_cache_path(store, "work");
        void_gmail::auth::TokenCache {
            access_token: "ya29.shared".into(),
            refresh_token: Some("1//r".into()),
            expires_at: Some(4_000_000_000),
        }
        .save(&legacy)
        .unwrap();
        let mut cfg = cfg_with(vec![conn("work", void_calendar::CONNECTOR_ID)]);

        rename_connection_in(&mut cfg, store, 0, "agenda").unwrap();

        let moved = void_calendar::connector::calendar_token_path(store, "agenda");
        assert!(moved.ends_with("agenda-calendar-token.json"));
        let token = void_gmail::auth::TokenCache::load(&moved).unwrap();
        assert_eq!(token.access_token, "ya29.shared");
        assert!(legacy.exists(), "the Gmail-named file is not touched");
        assert!(!void_calendar::connector::calendar_token_path(store, "work").exists());

        // A Calendar file already split is moved as is.
        rename_connection_in(&mut cfg, store, 0, "cal").unwrap();
        assert!(store.join("cal-calendar-token.json").exists());
        assert!(!moved.exists());
    }

    #[test]
    fn rename_onto_existing_id_fails_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        std::fs::write(store.join("gmail-token.json"), b"first").unwrap();
        std::fs::write(store.join("gmail2-token.json"), b"second").unwrap();
        let mut cfg = cfg_with(vec![
            conn("gmail", void_gmail::CONNECTOR_ID),
            conn("gmail2", void_gmail::CONNECTOR_ID),
        ]);

        assert!(rename_connection_in(&mut cfg, store, 1, "gmail").is_err());

        assert_eq!(cfg.connections[1].id, "gmail2");
        assert_eq!(
            std::fs::read(store.join("gmail-token.json")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(store.join("gmail2-token.json")).unwrap(),
            b"second"
        );
    }

    #[test]
    fn rename_refuses_to_overwrite_orphan_destination_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        std::fs::write(store.join("a-token.json"), b"a").unwrap();
        std::fs::write(store.join("b-token.json"), b"orphan").unwrap();
        let mut cfg = cfg_with(vec![conn("a", void_gmail::CONNECTOR_ID)]);

        assert!(rename_connection_in(&mut cfg, store, 0, "b").is_err());
        assert_eq!(cfg.connections[0].id, "a");
        assert_eq!(std::fs::read(store.join("a-token.json")).unwrap(), b"a");
    }

    #[test]
    fn rename_rejects_path_like_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg_with(vec![conn("a", void_gmail::CONNECTOR_ID)]);
        assert!(rename_connection_in(&mut cfg, dir.path(), 0, "../evil").is_err());
        assert_eq!(cfg.connections[0].id, "a");
    }

    #[test]
    fn remove_with_data_deletes_token_and_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        std::fs::write(store.join("work-token.json"), b"refresh").unwrap();
        std::fs::write(store.join("other-token.json"), b"keep").unwrap();
        let db = void_core::db::Database::open(&store.join("void.db")).unwrap();
        db.set_sync_state("work", "history_id", "1").unwrap();
        db.set_sync_state("other", "history_id", "2").unwrap();
        use void_core::test_fixtures::{make_conversation, make_message};
        db.upsert_conversation(&make_conversation("work-c1", "work", "c1"))
            .unwrap();
        db.upsert_message(&make_message("work-m1", "work-c1", "work", "hi", 1))
            .unwrap();
        drop(db);
        let mut cfg = cfg_with(vec![
            conn("work", void_gmail::CONNECTOR_ID),
            conn("other", void_gmail::CONNECTOR_ID),
        ]);

        remove_connection_in(&mut cfg, store, 0, true).unwrap();

        assert_eq!(cfg.connections.len(), 1);
        assert_eq!(cfg.connections[0].id, "other");
        assert!(!store.join("work-token.json").exists());
        assert!(store.join("other-token.json").exists());
        let db = void_core::db::Database::open(&store.join("void.db")).unwrap();
        assert_eq!(db.get_sync_state("work", "history_id").unwrap(), None);
        assert!(db.get_message("work-m1").unwrap().is_none());
        assert_eq!(
            db.get_sync_state("other", "history_id").unwrap().as_deref(),
            Some("2")
        );
    }

    #[test]
    fn remove_without_data_keeps_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("work-token.json"), b"refresh").unwrap();
        let mut cfg = cfg_with(vec![conn("work", void_gmail::CONNECTOR_ID)]);

        remove_connection_in(&mut cfg, dir.path(), 0, false).unwrap();

        assert!(cfg.connections.is_empty());
        assert!(dir.path().join("work-token.json").exists());
    }

    #[test]
    fn rename_updates_database_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        let db = void_core::db::Database::open(&store.join("void.db")).unwrap();
        db.set_sync_state("old", "cursor", "42").unwrap();
        drop(db);
        let mut cfg = cfg_with(vec![conn("old", void_slack::CONNECTOR_ID)]);

        rename_connection_in(&mut cfg, store, 0, "new").unwrap();

        let db = void_core::db::Database::open(&store.join("void.db")).unwrap();
        assert_eq!(
            db.get_sync_state("new", "cursor").unwrap().as_deref(),
            Some("42")
        );
        assert_eq!(db.get_sync_state("old", "cursor").unwrap(), None);
    }
}
