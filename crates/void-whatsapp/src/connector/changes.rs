//! Edits and "delete for everyone" of messages sent earlier.
//!
//! WhatsApp sends both as a protocol message carrying the key of the original.
//! The content is end-to-end encrypted, so the server does not check it: any
//! member of a group can send one about anybody's message. What decides is who
//! sent the change, never what its key says: the author of the message, or for
//! a deletion an admin of the group.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;
use tracing::{debug, warn};
use wa_rs::client::Client;
use wa_rs::proto_helpers::MessageExt;
use wa_rs::types::message::MessageInfo;
use wa_rs::Jid;
use wa_rs_proto::whatsapp::message::protocol_message::Type;
use wa_rs_proto::whatsapp::web_message_info::StubType;
use wa_rs_proto::whatsapp::{Message as WaMessage, WebMessageInfo};

use void_core::db::{ChangeAuthor, ChangeOutcome, ChangeTarget, Database, MessageChange};

use super::extract::extract_text;
use super::jid_alias;
use super::mentions;
use super::self_chat::OwnIdentity;
use super::sync::live_chat_jid;

/// A change of an earlier message, as received.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReceivedChange {
    pub target_id: String,
    pub change: MessageChange,
    /// The author the key names, set by an admin deleting for someone else.
    key_participant: Option<String>,
}

/// The change `msg` makes to an earlier message, at `at` (the time of the
/// stanza, set by the server). `None` for any other message, including the
/// other protocol messages (disappearing-message settings, keys...).
pub(super) fn parse(msg: &WaMessage, at: i64) -> Option<ReceivedChange> {
    let protocol = msg.get_base_message().protocol_message.as_ref()?;
    let key = protocol.key.as_ref()?;
    let target_id = key.id.clone().filter(|id| !id.is_empty())?;
    // The raw field: `r#type()` reads a missing type as REVOKE, which is 0.
    let kind = protocol.r#type?;
    let change = if kind == Type::Revoke as i32 {
        MessageChange::Deleted { at }
    } else if kind == Type::MessageEdit as i32 {
        let edited = protocol.edited_message.as_deref()?;
        let body = extract_text(edited)?;
        MessageChange::Edited {
            mentions: Some(mentions::said(edited, &body)),
            body,
            at,
        }
    } else {
        return None;
    };
    Some(ReceivedChange {
        target_id,
        change,
        key_participant: key.participant.clone(),
    })
}

/// Whether `msg` is the new version of the message with its own id: an
/// `edited_message` wrapper around content, not around a protocol message.
pub(super) fn is_new_version(msg: &WaMessage) -> bool {
    let sent = msg
        .device_sent_message
        .as_ref()
        .and_then(|m| m.message.as_deref())
        .unwrap_or(msg);
    let shown = sent
        .ephemeral_message
        .as_ref()
        .and_then(|m| m.message.as_deref())
        .unwrap_or(sent);
    shown.edited_message.is_some()
}

/// Whether the history says this message was deleted for everyone.
pub(super) fn is_revoked_stub(message: &WebMessageInfo) -> bool {
    message
        .message_stub_type
        .is_some_and(|t| t == StubType::Revoke as i32 || t == StubType::AdminRevoke as i32)
}

/// The user of this account, under every id a stored message can have.
pub(super) fn own_author(identity: &OwnIdentity, connection_id: &str) -> ChangeAuthor {
    ChangeAuthor::Person {
        ids: [&identity.lid_jid, &identity.phone_jid]
            .into_iter()
            .flatten()
            .cloned()
            .chain([connection_id.to_string()])
            .collect(),
        is_me: true,
    }
}

/// Someone else, given the JIDs known for them, completed with their other
/// form (phone number or LID).
pub(super) fn other_author(
    db: &Database,
    connection_id: &str,
    jids: impl IntoIterator<Item = String>,
) -> ChangeAuthor {
    let mut ids: Vec<String> = Vec::new();
    for jid in jids {
        let bare = jid
            .parse::<Jid>()
            .map(|j| j.to_non_ad().to_string())
            .unwrap_or(jid);
        let alias = jid_alias::lookup(db, connection_id, &bare);
        for id in [Some(bare), alias].into_iter().flatten() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ChangeAuthor::Person { ids, is_me: false }
}

/// Who sent a live message.
pub(super) fn live_author(
    db: &Database,
    connection_id: &str,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
) -> ChangeAuthor {
    if info.source.is_from_me {
        return own_author(own_identity, connection_id);
    }
    let mut jids = vec![info.source.sender.to_string()];
    jids.extend(info.source.sender_alt.as_ref().map(Jid::to_string));
    if !info.source.is_group {
        jids.push(info.source.chat.to_string());
    }
    other_author(db, connection_id, jids)
}

fn is_group_chat(info: &MessageInfo) -> bool {
    info.source.chat.server == "g.us"
}

/// Whether the change is a deletion only an admin of the group may make.
pub(super) fn needs_admin(
    db: &Database,
    connection_id: &str,
    received: &ReceivedChange,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
) -> bool {
    if !is_group_chat(info)
        || info.source.is_from_me
        || !matches!(received.change, MessageChange::Deleted { .. })
    {
        return false;
    }
    let sender = live_author(db, connection_id, info, own_identity);
    match db.find_message_by_external_id(connection_id, &received.target_id) {
        Ok(Some(stored)) => !stored.is_deleted() && !sender.may_change(&stored),
        Ok(None) => received.key_participant.as_ref().is_some_and(|author| {
            let named = other_author(db, connection_id, [author.clone()]);
            match (&sender, &named) {
                (ChangeAuthor::Person { ids, .. }, ChangeAuthor::Person { ids: named, .. }) => {
                    !ids.iter().any(|id| named.contains(id))
                }
                _ => true,
            }
        }),
        Err(_) => false,
    }
}

/// Apply a change received live. `sender_is_admin`: WhatsApp said that the
/// sender is an admin of the group.
pub(super) fn apply_live(
    db: &Database,
    connection_id: &str,
    received: &ReceivedChange,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
    sender_is_admin: bool,
) -> anyhow::Result<ChangeOutcome> {
    // My own devices only send a deletion I am allowed to make.
    let any_message = matches!(received.change, MessageChange::Deleted { .. })
        && is_group_chat(info)
        && (sender_is_admin || info.source.is_from_me);
    let author = if any_message {
        ChangeAuthor::Trusted
    } else {
        live_author(db, connection_id, info, own_identity)
    };
    let chat_jid = live_chat_jid(db, connection_id, info, own_identity);
    apply(db, connection_id, &chat_jid, received, &author)
}

/// Apply a change to a message of the chat `chat_jid`.
pub(super) fn apply(
    db: &Database,
    connection_id: &str,
    chat_jid: &str,
    received: &ReceivedChange,
    author: &ChangeAuthor,
) -> anyhow::Result<ChangeOutcome> {
    let mut change = received.change.clone();
    if let MessageChange::Edited {
        body,
        mentions: Some(said),
        ..
    } = &mut change
    {
        mentions::complete(db, connection_id, body, said);
    }
    let outcome = db.apply_message_change(
        ChangeTarget {
            connection_id,
            external_id: &received.target_id,
            conversation_id: &format!("wa_{connection_id}_{chat_jid}"),
        },
        author,
        &change,
    )?;
    if outcome == ChangeOutcome::Refused {
        warn!(connection_id, message_id = %received.target_id,
            "ignored the edit or deletion of a WhatsApp message by someone who may not change it");
    } else {
        debug!(connection_id, message_id = %received.target_id, ?outcome, "WhatsApp message changed");
    }
    Ok(outcome)
}

/// A known admin stays one for this long.
const ADMIN_TTL: Duration = Duration::from_secs(10 * 60);
/// WhatsApp is asked about a group at most once per this period, whatever its
/// members send.
const MIN_QUERY_INTERVAL: Duration = Duration::from_secs(60);
pub(super) const QUERY_TIMEOUT: Duration = Duration::from_secs(20);

/// Admins of the groups where one deleted somebody else's message.
#[derive(Default)]
pub(super) struct GroupAdmins {
    known: tokio::sync::Mutex<HashMap<String, (Instant, Vec<String>)>>,
}

impl GroupAdmins {
    /// Whether the sender of `info` is an admin of its group. `false` when
    /// WhatsApp does not answer: the message stays.
    pub(super) async fn is_sender_admin(&self, client: &Client, info: &MessageInfo) -> bool {
        let sender: Vec<String> = [Some(&info.source.sender), info.source.sender_alt.as_ref()]
            .into_iter()
            .flatten()
            .map(|j| j.to_non_ad().to_string())
            .collect();
        let group = &info.source.chat;
        self.check(&group.to_string(), &sender, || async {
            let groups = client.groups();
            let metadata =
                tokio::time::timeout(QUERY_TIMEOUT, groups.get_metadata(group)).await??;
            Ok(metadata
                .participants
                .into_iter()
                .filter(|p| p.is_admin)
                .flat_map(|p| [Some(p.jid), p.phone_number])
                .flatten()
                .map(|j| j.to_non_ad().to_string())
                .collect())
        })
        .await
    }

    async fn check<F>(&self, group: &str, sender: &[String], query: impl FnOnce() -> F) -> bool
    where
        F: Future<Output = anyhow::Result<Vec<String>>>,
    {
        // Held during the query: ten deletions at once ask once.
        let mut known = self.known.lock().await;
        let is_admin = |admins: &[String]| sender.iter().any(|id| admins.contains(id));
        if let Some((at, admins)) = known.get(group) {
            let age = at.elapsed();
            if (is_admin(admins) && age < ADMIN_TTL) || age < MIN_QUERY_INTERVAL {
                return is_admin(admins);
            }
        }
        let admins = query().await.unwrap_or_else(|e| {
            warn!(group, error = %e, "could not read the admins of a WhatsApp group: a deletion is ignored");
            Vec::new()
        });
        let answer = is_admin(&admins);
        known.insert(group.to_string(), (Instant::now(), admins));
        answer
    }
}

#[cfg(test)]
#[path = "changes_tests.rs"]
mod tests;
