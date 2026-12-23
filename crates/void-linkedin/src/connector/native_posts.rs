//! Comments on the member's own posts: one conversation per post, as with
//! Unipile (`linkedin_<connection>_post_<post>`), and `linkedin_<connection>_
//! comment_<comment>` or `…_comment_<comment>.<reply>` for its messages.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use void_core::models::{Conversation, ConversationKind, Message};

use super::native::Walk;
use crate::voyager::{Comment, Post, COMMENTS_PER_PAGE, POSTS_PER_PAGE};
use crate::CONNECTOR_ID;

const POST_KEY_PREFIX: &str = "linkedin_native_post_";

/// What the last complete walk of a post saw. LinkedIn counts replies in the
/// comments of a post, so an unchanged count means nothing new.
#[derive(Default, Serialize, Deserialize)]
struct Seen {
    count: i64,
    /// Number of replies of each comment that has some.
    replies: BTreeMap<String, i64>,
}

/// Read the comments of the posts published since `oldest`.
pub(super) async fn walk(ctx: &Walk<'_>, oldest: i64) -> anyhow::Result<bool> {
    let own_urn = ctx.me.mini_profile.object_urn.as_deref();
    let mut recent = HashSet::new();
    let mut complete = true;
    let mut start = 0;
    let mut cursor: Option<String> = None;
    loop {
        let page = ctx
            .client
            .posts(ctx.me.id(), start, cursor.as_deref())
            .await?;
        complete &= page.skipped == 0;
        for post in page.elements.iter().filter(|p| p.posted_at() >= oldest) {
            // The list holds reposts of others too: their comments are not
            // about this member.
            let own = own_urn.is_none_or(|urn| post.actor.urn.as_deref() == Some(urn));
            let Some(thread) = post.thread().filter(|_| own) else {
                continue;
            };
            if post.comment_count() > 0 {
                sync_post(ctx, post, &thread).await?;
            }
            recent.insert(thread);
        }
        let count = page.elements.len() + page.skipped;
        let past = page.elements.last().is_none_or(|p| p.posted_at() < oldest);
        let next = page.metadata.next_cursor.filter(|c| !c.is_empty());
        if past || count < POSTS_PER_PAGE || next.is_none() || next == cursor {
            break;
        }
        start += count;
        cursor = next;
    }
    if complete {
        // Older posts are not read any more.
        ctx.db.retain_sync_state(ctx.connection_id, |key| {
            key.strip_prefix(POST_KEY_PREFIX)
                .is_none_or(|thread| recent.contains(thread))
        })?;
    }
    Ok(true)
}

async fn sync_post(ctx: &Walk<'_>, post: &Post, thread: &str) -> anyhow::Result<()> {
    let key = format!("{POST_KEY_PREFIX}{thread}");
    let before: Seen = ctx
        .db
        .get_sync_state(ctx.connection_id, &key)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    if before.count == post.comment_count() {
        return Ok(());
    }

    let external_id = format!("linkedin_{}_post_{thread}", ctx.connection_id);
    let conv = Conversation {
        id: format!("{}-post-{thread}", ctx.connection_id),
        connection_id: ctx.connection_id.to_string(),
        connector: CONNECTOR_ID.to_string(),
        external_id,
        name: Some(label(post)),
        kind: ConversationKind::Thread,
        last_message_at: Some(post.posted_at() / 1000),
        unread_count: 0,
        is_muted: false,
        metadata: Some(serde_json::json!({
            "source": "linkedin_post",
            "post_id": thread,
            "share_url": post.url(),
            "comment_counter": post.comment_count(),
        })),
    };
    ctx.db.upsert_conversation(&conv)?;

    let mut seen = Seen {
        count: post.comment_count(),
        ..Seen::default()
    };
    let (comments, mut complete) = read_all(ctx, &post.social_detail.dash_entity_urn).await?;
    for comment in &comments {
        store(ctx, post, &conv, comment, None)?;
        let replies = comment.reply_count();
        if replies == 0 || comment.social_detail.entity_urn.is_empty() {
            continue;
        }
        if before.replies.get(comment.id()) != Some(&replies) {
            let (answers, all) = read_all(ctx, &comment.social_detail.entity_urn).await?;
            complete &= all;
            for answer in &answers {
                store(ctx, post, &conv, answer, Some(comment.id()))?;
            }
        }
        seen.replies.insert(comment.id().to_string(), replies);
    }
    // Otherwise it is read again next time.
    if complete {
        ctx.db
            .set_sync_state(ctx.connection_id, &key, &serde_json::to_string(&seen)?)?;
    }
    Ok(())
}

/// Every comment under a post or a comment, oldest first, and whether all
/// could be read.
async fn read_all(ctx: &Walk<'_>, social_detail: &str) -> anyhow::Result<(Vec<Comment>, bool)> {
    let mut all: Vec<Comment> = Vec::new();
    let mut complete = true;
    let mut start = 0;
    loop {
        let page = ctx.client.comments(social_detail, start).await?;
        let count = page.elements.len() + page.skipped;
        complete &= page.skipped == 0;
        all.extend(page.elements);
        if count < COMMENTS_PER_PAGE {
            break;
        }
        start += count;
    }
    all.retain(|c| !c.id().is_empty());
    all.sort_by_key(|c| c.created_at);
    Ok((all, complete))
}

fn store(
    ctx: &Walk<'_>,
    post: &Post,
    conv: &Conversation,
    comment: &Comment,
    parent: Option<&str>,
) -> anyhow::Result<()> {
    let id = match parent {
        Some(parent) => format!("{parent}.{}", comment.id()),
        None => comment.id().to_string(),
    };
    let external = |id: &str| format!("linkedin_{}_comment_{id}", ctx.connection_id);
    let external_id = external(&id);
    let text = comment.commentary.text.trim();
    let body = (!text.is_empty()).then(|| text.to_string());
    let stored = ctx
        .db
        .find_message_by_external_id(ctx.connection_id, &external_id)?;
    if stored.is_some_and(|m| m.body == body) {
        return Ok(());
    }
    let who = &comment.commenter;
    // A comment of the user does not bring the post back in the inbox.
    let archived = who.id() == ctx.me.id()
        && ctx
            .db
            .last_message_in_conversation(&conv.id)?
            .is_some_and(|m| m.is_archived);
    let name = Some(who.title.text.trim()).filter(|n| !n.is_empty());
    let message = Message {
        is_archived: archived,
        sender: who.id().to_string(),
        sender_name: name.map(str::to_string),
        sender_avatar_url: who.avatar_url(),
        body,
        timestamp: comment.created_at / 1000,
        reply_to_id: parent.map(external),
        metadata: Some(serde_json::json!({
            "source": "linkedin_post_comment",
            "comment_id": comment.id(),
            "post_url": post.url(),
            "author_name": name,
            "author_profile_url": who.navigation_url,
            "reply_counter": comment.reply_count(),
        })),
        context_id: Some(conv.external_id.clone()),
        ..Message::new(
            CONNECTOR_ID,
            ctx.connection_id,
            &conv.id,
            format!("{}-comment-{id}", ctx.connection_id),
            external_id,
        )
    };
    if ctx.db.upsert_message(&message)? {
        let direction = if who.id() == ctx.me.id() {
            "sent"
        } else {
            "new"
        };
        let preview: String = message
            .body
            .as_deref()
            .unwrap_or("[comment]")
            .chars()
            .take(80)
            .collect();
        void_core::status!(
            "[linkedin:{}] ({direction}) {} — {}: {preview}",
            ctx.connection_id,
            conv.name.as_deref().unwrap_or("LinkedIn post"),
            name.unwrap_or(who.id()),
        );
    }
    Ok(())
}

/// The start of the post's first line.
fn label(post: &Post) -> String {
    const MAX: usize = 60;
    let line = post.text().lines().next().unwrap_or_default().trim();
    if line.is_empty() {
        return "LinkedIn post".to_string();
    }
    let mut label: String = line.chars().take(MAX).collect();
    if line.chars().count() > MAX {
        label.push('…');
    }
    label
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::voyager::{Limits, Me, Session, VoyagerClient};
    use serde_json::json;
    use void_core::db::Database;
    use wiremock::matchers::{method, path, query_param_contains};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> VoyagerClient {
        let limits = Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            ..Limits::default()
        };
        let session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
        VoyagerClient::new(&server.uri(), session, limits, None).unwrap()
    }

    fn me() -> Me {
        serde_json::from_value(json!({"miniProfile": {
            "entityUrn": "urn:li:fs_miniProfile:ME", "objectUrn": "urn:li:member:1"}}))
        .unwrap()
    }

    fn post(id: u32, author: u32, at_ms: i64, count: i64) -> serde_json::Value {
        json!({
            "updateMetadata": {"urn": format!("urn:li:activity:{}", at_ms << 22)},
            "actor": {"urn": format!("urn:li:member:{author}")},
            "commentary": {"text": {"text": "Big news\nMore"}},
            "socialDetail": {
                "urn": format!("urn:li:ugcPost:{id}"),
                "dashEntityUrn": format!("urn:li:fsd_socialDetail:(p{id})"),
                "totalSocialActivityCounts": {"numComments": count}}})
    }

    fn comment(id: u32, text: &str, replies: i64) -> serde_json::Value {
        json!({
            "entityUrn": format!("urn:li:fsd_comment:({id},urn:li:ugcPost:12)"),
            "createdAt": 1_750_000_000_000_i64 + i64::from(id),
            "commentary": {"text": text},
            "commenter": {"title": {"text": "Bob Lee"}, "urn": "urn:li:member:2",
                "actor": {"profileUrn": {"entityUrn": "urn:li:fsd_profile:BOB"}}},
            "socialDetail": {
                "entityUrn": format!("urn:li:fsd_socialDetail:(c{id})"),
                "totalSocialActivityCounts": {"numComments": replies}}})
    }

    async fn mount_posts(server: &MockServer, posts: Vec<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/voyager/api/identity/profileUpdatesV2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"elements": posts})))
            .mount(server)
            .await;
    }

    async fn mount_comments(
        server: &MockServer,
        of: &str,
        start: usize,
        comments: Vec<serde_json::Value>,
        times: u64,
    ) {
        Mock::given(method("GET"))
            .and(path("/voyager/api/graphql"))
            .and(query_param_contains("variables", format!("({of})")))
            .and(query_param_contains("variables", format!("start:{start})")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "socialDashCommentsBySocialDetail": {"elements": comments}}})))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn comments_and_replies_of_own_recent_posts() {
        let now = chrono::Utc::now().timestamp_millis();
        let day = 24 * 3600 * 1000;
        let server = MockServer::start().await;
        mount_posts(
            &server,
            vec![
                post(12, 1, now - day, 12),
                // A repost, a post without comments, one that is too old.
                post(13, 9, now - day, 5),
                post(14, 1, now - 2 * day, 0),
                post(15, 1, now - 90 * day, 5),
            ],
        )
        .await;
        let mut first: Vec<_> = (100..109).map(|i| comment(i, "Bravo", 0)).collect();
        first.push(comment(7, "A question", 1));
        mount_comments(&server, "p12", 0, first, 1).await;
        mount_comments(&server, "p12", 10, vec![comment(8, "Late", 0)], 1).await;
        mount_comments(&server, "c7", 0, vec![comment(9, "An answer", 0)], 1).await;

        let db = Database::open_in_memory().unwrap();
        let (client, me) = (client(&server), me());
        let ctx = Walk {
            client: &client,
            db: &db,
            connection_id: "li",
            me: &me,
            memory: &Default::default(),
        };
        // Twice: nothing changed, so only the list of posts is read again.
        for _ in 0..2 {
            walk(&ctx, now - 15 * day).await.unwrap();
        }

        let get = |id: &str| {
            db.find_message_by_external_id("li", &format!("linkedin_li_comment_{id}"))
                .unwrap()
        };
        let question = get("7").unwrap();
        assert_eq!(question.body.as_deref(), Some("A question"));
        assert_eq!(question.sender, "BOB");
        assert_eq!(question.sender_name.as_deref(), Some("Bob Lee"));
        assert!(get("8").is_some());
        let answer = get("7.9").unwrap();
        assert_eq!(answer.reply_to_id.as_deref(), Some("linkedin_li_comment_7"));
        let conv = db.get_conversation("li-post-ugcPost-12").unwrap().unwrap();
        assert_eq!(conv.name.as_deref(), Some("Big news"));
        for other in ["ugcPost-13", "ugcPost-14", "ugcPost-15"] {
            let conv = db.get_conversation(&format!("li-post-{other}")).unwrap();
            assert!(conv.is_none(), "{other}");
        }
    }
}
