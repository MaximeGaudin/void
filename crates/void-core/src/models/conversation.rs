use serde::{Deserialize, Serialize};

use super::serde_ts::epoch_iso8601_opt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConversationKind {
    Dm,
    Group,
    Channel,
    Thread,
    /// WhatsApp "Message yourself" / notes-to-self (addressed via own @lid).
    SelfChat,
}

impl std::str::FromStr for ConversationKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "dm" => Ok(Self::Dm),
            "group" => Ok(Self::Group),
            "channel" => Ok(Self::Channel),
            "thread" => Ok(Self::Thread),
            "self" | "selfchat" => Ok(Self::SelfChat),
            _ => Err(format!(
                "unknown conversation kind '{s}': use dm, group, channel, thread or self"
            )),
        }
    }
}

impl std::fmt::Display for ConversationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dm => write!(f, "dm"),
            Self::Group => write!(f, "group"),
            Self::Channel => write!(f, "channel"),
            Self::Thread => write!(f, "thread"),
            Self::SelfChat => write!(f, "self"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub connection_id: String,
    pub connector: String,
    pub external_id: String,
    pub name: Option<String>,
    pub kind: ConversationKind,
    #[serde(with = "epoch_iso8601_opt")]
    pub last_message_at: Option<i64>,
    /// Messages not read yet. `None`: void does not know.
    #[serde(default)]
    pub unread_count: Option<i64>,
    pub is_muted: bool,
    pub metadata: Option<serde_json::Value>,
}
