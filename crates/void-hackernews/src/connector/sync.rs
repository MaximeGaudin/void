use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::poll::{run_polling, PollContext, PollHealth, PollOutcome, PollSpec};
use void_core::progress::BackfillProgress;

/// sync_state key: time of the last complete poll (absent until the first).
const LAST_SYNC_KEY: &str = "hn_last_sync";

use crate::api::{HnClient, HnItem};

const HN_BASE: &str = "https://news.ycombinator.com/item?id=";

/// What one Hacker News connection polls for.
pub(super) struct Feed<'a> {
    pub connection_id: &'a str,
    pub keywords: &'a [String],
    pub min_score: u32,
}

/// Poll Hacker News every `poll_interval_secs` on the shared loop
/// (`void_core::poll`): interval clamped, in-flight poll cancellable, errors
/// backed off and recorded in `health`.
pub(super) async fn run_sync(
    db: &Arc<Database>,
    client: &HnClient,
    feed: &Feed<'_>,
    poll_interval_secs: u64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let connection_id = feed.connection_id;
    let spec = PollSpec::new(
        format!("hackernews:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        if ctx.catching_up {
            info!(connection_id, "Hacker News sync catching up");
        } else {
            info!(connection_id, "polling Hacker News");
        }
        poll_stories(client, db, feed, &ctx.cancel, ctx.catching_up).await?;
        Ok(PollOutcome::Continue)
    })
    .await
}

/// The conversation (thread) of one story.
///
/// Its external id starts with the one of the single feed conversation used
/// before 1.1.0 (`hackernews_<connection>_feed`). `ignore_conversations`
/// patterns match a part of it, so muting that value silences every story, and
/// a feed muted before the upgrade stays muted.
fn build_story_conversation(
    connection_id: &str,
    id: u64,
    title: &str,
    url: &str,
    timestamp: i64,
) -> Conversation {
    Conversation {
        id: format!("{connection_id}-post-{id}"),
        connection_id: connection_id.to_string(),
        connector: "hackernews".to_string(),
        external_id: format!("hackernews_{connection_id}_feed_post_{id}"),
        name: Some(title.to_string()),
        kind: ConversationKind::Thread,
        last_message_at: Some(timestamp),
        unread_count: None,
        is_muted: false,
        metadata: Some(serde_json::json!({
            "hn_id": id,
            "url": url,
            "hn_url": format!("{HN_BASE}{id}"),
        })),
    }
}

/// Move the stories stored in the single feed conversation (before 1.1.0) to
/// one conversation each, then drop the empty feed. Messages keep their ids,
/// so nothing comes back as new and no hook fires. Does nothing once the feed
/// conversation is gone; an interrupted run is completed by the next one.
fn split_feed_conversation(db: &Database, connection_id: &str) -> anyhow::Result<usize> {
    let feed_id = format!("{connection_id}-feed");
    let Some(feed) = db.get_conversation(&feed_id)? else {
        return Ok(0);
    };
    let mut moved = 0;
    let mut unmuted = false;
    for msg in db.list_messages(&feed_id, i64::MAX, None, None)? {
        let meta = |key: &str| msg.metadata.as_ref().and_then(|m| m.get(key));
        let Some(id) = meta("hn_id").and_then(|v| v.as_u64()) else {
            continue;
        };
        // The title is the first line of the body (see `build_message`).
        let title = msg
            .body
            .as_deref()
            .and_then(|b| b.lines().next())
            .unwrap_or("(untitled)");
        let url = meta("url").and_then(|v| v.as_str()).unwrap_or("");
        let conv = Conversation {
            is_muted: feed.is_muted,
            ..build_story_conversation(connection_id, id, title, url, msg.timestamp)
        };
        db.upsert_conversation(&conv)?;
        if db.move_message(&msg.id, &conv.id)? {
            moved += 1;
        }
        unmuted |= db.pattern_mute(&conv) == Some(false);
    }
    db.delete_empty_conversation(&feed_id)?;
    if feed.is_muted && unmuted {
        warn!(
            connection_id,
            "the Hacker News feed was muted by name; each story is now its own conversation: \
             add \"hackernews_{connection_id}_feed\" to ignore_conversations to keep all of them muted"
        );
    }
    if moved > 0 {
        info!(
            connection_id,
            moved, "moved Hacker News stories to their own conversations"
        );
    }
    Ok(moved)
}

/// One Hacker News poll: store the top stories that match the filters.
///
/// The first poll of a connection stores what is already there (history,
/// not news): it runs inside `without_hooks` so no `new_message` hook fires
/// for it (CORE-04).
pub(super) async fn poll_stories(
    client: &HnClient,
    db: &Arc<Database>,
    feed: &Feed<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<()> {
    let first_run = db
        .get_sync_state(feed.connection_id, LAST_SYNC_KEY)?
        .is_none();
    let poll = poll_stories_stored(client, db, feed, cancel, show_progress);
    if first_run {
        void_core::hooks::without_hooks(poll).await
    } else {
        poll.await
    }
}

async fn poll_stories_stored(
    client: &HnClient,
    db: &Arc<Database>,
    feed: &Feed<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<()> {
    let Feed {
        connection_id,
        keywords,
        min_score,
    } = *feed;
    if let Err(e) = split_feed_conversation(db, connection_id) {
        warn!(connection_id, error = %e, "could not split the Hacker News feed conversation, retrying at the next poll");
    }
    // A failure here used to become an empty list and a "successful" poll.
    let story_ids = client.top_stories().await?;
    let total = story_ids.len() as u64;

    let mut progress = show_progress.then(|| {
        let mut p = BackfillProgress::new(&format!("hackernews:{connection_id}"), "stories")
            .with_secondary("ingested");
        p.set_items_total(total);
        p
    });

    // Stories that can never match (keyword or item type) are remembered for
    // as long as they stay on the front page: re-downloading ~495 of 500
    // stories every poll to learn about a handful was pure waste. A
    // `min_score` miss is not remembered (the score can still grow).
    let fingerprint = keywords.join("\u{1f}");
    let rejected_before = load_rejected(db, connection_id, &fingerprint)?;
    let mut rejected: HashSet<u64> = HashSet::new();
    // Stories stored once are remembered as long as they are listed: retention
    // may delete one before it leaves the front page.
    let stored_before = load_stored(db, connection_id)?;
    let mut stored: HashSet<u64> = HashSet::new();
    let mut to_fetch = Vec::new();
    for id in story_ids {
        let external_id = format!("hackernews_{connection_id}_{id}");
        if rejected_before.contains(&id) {
            rejected.insert(id);
        } else if stored_before.contains(&id) || db.message_exists(connection_id, &external_id)? {
            stored.insert(id);
        } else {
            to_fetch.push(id);
            continue;
        }
        if let Some(ref mut p) = progress {
            p.inc(1);
        }
    }

    let mut items = futures_util::stream::iter(to_fetch)
        .map(|id| async move { (id, client.get_item(id).await) })
        .buffered(FETCH_CONCURRENCY);
    while let Some((id, fetched)) = items.next().await {
        if cancel.is_cancelled() {
            break;
        }
        if let Some(ref mut p) = progress {
            p.inc(1);
        }
        let item = match fetched {
            Ok(Some(item)) => item,
            Ok(None) => continue,
            Err(e) => {
                warn!(id, error = %e, "failed to fetch HN item");
                continue;
            }
        };

        match matches_filters(&item, keywords, min_score) {
            Filter::Keep => {}
            Filter::Never => {
                rejected.insert(id);
                continue;
            }
            Filter::NotYet => continue,
        }

        let (conv, msg) = build_story_thread(&item, connection_id);
        db.upsert_conversation(&conv)?;
        db.upsert_message(&msg)?;
        stored.insert(id);
        if let Some(ref mut p) = progress {
            p.inc_secondary(1);
        }
    }
    save_stored(db, connection_id, &stored)?;
    save_rejected(db, connection_id, &fingerprint, &rejected)?;

    if let Some(p) = progress {
        p.finish();
    }

    if !cancel.is_cancelled() {
        db.set_sync_state(
            connection_id,
            LAST_SYNC_KEY,
            &chrono::Utc::now().timestamp().to_string(),
        )?;
    }

    Ok(())
}

/// What the filters say about a story.
#[derive(Debug, PartialEq, Eq)]
enum Filter {
    /// Store it.
    Keep,
    /// Not a story, or no keyword in its title: that will not change.
    Never,
    /// Below `min_score` for now.
    NotYet,
}

fn matches_filters(item: &HnItem, keywords: &[String], min_score: u32) -> Filter {
    if item.item_type.as_deref() != Some("story") {
        return Filter::Never;
    }

    if !keywords.is_empty() {
        let title = item.title.as_deref().unwrap_or("").to_lowercase();
        if !keywords.iter().any(|kw| title.contains(kw.as_str())) {
            return Filter::Never;
        }
    }

    if item.score.unwrap_or(0) < min_score {
        return Filter::NotYet;
    }
    Filter::Keep
}

/// sync_state key: `{keywords fingerprint, ids}` of front-page stories that
/// can never match. Forgotten when the keywords change.
const REJECTED_KEY: &str = "hn_rejected";
/// sync_state key: ids of the listed stories already stored once.
const STORED_KEY: &str = "hn_stored";
/// Items downloaded at the same time.
const FETCH_CONCURRENCY: usize = 8;

#[derive(serde::Serialize, serde::Deserialize)]
struct Rejected {
    keywords: String,
    ids: Vec<u64>,
}

fn load_stored(db: &Database, connection_id: &str) -> anyhow::Result<HashSet<u64>> {
    Ok(db
        .get_sync_state(connection_id, STORED_KEY)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

fn save_stored(db: &Database, connection_id: &str, ids: &HashSet<u64>) -> anyhow::Result<()> {
    let mut ids: Vec<u64> = ids.iter().copied().collect();
    ids.sort_unstable();
    db.set_sync_state(connection_id, STORED_KEY, &serde_json::to_string(&ids)?)?;
    Ok(())
}

fn load_rejected(
    db: &Database,
    connection_id: &str,
    fingerprint: &str,
) -> anyhow::Result<HashSet<u64>> {
    Ok(db
        .get_sync_state(connection_id, REJECTED_KEY)?
        .and_then(|raw| serde_json::from_str::<Rejected>(&raw).ok())
        .filter(|r| r.keywords == fingerprint)
        .map(|r| r.ids.into_iter().collect())
        .unwrap_or_default())
}

fn save_rejected(
    db: &Database,
    connection_id: &str,
    fingerprint: &str,
    ids: &HashSet<u64>,
) -> anyhow::Result<()> {
    let mut ids: Vec<u64> = ids.iter().copied().collect();
    ids.sort_unstable();
    let value = Rejected {
        keywords: fingerprint.to_string(),
        ids,
    };
    db.set_sync_state(connection_id, REJECTED_KEY, &serde_json::to_string(&value)?)?;
    Ok(())
}

/// The conversation of a story and its first message, the story itself.
fn build_story_thread(item: &HnItem, connection_id: &str) -> (Conversation, Message) {
    let timestamp = item.time.unwrap_or_else(|| chrono::Utc::now().timestamp());
    let conv = build_story_conversation(
        connection_id,
        item.id,
        item.title.as_deref().unwrap_or("(untitled)"),
        item.url.as_deref().unwrap_or(""),
        timestamp,
    );
    let msg = Message {
        timestamp,
        ..build_message(item, connection_id, &conv.id)
    };
    (conv, msg)
}

fn build_message(item: &HnItem, connection_id: &str, conv_id: &str) -> Message {
    let id = item.id;
    let title = item.title.as_deref().unwrap_or("(untitled)");
    let author = item.by.as_deref().unwrap_or("unknown");
    let score = item.score.unwrap_or(0);
    let url = item.url.as_deref().unwrap_or("").to_string();
    let hn_url = format!("{HN_BASE}{id}");
    let comments = item.descendants.unwrap_or(0);

    let body = if url.is_empty() {
        format!("{title}\n{hn_url}\n{score} points | {comments} comments")
    } else {
        format!("{title}\n{url}\n{hn_url}\n{score} points | {comments} comments")
    };

    let metadata = serde_json::json!({
        "hn_id": id,
        "score": score,
        "url": url,
        "hn_url": hn_url,
        "descendants": comments,
    });

    Message {
        sender: author.to_string(),
        sender_name: Some(author.to_string()),
        body: Some(body),
        timestamp: item.time.unwrap_or_else(|| chrono::Utc::now().timestamp()),
        metadata: Some(metadata),
        ..Message::new(
            "hackernews",
            connection_id,
            conv_id,
            format!("{connection_id}-{id}"),
            format!("hackernews_{connection_id}_{id}"),
        )
    }
}

#[cfg(test)]
mod loop_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn hn_server(stories: &[(u64, &str)]) -> MockServer {
        let server = MockServer::start().await;
        let ids: Vec<u64> = stories.iter().map(|(id, _)| *id).collect();
        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ids))
            .mount(&server)
            .await;
        for (id, title) in stories {
            Mock::given(method("GET"))
                .and(path(format!("/item/{id}.json")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": id, "title": title, "type": "story", "score": 10,
                    "by": "pg", "time": chrono::Utc::now().timestamp()
                })))
                .mount(&server)
                .await;
        }
        server
    }

    /// The loop polls into the database, a zero interval does not panic
    /// (it is clamped), and cancelling ends `run_sync` promptly.
    #[tokio::test]
    async fn run_sync_stores_stories_and_stops_on_cancel() {
        let server = hn_server(&[(1, "Rust 2.0")]).await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let client = HnClient::with_base_url(server.uri());
        let feed = Feed {
            connection_id: "hn",
            keywords: &[],
            min_score: 0,
        };
        let health = PollHealth::new();
        let cancel = CancellationToken::new();
        let stop = async {
            for _ in 0..200 {
                if db.message_exists("hn", "hackernews_hn_1").unwrap() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancel.cancel();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                run_sync(&db, &client, &feed, 0, health.clone(), cancel.clone()),
                stop
            )
        })
        .await
        .expect("run_sync ends after cancel");
        result.unwrap();
        assert!(db.message_exists("hn", "hackernews_hn_1").unwrap());
        assert!(health.status().last_success.is_some());
    }

    /// CORE-04: the first poll stores the current front page without firing
    /// hooks; a story that appears later fires one.
    #[tokio::test]
    async fn the_first_poll_is_stored_without_hooks() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let feed = Feed {
            connection_id: "hn",
            keywords: &[],
            min_score: 0,
        };
        let cancel = CancellationToken::new();

        let server = hn_server(&[(1, "Old")]).await;
        let client = HnClient::with_base_url(server.uri());
        poll_stories(&client, &db, &feed, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("hn", "hackernews_hn_1").unwrap());
        assert!(runs.settled_runs().await.is_empty());

        let server = hn_server(&[(1, "Old"), (2, "New")]).await;
        let client = HnClient::with_base_url(server.uri());
        poll_stories(&client, &db, &feed, &cancel, false)
            .await
            .unwrap();
        assert_eq!(runs.settled_runs().await, vec!["hn-2".to_string()]);
    }

    /// POLL-14: a story rejected for its keywords is not downloaded again on
    /// the next poll; one below `min_score` is.
    #[tokio::test]
    async fn keyword_rejected_stories_are_not_fetched_again() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![1_u64, 2]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/item/1.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 1, "title": "Python news", "type": "story", "score": 500
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/item/2.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": 2, "title": "Rust news", "type": "story", "score": 1
            })))
            .expect(2)
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keywords = vec!["rust".to_string()];
        let feed = Feed {
            connection_id: "hn",
            keywords: &keywords,
            min_score: 100,
        };
        let client = HnClient::with_base_url(server.uri());
        let cancel = CancellationToken::new();
        poll_stories(&client, &db, &feed, &cancel, false)
            .await
            .unwrap();
        poll_stories(&client, &db, &feed, &cancel, false)
            .await
            .unwrap();
        // `expect` checks: item 1 fetched once, item 2 (score may grow) twice.
    }

    /// POLL-14: a failing front-page request is an error, not an empty poll.
    #[tokio::test]
    async fn a_failing_front_page_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/topstories.json"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let feed = Feed {
            connection_id: "hn",
            keywords: &[],
            min_score: 0,
        };
        let client = HnClient::with_base_url(server.uri());
        assert!(
            poll_stories(&client, &db, &feed, &CancellationToken::new(), false)
                .await
                .is_err()
        );
        assert!(db.get_sync_state("hn", LAST_SYNC_KEY).unwrap().is_none());
    }

    /// #163: each story is its own thread, named after it.
    #[tokio::test]
    async fn each_story_gets_its_own_conversation() {
        let server = hn_server(&[(1, "Rust 2.0"), (2, "SQLite 4")]).await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let feed = Feed {
            connection_id: "hn",
            keywords: &[],
            min_score: 0,
        };
        let client = HnClient::with_base_url(server.uri());
        poll_stories(&client, &db, &feed, &CancellationToken::new(), false)
            .await
            .unwrap();
        for (id, title) in [(1, "Rust 2.0"), (2, "SQLite 4")] {
            let conv = db
                .get_conversation(&format!("hn-post-{id}"))
                .unwrap()
                .unwrap();
            assert_eq!(conv.name.as_deref(), Some(title));
            assert_eq!(conv.kind, ConversationKind::Thread);
            assert_eq!(conv.metadata.unwrap()["hn_id"], id);
            let msgs = db.list_messages(&conv.id, 10, None, None).unwrap();
            assert_eq!(msgs.len(), 1);
            assert_eq!(msgs[0].id, format!("hn-{id}"));
        }
        assert!(db.get_conversation("hn-feed").unwrap().is_none());
    }

    fn old_feed(db: &Database, name: &str, is_muted: bool) {
        db.upsert_conversation(&Conversation {
            id: "hn-feed".into(),
            connection_id: "hn".into(),
            connector: "hackernews".into(),
            external_id: "hackernews_hn_feed".into(),
            name: Some(name.into()),
            kind: ConversationKind::Channel,
            last_message_at: None,
            unread_count: None,
            is_muted,
            metadata: None,
        })
        .unwrap();
        for (id, title) in [(1, "Archived one"), (2, "Snoozed one")] {
            let item = HnItem {
                id,
                title: Some(title.into()),
                url: Some("https://example.com".into()),
                score: Some(10),
                by: Some("pg".into()),
                time: Some(1_700_000_000 + id as i64),
                item_type: Some("story".into()),
                descendants: None,
            };
            let msg = Message {
                is_archived: id == 1,
                is_saved: id == 1,
                ..build_message(&item, "hn", "hn-feed")
            };
            db.upsert_message(&msg).unwrap();
        }
    }

    /// #163: stories already stored move to their own thread with what the
    /// user did to them, and do not fire hooks.
    #[tokio::test]
    async fn splitting_the_old_feed_keeps_message_state() {
        let db = Database::open_in_memory().unwrap();
        old_feed(&db, "Hacker News", false);
        let snoozed = db.get_message("hn-2").unwrap().unwrap();
        db.snooze_message(&snoozed, 1, i64::MAX).unwrap();
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);

        assert_eq!(split_feed_conversation(&db, "hn").unwrap(), 2);
        assert!(runs.settled_runs().await.is_empty());
        assert!(db.get_conversation("hn-feed").unwrap().is_none());
        let first = db.get_message("hn-1").unwrap().unwrap();
        assert_eq!(first.conversation_id, "hn-post-1");
        assert!(first.is_archived && first.is_saved);
        let conv = db.get_conversation("hn-post-1").unwrap().unwrap();
        assert_eq!(conv.name.as_deref(), Some("Archived one"));
        assert_eq!(conv.last_message_at, Some(1_700_000_001));
        assert_eq!(conv.metadata.unwrap()["url"], "https://example.com");
        assert_eq!(
            db.list_active_snoozes().unwrap()[0].conversation_id,
            "hn-post-2"
        );
        assert_eq!(split_feed_conversation(&db, "hn").unwrap(), 0);
    }

    /// #163: a feed muted before the upgrade stays muted, new stories included.
    #[test]
    fn a_muted_feed_mutes_every_story() {
        let db = Database::open_in_memory().unwrap();
        let patterns = vec!["hackernews_hn_feed".to_string()];
        db.set_ignore_patterns([("hn".to_string(), patterns.clone())].into());
        old_feed(&db, "Hacker News", true);
        split_feed_conversation(&db, "hn").unwrap();
        db.upsert_conversation(&build_story_conversation("hn", 3, "New", "", 1))
            .unwrap();
        db.sync_ignore_conversations("hn", &patterns).unwrap();
        for id in 1..=3 {
            let conv = db
                .get_conversation(&format!("hn-post-{id}"))
                .unwrap()
                .unwrap();
            assert!(conv.is_muted, "story {id}");
        }
    }

    /// GP-14: a story deleted by retention does not come back as new while it
    /// is still listed.
    #[tokio::test]
    async fn a_pruned_story_still_listed_is_not_stored_again() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let feed = Feed {
            connection_id: "hn",
            keywords: &[],
            min_score: 0,
        };
        let cancel = CancellationToken::new();
        let server = hn_server(&[(1, "Long lived")]).await;
        let client = HnClient::with_base_url(server.uri());
        for _ in 0..3 {
            poll_stories(&client, &db, &feed, &cancel, false)
                .await
                .unwrap();
            db.prune_messages_before(i64::MAX).unwrap();
        }
        let downloads = server.received_requests().await.unwrap();
        let downloads = downloads.iter().filter(|r| r.url.path() == "/item/1.json");
        assert_eq!(downloads.count(), 1);
    }

    /// POLL-01: the retention prune deletes emptied conversations; the
    /// next story must still be stored (it used to hit the foreign key).
    #[tokio::test]
    async fn a_story_after_the_retention_prune_is_still_stored() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let feed = Feed {
            connection_id: "hn",
            keywords: &[],
            min_score: 0,
        };
        let cancel = CancellationToken::new();

        let server = hn_server(&[(1, "First")]).await;
        let client = HnClient::with_base_url(server.uri());
        poll_stories(&client, &db, &feed, &cancel, false)
            .await
            .unwrap();
        db.prune_messages_before(i64::MAX).unwrap();

        let server = hn_server(&[(2, "Second")]).await;
        let client = HnClient::with_base_url(server.uri());
        poll_stories(&client, &db, &feed, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("hn", "hackernews_hn_2").unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_item(id: u64, title: &str, score: u32) -> HnItem {
        HnItem {
            id,
            title: Some(title.to_string()),
            url: Some("https://example.com".to_string()),
            score: Some(score),
            by: Some("author".to_string()),
            time: Some(1_700_000_000),
            item_type: Some("story".to_string()),
            descendants: Some(10),
        }
    }

    #[test]
    fn matches_keyword_case_insensitive() {
        let item = make_item(1, "Rust is Amazing", 200);
        let keywords = vec!["rust".to_string()];
        assert_eq!(matches_filters(&item, &keywords, 0), Filter::Keep);
    }

    #[test]
    fn rejects_below_min_score() {
        let item = make_item(1, "Rust is Amazing", 50);
        let keywords = vec!["rust".to_string()];
        assert_ne!(matches_filters(&item, &keywords, 100), Filter::Keep);
    }

    #[test]
    fn rejects_non_matching_keyword() {
        let item = make_item(1, "Python is Great", 200);
        let keywords = vec!["rust".to_string()];
        assert_ne!(matches_filters(&item, &keywords, 0), Filter::Keep);
    }

    #[test]
    fn empty_keywords_matches_all_stories() {
        let item = make_item(1, "Anything Goes", 200);
        assert_eq!(matches_filters(&item, &[], 0), Filter::Keep);
    }

    #[test]
    fn rejects_non_story_type() {
        let mut item = make_item(1, "Rust job", 200);
        item.item_type = Some("job".to_string());
        let keywords = vec!["rust".to_string()];
        assert_ne!(matches_filters(&item, &keywords, 0), Filter::Keep);
    }

    #[test]
    fn deserialize_realistic_story_json() {
        let json = r#"{
            "id": 8863,
            "title": "My YC app: Dropbox - Throw away your USB drive",
            "url": "http://www.getdropbox.com/u/2/screencast.html",
            "score": 111,
            "by": "dhouston",
            "time": 1175714200,
            "type": "story",
            "descendants": 71
        }"#;
        let item: HnItem = serde_json::from_str(json).unwrap();
        assert_eq!(item.id, 8863);
        assert_eq!(item.item_type.as_deref(), Some("story"));
        assert_eq!(item.score, Some(111));
        // Above min_score and matching keyword -> included.
        let keywords = vec!["dropbox".to_string()];
        assert_eq!(matches_filters(&item, &keywords, 100), Filter::Keep);
        // Below threshold -> skipped.
        assert_ne!(matches_filters(&item, &keywords, 200), Filter::Keep);
        // Non-matching keyword -> skipped.
        assert_ne!(
            matches_filters(&item, &["nonsense".to_string()], 0),
            Filter::Keep
        );
        // Message build round-trips the fields.
        let msg = build_message(&item, "hn", "hn-post-1");
        assert!(msg.body.as_ref().unwrap().contains("111 points"));
        assert!(msg.body.as_ref().unwrap().contains("71 comments"));
    }

    #[test]
    fn deserialize_job_type_is_skipped() {
        let json = r#"{
            "id": 192327,
            "title": "Justin.tv is looking for a Lead Flash Engineer!",
            "score": 6,
            "by": "justin",
            "time": 1210981217,
            "type": "job"
        }"#;
        let item: HnItem = serde_json::from_str(json).unwrap();
        assert_eq!(item.item_type.as_deref(), Some("job"));
        // Jobs are never matched regardless of keywords/score.
        assert_ne!(matches_filters(&item, &[], 0), Filter::Keep);
    }

    #[test]
    fn deserialize_missing_score_defaults_to_zero() {
        let json = r#"{
            "id": 100,
            "title": "Scoreless Story",
            "type": "story",
            "by": "nobody",
            "time": 1700000000
        }"#;
        let item: HnItem = serde_json::from_str(json).unwrap();
        assert_eq!(item.score, None);
        // Missing score treated as 0 -> passes only with min_score 0.
        assert_eq!(matches_filters(&item, &[], 0), Filter::Keep);
        assert_ne!(matches_filters(&item, &[], 1), Filter::Keep);
        // build_message tolerates missing score/descendants.
        let msg = build_message(&item, "hn", "hn-post-1");
        assert!(msg.body.as_ref().unwrap().contains("0 points"));
    }

    #[test]
    fn deserialize_null_fields_tolerated() {
        let json = r#"{
            "id": 200,
            "title": null,
            "url": null,
            "score": null,
            "by": null,
            "time": null,
            "type": "story",
            "descendants": null
        }"#;
        let item: HnItem = serde_json::from_str(json).unwrap();
        assert!(item.title.is_none());
        assert!(item.url.is_none());
        assert!(item.score.is_none());
        // No title, empty keywords -> story still matches at score 0.
        assert_eq!(matches_filters(&item, &[], 0), Filter::Keep);
        // With a keyword and empty title -> no match.
        assert_ne!(
            matches_filters(&item, &["rust".to_string()], 0),
            Filter::Keep
        );
        // build_message falls back to placeholders and HN url (no external url).
        let msg = build_message(&item, "hn", "hn-post-1");
        let body = msg.body.as_ref().unwrap();
        assert!(body.contains("(untitled)"));
        assert!(body.contains("https://news.ycombinator.com/item?id=200"));
        assert_eq!(msg.sender, "unknown");
    }

    #[test]
    fn deserialize_malformed_json_returns_err_no_panic() {
        // Missing required `id` field.
        let bad = r#"{ "title": "No id here", "type": "story" }"#;
        assert!(serde_json::from_str::<HnItem>(bad).is_err());
        // Wrong type for `id`.
        let bad2 = r#"{ "id": "not-a-number", "type": "story" }"#;
        assert!(serde_json::from_str::<HnItem>(bad2).is_err());
        // Truncated JSON.
        let bad3 = r#"{ "id": 1, "title": "#;
        assert!(serde_json::from_str::<HnItem>(bad3).is_err());
    }

    #[test]
    fn build_message_includes_all_fields() {
        let item = make_item(42, "Show HN: Cool Tool", 350);
        let msg = build_message(&item, "hn", "hn-post-1");
        assert_eq!(msg.id, "hn-42");
        assert_eq!(msg.sender, "author");
        assert!(msg.body.as_ref().unwrap().contains("Show HN: Cool Tool"));
        assert!(msg.body.as_ref().unwrap().contains("350 points"));
        assert!(msg.body.as_ref().unwrap().contains("https://example.com"));
        let meta = msg.metadata.unwrap();
        assert_eq!(meta["hn_id"], 42);
        assert_eq!(meta["score"], 350);
    }
}
