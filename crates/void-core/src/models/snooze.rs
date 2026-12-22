use serde::{Deserialize, Serialize};

use super::serde_ts::{epoch_iso8601, epoch_iso8601_opt};

/// A snoozed inbox item: a message and the siblings sharing its `context_id`
/// (Gmail thread, Slack thread / time window, …), hidden from the inbox until
/// `snoozed_until`.
///
/// The row is kept after the item comes back, with `resurfaced_at` set, so
/// clients can flag it in the inbox. Archiving or snoozing the item again
/// replaces or removes the row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snooze {
    /// `ctx:<context_id>` or `msg:<message_id>` when the message has no context.
    pub group_key: String,
    /// The message the user snoozed.
    pub message_id: String,
    pub conversation_id: String,
    pub connection_id: String,
    pub connector: String,
    pub context_id: Option<String>,
    #[serde(with = "epoch_iso8601")]
    pub snoozed_at: i64,
    #[serde(with = "epoch_iso8601")]
    pub snoozed_until: i64,
    /// When the item came back to the inbox; `None` while it is still snoozed.
    #[serde(with = "epoch_iso8601_opt")]
    pub resurfaced_at: Option<i64>,
}

impl Snooze {
    /// Group key of a message: its context group, or the message alone.
    pub fn group_key_for(message_id: &str, context_id: Option<&str>) -> String {
        match context_id {
            Some(ctx) => format!("ctx:{ctx}"),
            None => format!("msg:{message_id}"),
        }
    }

    pub fn is_active(&self) -> bool {
        self.resurfaced_at.is_none()
    }
}
