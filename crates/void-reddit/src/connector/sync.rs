use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::avatars::{Round, Usage};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::poll::{run_polling, PollContext, PollHealth, PollOutcome, PollSpec};
use void_core::progress::BackfillProgress;

/// sync_state key: time of the last complete poll (absent until the first).
const LAST_SYNC_KEY: &str = "reddit_last_sync";

use crate::api::{sanitize_subreddit, RedditClient, RedditComment, RedditPost};

const REDDIT_BASE: &str = "https://www.reddit.com";
const POSTS_PER_SUBREDDIT: u32 = 100;
const COMMENT_FETCH_DELAY: Duration = Duration::from_millis(1100);

/// What one Reddit connection follows.
pub(super) struct Subscriptions<'a> {
    pub connection_id: &'a str,
    pub subreddits: &'a [String],
    pub keywords: &'a [String],
    pub min_score: u32,
    /// Comments are synced only with a user token (commenting enabled).
    pub comment_sync_enabled: bool,
}

/// Poll Reddit every `poll_interval_secs` on the shared loop
/// (`void_core::poll`).
pub(super) async fn run_sync(
    db: &Arc<Database>,
    client: &RedditClient,
    subs: &Subscriptions<'_>,
    poll_interval_secs: u64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let connection_id = subs.connection_id;
    let spec = PollSpec::new(
        format!("reddit:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        if ctx.catching_up {
            info!(connection_id, "Reddit sync catching up");
        } else {
            info!(connection_id, "polling Reddit");
        }
        poll_subreddits(client, db, subs, &ctx.cancel, ctx.catching_up).await?;
        let avatars = refresh_avatars(client, db, connection_id, COMMENT_FETCH_DELAY);
        if let Some(Err(e)) = ctx.cancel.run_until_cancelled(avatars).await {
            warn!(connection_id, error = %e, "could not fetch Reddit avatars");
        }
        Ok(PollOutcome::Continue)
    })
    .await
}

/// Requests for avatars per poll: one per author, within Reddit's rate limit.
const MAX_AVATAR_REQUESTS: usize = 30;

/// Give the authors of the stored posts and comments their avatar.
async fn refresh_avatars(
    client: &RedditClient,
    db: &Database,
    connection_id: &str,
    spacing: Duration,
) -> anyhow::Result<usize> {
    let usages = db
        .list_senders(connection_id)?
        .into_iter()
        // "[deleted]" is nobody.
        .filter(|name| !name.starts_with('['))
        .map(|name| Usage {
            key: name.clone(),
            ask: name.clone(),
            senders: vec![name],
            conversations: Vec::new(),
        })
        .collect();
    let round = Round {
        now: chrono::Utc::now().timestamp(),
        max_requests: MAX_AVATAR_REQUESTS,
        spacing,
    };
    let fetch = |name: String| async move { client.user_icon(&name).await };
    void_core::avatars::run_round(db, connection_id, usages, round, fetch).await
}

fn ensure_subreddit_conversation(
    db: &Arc<Database>,
    connection_id: &str,
    subreddit: &str,
) -> anyhow::Result<()> {
    let sub = sanitize_subreddit(subreddit);
    let conv_external_id = format!("reddit_{connection_id}_{sub}");
    let conv = Conversation {
        id: format!("{connection_id}-{sub}"),
        connection_id: connection_id.to_string(),
        connector: "reddit".to_string(),
        external_id: conv_external_id,
        name: Some(format!("r/{sub}")),
        kind: ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&conv)?;
    Ok(())
}

/// One Reddit poll: store the matching hot posts (and comments) of every subreddit.
///
/// The first poll of a connection stores what is already there (history,
/// not news): it runs inside `without_hooks` so no `new_message` hook fires
/// for it (CORE-04).
pub(super) async fn poll_subreddits(
    client: &RedditClient,
    db: &Arc<Database>,
    subs: &Subscriptions<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<()> {
    let first_run = db
        .get_sync_state(subs.connection_id, LAST_SYNC_KEY)?
        .is_none();
    let poll = poll_subreddits_stored(client, db, subs, cancel, show_progress);
    if first_run {
        void_core::hooks::without_hooks(poll).await
    } else {
        poll.await
    }
}

async fn poll_subreddits_stored(
    client: &RedditClient,
    db: &Arc<Database>,
    subs: &Subscriptions<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<()> {
    let Subscriptions {
        connection_id,
        subreddits,
        keywords,
        min_score,
        comment_sync_enabled,
    } = *subs;
    if subreddits.is_empty() {
        warn!(connection_id, "no subreddits configured, skipping poll");
        return Ok(());
    }

    let mut progress = show_progress.then(|| {
        BackfillProgress::new(&format!("reddit:{connection_id}"), "posts")
            .with_secondary("ingested")
    });

    let (mut fetched, mut failed) = (0usize, 0usize);
    let mut hot: HashSet<String> = HashSet::new();
    let mut last_error: Option<anyhow::Error> = None;
    for subreddit in subreddits {
        if cancel.is_cancelled() {
            break;
        }

        let sub = sanitize_subreddit(subreddit);
        let conv_id = format!("{connection_id}-{sub}");

        fetched += 1;
        let posts = match client.subreddit_hot(&sub, POSTS_PER_SUBREDDIT).await {
            Ok(posts) => posts,
            Err(e) => {
                warn!(subreddit = %sub, error = %e, "failed to fetch subreddit posts");
                last_error = Some(e);
                failed += 1;
                continue;
            }
        };

        let seen_key = format!("{SEEN_KEY_PREFIX}{sub}");
        let previously_seen = load_ids(db, connection_id, &seen_key)?;
        let mut seen = HashSet::new();
        for post in posts {
            if cancel.is_cancelled() {
                break;
            }

            if let Some(ref mut p) = progress {
                p.inc(1);
            }

            let external_id = format!("reddit_{connection_id}_{}", post.id);
            // Stored by an earlier poll, even if retention deleted the row
            // since: a long-lived "hot" post must not come back as new daily.
            let already_exists = previously_seen.contains(&post.id)
                || db.message_exists(connection_id, &external_id)?;

            if !already_exists {
                if !matches_filters(&post, keywords, min_score) {
                    continue;
                }

                let msg = build_message(&post, connection_id, &conv_id, &sub);
                // Re-asserted before every insert: the daily retention prune
                // deletes a conversation left empty.
                ensure_subreddit_conversation(db, connection_id, &sub)?;
                db.upsert_message(&msg)?;

                let when_str = chrono::DateTime::from_timestamp(msg.timestamp, 0)
                    .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_default();
                let title = post.title.as_deref().unwrap_or("(untitled)");
                let author = post.author.as_deref().unwrap_or("unknown");
                eprintln!("[reddit:{connection_id}] {when_str} (new) r/{sub} — {author}: {title}");

                if let Some(ref mut p) = progress {
                    p.inc_secondary(1);
                }
            }

            seen.insert(post.id.clone());

            if comment_sync_enabled
                && (already_exists || matches_filters(&post, keywords, min_score))
            {
                match sync_post_comments(client, db, connection_id, &post, &sub).await {
                    Ok(false) => {}
                    Ok(true) => tokio::time::sleep(COMMENT_FETCH_DELAY).await,
                    Err(e) => {
                        warn!(post_id = %post.id, error = %e, "failed to sync Reddit post comments");
                        tokio::time::sleep(COMMENT_FETCH_DELAY).await;
                    }
                }
            }
        }
        if !cancel.is_cancelled() {
            save_ids(db, connection_id, &seen_key, &seen)?;
        }
        hot.extend(seen);
    }

    if let Some(p) = progress {
        p.finish();
    }

    // One failing subreddit is skipped; all of them failing is a failed poll.
    if let Some(e) = last_error {
        if failed == fetched {
            return Err(e.context("every subreddit fetch failed"));
        }
    }

    if !cancel.is_cancelled() {
        if failed == 0 {
            forget_old_threads(db, connection_id, &hot)?;
        }
        db.set_sync_state(
            connection_id,
            LAST_SYNC_KEY,
            &chrono::Utc::now().timestamp().to_string(),
        )?;
    }

    Ok(())
}

/// Drop the state of the threads that left the hot listings and whose messages
/// retention has deleted.
fn forget_old_threads(
    db: &Database,
    connection_id: &str,
    hot: &HashSet<String>,
) -> anyhow::Result<usize> {
    let stored: HashSet<String> = db
        .list_conversations(Some(connection_id), Some("reddit"), i64::MAX, true)?
        .into_iter()
        .map(|c| c.id)
        .collect();
    Ok(db.retain_sync_state(connection_id, |key| {
        key.strip_prefix(THREAD_KEY_PREFIX).is_none_or(|id| {
            hot.contains(id) || stored.contains(&format!("{connection_id}-post-{id}"))
        })
    })?)
}

/// Per-thread state: the comment count when the thread was last read, and
/// the comment ids already stored.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct ThreadState {
    num_comments: Option<u32>,
    seen: HashSet<String>,
}

impl ThreadState {
    fn load(db: &Database, connection_id: &str, key: &str) -> anyhow::Result<Option<Self>> {
        Ok(db.get_sync_state(connection_id, key)?.map(|raw| {
            serde_json::from_str::<ThreadState>(&raw)
                // Written before the comment count was kept: ids only.
                .or_else(|_| {
                    serde_json::from_str::<HashSet<String>>(&raw).map(|seen| ThreadState {
                        num_comments: None,
                        seen,
                    })
                })
                .unwrap_or_default()
        }))
    }
}

/// Sync the comments of one post. Returns whether the comment tree was
/// downloaded: an unchanged `num_comments` (from the listing) skips the
/// request, the database writes and the pacing sleep.
async fn sync_post_comments(
    client: &RedditClient,
    db: &Arc<Database>,
    connection_id: &str,
    post: &RedditPost,
    subreddit: &str,
) -> anyhow::Result<bool> {
    let thread_key = format!("{THREAD_KEY_PREFIX}{}", post.id);
    let state = ThreadState::load(db, connection_id, &thread_key)?;
    if let (Some(state), Some(count)) = (&state, post.num_comments) {
        if state.num_comments == Some(count) {
            return Ok(false);
        }
    }

    let (thread_conv, post_body_msg) =
        build_post_thread_conversation(post, connection_id, subreddit);
    db.upsert_conversation(&thread_conv)?;
    // The post body is stored once per thread: after retention deleted it,
    // it must not come back as a new message. It repeats the post message of
    // the subreddit, which already fired the hooks: stored quietly.
    if state.is_none() {
        void_core::hooks::without_hooks_sync(|| db.upsert_message(&post_body_msg))?;
    }
    let previously_seen = state.map(|s| s.seen).unwrap_or_default();

    let (_, comments) = client.get_post_comments(&post.id, "new", 200, 3).await?;

    let mut seen = HashSet::new();
    for comment in comments {
        seen.insert(comment.id.clone());
        let external_id = format!("reddit_{connection_id}_comment_{}", comment.id);
        if previously_seen.contains(&comment.id)
            || db.message_exists(connection_id, &external_id)?
        {
            continue;
        }
        let msg = build_comment_message(
            &comment,
            connection_id,
            &thread_conv.id,
            subreddit,
            &post.id,
        );
        db.upsert_message(&msg)?;
    }
    let state = ThreadState {
        num_comments: post.num_comments,
        seen,
    };
    db.set_sync_state(connection_id, &thread_key, &serde_json::to_string(&state)?)?;

    Ok(true)
}

/// sync_state key prefix: post ids of a subreddit stored by the last poll.
const SEEN_KEY_PREFIX: &str = "reddit_seen_";
/// sync_state key prefix: comment ids of a post thread already stored.
const THREAD_KEY_PREFIX: &str = "reddit_thread_";

fn load_ids(db: &Database, connection_id: &str, key: &str) -> anyhow::Result<HashSet<String>> {
    Ok(db
        .get_sync_state(connection_id, key)?
        .map(|raw| serde_json::from_str(&raw).unwrap_or_default())
        .unwrap_or_default())
}

fn save_ids(
    db: &Database,
    connection_id: &str,
    key: &str,
    ids: &HashSet<String>,
) -> anyhow::Result<()> {
    let mut ids: Vec<&String> = ids.iter().collect();
    ids.sort();
    db.set_sync_state(connection_id, key, &serde_json::to_string(&ids)?)?;
    Ok(())
}

pub(crate) fn build_post_thread_conversation(
    post: &RedditPost,
    connection_id: &str,
    subreddit: &str,
) -> (Conversation, Message) {
    let post_id = &post.id;
    let conv_id = format!("{connection_id}-post-{post_id}");
    let conv_external_id = format!("reddit_{connection_id}_post_{post_id}");
    let title = post.title.as_deref().unwrap_or("(untitled)");
    let permalink = post.permalink.as_deref().unwrap_or("");
    let reddit_url = if permalink.starts_with("http") {
        permalink.to_string()
    } else {
        format!("{REDDIT_BASE}{permalink}")
    };

    let conv = Conversation {
        id: conv_id.clone(),
        connection_id: connection_id.to_string(),
        connector: "reddit".to_string(),
        external_id: conv_external_id.clone(),
        name: Some(title.to_string()),
        kind: ConversationKind::Thread,
        last_message_at: post.created_utc.map(|ts| ts as i64),
        unread_count: None,
        is_muted: false,
        metadata: Some(serde_json::json!({
            "reddit_id": post_id,
            "subreddit": subreddit,
            "permalink": reddit_url,
        })),
    };

    let post_body_msg = build_post_body_message(post, connection_id, &conv_id, subreddit);
    (conv, post_body_msg)
}

pub(crate) fn build_post_body_message(
    post: &RedditPost,
    connection_id: &str,
    conv_id: &str,
    subreddit: &str,
) -> Message {
    let post_id = &post.id;
    let title = post.title.as_deref().unwrap_or("(untitled)");
    let author = post.author.as_deref().unwrap_or("[deleted]");
    let selftext = post.selftext.as_deref().unwrap_or("").trim();
    let permalink = post.permalink.as_deref().unwrap_or("");
    let reddit_url = if permalink.starts_with("http") {
        permalink.to_string()
    } else {
        format!("{REDDIT_BASE}{permalink}")
    };

    let body = if selftext.is_empty() {
        format!("{title}\n{reddit_url}")
    } else {
        format!("{title}\n\n{selftext}\n\n{reddit_url}")
    };

    let timestamp = post
        .created_utc
        .map(|ts| ts as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    Message {
        sender: author.to_string(),
        sender_name: Some(author.to_string()),
        body: Some(body),
        timestamp,
        metadata: Some(serde_json::json!({
            "reddit_id": post_id,
            "subreddit": subreddit,
            "permalink": reddit_url,
            "source": "reddit_post_body",
        })),
        ..Message::new(
            "reddit",
            connection_id,
            conv_id,
            conv_id,
            format!("reddit_{connection_id}_postbody_{post_id}"),
        )
    }
}

pub(crate) fn build_comment_message(
    comment: &RedditComment,
    connection_id: &str,
    conv_id: &str,
    subreddit: &str,
    post_id: &str,
) -> Message {
    let author = comment.author.as_deref().unwrap_or("[deleted]");
    let body = comment.body.as_deref().unwrap_or("[removed]").to_string();
    let score = comment.score.unwrap_or(0).max(0) as u32;
    let timestamp = comment
        .created_utc
        .map(|ts| ts as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    Message {
        sender: author.to_string(),
        sender_name: Some(author.to_string()),
        body: Some(body),
        timestamp,
        metadata: Some(serde_json::json!({
            "reddit_id": comment.id,
            "post_id": post_id,
            "subreddit": subreddit,
            "parent_id": comment.parent_id,
            "score": score,
            "depth": comment.depth,
            "source": "reddit_comment",
        })),
        ..Message::new(
            "reddit",
            connection_id,
            conv_id,
            format!("{connection_id}-comment-{}", comment.id),
            format!("reddit_{connection_id}_comment_{}", comment.id),
        )
    }
}

pub(crate) fn matches_filters(post: &RedditPost, keywords: &[String], min_score: u32) -> bool {
    let score = post.score.unwrap_or(0).max(0) as u32;
    if score < min_score {
        return false;
    }

    if keywords.is_empty() {
        return true;
    }

    let title = post.title.as_deref().unwrap_or("").to_lowercase();
    keywords.iter().any(|kw| title.contains(kw.as_str()))
}

pub(crate) fn build_message(
    post: &RedditPost,
    connection_id: &str,
    conv_id: &str,
    subreddit: &str,
) -> Message {
    let post_id = &post.id;
    let title = post.title.as_deref().unwrap_or("(untitled)");
    let author = post.author.as_deref().unwrap_or("[deleted]");
    let score = post.score.unwrap_or(0).max(0) as u32;
    let url = post.url.as_deref().unwrap_or("").to_string();
    let permalink = post.permalink.as_deref().unwrap_or("");
    let reddit_url = if permalink.starts_with("http") {
        permalink.to_string()
    } else {
        format!("{REDDIT_BASE}{permalink}")
    };
    let comments = post.num_comments.unwrap_or(0);
    let upvote_ratio = post.upvote_ratio.unwrap_or(0.0);

    let body = if url.is_empty() || url == reddit_url {
        format!("{title}\n{reddit_url}\n{score} upvotes | {comments} comments")
    } else {
        format!("{title}\n{url}\n{reddit_url}\n{score} upvotes | {comments} comments")
    };

    let metadata = serde_json::json!({
        "reddit_id": post_id,
        "subreddit": subreddit,
        "score": score,
        "url": url,
        "reddit_url": reddit_url,
        "num_comments": comments,
        "upvote_ratio": upvote_ratio,
    });

    let timestamp = post
        .created_utc
        .map(|ts| ts as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    Message {
        sender: author.to_string(),
        sender_name: Some(author.to_string()),
        body: Some(body),
        timestamp,
        metadata: Some(metadata),
        ..Message::new(
            "reddit",
            connection_id,
            conv_id,
            format!("{connection_id}-{post_id}"),
            format!("reddit_{connection_id}_{post_id}"),
        )
    }
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(super) fn post_json(id: &str, title: &str, created: i64) -> serde_json::Value {
        serde_json::json!({"kind": "t3", "data": {
            "id": id, "title": title, "author": "alice", "score": 50,
            "permalink": format!("/r/rust/comments/{id}/x/"), "num_comments": 0,
            "created_utc": created as f64, "subreddit": "rust"
        }})
    }

    pub(super) async fn reddit_server(posts: Vec<serde_json::Value>) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok", "expires_in": 3600
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/r/rust/hot"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "children": posts }
            })))
            .mount(&server)
            .await;
        server
    }

    pub(super) fn client(server: &MockServer) -> RedditClient {
        RedditClient::with_bases("id", "secret", None, &server.uri(), &server.uri())
    }

    pub(super) fn subs(subreddits: &[String]) -> Subscriptions<'_> {
        Subscriptions {
            connection_id: "rd",
            subreddits,
            keywords: &[],
            min_score: 0,
            comment_sync_enabled: false,
        }
    }

    #[test]
    fn threads_are_forgotten_once_neither_hot_nor_stored() {
        let db = Database::open_in_memory().unwrap();
        let stored = Conversation {
            id: "rd-post-kept".into(),
            connection_id: "rd".into(),
            connector: "reddit".into(),
            external_id: "reddit_rd_post_kept".into(),
            name: None,
            kind: ConversationKind::Thread,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&stored).unwrap();
        for key in [
            "reddit_thread_kept",
            "reddit_thread_hot",
            "reddit_thread_gone",
            "reddit_seen_rust",
        ] {
            db.set_sync_state("rd", key, "{}").unwrap();
        }
        let hot = HashSet::from(["hot".to_string()]);
        assert_eq!(forget_old_threads(&db, "rd", &hot).unwrap(), 1);
        assert!(db
            .get_sync_state("rd", "reddit_thread_gone")
            .unwrap()
            .is_none());
        assert!(db
            .get_sync_state("rd", "reddit_seen_rust")
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn authors_get_their_avatar_once_asked() {
        let server = reddit_server(vec![]).await;
        Mock::given(method("GET"))
            .and(path("/user/alice/about"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "icon_img": "https://styles.redditmedia.com/a.png?w=1&amp;s=2" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        let db = Arc::new(db);
        ensure_subreddit_conversation(&db, "rd", "rust").unwrap();
        for (id, author) in [("a", "alice"), ("b", "gone"), ("c", "[deleted]")] {
            db.upsert_message(&Message {
                sender: author.into(),
                ..Message::new("reddit", "rd", "rd-rust", id, id)
            })
            .unwrap();
        }
        let client = client(&server);
        for expected in [2, 0] {
            let asked = refresh_avatars(&client, &db, "rd", Duration::ZERO).await;
            assert_eq!(asked.unwrap(), expected);
        }
        let avatar = |id: &str| db.get_message(id).unwrap().unwrap().sender_avatar_url;
        let url = "https://styles.redditmedia.com/a.png?w=1&s=2";
        assert_eq!(avatar("a").as_deref(), Some(url));
        assert_eq!((avatar("b"), avatar("c")), (None, None));
    }

    /// CORE-04: the first poll stores the current hot posts without firing
    /// hooks; a post that appears later fires one.
    #[tokio::test]
    async fn the_first_poll_is_stored_without_hooks() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let subreddits = vec!["rust".to_string()];
        let cancel = CancellationToken::new();
        let now = chrono::Utc::now().timestamp();

        let server = reddit_server(vec![post_json("p1", "Old", now)]).await;
        poll_subreddits(&client(&server), &db, &subs(&subreddits), &cancel, false)
            .await
            .unwrap();
        assert!(runs.settled_runs().await.is_empty());

        let server = reddit_server(vec![
            post_json("p1", "Old", now),
            post_json("p2", "New", now),
        ])
        .await;
        poll_subreddits(&client(&server), &db, &subs(&subreddits), &cancel, false)
            .await
            .unwrap();
        assert_eq!(runs.settled_runs().await, vec!["rd-p2".to_string()]);
    }

    /// POLL-02: a hot post older than the retention window, and its
    /// comments, are not inserted (and notified) again after the prune.
    #[tokio::test]
    async fn a_pruned_hot_post_and_its_comments_are_not_inserted_again() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let subreddits = vec!["rust".to_string()];
        let cancel = CancellationToken::new();
        let old = chrono::Utc::now().timestamp() - 40 * 86_400;
        let server = reddit_server(vec![post_json("p1", "Pinned", old)]).await;
        Mock::given(method("GET"))
            .and(path("/comments/p1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"data": {"children": [post_json("p1", "Pinned", old)]}},
                {"data": {"children": [{"kind": "t1", "data": {
                    "id": "c1", "author": "bob", "body": "hi", "created_utc": old as f64
                }}]}}
            ])))
            .mount(&server)
            .await;
        let mut with_comments = subs(&subreddits);
        with_comments.comment_sync_enabled = true;

        poll_subreddits(&client(&server), &db, &with_comments, &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("rd", "reddit_rd_p1").unwrap());
        assert!(db.message_exists("rd", "reddit_rd_comment_c1").unwrap());
        assert!(db.message_exists("rd", "reddit_rd_postbody_p1").unwrap());

        db.prune_messages_before(i64::MAX).unwrap();
        poll_subreddits(&client(&server), &db, &with_comments, &cancel, false)
            .await
            .unwrap();
        assert!(!db.message_exists("rd", "reddit_rd_p1").unwrap());
        assert!(!db.message_exists("rd", "reddit_rd_comment_c1").unwrap());
        assert!(!db.message_exists("rd", "reddit_rd_postbody_p1").unwrap());
    }

    /// POLL-15: the comment tree of a post whose comment count did not
    /// change is not downloaded again, and its post-body row fires no hook.
    #[tokio::test]
    async fn comments_of_an_unchanged_post_are_not_fetched_again() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.set_sync_state("rd", LAST_SYNC_KEY, "1").unwrap();
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let subreddits = vec!["rust".to_string()];
        let now = chrono::Utc::now().timestamp();
        let server = reddit_server(vec![post_json("p1", "Post", now)]).await;
        Mock::given(method("GET"))
            .and(path("/comments/p1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"data": {"children": [post_json("p1", "Post", now)]}},
                {"data": {"children": []}}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let mut with_comments = subs(&subreddits);
        with_comments.comment_sync_enabled = true;
        let cancel = CancellationToken::new();

        for _ in 0..2 {
            poll_subreddits(&client(&server), &db, &with_comments, &cancel, false)
                .await
                .unwrap();
        }
        assert_eq!(
            runs.settled_runs().await,
            vec!["rd-p1".to_string()],
            "the post fires once, its post-body copy does not"
        );
    }

    /// POLL-01: the retention prune deletes the empty subreddit conversation;
    /// the next post must still be stored.
    #[tokio::test]
    async fn a_post_after_the_retention_prune_is_still_stored() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let subreddits = vec!["rust".to_string()];
        let cancel = CancellationToken::new();
        let now = chrono::Utc::now().timestamp();

        let server = reddit_server(vec![post_json("p1", "First", now)]).await;
        poll_subreddits(&client(&server), &db, &subs(&subreddits), &cancel, false)
            .await
            .unwrap();
        db.prune_messages_before(i64::MAX).unwrap();

        let server = reddit_server(vec![post_json("p2", "Second", now)]).await;
        poll_subreddits(&client(&server), &db, &subs(&subreddits), &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("rd", "reddit_rd_p2").unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_post(id: &str, title: &str, score: i32) -> RedditPost {
        RedditPost {
            id: id.to_string(),
            title: Some(title.to_string()),
            author: Some("author".to_string()),
            score: Some(score),
            url: Some("https://example.com".to_string()),
            permalink: Some("/r/rust/comments/abc/hello/".to_string()),
            num_comments: Some(10),
            upvote_ratio: Some(0.95),
            created_utc: Some(1_700_000_000.0),
            subreddit: Some("rust".to_string()),
            selftext: Some("post body".to_string()),
        }
    }

    #[test]
    fn matches_keyword_case_insensitive() {
        let post = make_post("1", "Rust is Amazing", 200);
        let keywords = vec!["rust".to_string()];
        assert!(matches_filters(&post, &keywords, 0));
    }

    #[test]
    fn rejects_below_min_score() {
        let post = make_post("1", "Rust is Amazing", 50);
        let keywords = vec!["rust".to_string()];
        assert!(!matches_filters(&post, &keywords, 100));
    }

    #[test]
    fn rejects_non_matching_keyword() {
        let post = make_post("1", "Python is Great", 200);
        let keywords = vec!["rust".to_string()];
        assert!(!matches_filters(&post, &keywords, 0));
    }

    #[test]
    fn empty_keywords_matches_all_posts_above_threshold() {
        let post = make_post("1", "Anything Goes", 200);
        assert!(matches_filters(&post, &[], 0));
    }

    #[test]
    fn missing_score_defaults_to_zero() {
        let mut post = make_post("1", "No score", 0);
        post.score = None;
        assert!(matches_filters(&post, &[], 0));
        assert!(!matches_filters(&post, &[], 1));
    }

    #[test]
    fn build_message_includes_all_fields() {
        let post = make_post("abc123", "Cool Rust Tool", 350);
        let msg = build_message(&post, "reddit", "reddit-rust", "rust");
        assert_eq!(msg.id, "reddit-abc123");
        assert_eq!(msg.conversation_id, "reddit-rust");
        assert_eq!(msg.external_id, "reddit_reddit_abc123");
        assert_eq!(msg.sender, "author");
        assert!(msg.body.as_ref().unwrap().contains("Cool Rust Tool"));
        assert!(msg.body.as_ref().unwrap().contains("350 upvotes"));
        assert!(msg.body.as_ref().unwrap().contains("https://example.com"));
        let meta = msg.metadata.unwrap();
        assert_eq!(meta["reddit_id"], "abc123");
        assert_eq!(meta["subreddit"], "rust");
        assert_eq!(meta["score"], 350);
        assert_eq!(meta["num_comments"], 10);
    }

    #[test]
    fn build_post_thread_conversation_creates_thread_with_metadata() {
        let post = make_post("abc123", "Thread title", 100);
        let (conv, msg) = build_post_thread_conversation(&post, "reddit", "rust");
        assert_eq!(conv.id, "reddit-post-abc123");
        assert_eq!(conv.external_id, "reddit_reddit_post_abc123");
        assert_eq!(conv.kind, ConversationKind::Thread);
        assert_eq!(conv.metadata.as_ref().unwrap()["subreddit"], "rust");
        assert!(conv.metadata.as_ref().unwrap()["permalink"]
            .as_str()
            .unwrap()
            .contains("reddit.com"));
        assert_eq!(msg.external_id, "reddit_reddit_postbody_abc123");
        assert!(msg.body.as_ref().unwrap().contains("Thread title"));
        assert!(msg.body.as_ref().unwrap().contains("post body"));
    }

    #[test]
    fn build_comment_message_sets_parent_metadata() {
        let comment = RedditComment {
            id: "c1".to_string(),
            author: Some("user1".to_string()),
            body: Some("nice".to_string()),
            score: Some(5),
            parent_id: Some("t3_abc123".to_string()),
            link_id: Some("t3_abc123".to_string()),
            created_utc: Some(1_700_000_001.0),
            depth: Some(0),
            replies: crate::api::RedditReplies::Empty,
        };
        let msg = build_comment_message(&comment, "reddit", "reddit-post-abc123", "rust", "abc123");
        assert_eq!(msg.external_id, "reddit_reddit_comment_c1");
        assert_eq!(msg.sender, "user1");
        assert_eq!(msg.body.as_deref(), Some("nice"));
        let meta = msg.metadata.unwrap();
        assert_eq!(meta["parent_id"], "t3_abc123");
        assert_eq!(meta["post_id"], "abc123");
    }

    #[test]
    fn sanitize_subreddit_for_conversation_ids() {
        assert_eq!(sanitize_subreddit("r/Rust"), "rust");
        assert_eq!(sanitize_subreddit("start-ups!"), "startups");
    }
}
