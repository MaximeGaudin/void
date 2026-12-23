//! Whether the user's own messages arrived and were read, from the receipts
//! of the other people. void sends none here, and the receipts of the user's
//! other devices are left out: they say what the user did.
//!
//! wa-rs 0.2 gives the first id of a receipt that names several messages, and
//! drops the others. Opening a direct chat reads all of it, so there a read
//! receipt also counts for the messages it follows. In a group the other ids
//! are lost.

use serde_json::{json, Value};
use tracing::debug;
use wa_rs::types::events::Receipt;
use wa_rs::types::presence::ReceiptType;
use wa_rs::Jid;
use wa_rs_proto::whatsapp::web_message_info::Status;
use wa_rs_proto::whatsapp::WebMessageInfo;

use void_core::db::{ChangeOutcome, Database, ReceiptTarget};
use void_core::models::{Delivery, DeliveryStatus, Message, Reader, DELIVERY, MAX_READERS};

use super::jid_alias;
use super::self_chat::OwnIdentity;

/// Own messages of a direct chat looked at when the person reads it.
const READ_AT_ONCE: usize = 100;

/// The status of a message WhatsApp has just taken.
pub(super) fn sent(at: i64, is_group: bool) -> Delivery {
    for_chat(Delivery::new(DeliveryStatus::Sent, Some(at)), is_group)
}

fn for_chat(delivery: Delivery, is_group: bool) -> Delivery {
    if is_group {
        delivery.with_readers(Vec::new())
    } else {
        delivery
    }
}

pub(super) fn with_delivery(metadata: Option<Value>, delivery: Option<Delivery>) -> Option<Value> {
    let Some(delivery) = delivery else {
        return metadata;
    };
    let mut metadata = metadata.unwrap_or_else(|| json!({}));
    metadata[DELIVERY] = json!(delivery);
    Some(metadata)
}

/// What a receipt of someone else says. `None` for the other kinds: those of
/// the user's devices, and `inactive`, which phones do not show as delivered.
fn status_of(kind: &ReceiptType) -> Option<DeliveryStatus> {
    match kind {
        ReceiptType::Delivered => Some(DeliveryStatus::Delivered),
        // How wa-rs names a receipt without a type.
        ReceiptType::Other(kind) if kind == "delivery" => Some(DeliveryStatus::Delivered),
        ReceiptType::Read | ReceiptType::Played => Some(DeliveryStatus::Read),
        _ => None,
    }
}

fn bare(jid: &str) -> String {
    jid.parse::<Jid>()
        .map(|j| j.to_non_ad().to_string())
        .unwrap_or_else(|_| jid.to_string())
}

/// The name of the direct chat with the person.
fn chat_name(db: &Database, connection_id: &str, ids: &[String]) -> Option<String> {
    ids.iter().find_map(|jid| {
        let chat = db.get_conversation(&format!("wa_{connection_id}_{jid}"));
        chat.ok()
            .flatten()?
            .name
            .filter(|name| !name.is_empty() && !ids.contains(name))
    })
}

/// `jid`, and the other form of it when it is known.
fn forms(db: &Database, connection_id: &str, jid: String) -> Vec<String> {
    let alias = jid_alias::lookup(db, connection_id, &jid);
    std::iter::once(jid).chain(alias).collect()
}

pub(super) fn apply(
    db: &Database,
    connection_id: &str,
    receipt: &Receipt,
    own_identity: &OwnIdentity,
) -> anyhow::Result<()> {
    let Some(status) = status_of(&receipt.r#type) else {
        return Ok(());
    };
    let chat = receipt.source.chat.to_non_ad();
    let person = receipt.source.sender.to_non_ad();
    let is_group = chat.server == "g.us";
    // A group receipt without its participant does not say whose it is.
    let is_person = matches!(person.server.as_str(), "s.whatsapp.net" | "lid");
    let person = person.to_string();
    if !is_person || !is_group && chat.to_string() != person || own_identity.is_own_address(&person)
    {
        return Ok(());
    }
    let person = forms(db, connection_id, person);
    let chats = if is_group {
        vec![chat.to_string()]
    } else {
        person.clone()
    };
    let conversations: Vec<String> = chats
        .iter()
        .map(|jid| format!("wa_{connection_id}_{jid}"))
        .collect();
    let at = Some(receipt.timestamp.timestamp());

    for id in &receipt.message_ids {
        let stored = db.find_message_by_external_id(connection_id, id)?;
        let mut delivery = for_chat(Delivery::new(status, at), is_group);
        if is_group && status == DeliveryStatus::Read {
            let reader = reader(db, connection_id, &conversations[0], &person, &stored, at)?;
            delivery = delivery.with_readers(vec![reader]);
        }
        let target = ReceiptTarget {
            connection_id,
            external_id: id,
            conversation_ids: &conversations,
            any_direct: !is_group && chats.len() == 1,
        };
        let outcome = db.apply_receipt(&target, &delivery)?;
        debug!(connection_id, message_id = %id, ?status, ?outcome, "WhatsApp receipt");
        if is_group || receipt.r#type != ReceiptType::Read || outcome == ChangeOutcome::Refused {
            continue;
        }
        let up_to = stored.as_ref().map(|m| m.timestamp);
        let seen = |m: &Message| {
            let now = m.delivery().map(|d| d.status);
            let read = match now {
                Some(DeliveryStatus::Delivered) => true,
                Some(DeliveryStatus::Failed) => false,
                _ => up_to.is_some_and(|up_to| m.timestamp <= up_to),
            };
            // One stored before void followed the status was read some day.
            read.then(|| Delivery::new(status, at.filter(|_| now.is_some())))
        };
        let conversations = match &stored {
            Some(message) => std::slice::from_ref(&message.conversation_id),
            None => conversations.as_slice(),
        };
        for conversation in conversations {
            db.advance_own_messages(conversation, READ_AT_ONCE, seen)?;
        }
    }
    Ok(())
}

/// Who read a message of the group `conversation`: under the id they are
/// already listed with, if they are.
fn reader(
    db: &Database,
    connection_id: &str,
    conversation: &str,
    person: &[String],
    stored: &Option<Message>,
    at: Option<i64>,
) -> anyhow::Result<Reader> {
    let listed = stored
        .as_ref()
        .and_then(|m| m.delivery()?.read_by)
        .and_then(|readers| readers.into_iter().find(|r| person.contains(&r.id)));
    if let Some(listed) = listed {
        return Ok(listed);
    }
    let name = match db.recent_sender_name(conversation, person)? {
        Some(name) => Some(name),
        None => chat_name(db, connection_id, person),
    };
    Ok(Reader {
        id: person[0].clone(),
        name,
        at,
    })
}

/// What the phone's history says of a message of the user.
pub(super) fn of_history(
    db: &Database,
    connection_id: &str,
    message: &WebMessageInfo,
    is_group: bool,
    own_identity: &OwnIdentity,
) -> Option<Delivery> {
    if message.key.from_me != Some(true) {
        return None;
    }
    let others: Vec<_> = message
        .user_receipt
        .iter()
        .filter(|r| !own_identity.is_own_address(&bare(&r.user_jid)))
        .collect();
    let time = |at: Option<i64>| at.filter(|at| *at > 0);
    let read_at = |r: &wa_rs_proto::whatsapp::UserReceipt| {
        time(r.read_timestamp).or_else(|| time(r.played_timestamp))
    };
    let first_read = others.iter().filter_map(|r| read_at(r)).min();
    let first_delivered = others
        .iter()
        .filter_map(|r| time(r.receipt_timestamp))
        .min();

    let said = match message.status.and_then(|s| Status::try_from(s).ok()) {
        Some(Status::Error) => Some(DeliveryStatus::Failed),
        Some(Status::ServerAck) => Some(DeliveryStatus::Sent),
        Some(Status::DeliveryAck) => Some(DeliveryStatus::Delivered),
        Some(Status::Read | Status::Played) => Some(DeliveryStatus::Read),
        Some(Status::Pending) | None => None,
    };
    let shown = first_read
        .map(|_| DeliveryStatus::Read)
        .or(first_delivered.map(|_| DeliveryStatus::Delivered));
    let status = said.max(shown)?;
    let at = match status {
        DeliveryStatus::Sent => message.message_timestamp.map(|t| t as i64),
        DeliveryStatus::Failed => None,
        DeliveryStatus::Delivered => first_delivered,
        DeliveryStatus::Read => first_read,
    };
    let delivery = Delivery::new(status, at);
    if !is_group {
        return Some(delivery);
    }
    let mut readers: Vec<Reader> = others
        .iter()
        .filter_map(|r| {
            let at = read_at(r)?;
            let person = forms(db, connection_id, bare(&r.user_jid));
            Some(Reader {
                name: chat_name(db, connection_id, &person),
                id: person.into_iter().next()?,
                at: Some(at),
            })
        })
        .collect();
    readers.sort_by_key(|r| r.at);
    readers.truncate(MAX_READERS);
    Some(delivery.with_readers(readers))
}

#[cfg(test)]
#[path = "receipts_tests.rs"]
mod tests;
