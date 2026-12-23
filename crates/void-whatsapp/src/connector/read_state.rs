//! Marking messages as read, and following what is read on the phone.
//!
//! `wa-rs` cannot send the other half: marking a chat as unread is a change of
//! the state the devices share, and its senders are private.

use std::collections::BTreeMap;
use std::time::Duration;

use tracing::{debug, warn};
use wa_rs::client::Client;
use wa_rs::types::events::{MarkChatAsReadUpdate, Receipt};
use wa_rs::types::presence::ReceiptType;
use wa_rs::Jid;
use wa_rs_binary::builder::NodeBuilder;
use wa_rs_binary::jid::JidExt;
use wa_rs_binary::node::Node;
use wa_rs_core::iq::privacy::{PrivacyCategory, PrivacyValue};

use void_core::db::{Database, ReadPlace};
use void_core::read_state::{ReadMessage, ReadRequest};

use super::jid_alias;
use super::self_chat::OwnIdentity;
use super::send::parse_jid;

const QUERY_TIMEOUT: Duration = Duration::from_secs(20);
/// Most messages in one receipt.
const MAX_IDS: usize = 200;
/// A message that came this shortly before the receipt may not have been seen.
const SEEN_MARGIN_SECS: i64 = 5;

/// Returned with a mark that only the user's own devices got.
pub(crate) const NO_BLUE_TICK: &str = "void could not read the read receipts setting of this \
     WhatsApp account, so the messages are read on your devices but the sender gets no blue tick";

/// What a receipt says, and to whom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tick {
    /// To the sender too, who sees a blue tick.
    Blue,
    /// To the user's own devices only.
    Own,
}

impl Tick {
    fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "read",
            Self::Own => "read-self",
        }
    }
}

/// The tick the account's setting asks for. When it is not known, no blue tick,
/// and the warning to return.
pub(crate) fn tick_for(setting: Option<&PrivacyValue>) -> (Tick, Option<String>) {
    match setting {
        Some(PrivacyValue::All) => (Tick::Blue, None),
        Some(PrivacyValue::None) => (Tick::Own, None),
        _ => (Tick::Own, Some(NO_BLUE_TICK.to_string())),
    }
}

/// The read receipts setting of the account, asked each time: it can change on
/// the phone at any moment.
pub(crate) async fn receipts_setting(client: &Client) -> Option<PrivacyValue> {
    match tokio::time::timeout(QUERY_TIMEOUT, client.fetch_privacy_settings()).await {
        Ok(Ok(settings)) => settings.get_value(&PrivacyCategory::ReadReceipts).cloned(),
        Ok(Err(e)) => {
            warn!(error = %e, "could not read the WhatsApp privacy settings");
            None
        }
        Err(_) => {
            warn!("WhatsApp did not answer about the privacy settings");
            None
        }
    }
}

/// The receipts that mark `request`'s messages as read, in stanzas addressed
/// to `to`. In a group each names the author of its messages.
pub(crate) fn receipts(
    request: &ReadRequest,
    to: &Jid,
    tick: Tick,
    now: i64,
) -> anyhow::Result<Vec<Node>> {
    let in_group = to.is_group();
    if !in_group && !matches!(to.server.as_str(), "s.whatsapp.net" | "lid") {
        anyhow::bail!("void can only mark WhatsApp direct chats and groups as read, not {to}");
    }
    let mut by_sender: BTreeMap<Option<String>, Vec<&ReadMessage>> = BTreeMap::new();
    for message in &request.messages {
        let participant = if in_group {
            let author = parse_jid(&message.sender)?;
            if !matches!(author.server.as_str(), "s.whatsapp.net" | "lid") {
                // WhatsApp would ignore it, and the others can still be marked.
                warn!(message_id = %message.external_id, "author not known, no read receipt");
                continue;
            }
            Some(author.to_string())
        } else {
            None
        };
        by_sender.entry(participant).or_default().push(message);
    }
    let mut nodes = Vec::new();
    for (participant, messages) in &by_sender {
        for messages in messages.chunks(MAX_IDS) {
            let mut node = NodeBuilder::new("receipt")
                .attr("to", to.to_string())
                .attr("type", tick.as_str())
                .attr("id", &messages[0].external_id)
                .attr("t", now.to_string());
            if let Some(participant) = participant {
                node = node.attr("participant", participant);
            }
            if messages.len() > 1 {
                let items = messages[1..]
                    .iter()
                    .map(|m| NodeBuilder::new("item").attr("id", &m.external_id).build());
                let list = NodeBuilder::new("list").children(items.collect::<Vec<_>>());
                node = node.children(vec![list.build()]);
            }
            nodes.push(node.build());
        }
    }
    if nodes.is_empty() && !request.messages.is_empty() {
        anyhow::bail!("cannot mark as read in {to}: the authors of the messages are not known");
    }
    Ok(nodes)
}

/// Another device of the user read messages.
///
/// The receipt names all of them, but `wa-rs` only keeps the first. Opening a
/// chat reads the whole of it: when the receipt is `live`, so is everything
/// that was there. One that waited for void to connect says nothing of what
/// came after its message.
pub(super) fn apply_receipt(
    db: &Database,
    connection_id: &str,
    receipt: &Receipt,
    own_identity: &OwnIdentity,
    live: bool,
    now: i64,
) -> anyhow::Result<()> {
    // The phone sends one or the other, as the read receipts setting says. A
    // `read` of someone else is about a message of the user.
    let by_user = match receipt.r#type {
        ReceiptType::ReadSelf => true,
        ReceiptType::Read => {
            own_identity.is_own_address(&receipt.source.sender.to_non_ad().to_string())
        }
        _ => false,
    };
    if !by_user {
        return Ok(());
    }
    for id in &receipt.message_ids {
        let Some(message) = db.find_message_by_external_id(connection_id, id)? else {
            debug!(connection_id, message_id = %id, "read elsewhere, not in the store");
            continue;
        };
        let mut place = ReadPlace::from(&message);
        if live {
            let newest = db.newest_message(&message.conversation_id, true)?;
            let newest = newest.map_or(message.timestamp, |m| m.timestamp);
            place.timestamp = place.timestamp.max(newest.min(now - SEEN_MARGIN_SECS));
        }
        db.mark_read_up_to(&message.conversation_id, place)?;
    }
    Ok(())
}

/// The user chose "mark as read" or "mark as unread" on another device.
pub(super) fn apply_mark(
    db: &Database,
    connection_id: &str,
    update: &MarkChatAsReadUpdate,
) -> anyhow::Result<()> {
    let jid = jid_alias::canonical_chat_jid(db, connection_id, &update.jid.to_string(), None);
    let conversation_id = format!("wa_{connection_id}_{jid}");
    let Some(newest) = db.newest_message(&conversation_id, true)? else {
        return Ok(());
    };
    let range = update.action.message_range.as_ref();
    let up_to = range
        .and_then(|r| r.last_message_timestamp)
        .unwrap_or_else(|| update.timestamp.timestamp());
    if update.action.read.unwrap_or(false) {
        let place = ReadPlace {
            external_id: &newest.external_id,
            timestamp: newest.timestamp.min(up_to),
        };
        db.mark_read_up_to(&conversation_id, place)?;
    } else if !update.from_full_sync && newest.timestamp <= up_to {
        // Otherwise an old mark: the chat went on since.
        db.mark_unread_from(&conversation_id, ReadPlace::from(&newest))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "read_state_tests.rs"]
mod tests;
