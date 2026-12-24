//! Keeps the archived state of void and the "done" state of GitHub's
//! notification inbox together.
//!
//! Each notification thread or review request stored by the sync is an *open*
//! item: a `sync_state` row lists its messages. The row goes away once the
//! item is handled on one side and the other side knows. An item is therefore
//! handled once: a message put back in the inbox later stays there.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use reqwest::StatusCode;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::http::HttpError;
use void_core::models::Message;

use super::sync::parse_github_timestamp;
use crate::api::{GhNotification, GitHubClient, InvalidToken, SsoRequired};

/// `sync_state` key prefix of an open item, followed by `notification_<thread>`
/// or `review_<owner/repo>_<number>`. The value is a JSON list of message
/// external ids without their `github_<connection>_` prefix, which a renamed
/// connection changes.
const OPEN_PREFIX: &str = "github_open_";
/// Set once the messages stored by earlier versions have their row. Under
/// [`OPEN_PREFIX`], so that [`forget_all`] clears it too.
const SEEDED_KEY: &str = "github_open_seeded";

/// The last item [`push`] tried: the next poll starts after it, so that items
/// that keep failing do not take the turn of the others.
const LAST_TRIED_KEY: &str = "github_done_last_tried";

/// Threads one command marks as done; the sync daemon does the others.
const MAX_PER_COMMAND: usize = 20;
/// Threads one poll marks as done, with a pause before each next one: GitHub
/// asks for a second between requests that change something.
const MAX_PER_POLL: usize = 30;
const PAUSE: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 1000 });
/// A poll stops marking threads after this many errors (offline, rate limit).
const MAX_ERRORS: usize = 2;

fn id_prefix(connection_id: &str) -> String {
    format!("github_{connection_id}_")
}

/// The open item a message belongs to: `(sync_state key, id without prefix)`.
fn item_of<'a>(connection_id: &str, external_id: &'a str) -> Option<(String, &'a str)> {
    let id = external_id.strip_prefix(&id_prefix(connection_id))?;
    let item = match id.strip_prefix("notification_") {
        // `<thread>_<updated_at>`, or the thread alone in old rows.
        Some(rest) => format!("notification_{}", rest.split('_').next()?),
        // `<owner/repo>_<number>`, then `@<time>` for a repeated request.
        None => id
            .starts_with("review_")
            .then(|| match id.rsplit_once('@') {
                Some((request, _)) => request.to_string(),
                None => id.to_string(),
            })?,
    };
    Some((format!("{OPEN_PREFIX}{item}"), id))
}

/// Remember that a message just stored is open on GitHub.
pub(super) fn track(db: &Database, connection_id: &str, external_id: &str) -> anyhow::Result<()> {
    let Some((key, id)) = item_of(connection_id, external_id) else {
        return Ok(());
    };
    let mut ids: Vec<String> = db
        .get_sync_state(connection_id, &key)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    if !ids.iter().any(|known| known == id) {
        ids.push(id.to_string());
        db.set_sync_state(connection_id, &key, &serde_json::to_string(&ids)?)?;
    }
    Ok(())
}

fn forget(db: &Database, connection_id: &str, key: &str) -> anyhow::Result<()> {
    db.retain_sync_state(connection_id, |k| k != key)?;
    Ok(())
}

/// Forget every open item (`archive_marks_done = false`).
pub(super) fn forget_all(db: &Database, connection_id: &str) -> anyhow::Result<()> {
    db.retain_sync_state(connection_id, |k| !k.starts_with(OPEN_PREFIX))?;
    Ok(())
}

/// Messages of an open item still in the store.
fn messages_of(db: &Database, connection_id: &str, key: &str) -> anyhow::Result<Vec<Message>> {
    let ids: Vec<String> = db
        .get_sync_state(connection_id, key)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let mut messages = Vec::new();
    for id in ids {
        let external_id = format!("{}{id}", id_prefix(connection_id));
        messages.extend(db.find_message_by_external_id(connection_id, &external_id)?);
    }
    Ok(messages)
}

/// Open items, after adding once the inbox messages of earlier versions.
fn open_items(db: &Database, connection_id: &str) -> anyhow::Result<Vec<String>> {
    if db.get_sync_state(connection_id, SEEDED_KEY)?.is_none() {
        for m in db.recent_messages(Some(connection_id), Some("github"), i64::MAX, false, true)? {
            track(db, connection_id, &m.external_id)?;
        }
        db.set_sync_state(connection_id, SEEDED_KEY, "1")?;
    }
    Ok(db
        .list_sync_states()?
        .into_iter()
        .filter(|(connection, key, _)| {
            connection == connection_id && key.starts_with(OPEN_PREFIX) && key != SEEDED_KEY
        })
        .map(|(_, key, _)| key)
        .collect())
}

#[derive(Debug, PartialEq)]
enum Marked {
    /// Marked as done, or GitHub has no such notification.
    Done,
    /// GitHub has an update that the archived messages do not show.
    Newer,
}

/// Mark the notification of an open item as done, unless it was updated after
/// `shown`, the date of the newest archived message.
async fn mark_done(client: &GitHubClient, key: &str, shown: i64) -> anyhow::Result<Marked> {
    let item = key.strip_prefix(OPEN_PREFIX).unwrap_or(key);
    let thread = if let Some(id) = item.strip_prefix("notification_") {
        client.notification_thread(id).await?
    } else if let Some((repo, number)) = item
        .strip_prefix("review_")
        .and_then(|request| request.rsplit_once('_'))
    {
        client.pull_request_notification(repo, number).await?
    } else {
        None
    };
    let Some(thread) = thread else {
        return Ok(Marked::Done);
    };
    if parse_github_timestamp(&thread.updated_at) > shown {
        return Ok(Marked::Newer);
    }
    client.mark_thread_done(&thread.id).await?;
    Ok(Marked::Done)
}

/// `void archive` archived `messages`: mark their threads as done now. What
/// fails here stays open and is done by the daemon ([`push`]).
pub(super) async fn archived(
    client: &GitHubClient,
    db: &Database,
    connection_id: &str,
    messages: &[Message],
    already_marked: &mut usize,
) -> anyhow::Result<()> {
    let mut shown: BTreeMap<String, i64> = BTreeMap::new();
    for message in messages {
        if let Some((key, _)) = item_of(connection_id, &message.external_id) {
            let date = shown.entry(key).or_insert(message.timestamp);
            *date = message.timestamp.max(*date);
        }
    }
    let mut newer = 0;
    for (key, shown) in shown {
        if *already_marked >= MAX_PER_COMMAND {
            anyhow::bail!("too many notifications at once, `void sync` will mark the rest as done");
        }
        *already_marked += 1;
        match mark_done(client, &key, shown).await {
            Ok(Marked::Done) => forget(db, connection_id, &key)?,
            Ok(Marked::Newer) => newer += 1,
            Err(e) => return Err(e.context("not marked as done yet, `void sync` will try again")),
        }
    }
    if newer > 0 {
        anyhow::bail!(
            "{newer} notification(s) not marked as done: GitHub has an update newer than what \
             was archived"
        );
    }
    Ok(())
}

/// Mark as done the open items archived in void: those `void archive` could
/// not, and those of `void archive --before`. A snoozed item stays.
pub(super) async fn push(
    client: &GitHubClient,
    db: &Database,
    connection_id: &str,
) -> anyhow::Result<()> {
    let mut items = open_items(db, connection_id)?;
    let last_tried = db.get_sync_state(connection_id, LAST_TRIED_KEY)?;
    if let Some(last) = &last_tried {
        // Sorted by key.
        let next = items.partition_point(|key| key <= last);
        items.rotate_left(next);
    }
    let mut tried = 0;
    let mut errors = 0;
    for key in items {
        // Read here and not before the loop: it can last, and the user may
        // take a message back meanwhile.
        let messages = messages_of(db, connection_id, &key)?;
        let Some(newest) = messages.iter().max_by_key(|m| m.timestamp) else {
            // Deleted by the retention.
            forget(db, connection_id, &key)?;
            continue;
        };
        if messages.iter().any(|m| !m.is_archived)
            || db
                .snooze_for_message(newest)?
                .is_some_and(|s| s.is_active())
        {
            continue;
        }
        if tried >= MAX_PER_POLL || errors >= MAX_ERRORS {
            break;
        }
        tried += 1;
        db.set_sync_state(connection_id, LAST_TRIED_KEY, &key)?;
        match mark_done(client, &key, newest.timestamp).await {
            // An update that void stores opens the item again; one it does not
            // store (`reasons`) must stay visible on GitHub.
            Ok(_) => forget(db, connection_id, &key)?,
            Err(e) if e.is::<InvalidToken>() => return Err(e),
            Err(e) => {
                warn!(
                    connection_id,
                    "could not mark a GitHub notification as done, will retry: {e:#}"
                );
                if !is_refused(&e) {
                    errors += 1;
                }
            }
        }
        tokio::time::sleep(PAUSE).await;
    }
    Ok(())
}

/// GitHub refuses this item only: its repository is gone, or the token lost
/// access to it. Access may come back (SSO), so the item is kept.
fn is_refused(e: &anyhow::Error) -> bool {
    e.is::<SsoRequired>()
        || e.downcast_ref::<HttpError>()
            .is_some_and(|e| e.status() == Some(StatusCode::NOT_FOUND))
}

/// Archive the open notifications that were read or marked as done on GitHub.
///
/// A thread missing from a list proves nothing (page cap, SSO): it must be
/// listed as read, or as done. Review requests are left alone: reading the
/// notification is not giving the review.
pub(super) async fn pull(
    client: &GitHubClient,
    db: &Database,
    connection_id: &str,
) -> anyhow::Result<()> {
    let mut open: HashMap<String, (String, Vec<Message>)> = HashMap::new();
    for key in open_items(db, connection_id)? {
        let Some(thread) = key
            .strip_prefix(OPEN_PREFIX)
            .and_then(|item| item.strip_prefix("notification_"))
        else {
            continue;
        };
        let messages = messages_of(db, connection_id, &key)?;
        // A snoozed one too: once handled on GitHub it is no longer followed, so
        // that it comes back from its snooze and stays.
        let mut waiting = messages.iter().any(|m| !m.is_archived);
        if let Some(message) = messages.first() {
            waiting |= db
                .snooze_for_message(message)?
                .is_some_and(|s| s.is_active());
        }
        if waiting {
            open.insert(thread.to_string(), (key, messages));
        }
    }
    // `since` is exclusive, and a thread is never older than its messages.
    let Some(oldest) = open
        .values()
        .filter_map(|(_, messages)| messages.iter().map(|m| m.timestamp).max())
        .min()
    else {
        return Ok(());
    };
    let mut handled = Vec::new();
    for thread in client.all_notifications(oldest - 1, false).await? {
        if let Some(item) = open.remove(&thread.id) {
            if thread.unread == Some(false) {
                handled.push((item, thread));
            }
        }
    }
    if !open.is_empty() {
        for thread in client.all_notifications(oldest - 1, true).await? {
            if let Some(item) = open.remove(&thread.id) {
                handled.push((item, thread));
            }
        }
    }
    for ((key, messages), thread) in handled {
        archive_handled(db, connection_id, &key, &messages, &thread)?;
    }
    Ok(())
}

fn archive_handled(
    db: &Database,
    connection_id: &str,
    key: &str,
    messages: &[Message],
    thread: &GhNotification,
) -> anyhow::Result<()> {
    let updated = parse_github_timestamp(&thread.updated_at);
    if messages.iter().any(|m| m.timestamp > updated) {
        return Ok(());
    }
    for message in messages {
        db.mark_message_archived(&message.id)?;
    }
    info!(connection_id, thread = %thread.id, "handled on GitHub, archived");
    forget(db, connection_id, key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use void_core::models::{Conversation, ConversationKind};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const T10: &str = "2026-01-01T10:00:00Z";
    const T11: &str = "2026-01-01T11:00:00Z";

    /// One open message per external id suffix, dated `T10`.
    fn store(suffixes: &[&str]) -> Database {
        let db = Database::open_in_memory().unwrap();
        db.upsert_conversation(&Conversation {
            id: "c".into(),
            connection_id: "gh".into(),
            connector: "github".into(),
            external_id: "github_gh_o/r".into(),
            name: Some("o/r".into()),
            kind: ConversationKind::Channel,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .unwrap();
        for suffix in suffixes {
            db.upsert_message(&Message {
                timestamp: parse_github_timestamp(T10),
                ..Message::new("github", "gh", "c", *suffix, format!("github_gh_{suffix}"))
            })
            .unwrap();
        }
        db
    }

    fn message(db: &Database, id: &str) -> Message {
        db.get_message_exact(id).unwrap().unwrap()
    }

    fn thread(id: &str, updated_at: &str, unread: bool) -> serde_json::Value {
        json!({
            "id": id, "reason": "mention", "updated_at": updated_at, "unread": unread,
            "subject": {
                "title": "T", "type": "PullRequest",
                "url": "https://api.github.com/repos/o/r/pulls/42"
            },
            "repository": {"full_name": "o/r"}
        })
    }

    async fn get(server: &MockServer, at: &str, answer: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(answer)
            .mount(server)
            .await;
    }

    async fn expect_delete(server: &MockServer, id: &str, status: u16, times: u64) {
        Mock::given(method("DELETE"))
            .and(path(format!("/notifications/threads/{id}")))
            .respond_with(ResponseTemplate::new(status))
            .expect(times)
            .mount(server)
            .await;
    }

    fn client(server: &MockServer) -> GitHubClient {
        GitHubClient::with_base_url(server.uri(), "t")
            .with_retry_policy(void_core::http::RetryPolicy::none())
    }

    #[tokio::test]
    async fn archiving_marks_the_thread_as_done_unless_it_has_a_newer_update() {
        let server = MockServer::start().await;
        let ok = |v| ResponseTemplate::new(200).set_body_json(v);
        get(
            &server,
            "/notifications/threads/1",
            ok(thread("1", T10, true)),
        )
        .await;
        get(
            &server,
            "/notifications/threads/2",
            ok(thread("2", T11, true)),
        )
        .await;
        get(
            &server,
            "/notifications/threads/3",
            ResponseTemplate::new(404),
        )
        .await;
        expect_delete(&server, "1", 204, 1).await;
        expect_delete(&server, "2", 204, 0).await;
        let db = store(&[
            &format!("notification_1_{T10}"),
            &format!("notification_2_{T10}"),
            "notification_3",
        ]);
        let items = open_items(&db, "gh").unwrap();
        assert_eq!(items.len(), 3, "{items:?}");

        let messages = db.recent_messages(None, None, 10, true, true).unwrap();
        let err = archived(&client(&server), &db, "gh", &messages, &mut 0)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("1 notification(s)"), "{err:#}");
        assert_eq!(
            open_items(&db, "gh").unwrap(),
            ["github_open_notification_2"]
        );
    }

    /// Archived in void while GitHub does not answer: the daemon retries.
    #[tokio::test]
    async fn the_daemon_marks_what_the_command_could_not_but_not_a_snooze() {
        let failing = MockServer::start().await;
        get(
            &failing,
            "/notifications/threads/1",
            ResponseTemplate::new(403),
        )
        .await;
        let server = MockServer::start().await;
        for id in ["1", "2"] {
            let answer = ResponseTemplate::new(200).set_body_json(thread(id, T10, true));
            get(&server, &format!("/notifications/threads/{id}"), answer).await;
        }
        expect_delete(&server, "1", 204, 1).await;
        expect_delete(&server, "2", 204, 0).await;
        let db = store(&["notification_1", "notification_2", "notification_3"]);
        open_items(&db, "gh").unwrap();
        for id in ["notification_1", "notification_2"] {
            db.mark_message_archived(id).unwrap();
        }
        let now = chrono::Utc::now().timestamp();
        db.snooze_message(&message(&db, "notification_2"), now, now + 3600)
            .unwrap();

        let first = [message(&db, "notification_1")];
        archived(&client(&failing), &db, "gh", &first, &mut 0)
            .await
            .unwrap_err();
        push(&client(&failing), &db, "gh").await.unwrap();
        push(&client(&server), &db, "gh").await.unwrap();
        assert_eq!(
            open_items(&db, "gh").unwrap(),
            ["github_open_notification_2", "github_open_notification_3"]
        );
    }

    /// GP-6: items the token has no access to any more, and items that fail
    /// otherwise, stay open but do not stop the ones after them.
    #[tokio::test]
    async fn items_that_keep_failing_do_not_block_the_others() {
        for (answer, polls) in [
            (ResponseTemplate::new(404), 1),
            (
                ResponseTemplate::new(403)
                    .insert_header("x-github-sso", "required; url=https://github.com/x"),
                1,
            ),
            (ResponseTemplate::new(500), 2),
        ] {
            let server = MockServer::start().await;
            get(&server, "/repos/gone/r/notifications", answer).await;
            let listed = ResponseTemplate::new(200).set_body_json(json!([thread("7", T10, true)]));
            get(&server, "/repos/o/r/notifications", listed).await;
            expect_delete(&server, "7", 204, 1).await;
            let ids = ["review_gone/r_1", "review_gone/r_2", "review_o/r_42"];
            let db = store(&ids);
            open_items(&db, "gh").unwrap();
            for id in ids {
                db.mark_message_archived(id).unwrap();
            }
            for _ in 0..polls {
                push(&client(&server), &db, "gh").await.unwrap();
            }
            assert_eq!(
                open_items(&db, "gh").unwrap(),
                ["github_open_review_gone/r_1", "github_open_review_gone/r_2"]
            );
        }
    }

    #[tokio::test]
    async fn a_review_request_marks_the_notification_of_its_pull_request() {
        let server = MockServer::start().await;
        let listed = ResponseTemplate::new(200).set_body_json(json!([thread("7", T10, true)]));
        get(&server, "/repos/o/r/notifications", listed).await;
        expect_delete(&server, "7", 204, 1).await;
        let db = store(&["review_o/r_42", "review_o/r_4"]);
        let requests = [message(&db, "review_o/r_42"), message(&db, "review_o/r_4")];
        archived(&client(&server), &db, "gh", &requests, &mut 0)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn only_what_github_lists_as_read_or_done_is_archived() {
        let server = MockServer::start().await;
        for (done, threads) in [
            (
                "false",
                json!([thread("1", T10, true), thread("2", T10, false)]),
            ),
            ("true", json!([thread("3", T10, true)])),
        ] {
            Mock::given(path("/notifications"))
                .and(query_param("all", "true"))
                .and(query_param("is_done", done))
                .and(query_param("since", "2026-01-01T09:59:59Z"))
                .respond_with(ResponseTemplate::new(200).set_body_json(threads))
                .mount(&server)
                .await;
        }
        // 1 is unread, 2 read, 3 done, and 4 not listed at all.
        let ids = [
            "notification_1",
            "notification_2",
            "notification_3",
            "notification_4",
        ];
        let db = store(&ids);
        let state = || ids.map(|id| message(&db, id).is_archived);

        pull(&client(&server), &db, "gh").await.unwrap();
        assert_eq!(state(), [false, true, true, false]);

        // Put back in the inbox by the user: it stays there.
        db.set_conversation_archived("c", false).unwrap();
        pull(&client(&server), &db, "gh").await.unwrap();
        assert_eq!(state(), [false; 4]);
    }
}
