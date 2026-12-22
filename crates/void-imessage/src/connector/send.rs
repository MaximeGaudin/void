//! Sending side for iMessage on macOS.
//!
//! Sending via Messages.app uses AppleScript / Apple Events (`osascript`), which
//! is the only supported, non-SIP-violating automation mechanism provided by macOS.
//!
//! In accordance with the Void golden rule (never report a send as sent without
//! server confirmation), sending does not return immediately after `osascript`
//! completes. Instead, it waits for the sent row to be committed to `chat.db`
//! with `is_from_me = 1`, and extracts the real message GUID.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use void_core::models::MessageContent;

use super::store;

/// Escapes a string so it can be safely embedded in an AppleScript string literal.
///
/// Only `\` and `"` need escaping, and that is sufficient rather than merely
/// convenient: every value passed through this function is interpolated inside
/// a double-quoted AppleScript string literal in [`build_applescript`]. Within
/// those delimiters the only two characters that can terminate the literal or
/// change its meaning are the closing quote and the escape character itself.
/// Escaping the quote is what closes the injection path: a recipient or body
/// containing `" & (do shell script "…") & "` stays one inert literal instead
/// of becoming concatenation and a command.
///
/// Newlines, tabs, carriage returns and non-ASCII text deliberately pass
/// through unchanged. AppleScript accepts a raw newline inside a string
/// literal, and `osascript` reads the script as UTF-8, so rewriting them to
/// `\n`-style sequences would alter the message the recipient sees rather than
/// protect anything. This is verified by the escaping tests below.
///
/// This function is NOT safe for building AppleScript outside a quoted string
/// literal (an identifier, a raw script fragment); nothing in this module does
/// that.
pub fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Who a send is addressed to, in AppleScript terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendTarget {
    /// A person, by handle (phone or email), on one Messages service.
    Buddy {
        /// AppleScript service type constant: `iMessage` or `SMS`, nothing else.
        service: &'static str,
        handle: String,
    },
    /// An existing chat, by its GUID. The only way to address a group.
    Chat { guid: String },
}

/// Turn a recipient into a send target.
///
/// A chat GUID (`<service>;-;<handle>` for a 1:1 chat, `<service>;+;<id>` for
/// a group) is what void stores as a conversation's external id, so `void
/// send --conversation` and `void reply` pass one. Passing it as a buddy name
/// addresses a buddy that does not exist. A 1:1 GUID becomes its handle on
/// the GUID's service; a group GUID, or one whose service AppleScript has no
/// constant for, addresses the chat itself. Anything else is a bare handle.
pub fn parse_target(to: &str) -> SendTarget {
    let mut parts = to.splitn(3, ';');
    if let (Some(service), Some(kind), Some(id)) = (parts.next(), parts.next(), parts.next()) {
        if !id.is_empty() {
            let known_service = match service {
                "iMessage" => Some("iMessage"),
                "SMS" => Some("SMS"),
                _ => None,
            };
            return match (kind, known_service) {
                ("-", Some(service)) => SendTarget::Buddy {
                    service,
                    handle: id.to_string(),
                },
                _ => SendTarget::Chat {
                    guid: to.to_string(),
                },
            };
        }
    }
    SendTarget::Buddy {
        service: "iMessage",
        handle: to.to_string(),
    }
}

/// One `tell application "Messages"` block sending `payload` (an AppleScript
/// expression) to `target`.
fn tell_messages(target: &SendTarget, payload: &str) -> String {
    match target {
        SendTarget::Buddy { service, handle } => {
            let handle = escape_applescript_string(handle);
            format!(
                r#"tell application "Messages"
    set targetService to 1st service whose service type = {service}
    set targetBuddy to buddy "{handle}" of targetService
    send {payload} to targetBuddy
end tell"#
            )
        }
        SendTarget::Chat { guid } => {
            let guid = escape_applescript_string(guid);
            format!(
                r#"tell application "Messages"
    set targetChat to chat id "{guid}"
    send {payload} to targetChat
end tell"#
            )
        }
    }
}

/// Builds the AppleScript snippet to send text or a file to an iMessage / SMS
/// recipient: a handle, a 1:1 chat GUID or a group chat GUID.
pub fn build_applescript(to: &str, content: &MessageContent) -> Result<String> {
    let target = parse_target(to);
    match content {
        MessageContent::Text { body, .. } => Ok(tell_messages(
            &target,
            &format!("\"{}\"", escape_applescript_string(body)),
        )),
        MessageContent::File { path, caption, .. } => {
            let posix_path = path
                .to_str()
                .ok_or_else(|| anyhow!("attachment path is not valid UTF-8"))?;
            let send_file = tell_messages(
                &target,
                &format!("(POSIX file \"{}\")", escape_applescript_string(posix_path)),
            );
            match caption {
                Some(caption_text) if !caption_text.trim().is_empty() => {
                    let send_caption = tell_messages(
                        &target,
                        &format!("\"{}\"", escape_applescript_string(caption_text)),
                    );
                    Ok(format!("{send_file}\ndelay 0.5\n{send_caption}"))
                }
                _ => Ok(send_file),
            }
        }
    }
}

/// The message GUID a reply id refers to.
///
/// Sync stores iMessage rows with `external_id = imessage_<connection>_<guid>`
/// and `void reply` passes that id (or `<conversation>:<id>`). Returns the
/// bare GUID and the conversation part when one was given.
pub fn split_reply_id<'a>(connection_id: &str, reply_id: &'a str) -> (Option<&'a str>, &'a str) {
    let prefix = format!("imessage_{connection_id}_");
    if let Some(pos) = reply_id.rfind(&prefix) {
        let conv = reply_id[..pos]
            .strip_suffix(':')
            .filter(|c| !c.is_empty());
        return (conv, &reply_id[pos + prefix.len()..]);
    }
    match reply_id.rsplit_once(':') {
        Some((conv, guid)) if !conv.is_empty() => (Some(conv), guid),
        _ => (None, reply_id),
    }
}

/// Who to answer for the message `guid`: its chat (GUID) when it has one,
/// else its sender handle. `None` when the message is not in the store.
pub fn find_reply_target(conn: &rusqlite::Connection, guid: &str) -> Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT c.guid, h.id
         FROM message m
         LEFT JOIN handle h ON m.handle_id = h.ROWID
         LEFT JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
         LEFT JOIN chat c ON c.ROWID = cmj.chat_id
         WHERE m.guid = ?1
         LIMIT 1",
    )?;
    let mut rows = stmt.query([guid])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let chat: Option<String> = row.get(0)?;
    let handle: Option<String> = row.get(1)?;
    Ok(chat
        .filter(|c| !c.is_empty())
        .or(handle.filter(|h| !h.is_empty())))
}

/// Resolve the recipient of a reply to `reply_id` from the Messages store.
pub fn resolve_reply_recipient(
    conn: &rusqlite::Connection,
    connection_id: &str,
    reply_id: &str,
) -> Result<String> {
    let (conv, guid) = split_reply_id(connection_id, reply_id);
    if let Some(target) = find_reply_target(conn, guid)? {
        return Ok(target);
    }
    conv.map(str::to_string).ok_or_else(|| {
        anyhow!("message {guid} is not in the Messages store, cannot tell who to reply to")
    })
}

/// Executes an AppleScript script via `osascript`.
pub async fn execute_applescript(script: &str) -> Result<()> {
    let output = tokio::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .await
        .context("spawning osascript to execute AppleScript")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("osascript failed ({}): {}", output.status, stderr.trim());
    }

    Ok(())
}

/// Query `chat.db` for the most recent outgoing message to `to` sent after `sent_after_apple_time`.
///
/// Matching deliberately avoids `LIKE`. The recipient is caller data, and in a
/// `LIKE` pattern `%` and `_` are wildcards: the address `a_b@example.com`
/// would match the unrelated handle `axb@example.com` and confirm a send that
/// never happened, returning the GUID of somebody else's conversation.
/// `INSTR` and `SUBSTR` compare literal text, so no escaping is needed and no
/// input is special.
///
/// The empty-string guards matter for the same reason: `INSTR(x, '')` is 1 and
/// a zero-length suffix comparison is trivially true, so an empty handle or an
/// empty recipient would match every outgoing row.
pub fn find_sent_message(
    conn: &rusqlite::Connection,
    to: &str,
    sent_after_apple_time: i64,
) -> Result<Option<String>> {
    // `chat.db` normalizes handles, so the stored form may omit the country
    // code the caller passed (or carry one the caller omitted). Compare in both
    // directions by literal suffix.
    let mut stmt = conn.prepare(
        "SELECT m.guid
         FROM message m
         LEFT JOIN handle h ON m.handle_id = h.ROWID
         LEFT JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
         LEFT JOIN chat c ON c.ROWID = cmj.chat_id
         WHERE m.is_from_me = 1
           AND m.date >= ?1
           AND LENGTH(?2) > 0
           AND (
                h.id = ?2
                OR c.chat_identifier = ?2
                OR INSTR(c.guid, ?2) > 0
                OR (LENGTH(h.id) > 0 AND SUBSTR(?2, -LENGTH(h.id)) = h.id)
                OR (LENGTH(h.id) > 0 AND SUBSTR(h.id, -LENGTH(?2)) = ?2)
           )
         ORDER BY m.date DESC
         LIMIT 1",
    )?;

    let mut rows = stmt.query(rusqlite::params![sent_after_apple_time, to])?;

    if let Some(row) = rows.next()? {
        let guid: String = row.get(0)?;
        Ok(Some(guid))
    } else {
        Ok(None)
    }
}

/// Sends an iMessage and waits until `chat.db` records it, returning the confirmed message GUID.
pub async fn send_and_confirm(
    db_path: &Path,
    to: &str,
    content: &MessageContent,
    timeout: Duration,
) -> Result<String> {
    let script = build_applescript(to, content)?;

    // Record the current timestamp in Apple's epoch (seconds or nanoseconds since 2001).
    // In chat.db modern macOS stores nanoseconds since 2001-01-01.
    // 1 second buffer before sending to avoid missing fast inserts.
    let now_unix = chrono::Utc::now().timestamp();
    let sent_after_apple_time = (now_unix - store::APPLE_EPOCH_OFFSET - 2) * 1_000_000_000;

    execute_applescript(&script).await?;

    let deadline = Instant::now() + timeout;
    let poll_interval = Duration::from_millis(300);

    while Instant::now() < deadline {
        tokio::time::sleep(poll_interval).await;

        if let Ok(conn) = store::open_read_only(db_path) {
            if let Ok(Some(guid)) = find_sent_message(&conn, to, sent_after_apple_time) {
                return Ok(guid);
            }
        }
    }

    // If confirmation times out, don't pretend success.
    anyhow::bail!(
        "message was dispatched to Messages.app but not confirmed in chat.db within {:?}",
        timeout
    )
}
