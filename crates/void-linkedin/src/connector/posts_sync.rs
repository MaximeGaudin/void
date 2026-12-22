//! Sync comments on the connected account's LinkedIn posts (Unipile Posts API).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};

use crate::api::{AccountOwnerProfile, UnipileClient, UnipileComment, UnipilePost};

use super::extract;
use super::profiles::ProfileCache;
use super::sync::backfill_cutoff_iso;

/// sync_state key prefix: ids of the comments of one post already stored.
/// Kept after retention deletes the rows, so a comment older than
/// `retention_days` (possible when `linkedin_backfill_days` is larger) is
/// not re-inserted and re-notified on every poll.
const POST_COMMENTS_KEY_PREFIX: &str = "linkedin_post_comments_";

/// What is stored per post: the comment ids already ingested and, for each
/// comment, the reply count when its replies were last walked.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct PostState {
    ids: HashSet<String>,
    #[serde(default)]
    replies: HashMap<String, i64>,
}

/// Comment ids recorded for one post, and the ones met during this walk.
struct CommentIds {
    previous: HashSet<String>,
    current: HashSet<String>,
    previous_replies: HashMap<String, i64>,
    replies: HashMap<String, i64>,
}

impl CommentIds {
    fn load(db: &Database, connection_id: &str, post_id: &str) -> anyhow::Result<Self> {
        let state = db
            .get_sync_state(
                connection_id,
                &format!("{POST_COMMENTS_KEY_PREFIX}{post_id}"),
            )?
            .map(|raw| {
                serde_json::from_str::<PostState>(&raw)
                    // Written before reply counts were kept: ids only.
                    .or_else(|_| {
                        serde_json::from_str::<HashSet<String>>(&raw).map(|ids| PostState {
                            ids,
                            ..PostState::default()
                        })
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Ok(Self {
            previous: state.ids,
            current: HashSet::new(),
            previous_replies: state.replies,
            replies: HashMap::new(),
        })
    }

    /// Record `id`; `true` when it was already stored by an earlier walk.
    fn known(&mut self, id: &str) -> bool {
        self.current.insert(id.to_string());
        self.previous.contains(id)
    }

    /// Whether the replies of `comment` must be walked: its reply count
    /// changed since the last walk. Walking every reply thread on every poll
    /// was most of the ~50 requests a poll made.
    fn replies_changed(&mut self, comment: &UnipileComment) -> bool {
        let count = comment.reply_counter.unwrap_or(0);
        self.replies.insert(comment.id.clone(), count);
        count > 0 && self.previous_replies.get(&comment.id) != Some(&count)
    }

    /// Persist. An interrupted walk keeps the previous ids too, and forgets
    /// the reply counts it recorded (those threads are walked again).
    fn save(
        mut self,
        db: &Database,
        connection_id: &str,
        post_id: &str,
        complete: bool,
    ) -> anyhow::Result<()> {
        if !complete {
            self.current.extend(self.previous);
            self.replies = self.previous_replies;
        }
        let state = PostState {
            ids: self.current,
            replies: self.replies,
        };
        db.set_sync_state(
            connection_id,
            &format!("{POST_COMMENTS_KEY_PREFIX}{post_id}"),
            &serde_json::to_string(&state)?,
        )?;
        Ok(())
    }
}

const POST_PAGE_LIMIT: u32 = 50;
const COMMENT_PAGE_LIMIT: u32 = 50;

struct PostsSyncCtx<'a> {
    client: &'a UnipileClient,
    account_id: &'a str,
    db: &'a Arc<Database>,
    connection_id: &'a str,
    owner: &'a AccountOwnerProfile,
    cutoff_ts: i64,
    profile_cache: &'a mut ProfileCache,
    cancel: &'a CancellationToken,
}

pub(super) async fn sync_posts_backfill(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    backfill_days: u64,
    profile_cache: &mut ProfileCache,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let cutoff_iso = backfill_cutoff_iso(backfill_days);
    let cutoff_ts = chrono::DateTime::parse_from_rfc3339(&cutoff_iso)
        .map(|dt| dt.timestamp())
        .unwrap_or(0);

    let owner = profile_cache.owner(client, account_id).await?;
    if owner.provider_id.is_empty() {
        warn!(
            connection_id,
            "LinkedIn posts sync skipped: empty provider_id from users/me"
        );
        return Ok(());
    }

    sync_posts_for_user(&mut PostsSyncCtx {
        client,
        account_id,
        db,
        connection_id,
        owner: &owner,
        cutoff_ts,
        profile_cache,
        cancel,
    })
    .await
}

pub(super) async fn sync_posts_incremental(
    client: &UnipileClient,
    account_id: &str,
    db: &Arc<Database>,
    connection_id: &str,
    backfill_days: u64,
    profile_cache: &mut ProfileCache,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let cutoff_iso = backfill_cutoff_iso(backfill_days);
    let cutoff_ts = chrono::DateTime::parse_from_rfc3339(&cutoff_iso)
        .map(|dt| dt.timestamp())
        .unwrap_or(0);

    let owner = match profile_cache.owner(client, account_id).await {
        Ok(o) => o,
        Err(e) => {
            warn!(connection_id, error = %e, "LinkedIn posts incremental: users/me failed");
            return Ok(());
        }
    };
    if owner.provider_id.is_empty() {
        return Ok(());
    }

    sync_posts_for_user(&mut PostsSyncCtx {
        client,
        account_id,
        db,
        connection_id,
        owner: &owner,
        cutoff_ts,
        profile_cache,
        cancel,
    })
    .await
}

async fn sync_posts_for_user(ctx: &mut PostsSyncCtx<'_>) -> anyhow::Result<()> {
    let mut post_cursor: Option<String> = None;
    let mut posts_seen = 0u64;

    loop {
        if ctx.cancel.is_cancelled() {
            break;
        }

        let page = ctx
            .client
            .list_user_posts(
                ctx.account_id,
                &ctx.owner.provider_id,
                post_cursor.as_deref(),
                POST_PAGE_LIMIT,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let mut stop_pagination = false;
        for post in &page.items {
            if ctx.cancel.is_cancelled() {
                break;
            }
            if post.id.is_empty() || post.social_id.is_empty() {
                continue;
            }

            let post_ts = post_timestamp(post);
            if post_ts < ctx.cutoff_ts {
                stop_pagination = true;
                continue;
            }

            if post.comment_counter.unwrap_or(0) <= 0 {
                continue;
            }

            sync_post_comments(ctx, post).await?;
            posts_seen += 1;
        }

        if stop_pagination {
            break;
        }
        post_cursor = page.cursor;
        if post_cursor.is_none() {
            break;
        }
    }

    debug!(
        connection_id = ctx.connection_id,
        posts_with_comments = posts_seen,
        "LinkedIn post comments sync pass done"
    );
    Ok(())
}

async fn sync_post_comments(ctx: &mut PostsSyncCtx<'_>, post: &UnipilePost) -> anyhow::Result<()> {
    let (conv_id, conv_external_id) = post_conversation_ids(ctx.connection_id, post);
    let conv = post_to_conversation(ctx.connection_id, post, &conv_id, &conv_external_id);
    ctx.db.upsert_conversation(&conv)?;
    let mut ids = CommentIds::load(ctx.db, ctx.connection_id, &post.id)?;

    let mut cursor: Option<String> = None;
    loop {
        if ctx.cancel.is_cancelled() {
            break;
        }

        let page = ctx
            .client
            .list_post_comments(
                ctx.account_id,
                &post.social_id,
                cursor.as_deref(),
                None,
                COMMENT_PAGE_LIMIT,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        for comment in &page.items {
            if ctx.cancel.is_cancelled() {
                break;
            }
            if comment.id.is_empty() {
                continue;
            }
            let ts = comment_timestamp(comment);
            if ts < ctx.cutoff_ts {
                continue;
            }
            if !ids.known(&comment.id) {
                ingest_comment(ctx, post, &conv_id, &conv_external_id, comment).await?;
            }

            if ids.replies_changed(comment) {
                sync_comment_replies(ctx, post, &conv_id, &conv_external_id, comment, &mut ids)
                    .await?;
            }
        }

        cursor = page.cursor;
        if cursor.is_none() {
            break;
        }
    }

    ids.save(
        ctx.db,
        ctx.connection_id,
        &post.id,
        !ctx.cancel.is_cancelled(),
    )?;
    Ok(())
}

async fn sync_comment_replies(
    ctx: &mut PostsSyncCtx<'_>,
    post: &UnipilePost,
    conv_id: &str,
    conv_external_id: &str,
    parent: &UnipileComment,
    ids: &mut CommentIds,
) -> anyhow::Result<()> {
    let mut cursor: Option<String> = None;
    loop {
        if ctx.cancel.is_cancelled() {
            break;
        }

        let page = ctx
            .client
            .list_post_comments(
                ctx.account_id,
                &post.social_id,
                cursor.as_deref(),
                Some(&parent.id),
                COMMENT_PAGE_LIMIT,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        for comment in &page.items {
            if comment.id.is_empty() {
                continue;
            }
            let ts = comment_timestamp(comment);
            if ts < ctx.cutoff_ts {
                continue;
            }
            if !ids.known(&comment.id) {
                ingest_comment(ctx, post, conv_id, conv_external_id, comment).await?;
            }
        }

        cursor = page.cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(())
}

async fn ingest_comment(
    ctx: &mut PostsSyncCtx<'_>,
    post: &UnipilePost,
    conv_id: &str,
    conv_external_id: &str,
    comment: &UnipileComment,
) -> anyhow::Result<()> {
    let msg_external_id = format!("linkedin_{}_comment_{}", ctx.connection_id, comment.id);
    if ctx.db.message_exists(ctx.connection_id, &msg_external_id)? {
        return Ok(());
    }

    let provider_id = comment.author_provider_id();
    let profile = ctx
        .profile_cache
        .resolve_provider(ctx.client, ctx.account_id, provider_id, None)
        .await;

    let display_name = if profile.display_name == provider_id {
        comment.author_display_name()
    } else {
        profile.display_name
    };

    let void_msg = comment_to_void(CommentVoidInput {
        connection_id: ctx.connection_id,
        conv_id,
        conv_external_id,
        post,
        comment,
        display_name: &display_name,
        profile_url: &profile.profile_url,
        avatar_url: &profile.avatar_url,
    });

    ctx.db.upsert_message(&void_msg)?;

    let preview: String = void_msg
        .body
        .as_deref()
        .unwrap_or("[comment]")
        .chars()
        .take(80)
        .collect();
    let time = chrono::DateTime::from_timestamp(void_msg.timestamp, 0)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %Z")
                .to_string()
        })
        .unwrap_or_else(|| void_msg.timestamp.to_string());
    let direction = if void_msg.sender == ctx.owner.provider_id {
        "sent"
    } else {
        "new"
    };

    void_core::status!(
        "[linkedin:{}] {time} ({direction}) {} — {}: {preview}",
        ctx.connection_id,
        post.display_label(),
        display_name
    );

    Ok(())
}

struct CommentVoidInput<'a> {
    connection_id: &'a str,
    conv_id: &'a str,
    conv_external_id: &'a str,
    post: &'a UnipilePost,
    comment: &'a UnipileComment,
    display_name: &'a str,
    profile_url: &'a Option<String>,
    avatar_url: &'a Option<String>,
}

fn post_conversation_ids(connection_id: &str, post: &UnipilePost) -> (String, String) {
    let conv_id = format!("{connection_id}-post-{}", post.id);
    let conv_external_id = format!("linkedin_{connection_id}_post_{}", post.id);
    (conv_id, conv_external_id)
}

fn post_to_conversation(
    connection_id: &str,
    post: &UnipilePost,
    conv_id: &str,
    conv_external_id: &str,
) -> Conversation {
    Conversation {
        id: conv_id.to_string(),
        connection_id: connection_id.to_string(),
        connector: "linkedin".to_string(),
        external_id: conv_external_id.to_string(),
        name: Some(post.display_label()),
        kind: ConversationKind::Thread,
        last_message_at: Some(post_timestamp(post)),
        unread_count: 0,
        is_muted: false,
        metadata: Some(serde_json::json!({
            "source": "linkedin_post",
            "post_id": post.id,
            "social_id": post.social_id,
            "share_url": post.share_url,
            "comment_counter": post.comment_counter,
            "reaction_counter": post.reaction_counter,
        })),
    }
}

fn comment_to_void(input: CommentVoidInput<'_>) -> Message {
    let CommentVoidInput {
        connection_id,
        conv_id,
        conv_external_id,
        post,
        comment,
        display_name,
        profile_url,
        avatar_url,
    } = input;
    let author_id = comment.author_provider_id().to_string();
    let body = comment
        .text
        .as_ref()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string());

    let author_profile_url = profile_url.clone().or_else(|| {
        comment
            .author_details
            .as_ref()
            .and_then(|d| d.profile_url.clone())
    });

    Message {
        id: format!("{connection_id}-comment-{}", comment.id),
        conversation_id: conv_id.to_string(),
        connection_id: connection_id.to_string(),
        connector: "linkedin".to_string(),
        external_id: format!("linkedin_{connection_id}_comment_{}", comment.id),
        sender: author_id,
        sender_name: Some(display_name.to_string()),
        sender_avatar_url: avatar_url.clone(),
        body,
        timestamp: comment_timestamp(comment),
        synced_at: Some(chrono::Utc::now().timestamp()),
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: Some(serde_json::json!({
            "source": "linkedin_post_comment",
            "comment_id": comment.id,
            "post_id": post.id,
            "post_social_id": post.social_id,
            "author_name": display_name,
            "author_profile_url": author_profile_url,
            "reply_counter": comment.reply_counter,
        })),
        context_id: Some(conv_external_id.to_string()),
        context: None,
    }
}

fn post_timestamp(post: &UnipilePost) -> i64 {
    extract::parse_timestamp(post.parsed_datetime.as_deref())
}

fn comment_timestamp(comment: &UnipileComment) -> i64 {
    extract::parse_timestamp(comment.date.as_deref())
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) async fn posts_server(comment_date: &str, comment_counter: i64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/users/me"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"provider_id": "me1"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/users/me1/posts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "p1", "social_id": "s1", "comment_counter": comment_counter,
                           "parsed_datetime": comment_date}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/posts/s1/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "c1", "text": "Nice", "date": comment_date, "author": "Jane",
                           "author_details": {"id": "ACo1"}}]
            })))
            .mount(&server)
            .await;
        server
    }

    pub(crate) fn client(server: &MockServer) -> UnipileClient {
        UnipileClient::with_api_base(&format!("{}/api/v1", server.uri()), "k")
    }

    /// POLL-17: the replies of a comment are walked again only when its
    /// reply count changed, and `users/me` is asked once.
    #[tokio::test]
    async fn unchanged_reply_threads_are_not_walked_again() {
        let date = (chrono::Utc::now() - chrono::Duration::days(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/users/me"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"provider_id": "me1"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/users/me1/posts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "p1", "social_id": "s1", "comment_counter": 2,
                           "parsed_datetime": date}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/posts/s1/comments"))
            .and(wiremock::matchers::query_param("comment_id", "c1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "r1", "text": "Reply", "date": date, "author": "Bob"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/posts/s1/comments"))
            .and(wiremock::matchers::query_param_is_missing("comment_id"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{"id": "c1", "text": "Nice", "date": date, "author": "Jane",
                           "reply_counter": 1}]
            })))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        let mut cache = ProfileCache::default();

        for _ in 0..2 {
            sync_posts_incremental(&client(&server), "acc", &db, "li", 15, &mut cache, &cancel)
                .await
                .unwrap();
        }
        assert!(db.message_exists("li", "linkedin_li_comment_r1").unwrap());
    }

    /// POLL-02: with `linkedin_backfill_days` above `retention_days`, a
    /// comment older than the retention window is not inserted (and
    /// notified) again after the prune deleted it.
    #[tokio::test]
    async fn a_pruned_comment_is_not_inserted_again() {
        let date = (chrono::Utc::now() - chrono::Duration::days(40))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let server = posts_server(&date, 1).await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let cancel = CancellationToken::new();
        let mut cache = ProfileCache::default();
        let id = "linkedin_li_comment_c1";

        sync_posts_incremental(&client(&server), "acc", &db, "li", 60, &mut cache, &cancel)
            .await
            .unwrap();
        assert!(db.message_exists("li", id).unwrap());
        db.prune_messages_before(i64::MAX).unwrap();
        sync_posts_incremental(&client(&server), "acc", &db, "li", 60, &mut cache, &cancel)
            .await
            .unwrap();
        assert!(!db.message_exists("li", id).unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_conversation_ids_use_numeric_post_id() {
        let post = UnipilePost {
            id: "7332661864792854528".into(),
            social_id: "urn:li:activity:7332661864792854528".into(),
            ..Default::default()
        };
        let (conv_id, ext) = post_conversation_ids("li", &post);
        assert_eq!(conv_id, "li-post-7332661864792854528");
        assert_eq!(ext, "linkedin_li_post_7332661864792854528");
    }

    #[test]
    fn comment_to_void_sets_post_comment_metadata() {
        let post = UnipilePost {
            id: "p1".into(),
            social_id: "urn:li:activity:p1".into(),
            text: Some("My post".into()),
            ..Default::default()
        };
        let comment = UnipileComment {
            id: "c1".into(),
            text: Some("Nice!".into()),
            date: Some("2026-05-27T10:00:00.000Z".into()),
            author: Some("Jane".into()),
            author_details: Some(crate::api::UnipileCommentAuthor {
                id: Some("ACo123".into()),
                profile_url: Some("https://www.linkedin.com/in/jane".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let msg = comment_to_void(CommentVoidInput {
            connection_id: "li",
            conv_id: "li-post-p1",
            conv_external_id: "linkedin_li_post_p1",
            post: &post,
            comment: &comment,
            display_name: "Jane",
            profile_url: &None,
            avatar_url: &None,
        });
        assert_eq!(msg.external_id, "linkedin_li_comment_c1");
        assert_eq!(
            msg.metadata.as_ref().unwrap()["source"],
            "linkedin_post_comment"
        );
        assert_eq!(
            msg.metadata.as_ref().unwrap()["post_social_id"],
            "urn:li:activity:p1"
        );
    }
}
