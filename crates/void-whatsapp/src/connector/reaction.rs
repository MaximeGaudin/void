//! Building the reactions void sends, and their stored form.

use wa_rs::Jid;
use wa_rs_binary::jid::JidExt;
use wa_rs_proto::whatsapp::message::ReactionMessage;
use wa_rs_proto::whatsapp::{Message as WaMessage, MessageKey};

use void_core::reactions::{ReactionChange, ReactionRequest};

use super::self_chat::OwnIdentity;
use super::send::parse_jid;

/// The character to send, `None` to remove the reaction. A person has one
/// reaction per message on WhatsApp: a removal needs no emoji.
pub(crate) fn reaction_emoji(request: &ReactionRequest) -> anyhow::Result<Option<String>> {
    if request.remove {
        return Ok(None);
    }
    void_core::emoji::to_character(request.emoji.as_deref().unwrap_or_default()).map(Some)
}

/// The reaction to `request`'s message, in a stanza addressed to `to`.
///
/// The key names the message the way its chat knows it: the chat, whether the
/// user wrote it, and in a group the author, under the JID (LID or phone
/// number) the group shows for them. A wrong key is accepted by WhatsApp and
/// shows nothing, so an unknown author is an error here.
pub(crate) fn build_reaction(
    request: &ReactionRequest,
    emoji: Option<&str>,
    identity: &OwnIdentity,
    to: &Jid,
) -> anyhow::Result<WaMessage> {
    let in_group = to.is_group();
    if !in_group && !matches!(to.server.as_str(), "s.whatsapp.net" | "lid") {
        anyhow::bail!("void can only react in WhatsApp direct chats and groups, not in {to}");
    }
    let from_me = request.is_from_me || identity.is_own_address(&request.sender);
    let participant = if in_group && !from_me {
        let author = parse_jid(&request.sender)?;
        if !matches!(author.server.as_str(), "s.whatsapp.net" | "lid") {
            anyhow::bail!(
                "cannot react to message {}: its author is not known",
                request.external_id
            );
        }
        Some(author.to_string())
    } else {
        None
    };
    Ok(WaMessage {
        reaction_message: Some(ReactionMessage {
            key: Some(MessageKey {
                remote_jid: Some(to.to_string()),
                from_me: Some(from_me),
                id: Some(request.external_id.clone()),
                participant,
            }),
            text: Some(emoji.unwrap_or_default().to_string()),
            sender_timestamp_ms: Some(chrono::Utc::now().timestamp_millis()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// The change to store for the user's own reaction, whether void or the phone
/// sent it.
pub(crate) fn own_reaction(
    identity: &OwnIdentity,
    connection_id: &str,
    name: Option<&str>,
    emoji: Option<String>,
) -> ReactionChange {
    let sender = identity.own_sender(connection_id);
    ReactionChange::Single {
        aliases: [&identity.phone_jid, &identity.lid_jid]
            .into_iter()
            .flatten()
            .cloned()
            .chain([connection_id.to_string()])
            .filter(|id| *id != sender)
            .collect(),
        sender_name: Some(name.unwrap_or(&sender).to_string()),
        sender,
        is_from_me: true,
        emoji,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP: &str = "120363@g.us";
    const BOB: &str = "33611111111@s.whatsapp.net";

    fn identity() -> OwnIdentity {
        OwnIdentity {
            phone_jid: Some("33600000000@s.whatsapp.net".into()),
            lid_jid: Some("94004066660357@lid".into()),
        }
    }

    fn request(chat: &str, sender: &str, is_from_me: bool) -> ReactionRequest {
        ReactionRequest {
            external_id: "MSG1".into(),
            conversation_external_id: chat.into(),
            sender: sender.into(),
            is_from_me,
            emoji: Some("thumbsup".into()),
            remove: false,
        }
    }

    fn key(chat: &str, sender: &str, is_from_me: bool) -> anyhow::Result<MessageKey> {
        let request = request(chat, sender, is_from_me);
        let emoji = reaction_emoji(&request)?;
        let msg = build_reaction(&request, emoji.as_deref(), &identity(), &parse_jid(chat)?)?;
        let reaction = msg.reaction_message.unwrap();
        assert_eq!(reaction.text.as_deref(), Some("👍"));
        assert!(reaction.sender_timestamp_ms.unwrap() > 1_600_000_000_000);
        let key = reaction.key.unwrap();
        assert_eq!(key.id.as_deref(), Some("MSG1"));
        assert_eq!(key.remote_jid.as_deref(), Some(chat));
        Ok(key)
    }

    #[test]
    fn a_direct_chat_key_has_no_participant() {
        let theirs = key(BOB, BOB, false).unwrap();
        assert_eq!((theirs.from_me, theirs.participant), (Some(false), None));
        let mine = key(BOB, "94004066660357@lid", true).unwrap();
        assert_eq!((mine.from_me, mine.participant), (Some(true), None));
    }

    #[test]
    fn a_group_key_names_the_author_as_stored() {
        for author in [BOB, "777@lid"] {
            let theirs = key(GROUP, author, false).unwrap();
            assert_eq!(theirs.from_me, Some(false));
            assert_eq!(theirs.participant.as_deref(), Some(author));
        }

        // My own message, flagged or only known by one of my addresses.
        for (sender, flagged) in [
            ("wa", true),
            ("33600000000@s.whatsapp.net", false),
            ("94004066660357@lid", false),
        ] {
            let mine = key(GROUP, sender, flagged).unwrap();
            assert_eq!(
                (mine.from_me, mine.participant),
                (Some(true), None),
                "{sender}"
            );
        }
    }

    #[test]
    fn what_cannot_be_reacted_to_is_refused() {
        assert!(key(GROUP, GROUP, false).is_err(), "author unknown");
        assert!(key("123@newsletter", "123@newsletter", false).is_err());
        assert!(key("status@broadcast", BOB, false).is_err());
        let mut nothing = request(BOB, BOB, false);
        nothing.emoji = None;
        assert!(reaction_emoji(&nothing).is_err());
        nothing.emoji = Some(String::new());
        assert!(reaction_emoji(&nothing).is_err(), "would remove it");
    }

    #[test]
    fn a_removal_is_an_empty_reaction() {
        let mut removal = request(BOB, BOB, false);
        removal.remove = true;
        removal.emoji = None;
        assert_eq!(reaction_emoji(&removal).unwrap(), None);
        let msg = build_reaction(&removal, None, &identity(), &parse_jid(BOB).unwrap()).unwrap();
        assert_eq!(msg.reaction_message.unwrap().text.as_deref(), Some(""));
    }
}
