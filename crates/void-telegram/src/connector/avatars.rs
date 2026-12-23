//! Profile pictures of Telegram senders and chats.
//!
//! Telegram gives no link to a picture, only a file to download. Each message
//! names the current picture of its sender and chat by id, so a picture is
//! downloaded once, when that id is new, and kept in the store
//! (`void_core::db::Database::save_avatar`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use grammers_client::peer::Peer;
use grammers_client::Client;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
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

/// Whether `peer` is said to have no picture. The short form of a peer (`min`)
/// may leave it out.
fn has_no_photo(peer: &Peer) -> bool {
    use grammers_tl_types::enums::{Chat, User};
    let complete = match peer {
        Peer::User(user) => matches!(&user.raw, User::User(u) if !u.min),
        Peer::Group(group) => match &group.raw {
            Chat::Chat(_) => true,
            Chat::Channel(c) => !c.min,
            _ => false,
        },
        Peer::Channel(channel) => !channel.raw.min,
        Peer::Community(community) => !community.raw.min,
    };
    complete && photo_id(peer).is_none()
}

/// Take away the picture a peer had.
fn clear(db: &Database, connection_id: &str, peer_id: &str) -> anyhow::Result<()> {
    if load(db, connection_id, peer_id).is_none() {
        return Ok(());
    }
    apply(db, connection_id, peer_id, None)?;
    db.retain_sync_state(&namespace(connection_id), |key| key != peer_id)?;
    Ok(())
}

/// Show the picture at `url` on everything `peer_id` wrote and on its chat.
fn apply(
    db: &Database,
    connection_id: &str,
    peer_id: &str,
    url: Option<&str>,
) -> anyhow::Result<()> {
    db.set_sender_avatar(connection_id, &[peer_id.to_string()], url)?;
    db.set_conversation_avatar(&ids::conversation_row_id(connection_id, peer_id), url)?;
    Ok(())
}

/// Bring the picture of `peer` up to date.
pub(super) async fn refresh(
    client: &Client,
    db: &Database,
    connection_id: &str,
    peer: &Peer,
) -> anyhow::Result<()> {
    let peer_id = peer.id().to_string();
    if has_no_photo(peer) {
        return clear(db, connection_id, &peer_id);
    }
    let Some(photo_id) = photo_id(peer) else {
        return Ok(());
    };
    if let Some((known_id, url)) = load(db, connection_id, &peer_id) {
        if known_id == photo_id && db.get_avatar(&url)?.is_some() {
            return apply(db, connection_id, &peer_id, Some(&url));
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
    apply(db, connection_id, &peer_id, Some(&url))?;
    db.set_sync_state(
        &namespace(connection_id),
        &peer_id,
        &format!("{photo_id} {url}"),
    )?;
    Ok(())
}

/// Peers whose picture is being fetched at most; more wait for their next
/// message.
const MAX_PENDING: usize = 100;
/// A picture that could not be fetched is not asked for again before this.
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// [`refresh`] in the background, so that a download never delays the live
/// updates. Belongs to one sync run: dropping it stops the downloads.
#[derive(Default)]
pub(super) struct Refresher {
    state: Mutex<RefresherState>,
}

#[derive(Default)]
struct RefresherState {
    tasks: JoinSet<(String, bool)>,
    pending: HashSet<String>,
    failed: HashMap<String, Instant>,
}

impl RefresherState {
    /// Take note of the finished downloads.
    fn reap(&mut self) {
        while let Some(done) = self.tasks.try_join_next() {
            let Ok((peer_id, ok)) = done else { continue };
            self.pending.remove(&peer_id);
            if !ok {
                self.failed.insert(peer_id, Instant::now());
            }
        }
        self.failed.retain(|_, at| at.elapsed() < RETRY_AFTER);
        if self.tasks.is_empty() {
            // Also drops the ids of tasks that panicked.
            self.pending.clear();
        }
    }

    /// Whether to start a download for `peer_id`; marks it as pending.
    fn admit(&mut self, peer_id: &str) -> bool {
        self.reap();
        self.pending.len() < MAX_PENDING
            && !self.failed.contains_key(peer_id)
            && self.pending.insert(peer_id.to_string())
    }
}

impl Refresher {
    pub(super) fn spawn(
        &self,
        client: &Client,
        db: &Arc<Database>,
        connection_id: &str,
        peer: &Peer,
    ) {
        let peer_id = peer.id().to_string();
        if photo_id(peer).is_none() {
            if has_no_photo(peer) {
                if let Err(e) = clear(db, connection_id, &peer_id) {
                    debug!(connection_id, error = %e, "could not remove a Telegram profile picture");
                }
            }
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.admit(&peer_id) {
            return;
        }
        let (client, db) = (client.clone(), Arc::clone(db));
        let (id, peer) = (connection_id.to_string(), peer.clone());
        state.tasks.spawn(async move {
            let result = refresh(&client, &db, &id, &peer).await;
            if let Err(e) = &result {
                debug!(connection_id = %id, error = %e, "could not fetch a Telegram profile picture");
            }
            (peer_id, result.is_ok())
        });
    }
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
        apply(&db, "tg", "42", Some(&url)).unwrap();
        let msg = db.get_message("m").unwrap().unwrap();
        assert_eq!(msg.sender_avatar_url.as_deref(), Some(url.as_str()));
        let conv = db.get_conversation(&conv.id).unwrap().unwrap();
        assert_eq!(conv.metadata.unwrap()["avatar_url"], url);

        db.set_sync_state("tg/avatar", "42", &format!("7 {url}"))
            .unwrap();
        assert_eq!(cached_url(&db, "tg", "42"), Some(url));
        assert_eq!(cached_url(&db, "tg", "43"), None);

        // CH-24: the picture was removed.
        clear(&db, "tg", "42").unwrap();
        assert_eq!(cached_url(&db, "tg", "42"), None);
        let msg = db.get_message("m").unwrap().unwrap();
        assert_eq!(msg.sender_avatar_url, None);
    }

    #[tokio::test]
    async fn only_a_complete_peer_can_have_no_picture() {
        use grammers_client::peer::User;
        use grammers_tl_types::Deserializable;

        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("tg.json").to_string_lossy().into_owned();
        let connector = super::super::TelegramConnector::new("tg", &session, None, None);
        let conn = connector.open().unwrap();
        // Flags (`min` is bit 20), more flags, then the id.
        let user = |min: bool| {
            let bytes = [
                &(u32::from(min) << 20).to_le_bytes()[..],
                &[0; 4],
                &42i64.to_le_bytes(),
            ]
            .concat();
            let raw = grammers_tl_types::types::User::from_bytes(&bytes).unwrap();
            Peer::User(User::from_raw(&conn.client, raw.into()))
        };
        assert!(has_no_photo(&user(false)));
        assert!(!has_no_photo(&user(true)));
    }

    #[tokio::test]
    async fn one_download_per_peer_and_no_unbounded_queue() {
        let mut state = RefresherState::default();
        // Keeps the set busy, as a hanging download would.
        state.tasks.spawn(std::future::pending());
        assert!(state.admit("a"));
        assert!(!state.admit("a"), "already being fetched");
        for n in 0..2 * MAX_PENDING {
            state.admit(&n.to_string());
        }
        assert_eq!(state.pending.len(), MAX_PENDING);

        let mut state = RefresherState::default();
        assert!(state.admit("b"));
        state.tasks.spawn(async { ("b".to_string(), false) });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!state.admit("b"), "failed a moment ago");
        assert!(state.pending.is_empty());
    }
}
