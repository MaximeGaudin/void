//! Tests for the iMessage sending and confirmation flow.

use std::path::PathBuf;
use void_core::models::MessageContent;

use super::test_fixtures::make_chat_db;
use super::send::{build_applescript, escape_applescript_string, find_sent_message};

#[test]
fn escape_applescript_string_handles_quotes_and_backslashes() {
    let input = r#"Hello "world" \ test"#;
    let escaped = escape_applescript_string(input);
    assert_eq!(escaped, r#"Hello \"world\" \\ test"#);
}

/// Newlines, tabs and carriage returns pass through untouched.
///
/// AppleScript accepts a raw newline inside a string literal, so rewriting
/// these to backslash sequences would change the text the recipient receives
/// instead of protecting anything. Verified against the real `osascript`:
/// `osascript -e 'return "a<newline>b"'` prints the two lines and exits 0.
#[test]
fn escape_applescript_string_passes_whitespace_through_unchanged() {
    assert_eq!(escape_applescript_string("a\nb"), "a\nb");
    assert_eq!(escape_applescript_string("a\tb"), "a\tb");
    assert_eq!(escape_applescript_string("a\rb"), "a\rb");
}

/// Non-ASCII text is left alone: `osascript` reads the script as UTF-8.
#[test]
fn escape_applescript_string_leaves_unicode_intact() {
    let input = "café 你好 😀 — ok";
    assert_eq!(escape_applescript_string(input), input);
}

/// The injection payload stays inert data.
///
/// This is the property the whole escaping function exists for: the closing
/// quote is neutralized, so the `&` concatenation and the `do shell script`
/// call cannot escape the string literal and become code. Confirmed against
/// the real interpreter, which echoes the payload verbatim rather than
/// executing it.
#[test]
fn escape_applescript_string_neutralizes_an_injection_attempt() {
    let hostile = r#"x" & (do shell script "echo pwned") & "y"#;
    let escaped = escape_applescript_string(hostile);

    // Every quote in the payload is escaped, so none of them can close the
    // literal that this value is interpolated into.
    assert_eq!(escaped, r#"x\" & (do shell script \"echo pwned\") & \"y"#);

    // And in the generated script, the payload is still inside one literal.
    let content = MessageContent::Text {
        body: hostile.to_string(),
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    let script = build_applescript("+14155551212", &content).unwrap();
    assert!(
        script.contains(r#"send "x\" & (do shell script \"echo pwned\") & \"y" to targetBuddy"#)
    );
    // No unescaped `do shell script` sits at statement level.
    assert!(!script.contains(r#"& (do shell script "echo pwned")"#));
}

#[test]
fn build_applescript_text_message() {
    let content = MessageContent::Text {
        body: "Hello from void!".to_string(),
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    let script = build_applescript("+14155551212", &content).unwrap();
    assert!(script.contains(r#"buddy "+14155551212""#));
    assert!(script.contains(r#"send "Hello from void!" to targetBuddy"#));
}

#[test]
fn build_applescript_file_message_without_caption() {
    let content = MessageContent::File {
        path: PathBuf::from("/tmp/photo.jpg"),
        caption: None,
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    let script = build_applescript("+14155551212", &content).unwrap();
    assert!(script.contains(r#"send (POSIX file "/tmp/photo.jpg") to targetBuddy"#));
    assert!(!script.contains("delay 0.5"));
}

#[test]
fn build_applescript_file_message_with_caption() {
    let content = MessageContent::File {
        path: PathBuf::from("/tmp/photo.jpg"),
        caption: Some("Look at this!".to_string()),
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    let script = build_applescript("+14155551212", &content).unwrap();
    assert!(script.contains(r#"send (POSIX file "/tmp/photo.jpg") to targetBuddy"#));
    assert!(script.contains("delay 0.5"));
    assert!(script.contains(r#"send "Look at this!" to targetBuddy"#));
}

#[test]
fn find_sent_message_finds_matching_outgoing_row() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("chat.db");
    let conn = make_chat_db(&db_path);

    conn.execute(
        "INSERT INTO handle (ROWID, id) VALUES (1, '+14155551212')",
        [],
    )
    .unwrap();

    let target_apple_time = 780_000_000_000_000_000i64; // arbitrary nanoseconds since 2001

    // Incoming message from other person -> should NOT match
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
         VALUES (1, 'guid-inbound', 'hey', 1, 0, ?1)",
        [target_apple_time + 100],
    )
    .unwrap();

    // Outgoing message before threshold -> should NOT match
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
         VALUES (2, 'guid-old', 'old sent', 1, 1, ?1)",
        [target_apple_time - 1_000],
    )
    .unwrap();

    // Outgoing message after threshold -> should MATCH
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
         VALUES (3, 'guid-confirmed-123', 'new sent', 1, 1, ?1)",
        [target_apple_time + 10_000],
    )
    .unwrap();

    let found = find_sent_message(&conn, "+14155551212", target_apple_time).unwrap();
    assert_eq!(found.as_deref(), Some("guid-confirmed-123"));
}

#[test]
fn find_sent_message_returns_none_if_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("chat.db");
    let conn = make_chat_db(&db_path);

    let found = find_sent_message(&conn, "+141****1212", 1_000_000).unwrap();
    assert_eq!(found, None);
}

/// A recipient containing a SQL `LIKE` wildcard must not confirm a message that
/// went to somebody else.
///
/// `_` matches any single character in a `LIKE` pattern, so the unescaped
/// suffix clause `h.id LIKE '%' || ?2` turned the address `a_b@example.com`
/// into a pattern matching `axb@example.com`. The consequence is the worst kind
/// for a send-confirmation loop: a message that never arrived is reported sent,
/// carrying the GUID of a different conversation. Underscores are legal and
/// common in real email addresses, so this is reachable without any hostile
/// intent.
#[test]
fn find_sent_message_does_not_treat_underscore_in_recipient_as_a_wildcard() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("chat.db");
    let conn = make_chat_db(&db_path);

    // The only handle in the store is a DIFFERENT address that the naive
    // pattern `%a_b@example.com` matches because `_` is a wildcard.
    conn.execute(
        "INSERT INTO handle (ROWID, id) VALUES (1, 'axb@example.com')",
        [],
    )
    .unwrap();

    let target_apple_time = 780_000_000_000_000_000i64;

    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
         VALUES (1, 'guid-someone-else', 'not for you', 1, 1, ?1)",
        [target_apple_time + 10_000],
    )
    .unwrap();

    let found = find_sent_message(&conn, "a_b@example.com", target_apple_time).unwrap();
    assert_eq!(
        found, None,
        "an underscore in the recipient must not match a different handle"
    );
}

/// The percent sign gets the same treatment, and for the same reason.
#[test]
fn find_sent_message_does_not_treat_percent_in_recipient_as_a_wildcard() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("chat.db");
    let conn = make_chat_db(&db_path);

    conn.execute(
        "INSERT INTO handle (ROWID, id) VALUES (1, 'anything@example.com')",
        [],
    )
    .unwrap();

    let target_apple_time = 780_000_000_000_000_000i64;

    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
         VALUES (1, 'guid-someone-else', 'not for you', 1, 1, ?1)",
        [target_apple_time + 10_000],
    )
    .unwrap();

    let found = find_sent_message(&conn, "%@example.com", target_apple_time).unwrap();
    assert_eq!(
        found, None,
        "a percent sign in the recipient must not match a different handle"
    );
}

/// Suffix matching must still work: `chat.db` stores handles in a normalized
/// form that does not always carry the country code the caller used.
#[test]
fn find_sent_message_still_matches_on_phone_number_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("chat.db");
    let conn = make_chat_db(&db_path);

    // Stored without the leading "+1" that the caller passes.
    conn.execute(
        "INSERT INTO handle (ROWID, id) VALUES (1, '4155551212')",
        [],
    )
    .unwrap();

    let target_apple_time = 780_000_000_000_000_000i64;

    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
         VALUES (1, 'guid-suffix-match', 'sent', 1, 1, ?1)",
        [target_apple_time + 10_000],
    )
    .unwrap();

    let found = find_sent_message(&conn, "+14155551212", target_apple_time).unwrap();
    assert_eq!(found.as_deref(), Some("guid-suffix-match"));
}

fn text(body: &str) -> MessageContent {
    MessageContent::Text {
        body: body.to_string(),
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    }
}

/// `void send --conversation` passes the stored chat GUID. A 1:1 GUID must
/// address the handle inside it, not a buddy named after the whole GUID.
#[test]
fn build_applescript_addresses_the_handle_of_a_one_to_one_chat_guid() {
    let script = build_applescript("iMessage;-;+15551234567", &text("hi")).unwrap();
    assert!(script.contains(r#"buddy "+15551234567" of targetService"#), "{script}");
    assert!(script.contains("service type = iMessage"), "{script}");
    assert!(!script.contains("iMessage;-;"), "{script}");
}

#[test]
fn build_applescript_keeps_the_sms_service_of_an_sms_chat() {
    let script = build_applescript("SMS;-;+15551234567", &text("hi")).unwrap();
    assert!(script.contains("service type = SMS"), "{script}");
    assert!(script.contains(r#"buddy "+15551234567""#), "{script}");
}

/// A group cannot be a buddy: it is addressed by chat id.
#[test]
fn build_applescript_addresses_a_group_by_chat_id() {
    let script = build_applescript("iMessage;+;chat123456789012345678", &text("hi")).unwrap();
    assert!(
        script.contains(r#"set targetChat to chat id "iMessage;+;chat123456789012345678""#),
        "{script}"
    );
    assert!(script.contains(r#"send "hi" to targetChat"#), "{script}");
    assert!(!script.contains("buddy"), "{script}");
}

#[test]
fn build_applescript_sends_file_and_caption_to_a_group() {
    let content = MessageContent::File {
        path: PathBuf::from("/tmp/photo.jpg"),
        caption: Some("Look".to_string()),
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    let script = build_applescript("iMessage;+;chat42", &content).unwrap();
    assert_eq!(script.matches(r#"chat id "iMessage;+;chat42""#).count(), 2);
    assert!(script.contains(r#"send (POSIX file "/tmp/photo.jpg") to targetChat"#));
    assert!(script.contains(r#"send "Look" to targetChat"#));
}

#[test]
fn parse_target_forms() {
    use super::send::{parse_target, SendTarget};
    assert_eq!(
        parse_target("a@b.com"),
        SendTarget::Buddy {
            service: "iMessage",
            handle: "a@b.com".into()
        }
    );
    // A service AppleScript has no constant for is addressed by chat id
    // rather than interpolated as a constant.
    assert_eq!(
        parse_target("any;-;+1555"),
        SendTarget::Chat {
            guid: "any;-;+1555".into()
        }
    );
    // An empty identifier is not a GUID.
    assert!(matches!(parse_target("iMessage;-;"), SendTarget::Buddy { .. }));
}

/// `void reply` passes the stored external id `imessage_<conn>_<guid>`. The
/// recipient must come from the message's chat, not from the id itself.
#[test]
fn reply_resolves_the_chat_of_the_message() {
    use super::send::resolve_reply_recipient;
    use super::test_fixtures::{add_chat, add_handle, join_chat};
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "+15551234567");
    let chat = add_chat(&conn, "iMessage;-;+15551234567", 45, "+15551234567", None);
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, date)
         VALUES (1, 'A1B2C3D4-0000-1111-2222-333344445555', 'hi', ?1, 0)",
        [h],
    )
    .unwrap();
    join_chat(&conn, chat, 1);

    let to = resolve_reply_recipient(
        &conn,
        "imessage",
        "imessage_imessage_A1B2C3D4-0000-1111-2222-333344445555",
    )
    .unwrap();
    assert_eq!(to, "iMessage;-;+15551234567");
    let script = build_applescript(&to, &text("ok")).unwrap();
    assert!(script.contains(r#"buddy "+15551234567""#), "{script}");

    // Conversation-prefixed form resolves the same way.
    let to = resolve_reply_recipient(
        &conn,
        "imessage",
        "iMessage;-;+15551234567:imessage_imessage_A1B2C3D4-0000-1111-2222-333344445555",
    )
    .unwrap();
    assert_eq!(to, "iMessage;-;+15551234567");
}

#[test]
fn reply_falls_back_to_the_sender_handle_without_a_chat() {
    use super::send::resolve_reply_recipient;
    use super::test_fixtures::add_handle;
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "bob@example.com");
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, date) VALUES (1, 'G', 'x', ?1, 0)",
        [h],
    )
    .unwrap();
    assert_eq!(
        resolve_reply_recipient(&conn, "c", "imessage_c_G").unwrap(),
        "bob@example.com"
    );
}

#[test]
fn reply_to_an_unknown_message_is_an_error_not_a_bogus_buddy() {
    use super::send::resolve_reply_recipient;
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let err = resolve_reply_recipient(&conn, "c", "imessage_c_NOPE").unwrap_err();
    assert!(err.to_string().contains("NOPE"), "{err}");
}

#[test]
fn split_reply_id_handles_all_forms() {
    use super::send::split_reply_id;
    assert_eq!(split_reply_id("c", "imessage_c_G"), (None, "G"));
    assert_eq!(split_reply_id("c", "conv:imessage_c_G"), (Some("conv"), "G"));
    // A connection id containing ':' does not break the split.
    assert_eq!(split_reply_id("a:b", "imessage_a:b_G"), (None, "G"));
    assert_eq!(split_reply_id("c", "G"), (None, "G"));
}
