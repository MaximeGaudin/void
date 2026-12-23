use void_core::config::VoidConfig;

use crate::service::health::waiting_changes;

/// Output sync daemon status and per-connector sync info as JSON to stdout,
/// in the standard envelope (`{"data": {"daemon", "connections", ...}}`).
pub fn show_status() -> anyhow::Result<()> {
    let cfg = crate::context::config();

    if crate::context::is_remote() {
        return show_remote_status(cfg);
    }

    show_local_status(cfg)
}

fn show_remote_status(cfg: &VoidConfig) -> anyhow::Result<()> {
    let remote = crate::context::get().remote_status()?;
    let db = crate::context::open_db().ok();

    let connections = build_connection_status(cfg, db.as_ref());
    let daemon_running = remote
        .get("remote_daemon_running")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let output = serde_json::json!({
        "daemon": {
            "running": daemon_running,
            "location": "remote",
        },
        "connections": connections,
        "remote": remote,
        "store_mode": "remote",
    });
    crate::output::emit(output)
}

fn show_local_status(cfg: &VoidConfig) -> anyhow::Result<()> {
    let store_path = crate::context::store_path();
    let log_path = store_path.join("void-sync.log");

    let daemon = match void_core::sync::daemon_pid(&store_path) {
        Some(pid) => serde_json::json!({ "running": true, "pid": pid, "location": "local" }),
        None => serde_json::json!({
            "running": void_core::sync::daemon_running(&store_path),
            "location": "local",
        }),
    };

    let db = crate::context::open_db().ok();
    let connections = build_connection_status(cfg, db.as_ref());

    let mut output = serde_json::json!({
        "daemon": daemon,
        "connections": connections,
        "store_mode": "local",
    });

    if log_path.exists() {
        output["log_file"] = serde_json::json!(log_path.to_string_lossy());
        if let Ok(meta) = std::fs::metadata(&log_path) {
            output["log_file_bytes"] = serde_json::json!(meta.len());
        }
    }

    crate::output::emit(output)
}

fn build_connection_status(
    cfg: &VoidConfig,
    db: Option<&void_core::db::Database>,
) -> Vec<serde_json::Value> {
    let state_map = db
        .and_then(|db| db.list_sync_states().ok())
        .unwrap_or_default()
        .into_iter()
        .fold(
            std::collections::HashMap::<String, serde_json::Map<String, serde_json::Value>>::new(),
            |mut map, (conn_id, key, value)| {
                // Thousands of links, listed by `void slack emoji`, and as many
                // names and members.
                if key == void_slack::connector::EMOJI_KEY || void_core::db::is_directory_key(&key)
                {
                    return map;
                }
                map.entry(conn_id)
                    .or_default()
                    .insert(key, serde_json::Value::String(value));
                map
            },
        );

    let scheduled = db.map(|db| crate::service::scheduled::current(db, cfg));
    let scheduled = scheduled.unwrap_or_default();
    let mut connections = Vec::new();
    for connection in &cfg.connections {
        let conn_id = &connection.id;
        let connector_type = connection.connector_type.to_string();

        let last_message_at = db
            .and_then(|db| db.latest_message_timestamp(conn_id, &connector_type).ok())
            .flatten();

        let sync_state = state_map.get(conn_id).cloned().unwrap_or_default();

        let mut entry = serde_json::json!({
            "id": conn_id,
            "connector": connector_type,
        });
        if let Some(ts) = last_message_at {
            entry["last_message_at"] = serde_json::json!(ts);
        }
        if !sync_state.is_empty() {
            entry["sync_state"] = serde_json::Value::Object(sync_state);
        }
        // Archives and answers that the service has not taken yet.
        if let Some(changes) = db.and_then(|db| waiting_changes(db, conn_id)) {
            entry["remote_changes"] = serde_json::json!(changes);
        }
        if let Some(summary) = crate::service::scheduled::summary(&scheduled, conn_id) {
            entry["scheduled"] = serde_json::json!(summary);
        }
        connections.push(entry);
    }
    connections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_status_carries_sync_state_and_last_message() {
        let cfg = VoidConfig::parse(
            "[[connections]]\nid = \"hn\"\ntype = \"hackernews\"\n\n[[connections]]\nid = \"gh\"\ntype = \"github\"\n",
        )
        .unwrap();
        let db = void_core::db::Database::open_in_memory().unwrap();
        db.set_sync_state("hn", "supervisor_status", "running since 2026-01-01")
            .unwrap();
        db.set_sync_state("gh", void_slack::connector::EMOJI_KEY, "{}")
            .unwrap();

        let rows = build_connection_status(&cfg, Some(&db));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "hn");
        assert_eq!(rows[0]["connector"], "hackernews");
        assert_eq!(
            rows[0]["sync_state"]["supervisor_status"],
            "running since 2026-01-01"
        );
        assert!(rows[1].get("sync_state").is_none());

        // Without a database the configured connections are still listed.
        assert_eq!(build_connection_status(&cfg, None).len(), 2);
    }
}
