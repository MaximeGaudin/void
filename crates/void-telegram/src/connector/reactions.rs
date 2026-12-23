//! Reactions: sending the user's own, and storing those of a message.

use grammers_client::client::Client;
use grammers_mtsender::InvocationError;
use grammers_session::types::{PeerId, PeerRef};
use grammers_tl_types as tl;
use serde_json::{json, Value};
use tracing::{debug, warn};

use void_core::db::Database;
use void_core::reactions::{ReactionChange, ReactionRequest};

use super::ids;

/// What to send: one emoji, or nothing to remove the user's reaction. A new
/// reaction replaces the previous one, so a removal needs no emoji.
pub(crate) fn wanted_reaction(
    request: &ReactionRequest,
) -> anyhow::Result<Vec<tl::enums::Reaction>> {
    if request.remove {
        return Ok(Vec::new());
    }
    let emoji = void_core::emoji::to_character(request.emoji.as_deref().unwrap_or_default())?;
    // Telegram names its reactions without variation selectors.
    let emoticon = emoji.replace('\u{FE0F}', "");
    Ok(vec![tl::types::ReactionEmoji { emoticon }.into()])
}

/// Send the reaction and return the message's reactions as Telegram reports
/// them, `None` when it does not.
pub(crate) async fn send(
    client: &Client,
    peer: PeerRef,
    msg_id: i32,
    reaction: Vec<tl::enums::Reaction>,
) -> anyhow::Result<Option<ReactionChange>> {
    let updates = client
        .invoke(&tl::functions::messages::SendReaction {
            big: false,
            add_to_recent: false,
            peer: peer.into(),
            msg_id,
            reaction: Some(reaction),
        })
        .await
        .map_err(refusal)?;
    if let Some(change) = change_in(updates, msg_id) {
        return Ok(Some(change));
    }
    // The reaction is sent: failing to read it back is not a failure.
    let updates = client
        .invoke(&tl::functions::messages::GetMessagesReactions {
            peer: peer.into(),
            id: vec![msg_id],
        })
        .await;
    match updates {
        Ok(updates) => Ok(change_in(updates, msg_id)),
        Err(e) => {
            warn!(msg_id, error = %e, "could not read the reactions back");
            Ok(None)
        }
    }
}

fn refusal(error: InvocationError) -> anyhow::Error {
    match &error {
        InvocationError::Rpc(rpc) if rpc.name == "REACTION_INVALID" => anyhow::anyhow!(
            "Telegram does not accept this emoji as a reaction here: it only has a fixed set, \
             and a chat can allow fewer"
        ),
        _ => error.into(),
    }
}

fn change_in(updates: tl::enums::Updates, msg_id: i32) -> Option<ReactionChange> {
    let updates = match updates {
        tl::enums::Updates::Updates(u) => u.updates,
        tl::enums::Updates::Combined(u) => u.updates,
        tl::enums::Updates::UpdateShort(u) => vec![u.update],
        _ => return None,
    };
    updates.iter().find_map(|update| match update {
        tl::enums::Update::MessageReactions(u) if u.msg_id == msg_id => Some(ReactionChange::All {
            reactions: stored_form(&u.reactions),
        }),
        _ => None,
    })
}

/// Store the reactions of a live update.
pub(crate) fn apply_update(
    db: &Database,
    connection_id: &str,
    update: &tl::types::UpdateMessageReactions,
) -> anyhow::Result<()> {
    let chat_id = PeerId::from(&update.peer).to_string();
    let id = ids::message_row_id(connection_id, &chat_id, update.msg_id);
    let change = ReactionChange::All {
        reactions: stored_form(&update.reactions),
    };
    if !db.apply_reaction_change(&id, &change)? {
        debug!(id, "reactions of a message that is not stored");
    }
    Ok(())
}

/// One entry per emoji: `{emoji, count, users, is_from_me}`. `users` holds the
/// people Telegram names, which are the last ones only.
pub(crate) fn stored_form(reactions: &tl::enums::MessageReactions) -> Vec<Value> {
    let tl::enums::MessageReactions::Reactions(reactions) = reactions;
    let recent = reactions.recent_reactions.as_deref().unwrap_or_default();
    reactions
        .results
        .iter()
        .filter_map(|tl::enums::ReactionCount::Count(result)| {
            let mut entry = match &result.reaction {
                tl::enums::Reaction::Emoji(emoji) => json!({ "emoji": emoji.emoticon }),
                // Text, because the number does not fit a JavaScript one.
                tl::enums::Reaction::CustomEmoji(custom) => {
                    json!({ "custom_emoji_id": custom.document_id.to_string() })
                }
                tl::enums::Reaction::Paid => json!({ "emoji": "⭐", "paid": true }),
                tl::enums::Reaction::Empty => return None,
            };
            let by: Vec<_> = recent
                .iter()
                .map(|tl::enums::MessagePeerReaction::Reaction(by)| by)
                .filter(|by| by.reaction == result.reaction)
                .collect();
            entry["count"] = json!(result.count);
            entry["users"] = by
                .iter()
                .map(|by| PeerId::from(&by.peer_id).to_string())
                .collect();
            let mine = result.chosen_order.is_some() || by.iter().any(|by| by.my);
            // A `min` list leaves out which reactions are the user's.
            if mine || !reactions.min {
                entry["is_from_me"] = json!(mine);
            }
            Some(entry)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::models::{Conversation, ConversationKind};

    fn emoji(emoticon: &str) -> tl::enums::Reaction {
        tl::types::ReactionEmoji {
            emoticon: emoticon.into(),
        }
        .into()
    }

    fn user(id: i64) -> tl::enums::Peer {
        tl::types::PeerUser { user_id: id }.into()
    }

    fn reactions(
        min: bool,
        results: Vec<(tl::enums::Reaction, i32, bool)>,
        recent: Vec<(i64, &str)>,
    ) -> tl::enums::MessageReactions {
        tl::types::MessageReactions {
            min,
            can_see_list: true,
            reactions_as_tags: false,
            results: results
                .into_iter()
                .map(|(reaction, count, chosen)| {
                    tl::types::ReactionCount {
                        chosen_order: chosen.then_some(0),
                        reaction,
                        count,
                    }
                    .into()
                })
                .collect(),
            recent_reactions: Some(
                recent
                    .into_iter()
                    .map(|(id, by)| {
                        tl::types::MessagePeerReaction {
                            big: false,
                            unread: false,
                            my: false,
                            peer_id: user(id),
                            date: 0,
                            reaction: emoji(by),
                        }
                        .into()
                    })
                    .collect(),
            ),
            top_reactors: None,
        }
        .into()
    }

    #[test]
    fn stored_form_names_people_and_the_users_own() {
        let list = stored_form(&reactions(
            false,
            vec![
                (emoji("👍"), 2, true),
                (emoji("🔥"), 1, false),
                (
                    tl::types::ReactionCustomEmoji {
                        document_id: 5_368_324_170_671_202_286,
                    }
                    .into(),
                    1,
                    false,
                ),
                (tl::enums::Reaction::Paid, 3, false),
            ],
            vec![(1, "👍"), (2, "👍"), (3, "🔥")],
        ));
        assert_eq!(
            Value::from(list),
            json!([
                {"emoji": "👍", "count": 2, "users": ["1", "2"], "is_from_me": true},
                {"emoji": "🔥", "count": 1, "users": ["3"], "is_from_me": false},
                {"custom_emoji_id": "5368324170671202286", "count": 1, "users": [], "is_from_me": false},
                {"emoji": "⭐", "paid": true, "count": 3, "users": [], "is_from_me": false},
            ])
        );
        let min = stored_form(&reactions(true, vec![(emoji("👍"), 1, false)], vec![]));
        assert!(min[0].get("is_from_me").is_none(), "not said");
    }

    fn request(emoji: Option<&str>, remove: bool) -> ReactionRequest {
        ReactionRequest {
            external_id: "telegram_tg_42_7".into(),
            conversation_external_id: "telegram_tg_42".into(),
            sender: "42".into(),
            is_from_me: false,
            emoji: emoji.map(Into::into),
            remove,
        }
    }

    #[test]
    fn wanted_reaction_is_a_bare_emoji_or_nothing() {
        for (input, sent) in [("❤️", "❤"), ("thumbsup", "👍"), ("🔥", "🔥")] {
            assert_eq!(
                wanted_reaction(&request(Some(input), false)).unwrap(),
                vec![emoji(sent)]
            );
        }
        assert!(wanted_reaction(&request(None, true)).unwrap().is_empty());
        assert!(wanted_reaction(&request(None, false)).is_err());
        assert!(wanted_reaction(&request(Some("party_parrot"), false)).is_err());
    }

    fn update(
        peer: tl::enums::Peer,
        reactions: tl::enums::MessageReactions,
    ) -> tl::types::UpdateMessageReactions {
        tl::types::UpdateMessageReactions {
            peer,
            msg_id: 7,
            top_msg_id: None,
            saved_peer_id: None,
            reactions,
        }
    }

    #[test]
    fn the_answer_to_a_reaction_gives_the_new_list() {
        let ours = update(
            user(42),
            reactions(false, vec![(emoji("👍"), 1, true)], vec![]),
        );
        let updates = |update: tl::types::UpdateMessageReactions| {
            tl::enums::Updates::from(tl::types::Updates {
                updates: vec![update.into()],
                users: vec![],
                chats: vec![],
                date: 0,
                seq: 0,
            })
        };
        let change = change_in(updates(ours.clone()), 7).unwrap();
        let ReactionChange::All { reactions } = change else {
            panic!("{change:?}");
        };
        assert_eq!(reactions[0]["is_from_me"], true);
        assert!(change_in(updates(ours), 8).is_none(), "another message");
        assert!(change_in(tl::enums::Updates::TooLong, 7).is_none());
    }

    #[test]
    fn live_updates_are_stored_in_direct_chats_and_groups() {
        let db = Database::open_in_memory().unwrap();
        let channel: tl::enums::Peer = tl::types::PeerChannel { channel_id: 1234 }.into();
        let basic: tl::enums::Peer = tl::types::PeerChat { chat_id: 55 }.into();
        for peer in [user(42), basic, channel] {
            let chat = PeerId::from(&peer).to_string();
            let conv = ids::conversation_row_id("tg", &chat);
            db.upsert_conversation(&Conversation {
                id: conv.clone(),
                connection_id: "tg".into(),
                connector: "telegram".into(),
                external_id: ids::conversation_external_id("tg", &chat),
                name: None,
                kind: ConversationKind::Group,
                last_message_at: None,
                unread_count: None,
                is_muted: false,
                metadata: None,
            })
            .unwrap();
            let message = super::super::sync::build_void_message(
                &super::super::sync::TgMessageFields {
                    id: 7,
                    ..Default::default()
                },
                "tg",
                &chat,
                &conv,
            );
            db.upsert_message(&message).unwrap();
            let stored = || {
                db.get_message(&message.id)
                    .unwrap()
                    .unwrap()
                    .metadata
                    .unwrap()["reactions"]
                    .clone()
            };

            let mine = reactions(false, vec![(emoji("👍"), 1, true)], vec![]);
            apply_update(&db, "tg", &update(peer.clone(), mine)).unwrap();
            assert_eq!(stored()[0]["is_from_me"], true, "{chat}");

            // Someone else reacts; Telegram does not repeat which is ours.
            let two = reactions(true, vec![(emoji("👍"), 2, false)], vec![]);
            apply_update(&db, "tg", &update(peer.clone(), two)).unwrap();
            assert_eq!(stored()[0]["count"], 2);
            assert_eq!(stored()[0]["is_from_me"], true);

            // The message synced again says nothing about reactions.
            db.upsert_message(&message).unwrap();
            assert_eq!(stored()[0]["is_from_me"], true);

            let none = reactions(false, vec![], vec![]);
            apply_update(&db, "tg", &update(peer, none)).unwrap();
            assert_eq!(stored(), json!([]));
        }
        apply_update(
            &db,
            "tg",
            &update(user(999), reactions(false, vec![], vec![])),
        )
        .unwrap();
    }
}
