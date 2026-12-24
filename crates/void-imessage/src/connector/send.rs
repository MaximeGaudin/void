//! Sending side for iMessage on macOS.
//!
//! Sending via Messages.app uses AppleScript / Apple Events (`osascript`), which
//! is the only supported, non-SIP-violating automation mechanism provided by macOS.
//!
//! In accordance with the Void golden rule (never report a send as sent without
//! confirmation), sending does not return immediately after `osascript`
//! completes. It waits until Messages writes a new outgoing row for the exact
//! target in `chat.db` (a ROWID above the one recorded before the send) and
//! marks it sent (`is_sent = 1`, `error = 0`). That proves Messages accepted
//! and sent the message; it does not prove delivery to the recipient.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use void_core::models::MessageContent;
use void_core::scheduled::{not_sent, RefusedError};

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

/// `content` with the path of its file made absolute. Messages resolves a
/// relative path against its own directory, not the caller's, and a file it
/// cannot find gives no usable error.
pub(crate) fn with_absolute_path(content: &MessageContent) -> Result<MessageContent> {
    let mut content = content.clone();
    if let MessageContent::File { path, .. } = &mut content {
        *path = std::path::absolute(&*path)
            .with_context(|| format!("resolving the attachment path {}", path.display()))?;
        let metadata = std::fs::metadata(&*path)
            .with_context(|| format!("cannot read the attachment {}", path.display()))?;
        if !metadata.is_file() {
            anyhow::bail!("the attachment {} is not a file", path.display());
        }
    }
    Ok(content)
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
        let conv = reply_id[..pos].strip_suffix(':').filter(|c| !c.is_empty());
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

/// Longest `osascript` may run. The first send makes macOS ask, on the Mac's
/// screen, to let void control Messages; the prompt disappears when
/// `osascript` is killed, so leave time to see it and answer.
const OSASCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Executes an AppleScript script via `osascript`.
pub async fn execute_applescript(script: &str) -> Result<()> {
    let child = tokio::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(OSASCRIPT_TIMEOUT, child)
        .await
        .map_err(|_| {
            anyhow!(
                "Messages did not answer within {}s; the message may not have been sent. \
                 On the first send macOS asks, on the screen of the Mac running void, to let \
                 it control Messages: send again and click Allow (later: System Settings > \
                 Privacy & Security > Automation)",
                OSASCRIPT_TIMEOUT.as_secs()
            )
        })?
        .context("spawning osascript to execute AppleScript")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("osascript failed ({}): {}", output.status, stderr.trim());
    }

    Ok(())
}

/// Mark the AppleScript errors after which the only message of the script has
/// not left. Others, such as a time out of Messages, prove nothing.
pub(super) fn proven(error: anyhow::Error) -> anyhow::Error {
    let text = error.to_string();
    // macOS does not let void control Messages (-1743), or it is not running.
    if text.ends_with("(-1743)") || text.ends_with("(-600)") {
        return not_sent(error);
    }
    // The chat or the person does not exist.
    if text.ends_with("(-1728)") {
        return RefusedError(text).into();
    }
    error
}

/// Highest `message.ROWID` in the store; rows written by a send come after it.
pub fn max_rowid(conn: &rusqlite::Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(ROWID), 0) FROM message", [], |r| {
            r.get(0)
        })?,
    )
}

/// State of a send in `chat.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentCheck {
    /// Not (all) written or not marked sent yet.
    Pending,
    /// Every expected row is written and sent; the GUID of the last one.
    Sent(String),
    /// Messages wrote the row with an error code: the send failed.
    Failed(i64),
}

/// Look for the outgoing rows a send to `target` wrote after `after_rowid`.
///
/// Only rows newer than the snapshot taken before the send count, so an older
/// message (an earlier send to the same person, a message typed by the user)
/// cannot confirm this one. The chat must match exactly: the group GUID for a
/// chat target, the handle (or a phone number differing only by country
/// code, in a 1:1 chat) for a buddy. `expected` is the number of messages the
/// script sends (2 for a file with a caption).
///
/// Matching deliberately avoids `LIKE`: in a pattern `%` and `_` are
/// wildcards, so `a_b@example.com` would match `axb@example.com`. `SUBSTR`
/// compares literal text.
pub fn find_sent_message(
    conn: &rusqlite::Connection,
    target: &SendTarget,
    after_rowid: i64,
    expected: usize,
) -> Result<SentCheck> {
    let (chat_guid, handle) = match target {
        SendTarget::Chat { guid } => (Some(guid.as_str()), None),
        SendTarget::Buddy { handle, .. } => (None, Some(handle.as_str())),
    };
    // `chat.db` normalizes phone handles, so the stored form may omit the
    // country code the caller passed (or carry one the caller omitted).
    // The suffix rules only apply to phone-like values of 7+ characters and
    // never to group chats.
    let mut stmt = conn.prepare(
        "SELECT m.guid, COALESCE(m.error, 0), COALESCE(m.is_sent, 0)
         FROM message m
         LEFT JOIN handle h ON m.handle_id = h.ROWID
         LEFT JOIN chat_message_join cmj ON cmj.message_id = m.ROWID
         LEFT JOIN chat c ON c.ROWID = cmj.chat_id
         WHERE m.is_from_me = 1
           AND m.ROWID > ?1
           AND (
                (?2 IS NOT NULL AND c.guid = ?2)
                OR (?3 IS NOT NULL AND LENGTH(?3) > 0 AND COALESCE(c.style, 45) <> 43 AND (
                     h.id = ?3
                     OR c.chat_identifier = ?3
                     OR (LENGTH(h.id) >= 7 AND LENGTH(?3) >= 7 AND (
                         SUBSTR(?3, -LENGTH(h.id)) = h.id
                         OR SUBSTR(h.id, -LENGTH(?3)) = ?3))
                ))
           )
         ORDER BY m.ROWID ASC",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![after_rowid, chat_guid, handle], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    if let Some((_, error, _)) = rows.iter().find(|(_, error, _)| *error != 0) {
        return Ok(SentCheck::Failed(*error));
    }
    if rows.len() < expected.max(1) || rows.iter().any(|(_, _, sent)| *sent == 0) {
        return Ok(SentCheck::Pending);
    }
    Ok(rows
        .last()
        .map(|(guid, _, _)| SentCheck::Sent(guid.clone()))
        .unwrap_or(SentCheck::Pending))
}

/// Number of messages the script for `content` sends.
fn expected_rows(content: &MessageContent) -> usize {
    match content {
        MessageContent::File {
            caption: Some(caption),
            ..
        } if !caption.trim().is_empty() => 2,
        _ => 1,
    }
}

/// Sends an iMessage and waits until `chat.db` records it as sent. Returns
/// the id sync stores the message under (`imessage_<connection>_<guid>`).
pub async fn send_and_confirm(
    db_path: &Path,
    connection_id: &str,
    to: &str,
    content: &MessageContent,
    timeout: Duration,
) -> Result<String> {
    let content = &with_absolute_path(content).map_err(not_sent)?;
    let script = build_applescript(to, content).map_err(not_sent)?;
    let target = parse_target(to);
    let expected = expected_rows(content);

    let path = db_path.to_path_buf();
    let baseline = tokio::task::spawn_blocking(move || -> Result<i64> {
        let conn = store::open_read_only(&path)?;
        max_rowid(&conn)
    })
    .await
    .map_err(not_sent)?
    .map_err(not_sent)?;

    let run = execute_applescript(&script).await;
    // A file with a caption is two messages: the first may have left.
    run.map_err(|e| if expected == 1 { proven(e) } else { e })?;

    let deadline = Instant::now() + timeout;
    let poll_interval = Duration::from_millis(300);

    while Instant::now() < deadline {
        tokio::time::sleep(poll_interval).await;

        let (path, check_target) = (db_path.to_path_buf(), target.clone());
        let check = tokio::task::spawn_blocking(move || -> Result<SentCheck> {
            let conn = store::open_read_only(&path)?;
            find_sent_message(&conn, &check_target, baseline, expected)
        })
        .await;
        match check.unwrap_or_else(|e| Err(anyhow!(e))) {
            Ok(SentCheck::Sent(guid)) => return Ok(format!("imessage_{connection_id}_{guid}")),
            Ok(SentCheck::Failed(code)) => {
                let error = format!(
                    "Messages.app reported the send to {to} as failed (error {code}); \
                     the message was not sent"
                );
                return Err(match expected {
                    1 => RefusedError(error).into(),
                    _ => anyhow!(error),
                });
            }
            Ok(SentCheck::Pending) | Err(_) => {}
        }
    }

    // If confirmation times out, don't pretend success.
    anyhow::bail!(
        "message was handed to Messages.app but chat.db did not record it as sent within {:?}; \
         do not assume it was sent",
        timeout
    )
}
