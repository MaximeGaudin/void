//! Profile pictures of Telegram senders and chats.
//!
//! Telegram gives no link to a picture, only a file to download. Each message
//! names the current picture of its sender and chat by id, so a picture is
//! downloaded once, when that id is new, and kept in the store
//! (`void_core::db::Database::save_avatar`).

use std::sync::Arc;

use grammers_client::peer::Peer;
use grammers_client::Client;
use tokio::sync::Semaphore;
use tracing::debug;
use void_core::db::Database;

use super::{ids, media};

/// Pictures downloaded at the same time.
static DOWNLOADS: Semaphore = Semaphore::const_new(2);
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn namespace(connection_id: &str) -> String {
    format!("{connection_id}/avatar")
}

/// Photo id and store reference of the picture last seen for a peer, kept as
/// `<photo id> <reference>`.
fn load(db: &Database, connection_id: &str, peer_id: &str) -> Option<(i64, String)> {
    let raw = db
        .get_sync_state(&namespace(connection_id), peer_id)
        .ok()
        .flatten()?;
    let (photo_id, url) = raw.split_once(' ')?;
    Some((photo_id.parse().ok()?, url.to_string()))
}

/// The picture already stored for a sender, for a message being stored.
pub(super) fn cached_url(db: &Database, connection_id: &str, peer_id: &str) -> Option<String> {
    load(db, connection_id, peer_id).map(|(_, url)| url)
}

fn photo_id(peer: &Peer) -> Option<i64> {
    match peer {
        Peer::User(user) => user.photo().map(|p| p.photo_id),
        Peer::Group(group) => group.photo().map(|p| p.photo_id),
        Peer::Channel(channel) => channel.photo().map(|p| p.photo_id),
        Peer::Community(community) => community.photo().map(|p| p.photo_id),
    }
}

/// Show the picture at `url` on everything `peer_id` wrote and on its chat.
fn apply(db: &Database, connection_id: &str, peer_id: &str, url: &str) -> anyhow::Result<()> {
    db.set_sender_avatar(connection_id, &[peer_id.to_string()], Some(url))?;
    db.set_conversation_avatar(&ids::conversation_row_id(connection_id, peer_id), Some(url))?;
    Ok(())
}

/// Bring the picture of `peer` up to date.
pub(super) async fn refresh(
    client: &Client,
    db: &Database,
    connection_id: &str,
    peer: &Peer,
) -> anyhow::Result<()> {
    let Some(photo_id) = photo_id(peer) else {
        return Ok(());
    };
    let peer_id = peer.id().to_string();
    if let Some((known_id, url)) = load(db, connection_id, &peer_id) {
        if known_id == photo_id && db.get_avatar(&url)?.is_some() {
            return apply(db, connection_id, &peer_id, &url);
        }
    }
    let _permit = DOWNLOADS.acquire().await?;
    let Some(photo) = peer.photo(false).await? else {
        return Ok(());
    };
    let download = media::download_media_to_bytes(client, &photo);
    let data = tokio::time::timeout(DOWNLOAD_TIMEOUT, download).await??;
    let Some(url) = db.save_avatar(&data)? else {
        return Ok(());
    };
    apply(db, connection_id, &peer_id, &url)?;
    db.set_sync_state(
        &namespace(connection_id),
        &peer_id,
        &format!("{photo_id} {url}"),
    )?;
    Ok(())
}

/// [`refresh`] in the background, so that a download never delays the live
/// updates.
pub(super) fn spawn_refresh(client: &Client, db: &Arc<Database>, connection_id: &str, peer: &Peer) {
    if photo_id(peer).is_none() {
        return;
    }
    let (client, db) = (client.clone(), Arc::clone(db));
    let (id, peer) = (connection_id.to_string(), peer.clone());
    tokio::spawn(async move {
        if let Err(e) = refresh(&client, &db, &id, &peer).await {
            debug!(connection_id = %id, error = %e, "could not fetch a Telegram profile picture");
        }
    });
}

/// Bring the pictures of the chats up to date, once per start.
pub(super) async fn refresh_dialogs(client: &Client, db: &Database, connection_id: &str) {
    let mut dialogs = client.iter_dialogs();
    loop {
        let dialog = match dialogs.next().await {
            Ok(Some(dialog)) => dialog,
            Ok(None) => return,
            Err(e) => {
                debug!(connection_id, error = %e, "could not list Telegram dialogs for pictures");
                return;
            }
        };
        if let Err(e) = refresh(client, db, connection_id, dialog.peer()).await {
            debug!(connection_id, error = %e, "could not fetch a Telegram profile picture");
        }
    }
}

#[cfg(test)]
mod tests {
    use void_core::models::{ConversationKind, Message};

    use super::*;

    #[test]
    fn a_picture_shows_on_the_chat_and_its_messages() {
        let db = Database::open_in_memory().unwrap();
        let kind = ConversationKind::Dm;
        let conv = super::super::sync::live_conversation(
            None,
            "tg",
            "42",
            Some("Alice"),
            kind,
            1,
            false,
            false,
        );
        db.upsert_conversation(&conv).unwrap();
        db.upsert_message(&Message {
            sender: "42".into(),
            ..Message::new("telegram", "tg", &conv.id, "m", "m")
        })
        .unwrap();
        let url = db.save_avatar(b"jpeg").unwrap().unwrap();
        apply(&db, "tg", "42", &url).unwrap();
        let msg = db.get_message("m").unwrap().unwrap();
        assert_eq!(msg.sender_avatar_url.as_deref(), Some(url.as_str()));
        let conv = db.get_conversation(&conv.id).unwrap().unwrap();
        assert_eq!(conv.metadata.unwrap()["avatar_url"], url);

        db.set_sync_state("tg/avatar", "42", &format!("7 {url}"))
            .unwrap();
        assert_eq!(cached_url(&db, "tg", "42"), Some(url));
        assert_eq!(cached_url(&db, "tg", "43"), None);
    }
}
