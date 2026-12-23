use serde::Deserialize;

/// Unipile LinkedIn payloads often use `0`/`1` integers where docs describe booleans.
/// See https://developer.unipile.com/docs/message-payload
pub(crate) mod flexible {
    use serde::de::Deserializer;
    use serde::Deserialize;

    pub fn option_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum BoolOrInt {
            Bool(bool),
            Int(i64),
        }

        match Option::<BoolOrInt>::deserialize(deserializer)? {
            None => Ok(None),
            Some(BoolOrInt::Bool(b)) => Ok(Some(b)),
            Some(BoolOrInt::Int(0)) => Ok(Some(false)),
            Some(BoolOrInt::Int(n)) => Ok(Some(n != 0)),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ListResponse<T> {
    #[serde(default)]
    pub items: Vec<T>,
    #[serde(default)]
    pub cursor: Option<String>,
}

/// https://developer.unipile.com/docs/message-payload (chat parent object)
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnipileChat {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub account_type: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub attendee_provider_id: Option<String>,
    #[serde(default)]
    pub r#type: Option<i32>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub unread_count: Option<i32>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub pinned: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub archived: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub read_only: Option<bool>,
}

/// https://developer.unipile.com/docs/message-payload
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnipileMessage {
    /// Canonical Unipile message id (dedup key).
    #[serde(alias = "message_id")]
    pub id: String,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub chat_provider_id: Option<String>,
    #[serde(default)]
    pub sender_id: Option<String>,
    #[serde(default)]
    pub sender_attendee_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub attachments: Option<Vec<UnipileAttachment>>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub is_sender: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub seen: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub delivered: Option<bool>,
    /// In a group: attendee id to when they saw it, or whether they did.
    #[serde(default)]
    pub seen_by: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub hidden: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub deleted: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub edited: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub is_event: Option<bool>,
    #[serde(default)]
    pub event_type: Option<i32>,
    #[serde(default)]
    pub message_type: Option<String>,
    /// As they come, like `quoted`: another shape must not lose the message.
    #[serde(default)]
    pub reactions: serde_json::Value,
    #[serde(default)]
    pub quoted: serde_json::Value,
}

impl UnipileMessage {
    /// Whether this payload should be stored in the Void inbox.
    pub fn is_syncable(&self) -> bool {
        if self.id.is_empty() {
            return false;
        }
        if self.deleted.unwrap_or(false) {
            return false;
        }
        if self.hidden.unwrap_or(false) {
            return false;
        }
        if self.is_event.unwrap_or(false) {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnipileAttachment {
    pub id: String,
    #[serde(default)]
    pub mimetype: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub unavailable: Option<bool>,
    #[serde(default, deserialize_with = "flexible::option_bool")]
    pub sticker: Option<bool>,
}

/// https://developer.unipile.com/docs/retrieving-users
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnipileUserProfile {
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub public_identifier: Option<String>,
    #[serde(default)]
    pub profile_picture_url: Option<String>,
    #[serde(default)]
    pub public_profile_url: Option<String>,
}

impl UnipileUserProfile {
    pub fn display_name(&self) -> Option<String> {
        match (&self.first_name, &self.last_name) {
            (Some(f), Some(l)) if !f.is_empty() || !l.is_empty() => {
                Some(format!("{} {}", f.trim(), l.trim()).trim().to_string())
            }
            (Some(f), None) if !f.is_empty() => Some(f.trim().to_string()),
            (None, Some(l)) if !l.is_empty() => Some(l.trim().to_string()),
            _ => None,
        }
    }

    pub fn profile_url(&self) -> Option<String> {
        if let Some(url) = &self.public_profile_url {
            if !url.is_empty() {
                return Some(url.clone());
            }
        }
        self.public_identifier.as_ref().map(|id| {
            if id.starts_with("http") {
                id.clone()
            } else {
                format!("https://www.linkedin.com/in/{id}")
            }
        })
    }
}

/// https://developer.unipile.com/docs/retrieving-users
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnipileChatAttendee {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub profile_url: Option<String>,
    #[serde(default)]
    pub picture_url: Option<String>,
    /// The user of the account: 1 or 0, or a boolean.
    #[serde(default)]
    pub is_self: Option<serde_json::Value>,
}

impl UnipileChatAttendee {
    pub fn is_me(&self) -> Option<bool> {
        match self.is_self.as_ref()? {
            serde_json::Value::Bool(mine) => Some(*mine),
            other => other.as_i64().map(|n| n != 0),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccountResponse {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct SendMessageResponse {
    #[serde(default, alias = "message_id")]
    pub(super) id: Option<String>,
}

/// An invitation to connect received by the member.
/// https://developer.unipile.com/reference/userscontroller_listalluserinvitationsreceived
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UnipileInvitation {
    pub id: String,
    /// `date` is only a text for display.
    #[serde(default)]
    pub parsed_datetime: Option<String>,
    #[serde(default)]
    pub invitation_text: Option<String>,
    #[serde(default)]
    pub inviter: Option<UnipileInviter>,
    #[serde(default)]
    pub specifics: Option<UnipileInvitationSpecifics>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UnipileInviter {
    pub inviter_name: Option<String>,
    pub inviter_id: Option<String>,
    pub inviter_public_identifier: Option<String>,
    pub inviter_description: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UnipileInvitationSpecifics {
    /// Sent back with the answer.
    #[serde(default)]
    pub shared_secret: Option<String>,
}
