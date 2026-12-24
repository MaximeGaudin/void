//! WhatsApp connector: struct, Connector impl, and orchestration.

mod avatars;
mod changes;
mod connector_trait;
mod delivery;
mod events;
mod extract;
mod host;
mod jid_alias;
mod lifecycle;
mod media;
mod mentions;
mod ops;
mod own_messages;
mod presence;
mod quote;
mod reaction;
mod read_state;
mod receipts;
mod self_chat;
mod send;
mod standalone;
mod sync;

#[cfg(test)]
mod tests;

// Re-export public API for external crates
pub(crate) use media::create_part_file;
pub use media::{MAX_TRANSFER_TIMEOUT, MAX_UPLOAD_BYTES};
pub use mentions::{check_mention, check_mentions};
pub use self_chat::{OwnIdentity, SELF_CHAT_DISPLAY_NAME};
pub use send::{normalize_phone, normalize_recipient, parse_jid};

use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{error, info, warn};
use wa_rs::client::Client;
use wa_rs::types::events::Event;
use wa_rs_sqlite_storage::SqliteStore;

use standalone::Standalone;

/// How long a CLI-side connection may take to come up.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Where a sent message went, to file it under the conversation sync uses.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SentTo<'a> {
    /// A chat JID, as sent to.
    Chat(&'a str),
    /// Notes-to-self: stored under the account's own LID, the key sync uses
    /// for that thread, whatever form the target was given in.
    SelfChat(&'a str),
}

impl SentTo<'_> {
    fn chat_jid(self, identity: &OwnIdentity) -> String {
        match self {
            Self::Chat(jid) => jid.to_string(),
            Self::SelfChat(target) => identity.self_chat_jid().unwrap_or(target).to_string(),
        }
    }
}

pub struct WhatsAppConnector {
    config_id: String,
    session_db_path: String,
    client: Arc<Mutex<Option<Arc<Client>>>>,
    own_identity: Arc<std::sync::Mutex<OwnIdentity>>,
    /// Store that sent messages are recorded into (see [`Self::attach_store`]).
    store_db: Arc<std::sync::Mutex<Option<Arc<void_core::db::Database>>>>,
    /// Last terminal event of the sync connection (logout, ban, replaced
    /// stream...). Cleared when a new sync run starts.
    terminal: Arc<std::sync::Mutex<Option<lifecycle::TerminalReason>>>,
}

/// Open the WhatsApp session store, restricting it (and its WAL sidecars) to
/// owner-only. The SQLite DB holds the paired-device session keys, so it must
/// not be world-readable.
pub(crate) async fn open_session_store(path: &str) -> anyhow::Result<Arc<SqliteStore>> {
    let store = SqliteStore::new(path).await?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = std::path::PathBuf::from(format!("{path}{suffix}"));
        if p.exists() {
            let _ = void_core::config::restrict_file(&p);
        }
    }
    Ok(Arc::new(store))
}

impl WhatsAppConnector {
    pub fn new(connection_id: &str, session_db_path: &str) -> Self {
        Self {
            config_id: connection_id.to_string(),
            session_db_path: session_db_path.to_string(),
            client: Arc::new(Mutex::new(None)),
            own_identity: Arc::new(std::sync::Mutex::new(OwnIdentity::default())),
            store_db: Arc::new(std::sync::Mutex::new(None)),
            terminal: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Record messages sent through this connector into `db`. WhatsApp never
    /// echoes a device's own sends back to it, so this is the only way they
    /// reach the store. `start_sync` attaches its store itself.
    pub fn attach_store(&self, db: Arc<void_core::db::Database>) {
        *self.store_db.lock().expect("mutex") = Some(db);
    }

    /// Store a message this connector just sent; a failure is logged, never
    /// turned into a send error (the message did go out).
    pub(crate) async fn record_sent(
        &self,
        client: &Client,
        to: SentTo<'_>,
        msg_id: &str,
        msg: &wa_rs_proto::whatsapp::Message,
    ) {
        let Some(db) = self.store_db.lock().expect("mutex").clone() else {
            tracing::warn!(connection_id = %self.config_id, message_id = %msg_id, "no store attached, sent WhatsApp message not recorded");
            return;
        };
        // Outside the daemon the identity is only learnt from the client.
        let identity = self.own_identity.lock().expect("mutex").clone();
        let identity = identity.enrich_from_client(client).await;
        let chat_jid = to.chat_jid(&identity);
        if let Some(lid_user) = chat_jid.strip_suffix("@lid") {
            if let Some(pn) = client.get_phone_number_from_lid(lid_user).await {
                jid_alias::remember(
                    &db,
                    &self.config_id,
                    &chat_jid,
                    &format!("{pn}@s.whatsapp.net"),
                );
            }
        }
        self.store_sent(&db, &identity, &chat_jid, msg_id, msg);
    }

    fn store_sent(
        &self,
        db: &void_core::db::Database,
        identity: &OwnIdentity,
        chat_jid: &str,
        msg_id: &str,
        msg: &wa_rs_proto::whatsapp::Message,
    ) {
        let now = chrono::Utc::now().timestamp();
        if let Err(e) =
            sync::store_sent_message(db, &self.config_id, identity, chat_jid, msg_id, msg, now)
        {
            tracing::warn!(connection_id = %self.config_id, message_id = %msg_id, error = %e, "failed to store sent WhatsApp message");
        }
    }

    /// The store a CLI-side connection writes into: the attached one, else
    /// `void.db` next to the session file (both live in the store directory).
    ///
    /// Whatever WhatsApp delivers to a connection is acked by wa-rs and never
    /// delivered again, so a connection without a store loses messages.
    fn store_for_connection(&self) -> Option<Arc<void_core::db::Database>> {
        if let Some(db) = self.store_db.lock().expect("mutex").clone() {
            return Some(db);
        }
        let dir = std::path::Path::new(&self.session_db_path).parent()?;
        if !dir.is_dir() {
            return None;
        }
        match void_core::db::Database::open(&dir.join("void.db")) {
            Ok(db) => {
                let db = Arc::new(db);
                self.attach_store(Arc::clone(&db));
                Some(db)
            }
            Err(e) => {
                warn!(connection_id = %self.config_id, error = %e, "cannot open the void store");
                None
            }
        }
    }

    fn event_sink(
        &self,
        db: Option<Arc<void_core::db::Database>>,
        waiter: Option<tokio::sync::mpsc::UnboundedSender<Event>>,
    ) -> events::EventSink {
        events::EventSink::new(
            &self.config_id,
            db,
            Arc::clone(&self.own_identity),
            Arc::clone(&self.terminal),
            waiter,
        )
    }

    /// The client of this connection's session, with its events going through
    /// the shared [`events::EventSink`], published for sends. Every connection
    /// this crate opens goes through here, so none of them can drop incoming
    /// messages.
    async fn host(
        &self,
        db: Option<Arc<void_core::db::Database>>,
        waiter: Option<tokio::sync::mpsc::UnboundedSender<Event>>,
    ) -> anyhow::Result<Arc<host::Host>> {
        let host = host::acquire(&self.session_db_path, self.event_sink(db, waiter)).await?;
        *self.client.lock().await = Some(host.client());
        Ok(host)
    }

    /// Start the periodic tasks of one sync run. They stop with the returned
    /// guard: `cancel` belongs to the supervisor and outlives a failed run.
    fn spawn_refreshers(
        &self,
        db: Arc<void_core::db::Database>,
        cancel: &CancellationToken,
    ) -> DropGuard {
        let run = cancel.child_token();
        presence::spawn_unavailable_refresher(Arc::clone(&self.client), run.clone());
        avatars::spawn_refresher(
            Arc::clone(&self.client),
            db,
            self.config_id.clone(),
            run.clone(),
        );
        run.drop_guard()
    }

    /// Wait until a connection opened with a waiter channel is usable.
    ///
    /// `pairing` allows showing a QR code and accepts `PairSuccess`; without
    /// it a QR code means the session is not paired, which is an error.
    async fn await_ready(
        &self,
        bot_task: &mut tokio::task::JoinHandle<()>,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
        pairing: bool,
    ) -> anyhow::Result<()> {
        let wait = async {
            loop {
                match rx.recv().await {
                    Some(Event::Connected(_)) => {
                        info!(connection_id = %self.config_id, "WhatsApp connected");
                        return Ok(());
                    }
                    Some(Event::PairSuccess(_)) if pairing => {
                        info!(connection_id = %self.config_id, "WhatsApp paired successfully");
                        return Ok(());
                    }
                    Some(Event::PairingQrCode { code, .. }) if pairing => {
                        eprintln!(
                            "Scan this QR code with WhatsApp > Linked Devices > Link a Device:\n"
                        );
                        sync::render_qr(&code);
                    }
                    Some(Event::PairingQrCode { .. }) => {
                        anyhow::bail!(
                            "WhatsApp connection '{}' is not paired. Run `void setup` first.",
                            self.config_id
                        );
                    }
                    Some(Event::PairError(e)) => {
                        error!(connection_id = %self.config_id, error = ?e, "WhatsApp PairError");
                        anyhow::bail!("WhatsApp pairing error: {:?}. Run `void setup` first.", e);
                    }
                    Some(other) => {
                        if let Some(reason) = lifecycle::TerminalReason::from_event(&other) {
                            anyhow::bail!("{reason}");
                        }
                    }
                    None => {
                        error!(connection_id = %self.config_id, "WhatsApp connection closed unexpectedly");
                        anyhow::bail!("WhatsApp connection closed unexpectedly");
                    }
                }
            }
        };
        let result = tokio::select! {
            _ = bot_task => Err(anyhow::anyhow!("WhatsApp disconnected before connecting")),
            result = wait => result,
        };
        if result.is_err() {
            *self.client.lock().await = None;
        }
        result
    }

    /// The connection an operation (send, reply, react, download) runs on: the
    /// one of the sync run, else one opened with the saved session, to be
    /// closed after the operation. Messages WhatsApp delivers to it are stored
    /// like the daemon would.
    async fn connect(&self) -> anyhow::Result<Standalone> {
        if self.client.lock().await.is_some() {
            return Ok(Standalone::borrowed());
        }
        let turn = host::turn(&self.session_db_path).await;
        let Some(db) = self.store_for_connection() else {
            anyhow::bail!(
                "cannot open the void store to connect WhatsApp '{}' outside the daemon \
                 (messages received on that connection would be lost). Start `void sync` \
                 and retry.",
                self.config_id
            );
        };

        info!(connection_id = %self.config_id, "opening a WhatsApp connection for one operation");
        *self.terminal.lock().expect("mutex") = None;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
        let host = self.host(Some(db), Some(tx)).await?;
        let mut connection = Standalone::start(self, host, turn).await?;
        let Some(task) = connection.task() else {
            return Ok(connection);
        };
        // wa-rs retries a failed connect forever: offline, this would never
        // return.
        let ready =
            tokio::time::timeout(CONNECT_TIMEOUT, self.await_ready(task, &mut rx, false)).await;
        let error = match ready {
            Ok(Ok(())) => return Ok(connection),
            Ok(Err(e)) => e,
            Err(_) => anyhow::anyhow!(
                "WhatsApp did not connect within {}s (offline?)",
                CONNECT_TIMEOUT.as_secs()
            ),
        };
        connection.close().await;
        Err(error)
    }
}
