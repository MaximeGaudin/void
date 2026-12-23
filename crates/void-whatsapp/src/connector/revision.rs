//! Edits and "delete for everyone" of messages already stored.
//!
//! WhatsApp sends both as a protocol message naming the original one. Nothing
//! is ever inserted here: a change to a message that is not stored is dropped.

use tracing::debug;
use wa_rs::proto_helpers::MessageExt;
use wa_rs::types::message::MessageInfo;
use wa_rs_binary::jid::JidExt;
use wa_rs_proto::whatsapp::message::protocol_message::Type;
use wa_rs_proto::whatsapp::Message as WaMessage;

use void_core::db::Database;
use void_core::models::Message;

use super::extract::extract_text;
use super::jid_alias;
use super::self_chat::OwnIdentity;

/// Metadata key: epoch seconds of the last edit, as for iMessage.
const EDITED_AT: &str = "edited_at";

pub(super) enum Change<'a> {
    Revoke,
    Edit {
        content: &'a WaMessage,
        /// Epoch seconds, when WhatsApp says.
        at: Option<i64>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Applied,
    Ignored,
    /// Someone deletes another person's message in a group, which only an
    /// admin may do. Nothing was changed.
    NeedsAdmin,
}

/// The change `msg` asks for and the id of the message it is about.
pub(super) fn change_of(msg: &WaMessage) -> Option<(&str, Change<'_>)> {
    let protocol = msg.get_base_message().protocol_message.as_deref()?;
    let target = protocol.key.as_ref()?.id.as_deref()?;
    let change = match Type::try_from(protocol.r#type?).ok()? {
        Type::Revoke => Change::Revoke,
        Type::MessageEdit => Change::Edit {
            content: protocol.edited_message.as_deref()?,
            at: protocol.timestamp_ms.map(|ms| ms / 1000),
        },
        _ => return None,
    };
    Some((target, change))
}

/// Apply the change `msg` asks for to the stored message.
///
/// The text of the message is encrypted, so WhatsApp's servers cannot check
/// that its sender may do this: the target must be in the same chat, an edit
/// must come from its author, and a deletion from its author or a group admin
/// (`by_admin`, which the caller looks up on [`Outcome::NeedsAdmin`]).
pub(super) fn apply(
    db: &Database,
    connection_id: &str,
    msg: &WaMessage,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
    by_admin: bool,
) -> anyhow::Result<Outcome> {
    let Some((target, change)) = change_of(msg) else {
        return Ok(Outcome::Ignored);
    };
    let Some(stored) = db.find_message_by_external_id(connection_id, target)? else {
        debug!(target, "edited or deleted message not stored, skipping");
        return Ok(Outcome::Ignored);
    };
    let chat_jid = super::sync::chat_jid_of(db, connection_id, info, own_identity);
    if stored.conversation_id != format!("wa_{connection_id}_{chat_jid}") {
        debug!(target, "edit or deletion from another chat, skipping");
        return Ok(Outcome::Ignored);
    }
    let by_author = is_author(db, connection_id, &stored, info, own_identity);
    match change {
        Change::Revoke => {
            // My own devices only offer this on others' messages to an admin.
            let in_group = info.source.chat.is_group();
            if !by_author && !(in_group && (by_admin || info.source.is_from_me)) {
                return Ok(if in_group {
                    Outcome::NeedsAdmin
                } else {
                    Outcome::Ignored
                });
            }
            db.delete_message_by_external_id(connection_id, target)?;
            debug!(target, "deleted a message that was deleted for everyone");
            Ok(Outcome::Applied)
        }
        Change::Edit { content, at } => {
            let Some(body) = extract_text(content).filter(|_| by_author) else {
                debug!(target, "edit without text or not by the author, skipping");
                return Ok(Outcome::Ignored);
            };
            edit(
                db,
                stored,
                body,
                at.unwrap_or_else(|| info.timestamp.timestamp()),
            )
        }
    }
}

/// Replace the text of a stored message. An edit of a photo's caption does
/// not always repeat what is needed to download it, so the rest is kept.
fn edit(db: &Database, stored: Message, body: String, at: i64) -> anyhow::Result<Outcome> {
    let mut metadata = stored
        .metadata
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    if metadata[EDITED_AT].as_i64().is_some_and(|last| last > at) {
        return Ok(Outcome::Ignored);
    }
    metadata[EDITED_AT] = at.into();
    // Left out, they are kept as they are when the row is written.
    if let Some(metadata) = metadata.as_object_mut() {
        metadata.remove("reactions");
    }
    db.upsert_message(&Message {
        body: Some(body),
        metadata: Some(metadata),
        ..stored
    })?;
    Ok(Outcome::Applied)
}

/// Whether the sender of `info` wrote `stored`, a message of the same chat.
fn is_author(
    db: &Database,
    connection_id: &str,
    stored: &Message,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
) -> bool {
    let mine = is_mine(connection_id, stored, own_identity);
    if info.source.is_from_me || mine {
        return info.source.is_from_me && mine;
    }
    if !info.source.is_group {
        // Only the other person of the chat is left, under any address.
        return true;
    }
    let sender = info.source.sender.to_non_ad().to_string();
    let alt = info
        .source
        .sender_alt
        .as_ref()
        .map(|jid| jid.to_non_ad().to_string());
    stored.sender == sender
        || alt.as_ref() == Some(&stored.sender)
        || jid_alias::lookup(db, connection_id, &sender).as_ref() == Some(&stored.sender)
}

/// Whether I wrote `stored`, also when it was stored before my addresses were
/// known (its sender is then the connection id).
pub(super) fn is_mine(connection_id: &str, stored: &Message, own_identity: &OwnIdentity) -> bool {
    stored
        .metadata
        .as_ref()
        .is_some_and(|m| m["is_from_me"] == true)
        || stored.sender == connection_id
        || own_identity.is_own_address(&stored.sender)
}
