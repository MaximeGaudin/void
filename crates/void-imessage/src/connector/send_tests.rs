//! Tests for the iMessage sending and confirmation flow.

use std::path::PathBuf;
use void_core::models::MessageContent;

use super::send::{
    build_applescript, escape_applescript_string, find_sent_message, max_rowid, SendTarget,
    SentCheck,
};
use super::test_fixtures::make_chat_db;
use super::test_fixtures::{add_chat, add_handle, join_chat};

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
        more_files: Vec::new(),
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
        more_files: Vec::new(),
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

fn buddy(handle: &str) -> SendTarget {
    SendTarget::Buddy {
        service: "iMessage",
        handle: handle.to_string(),
    }
}

/// Insert an outgoing row (ROWID, guid, handle, error, is_sent) and join it.
fn outgoing(
    conn: &rusqlite::Connection,
    rowid: i64,
    guid: &str,
    handle: i64,
    error: i64,
    sent: i64,
    chat: Option<i64>,
) {
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, error, is_sent, date)
         VALUES (?1, ?2, 'x', ?3, 1, ?4, ?5, 0)",
        rusqlite::params![rowid, guid, handle, error, sent],
    )
    .unwrap();
    if let Some(chat) = chat {
        join_chat(conn, chat, rowid);
    }
}

#[test]
fn find_sent_message_finds_the_new_sent_row() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "+14155551212");
    // Inbound row: never a confirmation.
    conn.execute(
        "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date) VALUES (1, 'in', 'hey', ?1, 0, 0)",
        [h],
    )
    .unwrap();
    let baseline = max_rowid(&conn).unwrap();
    outgoing(&conn, 2, "guid-confirmed-123", h, 0, 1, None);

    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), baseline, 1).unwrap(),
        SentCheck::Sent("guid-confirmed-123".into())
    );
}

/// (a) An outgoing row written before the send (an earlier send to the same
/// person, a message the user typed) must not confirm this one.
#[test]
fn find_sent_message_ignores_rows_older_than_the_send() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "+14155551212");
    outgoing(&conn, 1, "OLD-TYPED-BY-USER", h, 0, 1, None);
    let baseline = max_rowid(&conn).unwrap();

    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), baseline, 1).unwrap(),
        SentCheck::Pending
    );
}

/// (b) A row Messages wrote with an error code is a failed send.
#[test]
fn find_sent_message_reports_a_failed_row_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "+14155551212");
    outgoing(&conn, 1, "NEW-BUT-FAILED", h, 22, 0, None);

    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), 0, 1).unwrap(),
        SentCheck::Failed(22)
    );
}

#[test]
fn find_sent_message_waits_until_the_row_is_marked_sent() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "+14155551212");
    outgoing(&conn, 1, "SENDING", h, 0, 0, None);
    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), 0, 1).unwrap(),
        SentCheck::Pending
    );
    conn.execute("UPDATE message SET is_sent = 1 WHERE ROWID = 1", [])
        .unwrap();
    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), 0, 1).unwrap(),
        SentCheck::Sent("SENDING".into())
    );
}

/// (c) A short recipient must not match an unrelated group chat.
#[test]
fn find_sent_message_does_not_match_a_group_for_a_buddy_target() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let group = add_chat(&conn, "iMessage;+;chat123", 43, "chat123", None);
    outgoing(&conn, 1, "GROUP-MSG", 0, 0, 1, Some(group));

    assert_eq!(
        find_sent_message(&conn, &buddy("chat"), 0, 1).unwrap(),
        SentCheck::Pending
    );
    assert_eq!(
        find_sent_message(&conn, &buddy("123"), 0, 1).unwrap(),
        SentCheck::Pending
    );
}

#[test]
fn find_sent_message_matches_a_group_by_exact_guid() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let group = add_chat(&conn, "iMessage;+;chat123", 43, "chat123", None);
    let other = add_chat(&conn, "iMessage;+;chat1234", 43, "chat1234", None);
    outgoing(&conn, 1, "OTHER-GROUP", 0, 0, 1, Some(other));
    let target = SendTarget::Chat {
        guid: "iMessage;+;chat123".into(),
    };
    assert_eq!(
        find_sent_message(&conn, &target, 0, 1).unwrap(),
        SentCheck::Pending
    );
    outgoing(&conn, 2, "THIS-GROUP", 0, 0, 1, Some(group));
    assert_eq!(
        find_sent_message(&conn, &target, 0, 1).unwrap(),
        SentCheck::Sent("THIS-GROUP".into())
    );
}

/// A file with a caption is two messages: both must be written.
#[test]
fn find_sent_message_waits_for_every_expected_row() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "+14155551212");
    outgoing(&conn, 1, "FILE", h, 0, 1, None);
    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), 0, 2).unwrap(),
        SentCheck::Pending
    );
    outgoing(&conn, 2, "CAPTION", h, 0, 1, None);
    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), 0, 2).unwrap(),
        SentCheck::Sent("CAPTION".into())
    );
}

/// A recipient containing a SQL `LIKE` wildcard must not confirm a message that
/// went to somebody else: `_` matches any single character in a `LIKE`
/// pattern, and underscores are common in real email addresses.
#[test]
fn find_sent_message_does_not_treat_underscore_in_recipient_as_a_wildcard() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "axb@example.com");
    outgoing(&conn, 1, "guid-someone-else", h, 0, 1, None);

    assert_eq!(
        find_sent_message(&conn, &buddy("a_b@example.com"), 0, 1).unwrap(),
        SentCheck::Pending,
        "an underscore in the recipient must not match a different handle"
    );
}

/// The percent sign gets the same treatment, and for the same reason.
#[test]
fn find_sent_message_does_not_treat_percent_in_recipient_as_a_wildcard() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "anything@example.com");
    outgoing(&conn, 1, "guid-someone-else", h, 0, 1, None);

    assert_eq!(
        find_sent_message(&conn, &buddy("%@example.com"), 0, 1).unwrap(),
        SentCheck::Pending,
        "a percent sign in the recipient must not match a different handle"
    );
}

/// Suffix matching must still work: `chat.db` stores handles in a normalized
/// form that does not always carry the country code the caller used.
#[test]
fn find_sent_message_still_matches_on_phone_number_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let conn = make_chat_db(&dir.path().join("chat.db"));
    let h = add_handle(&conn, "4155551212");
    outgoing(&conn, 1, "guid-suffix-match", h, 0, 1, None);

    assert_eq!(
        find_sent_message(&conn, &buddy("+14155551212"), 0, 1).unwrap(),
        SentCheck::Sent("guid-suffix-match".into())
    );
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
    assert!(
        script.contains(r#"buddy "+15551234567" of targetService"#),
        "{script}"
    );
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
        more_files: Vec::new(),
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
    use super::send::parse_target;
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
    assert!(matches!(
        parse_target("iMessage;-;"),
        SendTarget::Buddy { .. }
    ));
}

/// `void reply` passes the stored external id `imessage_<conn>_<guid>`. The
/// recipient must come from the message's chat, not from the id itself.
#[test]
fn reply_resolves_the_chat_of_the_message() {
    use super::send::resolve_reply_recipient;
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
    assert_eq!(
        split_reply_id("c", "conv:imessage_c_G"),
        (Some("conv"), "G")
    );
    // A connection id containing ':' does not break the split.
    assert_eq!(split_reply_id("a:b", "imessage_a:b_G"), (None, "G"));
    assert_eq!(split_reply_id("c", "G"), (None, "G"));
}

/// Every special character at once, end to end in the assembled script:
/// the recipient and the body each stay one AppleScript string literal.
#[test]
fn build_applescript_escapes_recipient_and_body_end_to_end() {
    let body = "say \"hi\"\nC:\\path \\\" end";
    let script = build_applescript("a\"b\\c@example.com", &text(body)).unwrap();
    assert!(
        script.contains(r#"buddy "a\"b\\c@example.com" of targetService"#),
        "{script}"
    );
    assert!(
        script.contains("send \"say \\\"hi\\\"\nC:\\\\path \\\\\\\" end\" to targetBuddy"),
        "{script}"
    );
}

#[test]
fn an_attachment_path_is_absolute_and_names_an_existing_file() {
    let file = |path: &std::path::Path| MessageContent::File {
        more_files: Vec::new(),
        path: path.to_path_buf(),
        caption: None,
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
    };
    // Tests run in the crate's directory.
    let resolved = super::send::with_absolute_path(&file("Cargo.toml".as_ref())).unwrap();
    let MessageContent::File { path, .. } = &resolved else {
        panic!("still a file");
    };
    assert!(path.is_absolute() && path.ends_with("Cargo.toml"));

    let missing = super::send::with_absolute_path(&file("no-such-file.pdf".as_ref())).unwrap_err();
    assert!(missing.to_string().contains("no-such-file.pdf"));
    assert!(
        super::send::with_absolute_path(&file("src".as_ref())).is_err(),
        "a directory"
    );
}

#[test]
fn only_apple_script_errors_that_prove_it_mean_not_sent() {
    use super::send::proven;
    use void_core::scheduled::{common_failure, SendFailure};
    let failed = |code: &str| {
        let text = format!("osascript failed (exit status: 1): execution error: x. ({code})");
        common_failure(&proven(anyhow::anyhow!(text)))
    };
    let later = SendFailure::NotSent { retry_in: None };
    assert_eq!(failed("-1743"), later, "macOS does not allow it");
    assert_eq!(failed("-1728"), SendFailure::Refused, "no such chat");
    assert_eq!(failed("-1712"), SendFailure::Unknown, "timed out");
}
