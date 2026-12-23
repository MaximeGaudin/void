//! Received invitations to connect, as conversations of one message.
//!
//! The metadata of the conversation says what void knows of the invitation.
//! `pending: true` keeps it from being deleted by `retention_days`; it ends,
//! with the invitation out of the inbox, once LinkedIn no longer lists it.
//! Archiving it in void changes neither that nor anything on LinkedIn.

use std::collections::HashSet;

use serde_json::{json, Value};
use void_core::db::{ChangeKind, Database, NewChange, RemoteChange};
pub use void_core::hooks::InvitationAnswer as Answer;
use void_core::models::{Conversation, ConversationKind, Message};

use crate::voyager::MutualConnections;
use crate::CONNECTOR_ID;

/// `metadata.source` of the conversation and of its message.
pub const SOURCE: &str = "linkedin_invitation";

/// `sync_state` prefix of the key that LinkedIn wants with an answer. Not in
/// the metadata, which every command shows.
const SECRET_KEY_PREFIX: &str = "linkedin_invitation_secret_";

/// Between two listings.
pub(super) const EVERY_MS: i64 = 2 * 3600 * 1000;

#[derive(Debug, Clone, Default)]
pub(super) struct Invitation {
    pub id: String,
    pub secret: Option<String>,
    pub member_id: Option<String>,
    pub name: Option<String>,
    pub headline: Option<String>,
    pub profile_url: Option<String>,
    pub avatar_url: Option<String>,
    pub note: Option<String>,
    /// Unix seconds.
    pub sent_at: Option<i64>,
    /// Only known without Unipile.
    pub mutual: Option<MutualConnections>,
}

/// Whether the external id of a conversation is one of an invitation.
pub(super) fn is_invitation(connection_id: &str, external_id: &str) -> bool {
    external_id.starts_with(&format!("linkedin_{connection_id}_invitation_"))
}

/// An invitation has no one to write to yet.
pub(super) fn refuse_message(connection_id: &str, external_id: &str) -> anyhow::Result<()> {
    if is_invitation(connection_id, external_id) {
        anyhow::bail!(
            "this is an invitation to connect, not a conversation: accept it first with \
             `void linkedin invitations accept`"
        );
    }
    Ok(())
}

fn field<'a>(conversation: &'a Conversation, name: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    let metadata = conversation.metadata.as_ref();
    metadata.and_then(|m| m.get(name)).unwrap_or(&NULL)
}

pub fn is_pending(conversation: &Conversation) -> bool {
    field(conversation, "source") == SOURCE && field(conversation, "pending") == true
}

/// The invitations still waiting for an answer, most recent first.
pub fn pending(db: &Database, connection_id: Option<&str>) -> anyhow::Result<Vec<Conversation>> {
    let mut all = db.list_conversations(connection_id, Some(CONNECTOR_ID), i64::MAX, true)?;
    all.retain(is_pending);
    Ok(all)
}

/// The invitations an answer can be given to: the pending ones, and those whose
/// answer has not reached LinkedIn yet.
pub fn answerable(db: &Database, connection_id: Option<&str>) -> anyhow::Result<Vec<Conversation>> {
    let mut found = Vec::new();
    for c in db.list_conversations(connection_id, Some(CONNECTOR_ID), i64::MAX, true)? {
        if is_pending(&c) || field(&c, "source") == SOURCE && waiting_answer(db, &c.id)?.is_some() {
            found.push(c);
        }
    }
    Ok(found)
}

/// The answer of an invitation that LinkedIn does not have yet.
fn waiting_answer(db: &Database, conversation_id: &str) -> anyhow::Result<Option<RemoteChange>> {
    let change = db.remote_change(conversation_id)?;
    Ok(change.filter(|c| c.kind.is_answer() && c.is_waiting()))
}

pub fn secret(db: &Database, conversation: &Conversation) -> anyhow::Result<Option<String>> {
    let id = field(conversation, "invitation_id")
        .as_str()
        .unwrap_or_default();
    let key = format!("{SECRET_KEY_PREFIX}{id}");
    if let Some(secret) = db.get_sync_state(&conversation.connection_id, &key)? {
        return Ok(Some(secret));
    }
    // Forgotten once answered, but for the answer that waits.
    let waiting = waiting_answer(db, &conversation.id)?;
    let data = waiting.and_then(|c| c.data);
    Ok(data.and_then(|d| d["secret"].as_str().map(str::to_string)))
}

/// The answer to give on LinkedIn, for [`void_core::remote_changes::request`].
pub fn answer_change(conversation: &Conversation, secret: &str, answer: Answer) -> NewChange {
    NewChange {
        conversation_id: conversation.id.clone(),
        connection_id: conversation.connection_id.clone(),
        external_id: conversation.external_id.clone(),
        kind: match answer {
            Answer::Accept => ChangeKind::Accept,
            Answer::Ignore => ChangeKind::Ignore,
        },
        data: Some(json!({"id": field(conversation, "invitation_id"), "secret": secret})),
        archived_up_to: 0,
        from_inbox: false,
        reaction: None,
    }
}

/// What `void inbox` shows: who asks, then their note.
fn body(invitation: &Invitation) -> String {
    let mut body = "Invitation to connect".to_string();
    let mutual = invitation.mutual.as_ref().map(|m| {
        let named = match m.names.join(", ") {
            names if names.is_empty() => String::new(),
            names if m.count > m.names.len() as i64 => format!(", including {names}"),
            names => format!(": {names}"),
        };
        let s = if m.count == 1 { "" } else { "s" };
        format!("{} mutual connection{s}{named}", m.count)
    });
    for line in [&invitation.headline, &mutual, &invitation.profile_url]
        .into_iter()
        .flatten()
    {
        body.push('\n');
        body.push_str(line);
    }
    if let Some(note) = &invitation.note {
        body.push_str("\n\n");
        body.push_str(note);
    }
    body
}

/// Store a listed invitation. One already there is left as the user left it,
/// archived or not.
pub(super) fn store(
    db: &Database,
    connection_id: &str,
    invitation: &Invitation,
) -> anyhow::Result<()> {
    let id = format!("{connection_id}-invitation-{}", invitation.id);
    let external_id = format!("linkedin_{connection_id}_invitation_{}", invitation.id);
    let message_external_id = format!("{external_id}_message");
    let known = db.get_conversation(&id)?;
    let answer = db.remote_change(&id)?.filter(|c| c.kind.is_answer());
    let answered = match answer {
        // LinkedIn does not have the answer yet.
        Some(change) if change.is_waiting() => true,
        // It refused the answer and still lists the invitation: ask again.
        Some(_) => false,
        // Answered with void: LinkedIn may list it a little longer.
        None => known
            .as_ref()
            .is_some_and(|c| !field(c, "answer").is_null()),
    };
    if answered {
        return Ok(());
    }
    if let Some(secret) = &invitation.secret {
        let key = format!("{SECRET_KEY_PREFIX}{}", invitation.id);
        if db.get_sync_state(connection_id, &key)?.as_ref() != Some(secret) {
            db.set_sync_state(connection_id, &key, secret)?;
        }
    }
    let body = body(invitation);
    let stored = db.find_message_by_external_id(connection_id, &message_external_id)?;
    let sent_at = invitation
        .sent_at
        .unwrap_or_else(|| chrono::Utc::now().timestamp());
    let metadata = json!({
        "source": SOURCE,
        "pending": true,
        "invitation_id": invitation.id,
        "member_id": invitation.member_id,
        "headline": invitation.headline,
        "profile_url": invitation.profile_url,
        "avatar_url": invitation.avatar_url,
        "note": invitation.note,
        "sent_at": sent_at,
        "mutual_connections": invitation.mutual.as_ref().map(|m| json!({
            "count": m.count,
            "names": m.names,
        })),
    });
    if let (Some(known), Some(message)) = (known.as_ref().filter(|c| is_pending(c)), &stored) {
        if message.body.as_ref() != Some(&body) {
            // Stored by a version that showed less, or changed since.
            db.upsert_conversation(&Conversation {
                metadata: Some(metadata),
                ..known.clone()
            })?;
            db.upsert_message(&Message {
                body: Some(body),
                ..message.clone()
            })?;
        }
        return Ok(());
    }

    db.upsert_conversation(&Conversation {
        id: id.clone(),
        connection_id: connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id: external_id.clone(),
        name: invitation.name.clone(),
        kind: ConversationKind::Dm,
        last_message_at: Some(sent_at),
        // Its message, below.
        unread_count: Some(0),
        is_muted: false,
        metadata: Some(metadata),
    })?;
    if stored.is_some() {
        // It had only been missing from the last listing.
        if !known.is_some_and(|c| field(&c, "was_archived") == true) {
            db.set_conversation_archived(&id, false)?;
        }
        db.set_unread_count(&id, 1)?;
        return Ok(());
    }
    let name = invitation.name.as_deref().unwrap_or("someone");
    let message = Message {
        sender: invitation.member_id.clone().unwrap_or_default(),
        sender_name: invitation.name.clone(),
        sender_avatar_url: invitation.avatar_url.clone(),
        body: Some(body),
        timestamp: sent_at,
        metadata: Some(json!({
            "source": SOURCE,
            "invitation_id": invitation.id,
            "author_name": invitation.name,
            "author_headline": invitation.headline,
            "author_profile_url": invitation.profile_url,
        })),
        context_id: Some(external_id),
        is_from_me: Some(false),
        ..Message::new(
            CONNECTOR_ID,
            connection_id,
            &id,
            format!("{id}-message"),
            message_external_id,
        )
    };
    if db.upsert_message(&message)? {
        void_core::status!("[linkedin:{connection_id}] (new) invitation to connect from {name}");
    }
    Ok(())
}

/// Take out of the inbox the pending invitations that a complete listing
/// lacks: they were answered or withdrawn elsewhere.
pub(super) fn end_unlisted(
    db: &Database,
    connection_id: &str,
    listed: &HashSet<String>,
) -> anyhow::Result<()> {
    for conversation in pending(db, Some(connection_id))? {
        let id = field(&conversation, "invitation_id").as_str();
        if id.is_some_and(|id| !listed.contains(id)) {
            end(db, conversation, None)?;
        }
    }
    Ok(())
}

/// Mark an invitation as no longer pending, answered with void or elsewhere.
/// Another answer to one already answered only replaces the first.
pub fn end(
    db: &Database,
    mut conversation: Conversation,
    answer: Option<Answer>,
) -> anyhow::Result<()> {
    let message = db.last_message_in_conversation(&conversation.id)?;
    if let Some(message) = &message {
        db.delete_snooze_for_message(message)?;
    }
    let was_archived = match field(&conversation, "was_archived").as_bool() {
        Some(before) if !is_pending(&conversation) => before,
        _ => message.is_some_and(|m| m.is_archived),
    };
    db.set_conversation_archived(&conversation.id, true)?;
    let id = field(&conversation, "invitation_id").as_str();
    let secret_key = format!("{SECRET_KEY_PREFIX}{}", id.unwrap_or_default());
    if let Some(Value::Object(metadata)) = &mut conversation.metadata {
        metadata.insert("pending".into(), false.into());
        metadata.insert("was_archived".into(), was_archived.into());
        if let Some(answer) = answer {
            metadata.insert("answer".into(), answer.as_str().into());
        }
    }
    conversation.unread_count = None;
    db.upsert_conversation(&conversation)?;
    db.set_unread_count(&conversation.id, 0)?;
    db.retain_sync_state(&conversation.connection_id, |key| key != secret_key)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invitation(id: &str) -> Invitation {
        Invitation {
            id: id.into(),
            secret: Some("s3cret".into()),
            member_id: Some("ACoBOB".into()),
            name: Some("Bob Lee".into()),
            note: Some("Hi!".into()),
            sent_at: Some(1_000),
            ..Default::default()
        }
    }

    fn archived(db: &Database, id: &str) -> bool {
        let message = db.get_message_exact(&format!("li-invitation-{id}-message"));
        message.unwrap().unwrap().is_archived
    }

    /// The agent of a hook limited to some connections sees the database
    /// through views: the end of an answered invitation must still be stored.
    #[test]
    fn an_answer_is_stored_through_a_restricted_database() {
        let db = Database::open_in_memory().unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        db.restrict_to_connections(&["li".to_string()]).unwrap();
        let conv = pending(&db, None).unwrap().remove(0);
        end(&db, conv, Some(Answer::Accept)).unwrap();
        assert!(pending(&db, None).unwrap().is_empty());
        assert!(archived(&db, "1"));
    }

    #[test]
    fn an_invitation_stays_until_it_is_no_longer_listed() {
        let db = Database::open_in_memory().unwrap();
        for id in ["1", "2"] {
            store(&db, "li", &invitation(id)).unwrap();
        }
        let conv = db.get_conversation("li-invitation-1").unwrap().unwrap();
        assert_eq!(secret(&db, &conv).unwrap().as_deref(), Some("s3cret"));
        assert!(!conv.metadata.unwrap().to_string().contains("s3cret"));
        let message = db
            .get_message_exact("li-invitation-1-message")
            .unwrap()
            .unwrap();
        assert_eq!(
            message.body.as_deref(),
            Some("Invitation to connect\n\nHi!")
        );
        assert_eq!(message.metadata.unwrap()["source"], SOURCE);

        // Archived in void only: still pending, and never brought back.
        db.set_conversation_archived("li-invitation-1", true)
            .unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        assert!(archived(&db, "1"));
        db.prune_messages_before(2_000).unwrap();
        assert_eq!(pending(&db, Some("li")).unwrap().len(), 2);

        let listed = HashSet::from(["1".to_string()]);
        end_unlisted(&db, "li", &listed).unwrap();
        assert!(archived(&db, "2"));
        assert_eq!(pending(&db, None).unwrap().len(), 1);
        // Listed again: it was only missing.
        store(&db, "li", &invitation("2")).unwrap();
        assert!(!archived(&db, "2"));

        // Unless the user had archived it.
        end_unlisted(&db, "li", &HashSet::new()).unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        assert!(archived(&db, "1"));

        end_unlisted(&db, "li", &HashSet::new()).unwrap();
        db.prune_messages_before(2_000).unwrap();
        assert!(db.get_conversation("li-invitation-1").unwrap().is_none());
    }

    #[test]
    fn the_message_says_who_asks_also_once_stored() {
        let db = Database::open_in_memory().unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        db.set_conversation_archived("li-invitation-1", true)
            .unwrap();
        let detailed = Invitation {
            headline: Some("CTO at Example".into()),
            profile_url: Some("https://www.linkedin.com/in/bob".into()),
            mutual: Some(MutualConnections {
                count: 4,
                names: vec!["Ada Roe".into()],
            }),
            ..invitation("1")
        };
        store(&db, "li", &detailed).unwrap();
        let message = db.get_message_exact("li-invitation-1-message");
        let message = message.unwrap().unwrap();
        assert_eq!(
            message.body.unwrap(),
            "Invitation to connect\nCTO at Example\n4 mutual connections, including Ada Roe\n\
             https://www.linkedin.com/in/bob\n\nHi!"
        );
        assert!(message.is_archived, "the user's choice is kept");
        let conv = pending(&db, None).unwrap().remove(0);
        assert_eq!(field(&conv, "mutual_connections")["count"], 4);
        assert_eq!(field(&conv, "headline"), "CTO at Example");
    }

    #[test]
    fn an_answered_invitation_does_not_come_back() {
        let db = Database::open_in_memory().unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        let conv = pending(&db, None).unwrap().remove(0);
        end(&db, conv.clone(), Some(Answer::Accept)).unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        assert!(pending(&db, None).unwrap().is_empty() && archived(&db, "1"));
        assert_eq!(secret(&db, &conv).unwrap(), None);
    }

    /// LinkedIn lists it until it has the answer, even once void deleted it.
    #[test]
    fn an_answer_that_waits_keeps_the_invitation_out_of_the_inbox() {
        let db = Database::open_in_memory().unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        let conv = pending(&db, None).unwrap().remove(0);
        let change = answer_change(&conv, "s3cret", Answer::Accept);
        let asked = db.request_change(&change, None, 1_000).unwrap();
        let void_core::db::Requested::Claimed(sending) = asked else {
            panic!("{asked:?}");
        };
        end(&db, conv, Some(Answer::Accept)).unwrap();
        db.change_waits(&sending, Some(1_000), 0, "limit", false)
            .unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        assert!(pending(&db, None).unwrap().is_empty() && archived(&db, "1"));
        // Another answer is still possible.
        let conv = answerable(&db, None).unwrap().remove(0);
        assert_eq!(secret(&db, &conv).unwrap().as_deref(), Some("s3cret"));
        end(&db, conv, Some(Answer::Ignore)).unwrap();

        db.prune_messages_before(2_000).unwrap();
        assert!(db.get_conversation("li-invitation-1").unwrap().is_none());
        store(&db, "li", &invitation("1")).unwrap();
        assert!(db.get_conversation("li-invitation-1").unwrap().is_none());
    }

    /// LinkedIn refused the answer and still lists it: the user has to know.
    #[test]
    fn an_invitation_whose_answer_was_given_up_comes_back() {
        let db = Database::open_in_memory().unwrap();
        store(&db, "li", &invitation("1")).unwrap();
        let conv = pending(&db, None).unwrap().remove(0);
        let change = answer_change(&conv, "s3cret", Answer::Accept);
        db.request_change(&change, Some(2_000), 1_000).unwrap();
        for answer in [Answer::Ignore, Answer::Accept] {
            end(&db, answerable(&db, None).unwrap().remove(0), Some(answer)).unwrap();
        }
        let sending = db.claim_next_change("li", true, 2_000).unwrap().unwrap();
        db.change_given_up(&sending, "HTTP 422", 2_000).unwrap();
        assert!(answerable(&db, None).unwrap().is_empty());
        store(&db, "li", &invitation("1")).unwrap();
        assert_eq!(pending(&db, None).unwrap().len(), 1);
        assert!(!archived(&db, "1"), "it was in the inbox before the answer");
    }

    #[test]
    fn nobody_can_be_written_to_yet() {
        assert!(refuse_message("li", "linkedin_li_invitation_1").is_err());
        assert!(refuse_message("li", "linkedin_li_2-abc").is_ok());
    }
}
