//! WhatsApp connector: struct, Connector impl, and orchestration.

mod connector_trait;
mod delivery;
mod extract;
mod lifecycle;
mod media;
mod ops;
mod presence;
mod self_chat;
mod send;
mod sync;

#[cfg(test)]
mod tests;

// Re-export public API for external crates
pub use self_chat::{OwnIdentity, SELF_CHAT_DISPLAY_NAME};
pub use send::{normalize_phone, parse_jid};

use std::sync::Arc;

use tokio::sync::Mutex;
use tracing::{error, info};
use wa_rs::bot::Bot;
use wa_rs::client::Client;
use wa_rs::types::events::Event;
use wa_rs_sqlite_storage::SqliteStore;
use wa_rs_tokio_transport::TokioWebSocketTransportFactory;
use wa_rs_ureq_http::UreqHttpClient;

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

    /// Connects to WhatsApp if not already connected using the saved session.
    /// Used by send/reply to establish a temporary connection.
    async fn ensure_connected(&self) -> anyhow::Result<()> {
        {
            let guard = self.client.lock().await;
            if guard.is_some() {
                return Ok(());
            }
        }

        info!(connection_id = %self.config_id, "starting WhatsApp connection for send");
        let backend = open_session_store(&self.session_db_path).await?;
        let client_holder = Arc::clone(&self.client);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Event>();

        let mut bot = Bot::builder()
            .with_backend(backend)
            .with_transport_factory(TokioWebSocketTransportFactory::new())
            .with_http_client(UreqHttpClient::new())
            .on_event(move |event, client| {
                let client_holder = Arc::clone(&client_holder);
                let tx = tx.clone();
                async move {
                    {
                        let mut holder = client_holder.lock().await;
                        if holder.is_none() {
                            *holder = Some(Arc::clone(&client));
                        }
                    }
                    if matches!(event, Event::Connected(_)) {
                        presence::schedule_unavailable(client);
                    }
                    let _ = tx.send(event);
                }
            })
            .build()
            .await?;

        let bot_future = bot.run().await?;

        tokio::select! {
            _ = bot_future => {
                anyhow::bail!("WhatsApp disconnected before connecting");
            }
            result = async {
                loop {
                    match rx.recv().await {
                        Some(Event::Connected(_)) => {
                            info!("WhatsApp connected for send");
                            return Ok::<(), anyhow::Error>(());
                        }
                        Some(Event::PairError(e)) => {
                            error!(connection_id = %self.config_id, error = ?e, "WhatsApp PairError");
                            return Err(anyhow::anyhow!("Auth error: {:?}. Run `void setup` first.", e));
                        }
                        Some(Event::LoggedOut(_)) => {
                            error!(connection_id = %self.config_id, "WhatsApp LoggedOut");
                            return Err(anyhow::anyhow!("Session expired. Run `void setup` to re-authenticate."));
                        }
                        None => {
                            error!(connection_id = %self.config_id, "WhatsApp connection closed unexpectedly");
                            return Err(anyhow::anyhow!("Connection closed unexpectedly"));
                        }
                        _ => {}
                    }
                }
            } => {
                result?;
            }
        }

        Ok(())
    }
}
