use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::delivery::{Delivery, DELIVERY};
use super::serde_ts::{epoch_iso8601, epoch_iso8601_opt};

/// Parse a connector reply ID of the form `{conversation_external_id}:{message_external_id}`.
///
/// Connectors address a reply target as `conv:msg`; this splits on the first
/// `:` only, so external IDs that themselves contain `:` are preserved in the
/// message portion. Returns an error (including the offending input) when no
/// `:` is present.
pub fn parse_reply_id(message_id: &str) -> anyhow::Result<(String, String)> {
    let (conv, msg) = message_id.split_once(':').ok_or_else(|| {
        anyhow::anyhow!(
            "invalid reply ID format, expected 'conversation_id:message_id': {message_id}"
        )
    })?;
    Ok((conv.to_string(), msg.to_string()))
}

/// Metadata key: epoch seconds of the last edit, on any connector.
pub const EDITED_AT: &str = "edited_at";
/// Metadata key: epoch seconds of the deletion, on any connector. A message
/// that has it is a tombstone: no body, no media, no reactions.
pub const DELETED_AT: &str = "deleted_at";

fn time_of(metadata: &Value, key: &str) -> Option<i64> {
    metadata.get(key).and_then(Value::as_i64)
}

pub(crate) fn is_deleted(metadata: &Value) -> bool {
    time_of(metadata, DELETED_AT).is_some()
}

pub(crate) fn delivery_of(metadata: &Value) -> Option<Delivery> {
    Delivery::deserialize(metadata.get(DELIVERY)?).ok()
}

mod metadata_and_changes {
    use std::borrow::Cow;

    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Serialize)]
    struct Fields<'a> {
        metadata: Option<Cow<'a, Value>>,
        #[serde(with = "epoch_iso8601_opt")]
        edited_at: Option<i64>,
        #[serde(with = "epoch_iso8601_opt")]
        deleted_at: Option<i64>,
        /// Not repeated in `metadata`: it can list a hundred people.
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery: Option<&'a Value>,
    }

    #[derive(Deserialize)]
    struct Stored {
        #[serde(default)]
        metadata: Option<Value>,
        #[serde(default)]
        delivery: Option<Value>,
    }

    /// `metadata` without the delivery, `None` when nothing else is in it.
    fn without_delivery(metadata: &Value) -> Option<Cow<'_, Value>> {
        let Some(fields) = metadata.as_object().filter(|m| m.contains_key(DELIVERY)) else {
            return Some(Cow::Borrowed(metadata));
        };
        let mut fields = fields.clone();
        fields.remove(DELIVERY);
        (!fields.is_empty()).then_some(Cow::Owned(Value::Object(fields)))
    }

    pub fn serialize<S: Serializer>(value: &Option<Value>, s: S) -> Result<S::Ok, S::Error> {
        let time = |key| value.as_ref().and_then(|m| time_of(m, key));
        Fields {
            metadata: value.as_ref().and_then(without_delivery),
            edited_at: time(EDITED_AT),
            deleted_at: time(DELETED_AT),
            delivery: value.as_ref().and_then(|m| m.get(DELIVERY)),
        }
        .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        let Stored { metadata, delivery } = Stored::deserialize(d)?;
        let Some(delivery) = delivery else {
            return Ok(metadata);
        };
        let mut metadata = metadata.unwrap_or_else(|| Value::Object(Default::default()));
        if let Some(fields) = metadata.as_object_mut() {
            fields.insert(DELIVERY.into(), delivery);
        }
        Ok(Some(metadata))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub connection_id: String,
    pub connector: String,
    pub external_id: String,
    pub sender: String,
    pub sender_name: Option<String>,
    pub sender_avatar_url: Option<String>,
    pub body: Option<String>,
    /// When the message was originally sent (ISO 8601 in JSON, epoch seconds internally).
    #[serde(with = "epoch_iso8601")]
    pub timestamp: i64,
    /// When we first synced this message (ISO 8601 in JSON, epoch seconds internally).
    #[serde(with = "epoch_iso8601_opt")]
    pub synced_at: Option<i64>,
    pub is_archived: bool,
    #[serde(default)]
    pub is_saved: bool,
    pub reply_to_id: Option<String>,
    pub media_type: Option<String>,
    /// Written as `metadata`, next to `edited_at`, `deleted_at` and
    /// `delivery` that are read from it.
    #[serde(flatten, with = "metadata_and_changes")]
    pub metadata: Option<serde_json::Value>,
    /// Groups related messages (thread, email chain, time-proximity window). Stored in DB.
    pub context_id: Option<String>,
    /// Related messages sharing the same context_id. Populated at query time, never stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Vec<Message>>,
    /// Whether the connection's own account sent this message; `None` when
    /// void does not know. A connector that is told sets it; else
    /// [`upsert_message`](crate::db::Database::upsert_message) works it out
    /// from [`Identity`](super::Identity).
    #[serde(default)]
    pub is_from_me: Option<bool>,
    /// Whether the user has read it, here or in another app of the service.
    /// `None`: void does not know. A connector sets it only where the service
    /// says it of each message: see `db::read_state`.
    #[serde(default)]
    pub is_read: Option<bool>,
    /// Who the body mentions; `None` when void cannot tell. Worked out at
    /// query time by
    /// [`fill_mentions`](crate::db::Database::fill_mentions), never stored.
    #[serde(default)]
    pub mentions: Option<Vec<crate::mentions::Mention>>,
}

impl Message {
    /// When the body last changed on the service (epoch seconds), if it did.
    pub fn edited_at(&self) -> Option<i64> {
        self.metadata.as_ref().and_then(|m| time_of(m, EDITED_AT))
    }

    /// When the message was deleted on the service (epoch seconds), if it was.
    pub fn deleted_at(&self) -> Option<i64> {
        self.metadata.as_ref().and_then(|m| time_of(m, DELETED_AT))
    }

    /// Whether the body mentions the user, or a group the user is in, once
    /// the mentions are filled. `None` when void cannot tell.
    pub fn mentions_me(&self) -> Option<bool> {
        let mentions = self.mentions.as_ref()?;
        if mentions.iter().any(|m| m.is_me == Some(true)) {
            return Some(true);
        }
        mentions.iter().all(|m| m.is_me.is_some()).then_some(false)
    }

    /// What became of a message the user sent, when void knows.
    pub fn delivery(&self) -> Option<Delivery> {
        self.metadata.as_ref().and_then(delivery_of)
    }

    /// Whether the message was deleted on the service: only a tombstone is left.
    pub fn is_deleted(&self) -> bool {
        self.metadata.as_ref().is_some_and(is_deleted)
    }

    /// A message with its identity set and every other field empty: no
    /// sender, no body, not archived or saved, `timestamp` and `synced_at`
    /// = now. Connectors fill in the rest with struct-update syntax:
    ///
    /// ```
    /// # use void_core::models::Message;
    /// let msg = Message {
    ///     sender: "alice".into(),
    ///     body: Some("hello".into()),
    ///     ..Message::new("hackernews", "hn", "hn-feed", "hn-42", "hackernews_hn_42")
    /// };
    /// assert!(!msg.is_archived);
    /// ```
    pub fn new(
        connector: impl Into<String>,
        connection_id: impl Into<String>,
        conversation_id: impl Into<String>,
        id: impl Into<String>,
        external_id: impl Into<String>,
    ) -> Self {
        let now = chrono::Utc::now().timestamp();
        Self {
            id: id.into(),
            conversation_id: conversation_id.into(),
            connection_id: connection_id.into(),
            connector: connector.into(),
            external_id: external_id.into(),
            sender: String::new(),
            sender_name: None,
            sender_avatar_url: None,
            body: None,
            timestamp: now,
            synced_at: Some(now),
            is_archived: false,
            is_saved: false,
            reply_to_id: None,
            media_type: None,
            metadata: None,
            context_id: None,
            context: None,
            is_from_me: None,
            is_read: None,
            mentions: None,
        }
    }
}
