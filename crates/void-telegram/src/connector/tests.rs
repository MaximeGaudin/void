use void_core::connector::Connector;
use void_core::models::ConnectorType;

use super::TelegramConnector;
use crate::CONNECTOR_ID;

#[test]
fn telegram_connector_new_sets_ids() {
    let session_path = std::env::temp_dir().join("tg.json");
    let c = TelegramConnector::new("conn-a", &session_path.to_string_lossy(), None, None);
    assert_eq!(c.connection_id(), "conn-a");
    assert_eq!(c.connector_type(), ConnectorType::from_static(CONNECTOR_ID));
}

#[tokio::test]
async fn health_check_missing_session_file_reports_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nonexistent.session");
    let connector = TelegramConnector::new("test-conn", &missing.to_string_lossy(), None, None);

    let status = connector.health_check().await.unwrap();

    assert!(!status.ok);
    assert!(status.message.contains("Session file not found"));
    assert_eq!(status.connection_id, "test-conn");
    assert_eq!(
        status.connector_type,
        ConnectorType::from_static(CONNECTOR_ID)
    );
}

/// An operation that fails after connecting, like a send to an unknown
/// recipient.
async fn failing_op(
    connector: &TelegramConnector,
    probe: &mut Option<tokio::task::AbortHandle>,
) -> anyhow::Result<()> {
    let conn = connector.open()?;
    *probe = Some(conn.runner.abort_handle());
    anyhow::bail!("could not resolve peer: @nobody")
}

/// TG-09: an early error return still stops the runner task instead of
/// leaking it with its connection.
#[tokio::test]
async fn failed_operation_stops_the_runner() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("tg.json");
    let connector = TelegramConnector::new("c", &session.to_string_lossy(), None, None);
    let mut probe = None;
    assert!(failing_op(&connector, &mut probe).await.is_err());
    tokio::task::yield_now().await;
    assert!(probe.unwrap().is_finished(), "runner must be stopped");
}

/// TG-09: an operation that never answers fails with a timeout.
#[tokio::test]
async fn operations_time_out() {
    let result: anyhow::Result<()> = super::within(
        std::time::Duration::from_millis(50),
        "the test",
        std::future::pending(),
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("within"));
}

/// TG-10: configured credentials replace the built-in pair.
#[test]
fn configured_api_credentials_replace_builtin_ones() {
    let session_path = std::env::temp_dir().join("tg.json");
    let path = session_path.to_string_lossy();
    assert!(TelegramConnector::new("c", &path, None, None).uses_builtin_api_credentials());
    let own = TelegramConnector::new("c", &path, Some(12345), Some("0123456789abcdef"));
    assert!(!own.uses_builtin_api_credentials());
    assert_eq!(own.api_id, 12345);
    assert_eq!(own.api_hash, "0123456789abcdef");
}

/// TG-09: while the connector syncs (in the daemon), operations reuse the
/// sync connection instead of opening a second one on the same session
/// file; once the sync ends they open their own again.
#[tokio::test]
async fn operations_reuse_the_live_sync_connection() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("tg.json");
    let connector = TelegramConnector::new("c", &session.to_string_lossy(), None, None);
    let sync_conn = connector.open().unwrap();
    {
        let _live = connector.set_live(sync_conn.client.clone());
        let op = connector.op_client().unwrap();
        assert!(op._own.is_none(), "must reuse the live connection");
    }
    let op = connector.op_client().unwrap();
    assert!(op._own.is_some(), "no live connection: open one");
}
