//! What `void read` and `void unread` ask a connector.
//!
//! Nothing else asks for it: a sync, a listing, a reply or an archive never
//! tells a service that the user read something. The store side is in
//! `db::read_state`.

use serde::{Deserialize, Serialize};

use crate::models::Message;

/// Mark a conversation as read up to a message, or as unread from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    /// The service's id of the conversation.
    pub conversation_external_id: String,
    /// The service's id of the message.
    pub external_id: String,
    /// Its date, in unix seconds.
    pub timestamp: i64,
    /// The received messages whose state changes, oldest first, as far as
    /// void knows. For a service that marks each message.
    pub messages: Vec<ReadMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadMessage {
    pub external_id: String,
    /// Who wrote it, as stored.
    pub sender: String,
}

impl ReadRequest {
    pub fn new(conversation_external_id: &str, at: &Message, messages: &[Message]) -> Self {
        Self {
            conversation_external_id: conversation_external_id.to_string(),
            external_id: at.external_id.clone(),
            timestamp: at.timestamp,
            messages: messages
                .iter()
                .map(|m| ReadMessage {
                    external_id: m.external_id.clone(),
                    sender: m.sender.clone(),
                })
                .collect(),
        }
    }
}
