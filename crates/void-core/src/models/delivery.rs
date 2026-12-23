//! What became of a message the user sent.

use serde::{Deserialize, Serialize};

use super::serde_ts::epoch_iso8601_opt;

/// Metadata key of a [`Delivery`]. In the JSON of a message it is a top-level
/// field instead.
pub const DELIVERY: &str = "delivery";

/// Most people listed in `read_by`: the first ones. A message is written again
/// for each of them, and shown with all of them.
pub const MAX_READERS: usize = 100;

/// In the order a message goes through them: a later one wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Sent,
    /// Before `Delivered`: a service that tries again can still succeed.
    Failed,
    Delivered,
    Read,
}

/// Someone who read a group message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reader {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Epoch seconds.
    #[serde(default, with = "epoch_iso8601_opt")]
    pub at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub status: DeliveryStatus,
    /// When the message reached `status`, in epoch seconds; `None` when the
    /// service does not say.
    #[serde(default, with = "epoch_iso8601_opt")]
    pub at: Option<i64>,
    /// In a group, when the service says who. At most [`MAX_READERS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_by: Option<Vec<Reader>>,
}

impl Delivery {
    pub fn new(status: DeliveryStatus, at: Option<i64>) -> Self {
        Self {
            status,
            at,
            read_by: None,
        }
    }

    pub fn with_readers(mut self, readers: Vec<Reader>) -> Self {
        self.read_by = Some(readers);
        self
    }

    /// Add what `other` says, never going back. Returns whether anything
    /// changed.
    pub fn absorb(&mut self, other: &Self) -> bool {
        let before = self.clone();
        if other.status > self.status {
            self.status = other.status;
            self.at = other.at;
        } else if other.status == self.status {
            self.at = self.at.or(other.at);
        }
        if let Some(readers) = &other.read_by {
            let known = self.read_by.get_or_insert_with(Vec::new);
            for reader in readers {
                if let Some(known) = known.iter_mut().find(|k| k.id == reader.id) {
                    known.name = known.name.take().or_else(|| reader.name.clone());
                    known.at = known.at.or(reader.at);
                } else if known.len() < MAX_READERS {
                    known.push(reader.clone());
                }
            }
        }
        *self != before
    }
}
