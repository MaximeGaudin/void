//! The chat and the sender of a live message.
//!
//! An update usually describes them. The short updates Telegram uses for text
//! in private chats and small groups, and its answer to a text void sends, only
//! give their ids: `Message::peer` and `Message::sender` are then empty.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use grammers_client::client::Client;
use grammers_client::message::Message as TgMessage;
use grammers_client::peer::Peer;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use tokio::sync::OnceCell;
use tracing::debug;
use void_core::models::ConversationKind;

/// Longest wait for Telegram to describe someone: live updates wait for it.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Someone Telegram did not describe is not asked about again before this.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// Whether the message is in the chat with oneself, which the answer to a
/// send names without an id.
fn is_to_self(raw: &tl::enums::Message) -> bool {
    matches!(raw, tl::enums::Message::Message(m)
        if matches!(m.peer_id, tl::enums::Peer::User(tl::types::PeerUser { user_id: 0 })))
}

/// The chat of a message, `None` for an empty one.
pub(super) fn chat_of(raw: &tl::enums::Message) -> Option<PeerId> {
    match raw {
        tl::enums::Message::Message(m) => Some(PeerId::from(&m.peer_id)),
        tl::enums::Message::Service(m) => Some(PeerId::from(&m.peer_id)),
        tl::enums::Message::Empty(_) => None,
    }
}

/// The sender of a message, `PeerId::self_user()` when it is this account
/// without its id. `None` for a post of a channel.
pub(super) fn sender_of(raw: &tl::enums::Message) -> Option<PeerId> {
    let (from, out, post) = match raw {
        tl::enums::Message::Message(m) => (&m.from_id, m.out, m.post),
        tl::enums::Message::Service(m) => (&m.from_id, m.out, m.post),
        tl::enums::Message::Empty(_) => return None,
    };
    match from {
        Some(tl::enums::Peer::User(tl::types::PeerUser { user_id: 0 })) => {
            Some(PeerId::self_user())
        }
        Some(from) => Some(PeerId::from(from)),
        None if post => None,
        None if out => Some(PeerId::self_user()),
        // In a private chat the other person is the sender.
        None => chat_of(raw).filter(|chat| chat.kind() == PeerKind::User),
    }
}

/// Kind of a chat known by its id only.
pub(super) fn kind_of(chat: PeerId, raw: &tl::enums::Message) -> ConversationKind {
    match chat.kind() {
        PeerKind::User => ConversationKind::Dm,
        PeerKind::Channel if matches!(raw, tl::enums::Message::Message(m) if m.post) => {
            ConversationKind::Channel
        }
        PeerKind::Chat | PeerKind::Channel => ConversationKind::Group,
    }
}

/// Who Telegram described during this sync.
#[derive(Default)]
pub(super) struct People {
    me: OnceCell<Peer>,
    asked: Mutex<HashMap<PeerId, (Option<Peer>, Instant)>>,
}

impl People {
    /// This account.
    pub(super) async fn me(&self, client: &Client) -> anyhow::Result<&Peer> {
        let ask = async {
            let me = tokio::time::timeout(LOOKUP_TIMEOUT, client.get_me()).await??;
            anyhow::Ok(Peer::User(me))
        };
        self.me.get_or_try_init(|| ask).await
    }

    /// `msg` with its chat, when that is the chat with oneself.
    pub(super) async fn with_chat(
        &self,
        client: &Client,
        msg: &TgMessage,
    ) -> anyhow::Result<TgMessage> {
        let mut msg = msg.clone();
        if is_to_self(&msg.raw) {
            let me = self.me(client).await?.id();
            if let (tl::enums::Message::Message(m), Some(user_id)) = (&mut msg.raw, me.bare_id()) {
                m.peer_id = tl::types::PeerUser { user_id }.into();
            }
        }
        Ok(msg)
    }

    /// Ask Telegram who `id` is, at most once. `reference` finds what is needed
    /// to ask.
    pub(super) async fn find<E>(
        &self,
        client: &Client,
        id: PeerId,
        reference: impl Future<Output = Result<Option<PeerRef>, E>>,
    ) -> Option<Peer> {
        if let Some(known) = self.known(id) {
            return known;
        }
        let ask = async {
            let reference = reference.await.ok().flatten()?;
            match client.resolve_peer(reference).await {
                Ok(peer) => Some(peer),
                Err(e) => {
                    debug!(error = %e, "Telegram did not describe a peer");
                    None
                }
            }
        };
        let found = tokio::time::timeout(LOOKUP_TIMEOUT, ask)
            .await
            .ok()
            .flatten();
        self.keep(id, found.clone());
        found
    }

    fn keep(&self, id: PeerId, found: Option<Peer>) {
        self.asked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (found, Instant::now()));
    }

    /// As if Telegram had described `peer`.
    #[cfg(test)]
    pub(super) fn remember(&self, peer: Peer) {
        self.keep(peer.id(), Some(peer));
    }

    fn known(&self, id: PeerId) -> Option<Option<Peer>> {
        let asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let (peer, at) = asked.get(&id)?;
        (peer.is_some() || at.elapsed() < RETRY_AFTER).then(|| peer.clone())
    }
}

#[cfg(test)]
mod tests {
    use grammers_tl_types::{Deserializable, Serializable};

    use super::*;

    /// A text message as the short updates give it.
    fn short(
        out: bool,
        from: Option<i64>,
        chat: tl::enums::Peer,
        text: &str,
    ) -> tl::enums::Message {
        let flags = u32::from(out) << 1 | u32::from(from.is_some()) << 8;
        let from = from.map(|id| user(id).to_bytes()).unwrap_or_default();
        let bytes = [
            flags.to_bytes(),
            0u32.to_bytes(),
            7i32.to_bytes(),
            from,
            chat.to_bytes(),
            1_700_000_000i32.to_bytes(),
            text.to_string().to_bytes(),
        ]
        .concat();
        tl::types::Message::from_bytes(&bytes).unwrap().into()
    }

    fn user(user_id: i64) -> tl::enums::Peer {
        tl::types::PeerUser { user_id }.into()
    }

    #[test]
    fn a_short_message_names_its_chat_and_sender() {
        let group: tl::enums::Peer = tl::types::PeerChat { chat_id: 55 }.into();
        for (raw, chat, sender, kind) in [
            (
                short(false, None, user(42), "hi"),
                "42",
                "42",
                ConversationKind::Dm,
            ),
            (
                short(true, None, user(42), "hi"),
                "42",
                "<self-user>",
                ConversationKind::Dm,
            ),
            (
                short(false, Some(9), group.clone(), "hi"),
                "-55",
                "9",
                ConversationKind::Group,
            ),
            (
                short(true, None, group, "hi"),
                "-55",
                "<self-user>",
                ConversationKind::Group,
            ),
        ] {
            let id = chat_of(&raw).unwrap();
            assert_eq!(id.to_string(), chat);
            assert_eq!(sender_of(&raw).unwrap().to_string(), sender);
            assert_eq!(kind_of(id, &raw), kind);
            assert!(!is_to_self(&raw));
        }
        assert!(is_to_self(&short(true, None, user(0), "note")));
    }
}
