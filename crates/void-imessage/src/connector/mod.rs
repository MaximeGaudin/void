#[cfg(target_os = "macos")]
mod attachments;
#[cfg(target_os = "macos")]
mod automation;
#[cfg(target_os = "macos")]
mod contacts;
#[cfg(target_os = "macos")]
pub mod send;
#[cfg(target_os = "macos")]
pub mod store;
#[cfg(target_os = "macos")]
mod sync;
pub mod typedstream;

#[cfg(all(test, target_os = "macos"))]
mod attachments_tests;
#[cfg(all(test, target_os = "macos"))]
mod send_tests;
#[cfg(all(test, target_os = "macos"))]
mod store_tests;
#[cfg(all(test, target_os = "macos"))]
mod test_fixtures;
#[cfg(test)]
mod typedstream_tests;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::mentions::Member;
use void_core::models::{ConnectorType, HealthStatus, Message, MessageContent};
#[cfg(target_os = "macos")]
use void_core::scheduled::not_sent;

use crate::CONNECTOR_ID;

/// Days of history the first sync imports unless configured otherwise.
pub const DEFAULT_BACKFILL_DAYS: u64 = 15;

/// Name and content of an attachment, or why it could not be read.
pub type DownloadedFile = (String, anyhow::Result<Vec<u8>>);

/// Off macOS the two store fields are carried but never read: every code path
/// that touches them is `#[cfg(target_os = "macos")]`, so `-D warnings` turns
/// the resulting dead-code lint into a build error on Linux and Windows. The
/// fields stay in the struct rather than being cfg-gated themselves so that
/// `new()` keeps one signature on every platform and the caller in void-cli
/// does not need its own gating.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct ImessageConnector {
    config_id: String,
    db_path: PathBuf,
    poll_interval_secs: u64,
    backfill_days: u64,
}

impl ImessageConnector {
    pub fn new(connection_id: &str, db_path: PathBuf, poll_interval_secs: u64) -> Self {
        Self {
            config_id: connection_id.to_string(),
            db_path,
            poll_interval_secs,
            backfill_days: DEFAULT_BACKFILL_DAYS,
        }
    }

    /// How much history the first sync imports, in days (default
    /// [`DEFAULT_BACKFILL_DAYS`]). Later syncs continue from the cursor.
    pub fn with_backfill_days(mut self, days: u64) -> Self {
        self.backfill_days = days;
        self
    }

    /// Read the files attached to `msg`, each with its name: the one at
    /// `index` (position in `metadata.attachments`), or all of them. With
    /// `to_jpeg`, HEIC pictures are converted to JPEG.
    ///
    /// One result means a single file; several keep the order, and thus the
    /// indexes, of `metadata.attachments`.
    pub async fn download(
        &self,
        msg: &Message,
        index: Option<usize>,
        to_jpeg: bool,
    ) -> anyhow::Result<Vec<DownloadedFile>> {
        #[cfg(target_os = "macos")]
        {
            attachments::download(&self.db_path, &self.config_id, msg, index, to_jpeg).await
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (msg, index, to_jpeg);
            anyhow::bail!("iMessage attachments can only be read on the Mac that synced them")
        }
    }
}

#[async_trait]
impl Connector for ImessageConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(CONNECTOR_ID)
    }

    fn connection_id(&self) -> &str {
        &self.config_id
    }

    /// `me`, the sender of the user's messages, and the numbers and addresses
    /// they were sent from, as the Messages store has them.
    #[cfg(target_os = "macos")]
    fn own_identity(&self) -> Option<void_core::models::Identity> {
        let mut me = void_core::models::Identity::new([sync::OWN_SENDER.to_string()]);
        match store::open_read_only(&self.db_path)
            .map_err(anyhow::Error::from)
            .and_then(|conn| store::own_handles(&conn))
        {
            Ok(handles) => me.add_ids(handles),
            Err(e) => {
                tracing::warn!(connection_id = %self.config_id, error = %e, "cannot read my own iMessage addresses")
            }
        }
        Some(me)
    }

    /// Nothing to authenticate: access is granted by macOS, not by a token.
    /// The interactive part is a system permission, so report what is actually
    /// blocking rather than pretending to log in.
    async fn authenticate(&mut self) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        {
            store::open_read_only(&self.db_path)?;
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            anyhow::bail!("iMessage is only available on macOS")
        }
    }

    async fn start_sync(
        &self,
        _db: Arc<Database>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        {
            sync::run_sync(
                &_db,
                &self.config_id,
                &self.db_path,
                self.poll_interval_secs,
                self.backfill_days,
                contacts::default_dir(),
                _cancel,
            )
            .await
        }
        #[cfg(not(target_os = "macos"))]
        {
            anyhow::bail!("iMessage is only available on macOS")
        }
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        #[cfg(target_os = "macos")]
        {
            // A real bounded read, not an existence check: the file's metadata
            // is readable without Full Disk Access, so `exists()` reports
            // healthy on a store we cannot actually read.
            let (ok, message) = match store::open_read_only(&self.db_path) {
                Ok(_) => (
                    true,
                    format!("Messages store readable at {:?}", self.db_path),
                ),
                Err(err) => (false, err.to_string()),
            };
            Ok(HealthStatus {
                connection_id: self.config_id.clone(),
                connector_type: ConnectorType::from_static(CONNECTOR_ID),
                ok,
                message,
                last_sync: None,
                message_count: None,
                warning: automation::warning().await,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(HealthStatus::unhealthy(
                &self.config_id,
                ConnectorType::from_static(CONNECTOR_ID),
                "iMessage is only available on macOS".to_string(),
            ))
        }
    }

    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        #[cfg(target_os = "macos")]
        {
            send::send_and_confirm(
                &self.db_path,
                &self.config_id,
                to,
                &content,
                std::time::Duration::from_secs(15),
            )
            .await
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (to, content);
            anyhow::bail!("iMessage sending is only available on macOS")
        }
    }

    async fn reply(
        &self,
        message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        #[cfg(target_os = "macos")]
        {
            // The reply id names a message, not a recipient: look up its chat
            // (or sender) in the Messages store.
            let to = {
                let conn = store::open_read_only(&self.db_path).map_err(not_sent)?;
                send::resolve_reply_recipient(&conn, &self.config_id, message_id)
                    .map_err(not_sent)?
            };
            send::send_and_confirm(
                &self.db_path,
                &self.config_id,
                &to,
                &content,
                std::time::Duration::from_secs(15),
            )
            .await
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (message_id, content, _in_thread);
            anyhow::bail!("iMessage sending is only available on macOS")
        }
    }

    /// Read from the Messages store of this Mac, with the names of Contacts.
    async fn members(&self, conversation: &str) -> anyhow::Result<Vec<Member>> {
        #[cfg(target_os = "macos")]
        {
            let mut book = contacts::ContactBook::new(contacts::default_dir());
            book.refresh();
            sync::members(&self.db_path, conversation, &book.contacts)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = conversation;
            anyhow::bail!("iMessage is only available on macOS")
        }
    }
}
