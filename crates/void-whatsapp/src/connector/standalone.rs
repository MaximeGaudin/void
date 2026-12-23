//! A connection opened for one operation, outside the sync daemon.
//!
//! It is closed as soon as the operation ends. `void mcp` lives as long as
//! its client: left open, the connection would make the next operation fail
//! (a running wa-rs client cannot be started again) and take the session away
//! from a daemon started later.

use std::sync::Arc;

use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;
use wa_rs::client::Client;

use super::lifecycle::{self, TerminalReason};
use super::{host, WhatsAppConnector};

/// The connection an operation runs on. Holds nothing when the connector
/// already had one, which belongs to the sync run.
///
/// Dropping it closes the connection too, in the background: an MCP client can
/// cancel an operation half-way.
#[must_use = "the connection is closed when this is dropped"]
pub(super) struct Standalone(Option<Open>);

struct Open {
    client: Arc<Client>,
    task: JoinHandle<()>,
    /// Where the connector publishes the client for its sends.
    slot: Arc<Mutex<Option<Arc<Client>>>>,
    terminal: Arc<std::sync::Mutex<Option<TerminalReason>>>,
    session_path: String,
    /// Operations on one session wait for each other: they share its client.
    _turn: OwnedMutexGuard<()>,
}

impl Standalone {
    pub(super) const fn borrowed() -> Self {
        Self(None)
    }

    /// Start `host`, whose client `connector` has published.
    ///
    /// In a task of its own: a start that is interrupted leaves a client that
    /// can neither be used nor started again.
    pub(super) async fn start(
        connector: &WhatsAppConnector,
        host: Arc<host::Host>,
        turn: OwnedMutexGuard<()>,
    ) -> anyhow::Result<Self> {
        let slot = Arc::clone(&connector.client);
        let terminal = Arc::clone(&connector.terminal);
        let session_path = connector.session_db_path.clone();
        tokio::spawn(async move {
            match host.run().await {
                Ok(task) => Ok(Self(Some(Open {
                    client: host.client(),
                    task,
                    slot,
                    terminal,
                    session_path,
                    _turn: turn,
                }))),
                Err(e) => {
                    slot.lock().await.take();
                    host::forget(&session_path).await;
                    Err(e)
                }
            }
        })
        .await?
    }

    /// The task that runs the connection.
    pub(super) fn task(&mut self) -> Option<&mut JoinHandle<()>> {
        self.0.as_mut().map(|open| &mut open.task)
    }

    pub(super) async fn close(mut self) {
        if let Some(open) = self.0.take() {
            // Goes on when the caller is cancelled while it waits.
            let _ = tokio::spawn(open.close()).await;
        }
    }
}

impl Drop for Standalone {
    fn drop(&mut self) {
        if let (Some(open), Ok(runtime)) = (self.0.take(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(open.close());
        }
    }
}

impl Open {
    async fn close(mut self) {
        self.slot.lock().await.take();
        let stopped = lifecycle::close(self.client.disconnect(), &mut self.task).await;
        let logged_out = matches!(
            *self.terminal.lock().expect("mutex"),
            Some(TerminalReason::LoggedOut(_))
        );
        if !stopped || logged_out {
            host::forget(&self.session_path).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A connection whose wa-rs client runs, and retries for ever because
    /// nothing listens on its address.
    async fn running(connector: &WhatsAppConnector, client: &Arc<Client>) -> Standalone {
        *connector.client.lock().await = Some(Arc::clone(client));
        let runner = Arc::clone(client);
        Standalone(Some(Open {
            client: Arc::clone(client),
            task: tokio::spawn(async move { runner.run().await }),
            slot: Arc::clone(&connector.client),
            terminal: Arc::clone(&connector.terminal),
            session_path: connector.session_db_path.clone(),
            _turn: host::turn(&connector.session_db_path).await,
        }))
    }

    /// `run` returns at once on a client that is already running, which an
    /// operation reports as "disconnected before connecting".
    async fn can_run(client: &Arc<Client>) -> bool {
        let runner = Arc::clone(client);
        let mut task = tokio::spawn(async move { runner.run().await });
        let returned = tokio::time::timeout(Duration::from_millis(500), &mut task).await;
        task.abort();
        returned.is_err()
    }

    fn connector(session: &str) -> WhatsAppConnector {
        WhatsAppConnector::new("c", session)
    }

    #[tokio::test]
    async fn a_closed_connection_can_be_opened_again() {
        let client = super::super::tests::offline_client().await;
        let connector = connector("/nonexistent/standalone-close.db");

        let connection = running(&connector, &client).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!can_run(&client).await, "still running");
        connection.close().await;
        assert!(connector.client.lock().await.is_none());
        assert!(can_run(&client).await);
    }

    #[tokio::test]
    async fn a_cancelled_operation_closes_its_connection() {
        let client = super::super::tests::offline_client().await;
        let connector = connector("/nonexistent/standalone-drop.db");

        drop(running(&connector, &client).await);
        // The next operation gets its turn once the connection is closed.
        let turn = host::turn(&connector.session_db_path);
        let _turn = tokio::time::timeout(Duration::from_secs(20), turn)
            .await
            .expect("the turn is given back");
        assert!(connector.client.lock().await.is_none());
        assert!(can_run(&client).await);
    }

    #[tokio::test]
    async fn the_connection_of_a_sync_run_is_left_open() {
        let client = super::super::tests::offline_client().await;
        let connector = connector("/nonexistent/standalone-sync.db");
        *connector.client.lock().await = Some(client);
        let connection = connector.connect().await.unwrap();
        connection.close().await;
        assert!(connector.client.lock().await.is_some());
    }
}
