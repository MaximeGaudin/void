//! Attachment cache: background downloads, size cap, retry limit.

use std::time::Duration;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;

use super::sync_tests::seed_message;
use super::SlackConnector;

fn connector(server: &MockServer, store: &std::path::Path) -> SlackConnector {
    let mut c = SlackConnector::new(
        "test-slack",
        "xoxp-test",
        "xapp-test",
        None,
        None,
        store,
        None,
    )
    .unwrap()
    .with_api_base_url(&server.uri());
    c.files_host_override = Some(server.uri());
    c
}

fn file_event(ts: &str, size: u64) -> serde_json::Value {
    serde_json::json!({"event": {
        "type": "message", "subtype": "file_share", "channel": "C1", "ts": ts, "user": "", "text": "",
        "files": [{"id": "F1", "name": "big.bin", "mimetype": "application/octet-stream", "size": size,
                   "url_private": "https://files.slack.com/files-pri/T-F1/big.bin",
                   "url_private_download": "https://files.slack.com/files-pri/T-F1/big.bin"}]
    }})
}

fn file_entry(db: &Database, ts: &str) -> serde_json::Value {
    db.get_message(&format!("test-slack-C1-{ts}"))
        .unwrap()
        .unwrap()
        .metadata
        .unwrap()["files"][0]
        .clone()
}

/// SLK-11: the message is stored before its file is downloaded; the file
/// is then fetched by the downloader and streamed to the cache.
#[tokio::test]
async fn message_is_stored_before_its_file_downloads() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/files-pri/T-F1/big.bin"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(vec![7u8; 4096])
                .set_delay(Duration::from_secs(2)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let store = tempfile::tempdir().unwrap();
    let c = connector(&server, store.path());
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");

    let started = std::time::Instant::now();
    c.handle_socket_event(&file_event("1741700001.000100", 4096), &db)
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the socket handler must not wait for the download"
    );
    assert!(file_entry(&db, "1741700001.000100")
        .get("local_path")
        .is_none());

    c.download_pending_files(&db).await;
    let entry = file_entry(&db, "1741700001.000100");
    let local = entry["local_path"].as_str().expect("downloaded");
    assert_eq!(std::fs::read(local).unwrap().len(), 4096);
    assert!(local.starts_with(store.path().to_str().unwrap()));
}

/// SLK-11: a file above the cap is skipped without a request.
#[tokio::test]
async fn oversized_file_is_skipped_without_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/files-pri/T-F1/big.bin"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let store = tempfile::tempdir().unwrap();
    let c = connector(&server, store.path());
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    c.handle_socket_event(
        &file_event("1741700001.000100", super::MAX_DOWNLOAD_BYTES + 1),
        &db,
    )
    .await;
    c.download_pending_files(&db).await;
    let entry = file_entry(&db, "1741700001.000100");
    assert_eq!(entry["download_skip_reason"], "too_large");
}

/// SLK-11: a file that keeps failing is given up after a few attempts
/// instead of being downloaded again after every catch-up.
#[tokio::test]
async fn failing_download_is_given_up() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/files-pri/T-F1/big.bin"))
        .respond_with(ResponseTemplate::new(500))
        .expect(super::MAX_DOWNLOAD_ATTEMPTS)
        .mount(&server)
        .await;
    let store = tempfile::tempdir().unwrap();
    let c = connector(&server, store.path());
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    c.handle_socket_event(&file_event("1741700001.000100", 10), &db)
        .await;
    for _ in 0..super::MAX_DOWNLOAD_ATTEMPTS + 2 {
        c.download_pending_files(&db).await;
    }
    let entry = file_entry(&db, "1741700001.000100");
    assert_eq!(entry["download_skip_reason"], "failed");
}

/// SLK-11: an upload is streamed from disk and Slack receives exactly the
/// file's bytes.
#[tokio::test]
async fn upload_streams_the_file_bytes() {
    let server = MockServer::start().await;
    let upload_url = format!("{}/up-stream", server.uri());
    Mock::given(method("GET"))
        .and(path("/files.getUploadURLExternal"))
        .and(wiremock::matchers::query_param("length", "300000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"ok": true, "upload_url": upload_url, "file_id": "F9"}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/up-stream"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/files.completeUploadExternal"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "files": [{"id": "F9"}]})),
        )
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.bin");
    let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&file, &content).unwrap();
    let c = connector(&server, dir.path());
    let id = c
        .upload_file("C1", file.to_str().unwrap(), None, None)
        .await
        .unwrap();
    assert_eq!(id, "F9");

    let requests = server.received_requests().await.unwrap();
    let body = &requests
        .iter()
        .find(|r| r.url.path() == "/up-stream")
        .unwrap()
        .body;
    assert!(
        body.windows(content.len()).any(|w| w == content.as_slice()),
        "multipart body must carry the whole file"
    );
}
