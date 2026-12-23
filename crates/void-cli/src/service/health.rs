use std::path::Path;

use chrono::{Local, TimeZone};
use void_core::config::{settings_str, ConnectionConfig, VoidConfig};
use void_core::db::Database;

use serde::Serialize;

use crate::commands::connector_factory;

#[derive(Debug, Serialize)]
pub struct ConnectionHealth {
    pub connection_id: String,
    pub connector_type: String,
    pub ok: bool,
    pub message: String,
    /// Something to fix although the connection works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Push state of a Gmail or Calendar connection (see [`push_health`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push: Option<String>,
    /// See [`waiting_changes`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_changes: Option<WaitingChanges>,
    /// Messages to send later, and those that did not leave.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled: Option<super::scheduled::ScheduledSummary>,
}

/// Changes of a connection that its service has not made: archives, read marks,
/// answers to invitations.
#[derive(Debug, Default, Serialize)]
pub struct WaitingChanges {
    /// `void sync` will make them.
    pub waiting: usize,
    /// When the next one is tried at the earliest, if that is known.
    pub next_retry_at: Option<serde_json::Value>,
    /// Why the oldest one waits.
    pub reason: Option<String>,
    /// Refused by the service, not tried again.
    pub given_up: Vec<GivenUpChange>,
}

#[derive(Debug, Serialize)]
pub struct GivenUpChange {
    pub conversation_id: String,
    pub conversation: Option<String>,
    /// `archive`, `unarchive`, `accept`, `ignore`, `react`, `unreact` or `read`.
    pub change: &'static str,
    pub error: Option<String>,
    pub given_up_at: serde_json::Value,
}

/// `None` when there are none.
pub fn waiting_changes(db: &Database, connection_id: &str) -> Option<WaitingChanges> {
    use crate::service::writes::local_time;
    let changes = db.remote_changes(connection_id).ok()?;
    if changes.is_empty() {
        return None;
    }
    let mut out = WaitingChanges::default();
    let mut next = None;
    for change in changes {
        let Some(given_up_at) = change.given_up_at else {
            out.waiting += 1;
            out.reason = out.reason.or(change.error);
            next = next.into_iter().chain(change.retry_at).min();
            continue;
        };
        let conversation = db.get_conversation(&change.conversation_id).ok().flatten();
        out.given_up.push(GivenUpChange {
            conversation_id: change.conversation_id,
            conversation: conversation.and_then(|c| c.name),
            change: change.kind.as_str(),
            error: change.error,
            given_up_at: local_time(given_up_at),
        });
    }
    out.next_retry_at = next.map(local_time);
    Some(out)
}

impl WaitingChanges {
    /// Lines for `void doctor`.
    pub fn lines(&self, connection_id: &str) -> Vec<String> {
        let mut lines = Vec::new();
        if self.waiting > 0 {
            let next = self.next_retry_at.as_ref().and_then(|at| at.as_str());
            let next = next.map(|at| format!(", not before {at}"));
            let reason = self.reason.as_deref().map(|r| format!(" (last try: {r})"));
            lines.push(format!(
                "[--] {connection_id}: {} change(s) to make on the service, `void sync` does it{}{}",
                self.waiting,
                next.unwrap_or_default(),
                reason.unwrap_or_default()
            ));
        }
        for change in &self.given_up {
            let name = change.conversation.as_deref();
            lines.push(format!(
                "[WARN] {connection_id}: {} not done on the service: {} ({})",
                change.change,
                name.unwrap_or(&change.conversation_id),
                change.error.as_deref().unwrap_or("refused"),
            ));
        }
        lines
    }
}

/// Why the custom emoji of a Slack connection cannot be read, as the daemon
/// saved it. The rest of the connection works.
pub fn emoji_warning(db: &Database, connection_id: &str) -> Option<String> {
    let status = void_slack::connector::emoji_status(db, connection_id)?;
    if status.missing_scope() {
        return Some(format!(
            "{connection_id}: no custom emoji, the Slack app lacks the user scope `emoji:read`. \
             Add it at https://api.slack.com/apps (OAuth & Permissions > User Token Scopes), \
             reinstall the app, put the token in void with `void setup` if it changed, then \
             run `void sync restart`"
        ));
    }
    let error = status.error?;
    Some(format!(
        "{connection_id}: could not read the custom emoji, void tries again within an hour: {error}"
    ))
}

/// Why the user groups of a Slack connection cannot be read: their mentions
/// keep their id, and `mentions_me` misses them. The rest works.
pub fn groups_warning(db: &Database, connection_id: &str) -> Option<String> {
    let status = void_slack::connector::groups_status(db, connection_id)?;
    if status.missing_scope() {
        return Some(format!(
            "{connection_id}: no names for the mentions of user groups, the Slack app lacks the \
             user scope `usergroups:read`. Add it at https://api.slack.com/apps (OAuth & \
             Permissions > User Token Scopes), reinstall the app, put the token in void with \
             `void setup` if it changed, then run `void sync restart`"
        ));
    }
    let error = status.error?;
    Some(format!(
        "{connection_id}: could not read the user groups, void tries again within an hour: {error}"
    ))
}

/// What a Slack connection lacks although it works.
pub fn slack_warnings(db: &Database, connection_id: &str) -> Vec<String> {
    [
        emoji_warning(db, connection_id),
        groups_warning(db, connection_id),
    ]
    .into_iter()
    .flatten()
    .collect()
}

pub async fn check_connections(
    cfg: &VoidConfig,
    store_path: &Path,
    db: Option<&Database>,
) -> Vec<ConnectionHealth> {
    let daemon_running = void_core::sync::daemon_running(store_path);
    let scheduled = db.map(|db| super::scheduled::current(db, cfg));
    let scheduled = scheduled.unwrap_or_default();
    let mut results = Vec::new();
    for conn_config in &cfg.connections {
        let (ok, message, warning) =
            match connector_factory::build_connector(conn_config, store_path) {
                Ok(connector) => match connector.health_check().await {
                    Ok(status) => (status.ok, status.message, status.warning),
                    Err(e) => (false, e.to_string(), None),
                },
                Err(e) => (false, format!("ERROR BUILDING: {e}"), None),
            };
        results.push(ConnectionHealth {
            connection_id: conn_config.id.clone(),
            connector_type: conn_config.connector_type.to_string(),
            ok,
            message,
            warning: warning.or_else(|| {
                let warnings = db.map(|db| slack_warnings(db, &conn_config.id));
                warnings.filter(|w| !w.is_empty()).map(|w| w.join("\n"))
            }),
            push: push_health(
                conn_config,
                db,
                daemon_running,
                chrono::Utc::now().timestamp(),
            )
            .map(|p| p.text),
            remote_changes: db.and_then(|db| waiting_changes(db, &conn_config.id)),
            scheduled: super::scheduled::summary(&scheduled, &conn_config.id),
        });
    }
    results
}

/// Push health of one connection, for `void doctor` and the MCP `health`
/// tool. The state comes from the store, where the daemon writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushHealth {
    pub text: String,
    /// Something the user should fix (`void doctor` counts it as an issue).
    pub problem: bool,
}

/// A Gmail IMAP IDLE connection down for longer than this is a problem
/// (shorter drops are reconnected within seconds).
const PUSH_DOWN_PROBLEM_SECS: i64 = 15 * 60;

/// `None` for connectors without push; "off" when push is not enabled.
pub fn push_health(
    conn: &ConnectionConfig,
    db: Option<&Database>,
    daemon_running: bool,
    now: i64,
) -> Option<PushHealth> {
    let health = |text: String, problem: bool| Some(PushHealth { text, problem });
    match conn.connector_type.as_str() {
        "gmail" => {
            let on = matches!(
                void_gmail::connector::PushSettings::from_setting(
                    settings_str(&conn.settings, "push"),
                    None
                ),
                Ok(Some(_))
            );
            if !on {
                return health("off".into(), false);
            }
            let status = db.and_then(|db| void_gmail::connector::load_push_status(db, &conn.id));
            gmail_push_text(status.as_ref(), daemon_running, now)
        }
        "calendar" => {
            let on = settings_str(&conn.settings, "push_url").is_some_and(|u| !u.trim().is_empty());
            if !on {
                return health("off".into(), false);
            }
            let summary = db.and_then(|db| {
                void_calendar::connector::push_channels_summary(db, &conn.id, now * 1000).ok()
            });
            calendar_push_text(summary.as_ref(), daemon_running)
        }
        _ => None,
    }
}

fn local_time(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn gmail_push_text(
    status: Option<&void_gmail::connector::PushStatus>,
    daemon_running: bool,
    now: i64,
) -> Option<PushHealth> {
    use void_gmail::connector::PushPhase;
    let (text, problem) = match status.map(|s| (s.phase, s)) {
        Some((PushPhase::MissingScope, _)) => (
            format!(
                "IMAP IDLE missing scope: the token lacks {}; re-run `void setup` for this connection and accept push (polling meanwhile)",
                void_gmail::auth::MAIL_SCOPE
            ),
            true,
        ),
        _ if !daemon_running => ("IMAP IDLE on, daemon not running".into(), false),
        None => ("IMAP IDLE on, not started yet".into(), false),
        Some((PushPhase::WaitingForSync, _)) => {
            ("IMAP IDLE waiting for the first sync".into(), false)
        }
        Some((PushPhase::Connected, s)) => (
            format!("IMAP IDLE connected since {}", local_time(s.since)),
            false,
        ),
        Some((PushPhase::Disconnected, s)) => (
            format!(
                "IMAP IDLE disconnected since {}, reconnecting{}",
                local_time(s.since),
                s.error
                    .as_deref()
                    .map(|e| format!(" (last error: {e})"))
                    .unwrap_or_default()
            ),
            now - s.since > PUSH_DOWN_PROBLEM_SECS,
        ),
        Some((PushPhase::Stopped, _)) => ("IMAP IDLE on, not running".into(), false),
    };
    Some(PushHealth { text, problem })
}

fn calendar_push_text(
    summary: Option<&void_calendar::connector::PushChannelsSummary>,
    daemon_running: bool,
) -> Option<PushHealth> {
    let Some(s) = summary.filter(|s| s.total > 0) else {
        let text = if daemon_running {
            "on, no channel open yet"
        } else {
            "on, daemon not running"
        };
        return Some(PushHealth {
            text: text.into(),
            problem: false,
        });
    };
    let mut text = format!("{}/{} channel(s) verified", s.verified, s.total);
    if s.verified < s.total {
        text.push_str(" (Google has not reached push_url on the others yet)");
    }
    if s.expiring > 0 {
        text.push_str(&format!(", {} expiring (renewal due)", s.expiring));
    }
    if s.expired > 0 {
        text.push_str(&format!(", {} expired", s.expired));
    }
    if let Some(next) = s.next_expiry_ms {
        text.push_str(&format!(", next expiry {}", local_time(next / 1000)));
    }
    if !daemon_running {
        text.push_str("; daemon not running");
    }
    // The daemon renews channels before they expire: an expired channel
    // while it runs means renewal failed.
    let problem = daemon_running && s.expired > 0;
    Some(PushHealth { text, problem })
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_gmail::connector::{PushPhase, PushStatus};

    fn connection(toml_text: &str) -> ConnectionConfig {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn push_is_reported_for_gmail_and_calendar_only() {
        let now = 1_800_000_000;
        let hn = connection("id = \"hn\"\ntype = \"hackernews\"");
        assert_eq!(push_health(&hn, None, true, now), None);
        let gm = connection("id = \"g\"\ntype = \"gmail\"");
        assert_eq!(push_health(&gm, None, true, now).unwrap().text, "off");
        let cal = connection("id = \"c\"\ntype = \"calendar\"\npush_listen = \"127.0.0.1:8787\"");
        assert_eq!(push_health(&cal, None, true, now).unwrap().text, "off");
    }

    #[test]
    fn gmail_push_states() {
        let now = 1_800_000_000;
        let gm = connection("id = \"g\"\ntype = \"gmail\"\npush = \"imap_idle\"");
        let db = Database::open_in_memory().unwrap();
        let text = |running| push_health(&gm, Some(&db), running, now).unwrap();
        assert_eq!(text(true).text, "IMAP IDLE on, not started yet");
        let save = |phase, since, error: Option<&str>| {
            let status = PushStatus {
                phase,
                since,
                error: error.map(String::from),
            };
            db.set_sync_state(
                "g",
                void_gmail::connector::PUSH_STATUS_KEY,
                &serde_json::to_string(&status).unwrap(),
            )
            .unwrap();
        };
        save(PushPhase::Connected, now - 60, None);
        let h = text(true);
        assert!(h.text.starts_with("IMAP IDLE connected since"), "{h:?}");
        assert!(!h.problem);
        assert_eq!(text(false).text, "IMAP IDLE on, daemon not running");

        save(PushPhase::MissingScope, now - 60, None);
        for running in [true, false] {
            let h = text(running);
            assert!(
                h.text.contains("missing scope") && h.text.contains("void setup"),
                "{h:?}"
            );
            assert!(h.problem);
        }

        save(PushPhase::Disconnected, now - 60, Some("connection reset"));
        let h = text(true);
        assert!(
            h.text.contains("disconnected") && h.text.contains("connection reset"),
            "{h:?}"
        );
        assert!(!h.problem, "a short drop is not a problem");
        save(
            PushPhase::Disconnected,
            now - 3600,
            Some("connection reset"),
        );
        assert!(text(true).problem);
    }

    #[test]
    fn calendar_push_states() {
        let now = 1_800_000_000;
        let cal = connection(
            "id = \"c\"\ntype = \"calendar\"\npush_url = \"https://v.example.com/c\"\npush_listen = \"127.0.0.1:8787\"",
        );
        let db = Database::open_in_memory().unwrap();
        let h = push_health(&cal, Some(&db), true, now).unwrap();
        assert_eq!(h.text, "on, no channel open yet");
        let put = |cal_id: &str, expiration_s: i64, verified: bool| {
            db.set_sync_state(
                "c",
                &format!("push_channel:{cal_id}"),
                &serde_json::json!({
                    "id": cal_id, "token": "t", "resource_id": "r",
                    "expiration": expiration_s * 1000,
                    "address": "https://v.example.com/c", "verified": verified
                })
                .to_string(),
            )
            .unwrap();
        };
        put("primary", now + 3 * 86400, true);
        put("work", now + 3600, false);
        let h = push_health(&cal, Some(&db), true, now).unwrap();
        assert!(h.text.starts_with("1/2 channel(s) verified"), "{h:?}");
        assert!(h.text.contains("1 expiring"), "{h:?}");
        assert!(!h.problem);
        put("work", now - 60, true);
        let h = push_health(&cal, Some(&db), true, now).unwrap();
        assert!(
            h.text.contains("2/2") && h.text.contains("1 expired"),
            "{h:?}"
        );
        assert!(h.problem, "expired while the daemon runs: renewal failed");
        assert!(!push_health(&cal, Some(&db), false, now).unwrap().problem);
    }
}
