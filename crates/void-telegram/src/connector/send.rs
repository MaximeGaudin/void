use grammers_client::client::Client;
use grammers_client::message::InputMessage;
use grammers_client::peer::Peer;
use grammers_session::types::{PeerId, PeerRef};
use grammers_tl_types as tl;
use void_core::mentions::clean_name;
use void_core::models::MessageContent;

use crate::mentions::{parse_person, Person};

pub(crate) fn build_input_message(content: &MessageContent) -> InputMessage {
    InputMessage::new().text(content.text())
}

/// Strip the `telegram_<connection_id>_` prefix from an external ID, returning
/// the bare numeric portion. If the prefix is absent, the input is returned
/// unchanged (callers then attempt to parse it directly).
pub(crate) fn strip_telegram_prefix<'a>(raw: &'a str, connection_id: &str) -> &'a str {
    let prefix = format!("telegram_{connection_id}_");
    raw.strip_prefix(&prefix).unwrap_or(raw)
}

/// Resolve a Bot API dialog ID to a live `Peer` via ambient authority.
pub(crate) async fn resolve_numeric_peer(client: &Client, id: i64) -> anyhow::Result<Peer> {
    let peer_id = PeerId::from_bot_api_dialog_id(id)
        .ok_or_else(|| anyhow::anyhow!("invalid peer ID: {id}"))?;
    Ok(client.resolve_peer(peer_id.to_ambient_ref()).await?)
}

/// Unwrap `Peer::to_ref`, which returns `Result<Option<PeerRef>, _>` in grammers 0.10.
pub(crate) async fn peer_ref(peer: &Peer) -> anyhow::Result<PeerRef> {
    peer.to_ref()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .ok_or_else(|| anyhow::anyhow!("could not resolve peer ref"))
}

/// Resolve a user-provided recipient string to a Telegram peer.
/// Accepts: @username, username, or numeric chat ID.
pub(crate) async fn resolve_peer(client: &Client, input: &str) -> anyhow::Result<Peer> {
    let input = input.trim();

    if let Ok(id) = input.parse::<i64>() {
        return resolve_numeric_peer(client, id).await;
    }

    let username = input.strip_prefix('@').unwrap_or(input);
    match client.resolve_username(username).await? {
        Some(peer) => Ok(peer),
        None => anyhow::bail!("could not resolve peer: {input}"),
    }
}

/// The people to mention by numeric id: the id as given, the name to show and
/// the user to notify.
pub(crate) async fn people(
    client: &Client,
    ids: &[String],
) -> anyhow::Result<Vec<(String, String, tl::enums::InputUser)>> {
    let mut people = Vec::with_capacity(ids.len());
    for id in ids {
        let Person::Id(number) = parse_person(id)? else {
            anyhow::bail!("'{id}' is written in the text, not sent apart");
        };
        let peer = resolve_numeric_peer(client, number).await.map_err(|e| {
            anyhow::anyhow!("cannot mention '{id}': Telegram did not give this user ({e})")
        })?;
        let name = peer.name().and_then(clean_name);
        let user = peer_ref(&peer).await?;
        people.push((
            id.clone(),
            name.unwrap_or_else(|| id.clone()),
            tl::enums::InputUser::from(&user),
        ));
    }
    Ok(people)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_telegram_prefix_removes_matching_prefix() {
        assert_eq!(strip_telegram_prefix("telegram_conn1_42", "conn1"), "42");
        assert_eq!(
            strip_telegram_prefix("telegram_conn1_-100987654321", "conn1"),
            "-100987654321"
        );
    }

    #[test]
    fn strip_telegram_prefix_passthrough_when_absent() {
        // Raw numeric IDs with no prefix are returned unchanged.
        assert_eq!(strip_telegram_prefix("42", "conn1"), "42");
        assert_eq!(strip_telegram_prefix("-100123", "conn1"), "-100123");
    }

    #[test]
    fn strip_telegram_prefix_wrong_connection_id_not_stripped() {
        // Prefix for a different connection id must not be stripped.
        assert_eq!(
            strip_telegram_prefix("telegram_other_42", "conn1"),
            "telegram_other_42"
        );
    }

    #[test]
    fn strip_telegram_prefix_roundtrip_with_sync_format() {
        // Message ids carry their chat: telegram_<conn>_<chat>_<msg>.
        let connection_id = "abc";
        let msg_id: i32 = 12345;
        let external_id = super::super::ids::message_external_id(connection_id, "-100777", msg_id);
        let parsed =
            super::super::ids::parse_message_external_id(&external_id, connection_id).unwrap();
        assert_eq!(parsed.msg_id(), msg_id);

        let chat_id: i64 = -1001234567890;
        let conv_external_id = format!("telegram_{connection_id}_{chat_id}");
        let stripped_chat = strip_telegram_prefix(&conv_external_id, connection_id);
        assert_eq!(stripped_chat.parse::<i64>().unwrap(), chat_id);
    }

    #[test]
    fn strip_telegram_prefix_only_strips_once() {
        // Only the leading prefix is removed; an embedded repeat stays.
        assert_eq!(
            strip_telegram_prefix("telegram_c_telegram_c_5", "c"),
            "telegram_c_5"
        );
    }
}
