mod avatars;
mod backfill;
mod connector_trait;
mod extract;
mod gaps;
mod ids;
mod media;
mod members;
mod own_messages;
mod people;
mod reactions;
mod read_state;
mod read_status;
mod scheduled;
mod send;
mod sync;
mod update_loop;

#[cfg(test)]
mod tests;

pub use media::MAX_UPLOAD_BYTES;

use std::sync::Arc;
use std::time::Duration;

use crate::session::JsonFileSession;
use grammers_client::client::Client;
use grammers_mtsender::{SenderPool, SenderPoolFatHandle};
use grammers_session::updates::UpdatesLike;
use tracing::info;

use crate::error::TelegramError;

/// Built-in credentials, used when the connection config has no `api_id` /
/// `api_hash`. They were not registered for void: users should set their
/// own (https://my.telegram.org/apps); see docs/connectors.md.
const DEFAULT_API_ID: i32 = 2040;
const DEFAULT_API_HASH: &str = "b18441a1ff607e10a989891a5462e627";

pub struct TelegramConnector {
    config_id: String,
    session_path: String,
    api_id: i32,
    api_hash: String,
    /// The sync connection while `start_sync` runs. Operations (send,
    /// reply, forward, mark read, download) use it instead of opening a
    /// second connection on the same session file (TG-09).
    live: std::sync::Mutex<Option<Client>>,
    /// Days of history the one re-walk after the message id migration
    /// re-reads (`retention_days`); `0` = no limit beyond the per-dialog cap.
    history_days: u64,
}

impl TelegramConnector {
    /// Telegram's id of a stored conversation.
    pub(crate) fn chat_id_of(&self, conversation: &str) -> anyhow::Result<i64> {
        send::strip_telegram_prefix(conversation, &self.config_id)
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid conversation ID: {conversation}"))
    }

    pub fn new(
        connection_id: &str,
        session_path: &str,
        api_id: Option<i32>,
        api_hash: Option<&str>,
    ) -> Self {
        Self {
            config_id: connection_id.to_string(),
            session_path: session_path.to_string(),
            api_id: api_id.unwrap_or(DEFAULT_API_ID),
            api_hash: api_hash.unwrap_or(DEFAULT_API_HASH).to_string(),
            live: std::sync::Mutex::new(None),
            history_days: 0,
        }
    }

    /// Bound the one history re-walk that follows the message id migration
    /// to the last `days` days (the store's `retention_days`; `0` = no bound).
    pub fn with_history_days(mut self, days: u64) -> Self {
        self.history_days = days;
        self
    }

    /// Oldest timestamp the post-migration re-walk stores.
    pub(crate) fn history_cutoff(&self) -> Option<i64> {
        (self.history_days > 0).then(|| {
            let secs = i64::try_from(self.history_days.saturating_mul(86_400)).unwrap_or(i64::MAX);
            chrono::Utc::now().timestamp().saturating_sub(secs)
        })
    }

    /// Whether the built-in (not void-registered) API credentials are used.
    pub fn uses_builtin_api_credentials(&self) -> bool {
        self.api_id == DEFAULT_API_ID && self.api_hash == DEFAULT_API_HASH
    }

    /// Open a client on this connection's session and start its connection
    /// runner. Dropping the returned guard disconnects and stops the runner,
    /// on every return path (errors included).
    pub(crate) fn open(&self) -> anyhow::Result<Connected> {
        let session = Arc::new(JsonFileSession::load_or_create(&self.session_path)?);
        let pool = SenderPool::new(Arc::clone(&session), self.api_id);
        let client = Client::new(pool.handle.clone());
        let runner = tokio::spawn(pool.runner.run());
        Ok(Connected {
            client,
            handle: pool.handle,
            updates: Some(pool.updates),
            runner,
        })
    }

    /// Client for one operation: the live sync connection when this
    /// connector is syncing (the daemon), else a short-lived one that is
    /// closed when the returned value is dropped.
    pub(crate) fn op_client(&self) -> anyhow::Result<OpClient> {
        let live = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(client) = live {
            return Ok(OpClient { client, _own: None });
        }
        let own = self.open()?;
        Ok(OpClient {
            client: own.client.clone(),
            _own: Some(own),
        })
    }

    /// Publish `client` as the live connection until the guard is dropped.
    pub(crate) fn set_live(&self, client: Client) -> LiveGuard<'_> {
        *self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(client);
        LiveGuard(&self.live)
    }

    pub(crate) async fn download_by_id(
        &self,
        message_id: i32,
        chat_id: i64,
    ) -> Result<Vec<u8>, TelegramError> {
        let conn = self
            .op_client()
            .map_err(|e| TelegramError::Connection(e.to_string()))?;
        let client = &conn.client;

        let work = async {
            let peer = send::resolve_numeric_peer(client, chat_id)
                .await
                .map_err(|e| TelegramError::Connection(e.to_string()))?;

            let peer_ref = send::peer_ref(&peer)
                .await
                .map_err(|e| TelegramError::Media(e.to_string()))?;

            let messages = client
                .get_messages_by_id(peer_ref, &[message_id])
                .await
                .map_err(|e| TelegramError::Media(e.to_string()))?;

            let msg =
                messages.into_iter().flatten().next().ok_or_else(|| {
                    TelegramError::Media(format!("message not found: {message_id}"))
                })?;

            let downloadable = msg
                .media()
                .ok_or_else(|| TelegramError::Media("message has no media".into()))?;

            info!(
                connection_id = %self.config_id,
                message_id,
                chat_id,
                "downloading Telegram media"
            );

            media::download_media_to_bytes(client, &downloadable).await
        };
        match tokio::time::timeout(TRANSFER_TIMEOUT, work).await {
            Ok(result) => result,
            Err(_) => Err(TelegramError::Connection(format!(
                "Telegram did not finish the download within {}s",
                TRANSFER_TIMEOUT.as_secs()
            ))),
        }
    }
}

/// A connected client. Dropping it disconnects and stops the connection
/// runner, so an early `?` can never leak the runner task and its socket.
pub(crate) struct Connected {
    pub client: Client,
    pub handle: SenderPoolFatHandle,
    pub updates: Option<tokio::sync::mpsc::Receiver<UpdatesLike>>,
    pub runner: tokio::task::JoinHandle<()>,
}

impl Drop for Connected {
    fn drop(&mut self) {
        self.client.disconnect();
        self.runner.abort();
    }
}

/// A client for one operation; see [`TelegramConnector::op_client`].
pub(crate) struct OpClient {
    pub client: Client,
    /// Set when the operation opened its own connection: dropping it
    /// disconnects.
    pub(crate) _own: Option<Connected>,
}

/// Clears the live connection when the sync ends.
pub(crate) struct LiveGuard<'a>(&'a std::sync::Mutex<Option<Client>>);

impl Drop for LiveGuard<'_> {
    fn drop(&mut self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Limit for one request/response operation (send, reply, mark read…).
pub(crate) const OP_TIMEOUT: Duration = Duration::from_secs(120);
/// Limit for operations that move a file.
pub(crate) const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Run `fut` with a time limit, so a black-holed network cannot hang a
/// command until the OS TCP timeout.
pub(crate) async fn within<T>(
    limit: Duration,
    what: &str,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(limit, fut).await.map_err(|_| {
        anyhow::anyhow!("Telegram did not answer {what} within {}s", limit.as_secs())
    })?
}
