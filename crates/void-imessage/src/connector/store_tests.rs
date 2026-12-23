//! Tests for the store reader.
//!
//! These build a synthetic `chat.db` with the real Messages schema rather than
//! touching anyone's actual database: the tests must run on CI, on Linux, and
//! without Full Disk Access.

use super::store::{
    apple_time_to_unix, fetch_since, open_read_only, own_handles, resolve_body, StoreError,
};
use super::test_fixtures::make_chat_db;

const ASCII_BLOB: &[u8] = include_bytes!("fixtures/ts_ascii.bin");

#[test]
fn prefers_text_column_when_it_has_content() {
    assert_eq!(
        resolve_body(Some("plain text"), Some(ASCII_BLOB)),
        Some("plain text".to_string())
    );
}

#[test]
fn falls_back_to_attributed_body_when_text_is_null() {
    // This is the whole reason the typedstream decoder exists: on recent macOS
    // the text column is NULL and the body lives only in attributedBody.
    assert_eq!(
        resolve_body(None, Some(ASCII_BLOB)),
        Some("Hello from a synthetic fixture".to_string())
    );
}

#[test]
fn falls_back_to_attributed_body_when_text_is_empty_string() {
    assert_eq!(
        resolve_body(Some(""), Some(ASCII_BLOB)),
        Some("Hello from a synthetic fixture".to_string())
    );
}

#[test]
fn returns_none_when_both_sources_are_absent() {
    assert_eq!(resolve_body(None, None), None);
}

#[test]
fn undecodable_attributed_body_does_not_lose_the_row() {
    // A blob we cannot parse must not take the message down with it.
    assert_eq!(resolve_body(None, Some(b"garbage")), None);
    assert_eq!(
        resolve_body(Some("fallback"), Some(b"garbage")),
        Some("fallback".to_string())
    );
}

#[test]
fn converts_nanosecond_apple_timestamps() {
    // 2026-09-14T12:00:00Z expressed as nanoseconds since 2001.
    let raw = (1_789_387_200_i64 - 978_307_200) * 1_000_000_000;
    assert_eq!(apple_time_to_unix(raw), 1_789_387_200);
}

#[test]
fn converts_legacy_second_apple_timestamps() {
    // Older rows store seconds since 2001 in the same column.
    assert_eq!(
        apple_time_to_unix(1_789_387_200 - 978_307_200),
        1_789_387_200
    );
}

#[test]
fn treats_zero_timestamp_as_zero_not_as_2001() {
    // date_delivered is 0 for a message that was never delivered. Mapping it to
    // 2001-01-01 would make undelivered messages look delivered 25 years ago.
    assert_eq!(apple_time_to_unix(0), 0);
}

#[test]
fn reads_rows_after_the_cursor_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = make_chat_db(&path);
    conn.execute(
        "INSERT INTO handle (ROWID, id) VALUES (1, '+15551234567')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO chat (ROWID, guid) VALUES (1, 'iMessage;-;+15551234567')",
        [],
    )
    .unwrap();
    for rowid in 1..=5 {
        conn.execute(
            "INSERT INTO message
             (ROWID, guid, text, attributedBody, handle_id, service, is_from_me,
              date, date_delivered, date_read)
             VALUES (?1, ?2, ?3, NULL, 1, 'iMessage', 0, 0, 0, 0)",
            rusqlite::params![rowid, format!("guid-{rowid}"), format!("message {rowid}")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_message_join (chat_id, message_id) VALUES (1, ?1)",
            rusqlite::params![rowid],
        )
        .unwrap();
    }
    drop(conn);

    let read = open_read_only(&path).unwrap();
    let rows = fetch_since(&read, 2, 10).unwrap();

    assert_eq!(rows.len(), 3, "cursor must exclude rows 1 and 2");
    assert_eq!(rows[0].rowid, 3);
    assert_eq!(rows[0].body.as_deref(), Some("message 3"));
    assert_eq!(rows[0].handle.as_deref(), Some("+15551234567"));
    assert_eq!(
        rows[0].chat_guid.as_deref(),
        Some("iMessage;-;+15551234567")
    );
    assert_eq!(rows[2].rowid, 5, "rows must come back oldest first");
}

/// GH-226: the addresses the user writes from, not those of others.
#[test]
fn own_handles_are_those_my_messages_were_sent_from() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    for (rowid, mine, address) in [
        (1, 1, Some("+33600000000")),
        (2, 1, Some("me@icloud.com")),
        (3, 1, Some("+33600000000")),
        (4, 1, None),
        (5, 0, Some("other@icloud.com")),
    ] {
        conn.execute(
            "INSERT INTO message (ROWID, guid, is_from_me, date, destination_caller_id)
             VALUES (?1, ?1, ?2, 0, ?3)",
            rusqlite::params![rowid, mine, address],
        )
        .unwrap();
    }
    assert_eq!(
        own_handles(&conn).unwrap(),
        ["+33600000000", "me@icloud.com"]
    );
    conn.execute_batch("ALTER TABLE message DROP COLUMN destination_caller_id")
        .unwrap();
    assert!(own_handles(&conn).unwrap().is_empty());
}

#[test]
fn decodes_attributed_body_through_the_query() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = make_chat_db(&path);
    conn.execute(
        "INSERT INTO message
         (ROWID, guid, text, attributedBody, handle_id, service, is_from_me,
          date, date_delivered, date_read)
         VALUES (1, 'g1', NULL, ?1, NULL, 'iMessage', 1, 0, 0, 0)",
        rusqlite::params![ASCII_BLOB],
    )
    .unwrap();
    drop(conn);

    let read = open_read_only(&path).unwrap();
    let rows = fetch_since(&read, 0, 10).unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].body.as_deref(),
        Some("Hello from a synthetic fixture"),
        "a NULL text column must not produce an empty message"
    );
    assert!(rows[0].is_from_me);
}

#[test]
fn respects_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = make_chat_db(&path);
    for rowid in 1..=10 {
        conn.execute(
            "INSERT INTO message
             (ROWID, guid, text, attributedBody, handle_id, service, is_from_me,
              date, date_delivered, date_read)
             VALUES (?1, ?2, 'x', NULL, NULL, 'SMS', 0, 0, 0, 0)",
            rusqlite::params![rowid, format!("g{rowid}")],
        )
        .unwrap();
    }
    drop(conn);

    let read = open_read_only(&path).unwrap();
    assert_eq!(fetch_since(&read, 0, 4).unwrap().len(), 4);
}

#[test]
fn missing_database_is_reported_as_missing_not_as_denied() {
    // The two cases need different advice: one means "set up Messages", the
    // other means "grant Full Disk Access". Conflating them sends the user to
    // the wrong place.
    let dir = tempfile::tempdir().unwrap();
    let err = open_read_only(&dir.path().join("nope.db")).unwrap_err();
    assert!(
        matches!(err, StoreError::Missing(_)),
        "expected Missing, got: {err}"
    );
}

#[test]
fn access_denied_error_names_full_disk_access() {
    // The message is the entire value of this error path: a user who hits it
    // must know which switch to flip.
    let err = StoreError::AccessDenied(std::path::PathBuf::from("/tmp/chat.db"));
    let text = err.to_string();
    assert!(text.contains("Full Disk Access"), "got: {text}");
    assert!(text.contains("System Settings"), "got: {text}");
}

#[test]
fn group_detection_uses_chat_style_then_guid() {
    use super::store::is_group_chat;
    assert!(is_group_chat(Some(43), "iMessage;-;whatever"));
    assert!(!is_group_chat(Some(45), "iMessage;+;chat1"));
    // Every chat GUID contains ';': the old check classified all of them as Dm.
    assert!(is_group_chat(None, "iMessage;+;chat123456789012345678"));
    assert!(!is_group_chat(None, "iMessage;-;+15551234567"));
}

#[test]
fn fetch_since_reads_chat_style_and_display_name() {
    use super::test_fixtures::{add_chat, add_handle, join_chat};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = make_chat_db(&path);
    let h = add_handle(&conn, "+15550000001");
    let chat = add_chat(&conn, "iMessage;+;chat99", 43, "chat99", Some("Family"));
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, service, date)
         VALUES (1, 'g1', 'hi', ?1, 'iMessage', 0)",
        [h],
    )
    .unwrap();
    join_chat(&conn, chat, 1);
    drop(conn);

    let rows = fetch_since(&open_read_only(&path).unwrap(), 0, 10).unwrap();
    assert_eq!(rows[0].chat_style, Some(43));
    assert_eq!(rows[0].chat_display_name.as_deref(), Some("Family"));
}

/// A directory is not "grant Full Disk Access": the advice would be wrong.
#[test]
fn directory_path_is_not_reported_as_access_denied() {
    let dir = tempfile::tempdir().unwrap();
    let err = open_read_only(dir.path()).unwrap_err();
    assert!(matches!(err, StoreError::NotAFile(_)), "got: {err}");
}

#[test]
fn unix_permission_denial_is_not_reported_as_full_disk_access() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    drop(make_chat_db(&path));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads anything: nothing to check there.
    if std::fs::File::open(&path).is_ok() {
        return;
    }
    let err = open_read_only(&path).unwrap_err();
    assert!(matches!(err, StoreError::Unreadable(_)), "got: {err}");
}

#[test]
fn apple_time_threshold_and_negative_values() {
    // Exactly at the threshold the value is still read as seconds.
    assert_eq!(
        apple_time_to_unix(1_000_000_000_000),
        1_000_000_000_000 + 978_307_200
    );
    // One past it, nanoseconds.
    assert_eq!(apple_time_to_unix(1_000_000_000_001), 1_000 + 978_307_200);
    // Dates before 2001 are negative in both encodings.
    assert_eq!(apple_time_to_unix(-86_400), 978_307_200 - 86_400);
    assert_eq!(
        apple_time_to_unix(-86_400 * 1_000_000_000),
        978_307_200 - 86_400
    );
}

/// A message joined to two chats must come back once, not twice.
#[test]
fn message_joined_to_two_chats_is_read_once() {
    use super::test_fixtures::{add_chat, join_chat};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = make_chat_db(&path);
    let a = add_chat(&conn, "iMessage;-;+1", 45, "+1", None);
    let b = add_chat(&conn, "SMS;-;+1", 45, "+1", None);
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, date) VALUES (1, 'g1', 'x', 0)",
        [],
    )
    .unwrap();
    join_chat(&conn, a, 1);
    join_chat(&conn, b, 1);
    drop(conn);

    let rows = fetch_since(&open_read_only(&path).unwrap(), 0, 10).unwrap();
    assert_eq!(rows.len(), 1);
}
