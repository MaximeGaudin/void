mod calendar;
mod connector;
mod contact;
mod conversation;
mod delivery;
mod health;
mod identity;
mod message;
mod serde_ts;
mod snooze;

pub use calendar::CalendarEvent;
pub use connector::ConnectorType;
pub use contact::{Contact, SyncState};
pub use conversation::{Conversation, ConversationKind};
pub use delivery::{Delivery, DeliveryStatus, Reader, DELIVERY, MAX_READERS};
pub use health::{AttachedFile, HealthStatus, MessageContent};
pub(crate) use identity::comparable;
pub use identity::Identity;
pub(crate) use message::{delivery_of, is_deleted};
pub use message::{parse_reply_id, Message, DELETED_AT, EDITED_AT};
pub use snooze::Snooze;

#[cfg(test)]
mod tests;
