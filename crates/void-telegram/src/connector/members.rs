//! Who is in a chat.

use grammers_client::client::Client;
use grammers_client::peer::{Peer, User};

use void_core::mentions::Member;

use super::send::{peer_ref, resolve_numeric_peer};

/// Telegram itself does not give more of a supergroup.
const MAX_MEMBERS: usize = 10_000;

fn member(user: &User) -> Member {
    let name = user.full_name();
    Member {
        id: user.id().to_string(),
        name: Some(name.trim().to_string()).filter(|n| !n.is_empty()),
        handle: user.username().map(str::to_string),
        avatar_url: None,
        is_me: Some(user.is_self()),
    }
}

pub(super) async fn list(client: &Client, chat_id: i64) -> anyhow::Result<Vec<Member>> {
    let peer = resolve_numeric_peer(client, chat_id).await?;
    if let Peer::User(user) = &peer {
        let mut members = vec![member(user)];
        if !user.is_self() {
            members.push(member(&client.get_me().await?));
        }
        return Ok(members);
    }
    let mut participants = client.iter_participants(peer_ref(&peer).await?);
    let mut members = Vec::new();
    while let Some(participant) = participants.next().await? {
        members.push(member(&participant.user));
        anyhow::ensure!(
            members.len() < MAX_MEMBERS,
            "this chat has more than {MAX_MEMBERS} members: void does not list them"
        );
    }
    Ok(members)
}
