//! The workspace's own emoji, kept in `sync_state`: read once a day and when
//! Slack says they changed, so that showing a reaction never waits for Slack.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use void_core::db::Database;

use crate::api::MISSING_SCOPE;
use crate::connector::SlackConnector;
use crate::error::SlackError;

/// `sync_state` key of the list as Slack gives it: name to image URL, or to
/// `alias:<name>`.
pub const EMOJI_KEY: &str = "custom_emoji";
/// `sync_state` key of the [`EmojiStatus`].
pub const EMOJI_STATUS_KEY: &str = "custom_emoji_status";

const ALIAS: &str = "alias:";
const REFRESH_SECS: i64 = 24 * 60 * 60;
/// After a failure.
const RETRY_SECS: i64 = 60 * 60;
/// How often the wall clock is read (a timer stops while the machine sleeps).
const CHECK_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// Pause after a change, so that many emoji added at once cost few requests.
const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 10_000 });

/// How the last reading went.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmojiStatus {
    pub checked_at: i64,
    /// When the stored list was read.
    pub refreshed_at: Option<i64>,
    pub error: Option<String>,
}

impl EmojiStatus {
    pub fn missing_scope(&self) -> bool {
        self.error.as_deref() == Some(MISSING_SCOPE)
    }

    pub(super) fn is_due(&self, now: i64) -> bool {
        let period = if self.error.is_some() {
            RETRY_SECS
        } else {
            REFRESH_SECS
        };
        // Also when the clock went back.
        !(0..period).contains(&(now - self.checked_at))
    }
}

pub fn emoji_status(db: &Database, connection_id: &str) -> Option<EmojiStatus> {
    let status = db.get_sync_state(connection_id, EMOJI_STATUS_KEY).ok()??;
    serde_json::from_str(&status).ok()
}

/// The stored list of each connection that has one.
pub fn custom_emoji(
    db: &Database,
    connection_filter: Option<&str>,
) -> anyhow::Result<Vec<(String, BTreeMap<String, String>)>> {
    db.sync_states_of_key(EMOJI_KEY, connection_filter)?
        .into_iter()
        .map(|(connection_id, list)| Ok((connection_id, serde_json::from_str(&list)?)))
        .collect()
}

/// How to show an emoji: an image, or a character for an alias of a standard
/// one. Neither when what it is an alias of is unknown.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResolvedEmoji {
    pub url: Option<String>,
    pub character: Option<String>,
    /// The emoji at the end of the chain of aliases.
    pub alias_for: Option<String>,
}

/// Follow the aliases of `value`, the value of an emoji in `list`.
pub fn resolve_emoji(list: &BTreeMap<String, String>, value: &str) -> ResolvedEmoji {
    let mut value = value;
    let mut path: Vec<&str> = Vec::new();
    while let Some(next) = value.strip_prefix(ALIAS) {
        if path.contains(&next) {
            // A cycle: only what the emoji itself points at means something.
            return ResolvedEmoji {
                alias_for: path.first().map(|first| first.to_string()),
                ..Default::default()
            };
        }
        path.push(next);
        let Some(found) = list.get(next) else {
            return ResolvedEmoji {
                url: None,
                character: void_core::emoji::to_character(next).ok(),
                alias_for: Some(next.to_string()),
            };
        };
        value = found;
    }
    ResolvedEmoji {
        url: Some(value.to_string()),
        character: None,
        alias_for: path.last().map(|last| last.to_string()),
    }
}

impl SlackConnector {
    /// Keep the stored list current until `stop`.
    pub(crate) async fn emoji_worker(&self, db: &Database, stop: &CancellationToken) {
        // The scope may have been added before this start.
        let mut refresh = emoji_status(db, &self.connection_id).is_none_or(|s| s.error.is_some());
        loop {
            let now = chrono::Utc::now().timestamp();
            if refresh || emoji_status(db, &self.connection_id).is_none_or(|s| s.is_due(now)) {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = self.refresh_emoji(db) => {}
                }
            }
            refresh = tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(CHECK_INTERVAL) => false,
                _ = self.emoji_changed.notified() => {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(SETTLE) => true,
                    }
                }
            };
        }
    }

    /// Read the list and store it. A failure keeps the stored one, and is
    /// logged when it is not the same as the last time.
    pub(crate) async fn refresh_emoji(&self, db: &Database) {
        let connection_id = &self.connection_id;
        let before = emoji_status(db, connection_id).unwrap_or_default();
        let mut status = EmojiStatus {
            checked_at: chrono::Utc::now().timestamp(),
            refreshed_at: before.refreshed_at,
            error: None,
        };
        let read = self.api.emoji_list().await;
        let stored = match &read {
            Ok(resp) => {
                status.refreshed_at = Some(status.checked_at);
                info!(%connection_id, count = resp.emoji.len(), "read the custom emoji");
                serde_json::to_string(&resp.emoji)
                    .map_err(anyhow::Error::from)
                    .and_then(|list| Ok(db.set_sync_state(connection_id, EMOJI_KEY, &list)?))
            }
            Err(e) => {
                status.error = Some(match e {
                    SlackError::Api(text) if text.ends_with(MISSING_SCOPE) => MISSING_SCOPE.into(),
                    e => e.to_string(),
                });
                Ok(())
            }
        };
        let stored = stored.and_then(|()| {
            let status = serde_json::to_string(&status)?;
            Ok(db.set_sync_state(connection_id, EMOJI_STATUS_KEY, &status)?)
        });
        if let Err(e) = stored {
            warn!(%connection_id, error = %e, "could not store the custom emoji");
        }
        if status.error == before.error {
            return;
        }
        if status.missing_scope() {
            info!(%connection_id, "no custom emoji: the Slack app lacks the scope emoji:read");
        } else if let Some(error) = &status.error {
            warn!(%connection_id, error, "could not read the custom emoji");
        }
    }
}
