//! Editing and deleting, on their service, messages the user sent.
//!
//! What `void edit` and `void delete` ask a connector to do. The caller has
//! checked that the user wrote the message; the connector refuses what its
//! service does not allow, in plain words, before or after asking it. An error
//! means that nothing is known to have changed.

use serde::{Deserialize, Serialize};

/// A new text for a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRequest {
    /// The service's id of the message.
    pub external_id: String,
    /// The service's id of its conversation.
    pub conversation_external_id: String,
    /// When the message was sent, epoch seconds.
    pub sent_at: i64,
    /// Media the message carries, as stored: its text is then a caption.
    pub media_type: Option<String>,
    pub text: String,
}

/// What the service made of an edit. `None`: it did not say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditedMessage {
    /// The new body, in the form the connector stores.
    pub body: Option<String>,
    /// When the message was edited, epoch seconds.
    pub at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRequest {
    /// The service's id of the message.
    pub external_id: String,
    /// The service's id of its conversation.
    pub conversation_external_id: String,
    /// When the message was sent, epoch seconds.
    pub sent_at: i64,
    /// Only for the user: the others keep the message. A connector that
    /// cannot do this must refuse, never delete for everyone.
    pub for_me: bool,
}
