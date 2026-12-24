//! What a quoted reply says about the message it answers.

use wa_rs::Jid;
use wa_rs_binary::jid::JidExt;
use wa_rs_proto::whatsapp::{ContextInfo, Message as WaMessage};

use void_core::db::Database;
use void_core::models::Message;

use super::jid_alias;
use super::self_chat::OwnIdentity;

/// The quote of message `id` for a reply in `chat_jid`, sent to `to`.
///
/// The recipient's phone shows the author and text given here when it does
/// not have the message itself. Both come from the store; what is not known
/// there is left out.
pub(crate) fn quote_context(
    db: Option<&Database>,
    connection_id: &str,
    own_identity: &OwnIdentity,
    chat_jid: &str,
    to: &Jid,
    id: String,
) -> ContextInfo {
    let stored = db
        .and_then(|db| {
            Some((
                db,
                db.find_message_by_external_id(connection_id, &id).ok()??,
            ))
        })
        // Never copy text from one chat into another.
        .filter(|(db, message)| is_in_chat(db, connection_id, own_identity, message, chat_jid))
        .map(|(_, message)| message);
    let participant = stored
        .as_ref()
        .and_then(|message| author(connection_id, own_identity, message, to));
    let quoted_message = stored.and_then(|m| m.body).map(|body| {
        Box::new(WaMessage {
            conversation: Some(body),
            ..Default::default()
        })
    });
    ContextInfo {
        stanza_id: Some(id),
        participant,
        quoted_message,
        ..Default::default()
    }
}

fn is_in_chat(
    db: &Database,
    connection_id: &str,
    own_identity: &OwnIdentity,
    message: &Message,
    chat_jid: &str,
) -> bool {
    let is = |jid: &str| message.conversation_id == format!("wa_{connection_id}_{jid}");
    is(chat_jid)
        || jid_alias::lookup(db, connection_id, chat_jid).is_some_and(|jid| is(&jid))
        || (own_identity.is_own_address(chat_jid) && own_identity.self_chat_jid().is_some_and(is))
}

/// The author of `message`, under the kind of address the chat uses.
fn author(
    connection_id: &str,
    own_identity: &OwnIdentity,
    message: &Message,
    to: &Jid,
) -> Option<String> {
    let is_mine = is_mine(connection_id, message, own_identity);
    if to.is_group() {
        let author = if is_mine {
            own_identity.own_sender(connection_id)
        } else {
            message.sender.clone()
        };
        // Neither a person's address when the author is not known.
        return Some(author).filter(|a| a.ends_with("@lid") || a.ends_with("@s.whatsapp.net"));
    }
    if !is_mine {
        return Some(to.to_string());
    }
    if to.is_lid() {
        own_identity.lid_jid.clone()
    } else {
        own_identity.phone_jid.clone()
    }
}

/// Whether I wrote `stored`, also when it was stored before my addresses were
/// known (its sender is then the connection id).
fn is_mine(connection_id: &str, stored: &Message, own_identity: &OwnIdentity) -> bool {
    stored
        .metadata
        .as_ref()
        .is_some_and(|m| m["is_from_me"] == true)
        || stored.sender == connection_id
        || own_identity.is_own_address(&stored.sender)
}
