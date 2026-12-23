//! The one event handler installed on every WhatsApp connection this crate opens.
//!
//! wa-rs acks and receipts every incoming message stanza on its own, whatever
//! the application handler does with it. Once acked, the server will not
//! deliver it again. A connection whose handler ignores `Event::Message` (as
//! the CLI-side send/download connection and the pairing connection used to)
//! therefore makes those messages disappear for good. Every connection gets
//! this handler, so whatever WhatsApp delivers to it is stored.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, info, warn};
use wa_rs::client::Client;
use wa_rs::features::GroupParticipant;
use wa_rs::types::events::Event;
use wa_rs::types::message::{MessageInfo, MessageSource};
use wa_rs_binary::jid::JidExt;

use void_core::db::Database;

use super::lifecycle::TerminalReason;
use super::presence::schedule_unavailable;
use super::revision::{self, Change, Outcome};
use super::self_chat::OwnIdentity;
use super::sync::{handle_message, render_qr, store_conversation};

/// Shared state of one connection's event handler.
pub(crate) struct EventSink {
    pub(crate) config_id: String,
    /// Where messages are stored. `None` only when no store could be opened
    /// at all; such messages are then logged as lost.
    pub(crate) db: Option<Arc<Database>>,
    pub(crate) own_identity: Arc<std::sync::Mutex<OwnIdentity>>,
    pub(crate) terminal: Arc<std::sync::Mutex<Option<TerminalReason>>>,
    /// Receives the connection-state events a caller waits on (connected,
    /// pairing, logout). `None` for the long-running sync connection.
    pub(crate) waiter: Option<UnboundedSender<Event>>,
    /// Cumulative number of imported history messages.
    history_count: AtomicU64,
    /// wa-rs spawns one task per event. Serialize history decode+store so a
    /// backfill of hundreds of conversations does not decode every payload at
    /// once while they convoy on the database mutex.
    history_gate: tokio::sync::Mutex<()>,
    /// Live messages one at a time: two messages of a chat arriving together
    /// would otherwise race on the context window (read the last message,
    /// then insert) and fire their hooks in arbitrary order.
    live_gate: tokio::sync::Mutex<()>,
}

impl EventSink {
    pub(crate) fn new(
        config_id: &str,
        db: Option<Arc<Database>>,
        own_identity: Arc<std::sync::Mutex<OwnIdentity>>,
        terminal: Arc<std::sync::Mutex<Option<TerminalReason>>>,
        waiter: Option<UnboundedSender<Event>>,
    ) -> Self {
        Self {
            config_id: config_id.to_string(),
            db,
            own_identity,
            terminal,
            waiter,
            history_count: AtomicU64::new(0),
            history_gate: tokio::sync::Mutex::new(()),
            live_gate: tokio::sync::Mutex::new(()),
        }
    }

    /// Entry point registered with `Bot::on_event`.
    pub(crate) async fn handle(&self, event: Event, client: Arc<Client>) {
        if let Some(reason) = TerminalReason::from_event(&event) {
            error!(connection_id = %self.config_id, %reason, "WhatsApp connection ended");
            void_core::status!("[whatsapp:{}] [error] {reason}", self.config_id);
            *self.terminal.lock().expect("mutex") = Some(reason);
        }

        match &event {
            Event::Connected(_) => {
                info!(connection_id = %self.config_id, "WhatsApp connected");
                let pn = client.get_pn().await;
                let lid = client.get_lid().await;
                self.own_identity
                    .lock()
                    .expect("mutex")
                    .update_from_connected(pn, lid);
                // wa-rs marks available just before Connected; override it.
                schedule_unavailable(Arc::clone(&client));
            }
            Event::SelfPushNameUpdated(_) => {
                // wa-rs may call set_available after pushname sync; beat that race.
                schedule_unavailable(Arc::clone(&client));
            }
            Event::PairingQrCode { code, .. } if self.waiter.is_none() => {
                eprintln!("Scan this QR code with WhatsApp:\n");
                render_qr(code);
            }
            _ => {}
        }

        if !self.delete_revoked(&event, &client).await {
            self.store(&event).await;
        }

        if let Some(tx) = &self.waiter {
            if is_connection_state(&event) {
                let _ = tx.send(event);
            }
        }
    }

    /// Delete the message that `event` deletes for everyone, asking WhatsApp
    /// for the group's admins when its author is someone else. Returns `false`
    /// for any other event.
    ///
    /// Admin rights that cannot be confirmed count as none: a message kept by
    /// mistake can still be archived, one deleted by mistake is lost.
    async fn delete_revoked(&self, event: &Event, client: &Client) -> bool {
        let (Event::Message(msg, info), Some(db)) = (event, self.db.as_deref()) else {
            return false;
        };
        if !matches!(revision::change_of(msg), Some((_, Change::Revoke))) {
            return false;
        }
        let mut outcome = self.revoke(db, msg, info, false).await;
        if matches!(outcome, Ok(Outcome::NeedsAdmin)) {
            let lookup = is_group_admin(client, &info.source);
            let is_admin = match tokio::time::timeout(ADMIN_LOOKUP_TIMEOUT, lookup).await {
                Ok(Ok(is_admin)) => is_admin,
                Ok(Err(e)) => {
                    warn!(connection_id = %self.config_id, error = %e, "cannot tell who the admins of a WhatsApp group are");
                    false
                }
                Err(_) => {
                    warn!(connection_id = %self.config_id, "WhatsApp did not name the admins of a group in time");
                    false
                }
            };
            if is_admin {
                outcome = self.revoke(db, msg, info, true).await;
            } else {
                debug!(msg_id = %info.id, "keeping a message deleted by someone not known to be an admin");
            }
        }
        if let Err(e) = outcome {
            warn!(connection_id = %self.config_id, error = %e, "failed to delete a WhatsApp message");
        }
        true
    }

    async fn revoke(
        &self,
        db: &Database,
        msg: &wa_rs_proto::whatsapp::Message,
        info: &MessageInfo,
        by_admin: bool,
    ) -> anyhow::Result<Outcome> {
        let _guard = self.live_gate.lock().await;
        let own_identity = self.own_identity.lock().expect("mutex").clone();
        revision::apply(db, &self.config_id, msg, info, &own_identity, by_admin)
    }

    /// Store what `event` carries. Needs no client, so it is testable on its own.
    pub(crate) async fn store(&self, event: &Event) {
        match event {
            Event::Message(msg, info) => {
                let _guard = self.live_gate.lock().await;
                if info.source.is_from_me {
                    self.own_identity
                        .lock()
                        .expect("mutex")
                        .update_from_message(&info.source);
                }
                let Some(db) = self.db.as_deref() else {
                    warn!(connection_id = %self.config_id, msg_id = %info.id, "no store attached, WhatsApp message not stored");
                    return;
                };
                let own_identity = self.own_identity.lock().expect("mutex").clone();
                match handle_message(db, &self.config_id, msg, info, &own_identity) {
                    Ok(Some(stored)) => {
                        // Message text stays out of the daemon log (a plain
                        // file in the store) unless debug logging is on.
                        debug!(
                            connection_id = %self.config_id,
                            timestamp = stored.timestamp,
                            conversation = %stored.conv_name,
                            from_me = info.source.is_from_me,
                            preview = %stored.body_preview,
                            "stored WhatsApp message"
                        );
                    }
                    Ok(None) => {}
                    Err(e) => warn!("Failed to store WA message: {e}"),
                }
            }
            Event::JoinedGroup(lazy_conv) => {
                // wa-rs 0.2 delivers history sync here, one conversation per
                // event, not through Event::HistorySync (never dispatched).
                //
                // Use get(), not conversation(): the latter clears
                // conv.messages after decoding to save memory, so it would
                // hand us metadata with an empty message list. get() keeps the
                // messages and returns None when decode yields an empty id
                // (empty or undecodable payload).
                let Some(db) = self.db.as_deref() else {
                    warn!(connection_id = %self.config_id, "no store attached, WhatsApp history conversation not stored");
                    return;
                };
                let _guard = self.history_gate.lock().await;
                let own_identity = self.own_identity.lock().expect("mutex").clone();
                let Some(conv) = lazy_conv.get() else {
                    warn!(
                        connection_id = %self.config_id,
                        "skipping history conversation with empty or undecodable id"
                    );
                    return;
                };
                match store_conversation(db, &self.config_id, &own_identity, conv) {
                    Ok(0) => {}
                    Ok(n) => {
                        let hist = self.history_count.fetch_add(n, Ordering::Relaxed) + n;
                        // Cumulative counter rather than one line per
                        // conversation: a backfill carries hundreds.
                        if hist % 250 < n {
                            eprintln!(
                                "[whatsapp:{}] history sync: {hist} messages imported",
                                self.config_id
                            );
                        }
                    }
                    Err(e) => warn!("Failed to store history conversation: {e}"),
                }
            }
            Event::MuteUpdate(mute) => {
                debug!(
                    jid = %mute.jid,
                    is_muted = mute.action.muted.unwrap_or(false),
                    from_full_sync = mute.from_full_sync,
                    "WhatsApp mute update ignored (mute list is managed in config.toml)"
                );
            }
            Event::Disconnected(_) => {
                warn!(connection_id = %self.config_id, "WhatsApp disconnected, waiting for reconnect");
            }
            _ => {
                debug!(event = ?std::mem::discriminant(event), "WhatsApp event");
            }
        }
    }
}

/// Longest wait for the participants of a group.
const ADMIN_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Ask WhatsApp whether the sender of a group message is one of its admins.
async fn is_group_admin(client: &Client, source: &MessageSource) -> anyhow::Result<bool> {
    let group = client.groups().get_metadata(&source.chat).await?;
    Ok(admins_include(&group.participants, source))
}

/// The group and the message may each name a person by phone number or LID.
fn admins_include(participants: &[GroupParticipant], source: &MessageSource) -> bool {
    let sender = [Some(&source.sender), source.sender_alt.as_ref()];
    participants.iter().filter(|p| p.is_admin).any(|admin| {
        [Some(&admin.jid), admin.phone_number.as_ref()]
            .into_iter()
            .flatten()
            .any(|jid| sender.into_iter().flatten().any(|s| s.is_same_user_as(jid)))
    })
}

/// Events a caller waiting for the connection to come up cares about.
fn is_connection_state(event: &Event) -> bool {
    matches!(
        event,
        Event::Connected(_)
            | Event::PairSuccess(_)
            | Event::PairError(_)
            | Event::PairingQrCode { .. }
            | Event::LoggedOut(_)
            | Event::StreamReplaced(_)
            | Event::ClientOutdated(_)
            | Event::TemporaryBan(_)
            | Event::ConnectFailure(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_admin_is_known_by_either_address() {
        let jid = |jid: &str| jid.parse::<wa_rs::Jid>().unwrap();
        let member = |lid: &str, phone: &str, is_admin| GroupParticipant {
            jid: jid(lid),
            phone_number: Some(jid(phone)),
            is_admin,
        };
        let group = [
            member("111@lid", "33611111111@s.whatsapp.net", true),
            member("222@lid", "33622222222@s.whatsapp.net", false),
        ];
        let from = |sender: &str, alt: Option<&str>| MessageSource {
            sender: jid(sender),
            sender_alt: alt.map(jid),
            ..Default::default()
        };
        for (sender, alt, expected) in [
            ("111:3@lid", None, true),
            ("33611111111@s.whatsapp.net", None, true),
            ("999@lid", Some("33611111111@s.whatsapp.net"), true),
            ("222@lid", None, false),
            ("333@lid", None, false),
        ] {
            assert_eq!(
                admins_include(&group, &from(sender, alt)),
                expected,
                "{sender}"
            );
        }
    }
}
