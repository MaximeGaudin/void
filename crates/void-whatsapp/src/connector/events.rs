//! The one event handler installed on every WhatsApp connection this crate opens.
//!
//! wa-rs acks and receipts every incoming message stanza on its own, whatever
//! the application handler does with it. Once acked, the server will not
//! deliver it again. A connection whose handler ignores `Event::Message` (as
//! the CLI-side send/download connection and the pairing connection used to)
//! therefore makes those messages disappear for good. Every connection gets
//! this handler, so whatever WhatsApp delivers to it is stored.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};
use wa_rs::client::Client;
use wa_rs::types::events::Event;
use wa_rs::types::message::MessageInfo;

use void_core::db::Database;

use super::changes::{self, GroupAdmins};
use super::lifecycle::TerminalReason;
use super::presence::schedule_unavailable;
use super::read_state;
use super::receipts;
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
    group_admins: GroupAdmins,
    /// What waited for void to connect has all come: events are of now.
    live: AtomicBool,
    streams: std::sync::Mutex<Streams>,
}

/// What tells that WhatsApp has not sent everything after all.
#[derive(Default)]
struct Streams {
    lost: u64,
    /// When it last said that messages waited for void.
    announced: Option<Instant>,
}

/// Time given to the messages received while void was offline to be stored,
/// once WhatsApp said that it sent the last one.
const OFFLINE_STORE_DELAY: Duration = Duration::from_secs(5);

/// Each event has its own task: the beginning of a sync may be handled this
/// long after its end.
const EVENT_SKEW: Duration = Duration::from_secs(1);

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
            group_admins: GroupAdmins::default(),
            live: AtomicBool::new(false),
            streams: Default::default(),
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
                let me = {
                    let mut me = self.own_identity.lock().expect("mutex");
                    me.update_from_connected(pn, lid);
                    me.clone()
                };
                if let Some(db) = self.db.as_deref() {
                    me.save(db, &self.config_id);
                }
                // wa-rs marks available just before Connected; override it.
                schedule_unavailable(Arc::clone(&client));
            }
            Event::Disconnected(_)
            | Event::OfflineSyncPreview(_)
            | Event::OfflineSyncCompleted(_) => {
                if !self.follow_stream(&event).await {
                    return;
                }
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

        let sender_is_admin = match &event {
            Event::Message(msg, info) if self.needs_admin(msg, info) => {
                self.group_admins.is_sender_admin(&client, info).await
            }
            _ => false,
        };
        self.store(&event, sender_is_admin).await;

        if let Some(tx) = &self.waiter {
            if is_connection_state(&event) {
                let _ = tx.send(event);
            }
        }
    }

    fn streams(&self) -> std::sync::MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Say whether the store has every message. After some errors wa-rs opens
    /// a new stream without [`Event::Disconnected`]: only the beginning of its
    /// offline sync tells. Returns whether the event is about the stream that
    /// is open.
    async fn follow_stream(&self, event: &Event) -> bool {
        let Some(db) = self.db.as_deref() else {
            return true;
        };
        match event {
            Event::Disconnected(_) => self.streams().lost += 1,
            Event::OfflineSyncPreview(_) => {
                self.live.store(false, Ordering::Relaxed);
                self.streams().announced = Some(Instant::now());
            }
            Event::OfflineSyncCompleted(_) => {
                let (lost, ended) = (self.streams().lost, Instant::now());
                let as_of = chrono::Utc::now().timestamp();
                // The messages of that sync are stored by tasks of their own.
                tokio::time::sleep(OFFLINE_STORE_DELAY).await;
                let stored = self.live_gate.lock().await;
                drop(stored);
                let streams = self.streams();
                let is_same = streams.lost == lost
                    && streams.announced.is_none_or(|at| at <= ended + EVENT_SKEW);
                if is_same {
                    void_core::sync::caught_up(db, &self.config_id, as_of);
                }
                return is_same;
            }
            _ => return true,
        }
        void_core::sync::missed_something(db, &self.config_id);
        true
    }

    /// Whether `msg` deletes a message its sender did not write: allowed to
    /// the admins of the group only.
    fn needs_admin(&self, msg: &wa_rs_proto::whatsapp::Message, info: &MessageInfo) -> bool {
        let Some(db) = self.db.as_deref() else {
            return false;
        };
        let own_identity = self.own_identity.lock().expect("mutex").clone();
        changes::parse(msg, info.timestamp.timestamp()).is_some_and(|received| {
            changes::needs_admin(db, &self.config_id, &received, info, &own_identity)
        })
    }

    /// Store what `event` carries. Needs no client, so it is testable on its
    /// own. `sender_is_admin`: of the group the message was sent to, as far as
    /// [`Self::needs_admin`] asked.
    pub(crate) async fn store(&self, event: &Event, sender_is_admin: bool) {
        match event {
            Event::Message(msg, info) => {
                let _guard = self.live_gate.lock().await;
                let learnt = info.source.is_from_me.then(|| {
                    let mut me = self.own_identity.lock().expect("mutex");
                    let before = me.clone();
                    me.update_from_message(&info.source);
                    (*me != before).then(|| me.clone())
                });
                let Some(db) = self.db.as_deref() else {
                    warn!(connection_id = %self.config_id, msg_id = %info.id, "no store attached, WhatsApp message not stored");
                    return;
                };
                if let Some(me) = learnt.flatten() {
                    me.save(db, &self.config_id);
                }
                let own_identity = self.own_identity.lock().expect("mutex").clone();
                if let Some(received) = changes::parse(msg, info.timestamp.timestamp()) {
                    if let Err(e) = changes::apply_live(
                        db,
                        &self.config_id,
                        &received,
                        info,
                        &own_identity,
                        sender_is_admin,
                    ) {
                        warn!(connection_id = %self.config_id, error = %e, "failed to store the edit or deletion of a WhatsApp message");
                    }
                    return;
                }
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
            Event::Receipt(receipt) => {
                let Some(db) = self.db.as_deref() else {
                    return;
                };
                // In order with the messages: a read receipt says something
                // about those delivered before it.
                let _guard = self.live_gate.lock().await;
                let own_identity = self.own_identity.lock().expect("mutex").clone();
                if let Err(e) = receipts::apply(db, &self.config_id, receipt, &own_identity) {
                    warn!(connection_id = %self.config_id, error = %e, "failed to store the status of a sent WhatsApp message");
                }
                let live = self.live.load(Ordering::Relaxed);
                let now = chrono::Utc::now().timestamp();
                if let Err(e) = read_state::apply_receipt(
                    db,
                    &self.config_id,
                    receipt,
                    &own_identity,
                    live,
                    now,
                ) {
                    warn!(connection_id = %self.config_id, error = %e, "failed to store what was read on another WhatsApp device");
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
            Event::OfflineSyncCompleted(_) => self.live.store(true, Ordering::Relaxed),
            Event::MarkChatAsReadUpdate(update) => {
                let _guard = self.live_gate.lock().await;
                let Some(db) = self.db.as_deref() else { return };
                if let Err(e) = read_state::apply_mark(db, &self.config_id, update) {
                    warn!(connection_id = %self.config_id, error = %e, "failed to store a WhatsApp chat marked as read or unread");
                }
            }
            Event::Disconnected(_) => {
                self.live.store(false, Ordering::Relaxed);
                warn!(connection_id = %self.config_id, "WhatsApp disconnected, waiting for reconnect");
            }
            _ => {
                debug!(event = ?std::mem::discriminant(event), "WhatsApp event");
            }
        }
    }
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
    use wa_rs::types::events::{Disconnected, OfflineSyncCompleted, OfflineSyncPreview};

    use super::*;

    fn preview() -> Event {
        Event::OfflineSyncPreview(OfflineSyncPreview {
            total: 1,
            app_data_changes: 0,
            messages: 1,
            notifications: 0,
            receipts: 0,
        })
    }

    /// The events of `story`, each after a number of milliseconds, handled as
    /// wa-rs does: by a task each. Then whether the store has every message.
    async fn knows_everything(story: Vec<(u64, Event)>) -> bool {
        let (known, live) = after(story).await;
        // R5-6: a receipt that waited is not taken for one of now.
        assert_eq!(live, known);
        known
    }

    async fn after(story: Vec<(u64, Event)>) -> (bool, bool) {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = Some(Arc::clone(&db));
        let sink = EventSink::new("c", store, Default::default(), Default::default(), None);
        let sink = Arc::new(sink);
        let mut tasks = Vec::new();
        for (after, event) in story {
            tokio::time::sleep(Duration::from_millis(after)).await;
            let sink = Arc::clone(&sink);
            tasks.push(tokio::spawn(async move {
                if sink.follow_stream(&event).await {
                    sink.store(&event, false).await;
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let at = db.get_sync_state("c", "caught_up_at").unwrap();
        let known = at.is_some_and(|at| !at.is_empty());
        (known, sink.live.load(Ordering::Relaxed))
    }

    /// R4-CH-7: what an earlier stream had read says nothing of the next one.
    #[tokio::test(start_paused = true)]
    async fn caught_up_is_about_the_stream_that_is_open() {
        let done = || Event::OfflineSyncCompleted(OfflineSyncCompleted { count: 1 });
        let lost = || Event::Disconnected(Disconnected);

        assert!(knows_everything(vec![(0, preview()), (10, done())]).await);
        // The beginning handled just after the end.
        assert!(knows_everything(vec![(0, done()), (10, preview())]).await);
        assert!(!knows_everything(vec![(0, done()), (9_000, lost())]).await);
        // A new stream without a word about the end of the former one.
        assert!(!knows_everything(vec![(0, done()), (9_000, preview())]).await);
        assert!(!knows_everything(vec![(0, done()), (3_000, preview())]).await);
        // Lost, and open again, while the messages were being stored.
        assert!(!knows_everything(vec![(0, done()), (1_000, lost())]).await);
        let again = vec![
            (0, done()),
            (1_000, lost()),
            (1_000, preview()),
            (9_000, done()),
        ];
        assert!(knows_everything(again).await);
    }
}
