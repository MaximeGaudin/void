//! Comments on the member's own posts: one conversation per post, as with
//! Unipile (`linkedin_<connection>_post_<post>`), and `linkedin_<connection>_
//! comment_<comment>` or `…_comment_<comment>.<reply>` for its messages.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use void_core::models::{Conversation, ConversationKind, Message};

use super::native::{unreadable_wait, Walk};
use crate::clock::now_ms;
use crate::error::LinkedInError;
use crate::voyager::{Comment, Post, COMMENTS_PER_PAGE, POSTS_PER_PAGE};
use crate::CONNECTOR_ID;

const POST_KEY_PREFIX: &str = "linkedin_native_post_";

/// Requests for comments each walk may make whatever else was read: above, it
/// only uses those the messages can spare.
const FREE_REQUESTS: u32 = 10;
/// Posts in a row whose comments cannot be read that end the walk.
const TOO_MANY_FAILURES: u32 = 3;

/// What was read of a post.
#[derive(Default, Serialize, Deserialize)]
struct Seen {
    /// Comments at the last complete walk. LinkedIn counts replies in the
    /// comments of a post, so an unchanged count means nothing new.
    count: i64,
    /// Number of replies of each comment whose replies were read.
    replies: BTreeMap<String, i64>,
    /// When comments that void does not understand were read, and how many
    /// times. All is read again later, after longer each time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unreadable: Option<(i64, u32)>,
    /// The walk under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    under_way: Option<Position>,
}

/// Where a walk of a post stopped. Comments come most recent first: one posted
/// since then only moves the others further. The count then tells of it.
#[derive(Serialize, Deserialize)]
struct Position {
    /// Comments of the post when the walk began.
    count: i64,
    /// Comments of the pages read so far.
    start: usize,
    /// The comment whose replies are being read, and how many were.
    thread: Option<(String, usize)>,
    /// Whether everything could be read.
    complete: bool,
}

struct Budget<'a> {
    ctx: &'a Walk<'a>,
    free: u32,
}

impl Seen {
    fn has_nothing_new(&self, post: &Post) -> bool {
        let again = |(at, times): (i64, u32)| now_ms() >= at + unreadable_wait(times);
        self.under_way.is_none()
            && self.count == post.comment_count()
            && !self.unreadable.is_some_and(again)
    }
}

impl Budget<'_> {
    async fn allows(&mut self) -> bool {
        if self.free > 0 {
            self.free -= 1;
            return true;
        }
        self.ctx.client.has_spare_reads().await
    }
}

/// Read the comments of the posts published since `oldest`. Returns whether it
/// is over; otherwise the next walk goes on from there.
pub(super) async fn walk(ctx: &Walk<'_>, oldest: i64) -> anyhow::Result<bool> {
    let own_urn = ctx.me.mini_profile.object_urn.as_deref();
    let mut recent = HashSet::new();
    let mut complete = true;
    let mut start = 0;
    let mut cursor: Option<String> = None;
    let mut budget = Budget {
        ctx,
        free: FREE_REQUESTS,
    };
    let mut failures = 0;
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
                match sync_post(ctx, post, &thread, &mut budget).await {
                    Ok(true) => failures = 0,
                    Ok(false) => return Ok(false),
                    // The others go on without this one.
                    Err(e) if is_failure(&e) && failures + 1 < TOO_MANY_FAILURES => {
                        failures += 1;
                        tracing::warn!(error = %e, "cannot read the comments of a LinkedIn post");
                    }
                    Err(e) => return Err(e),
                }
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

fn is_failure(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(LinkedInError::Connection(_)))
}

/// Returns `false` when it stopped for lack of requests.
async fn sync_post(
    ctx: &Walk<'_>,
    post: &Post,
    thread: &str,
    budget: &mut Budget<'_>,
) -> anyhow::Result<bool> {
    let key = format!("{POST_KEY_PREFIX}{thread}");
    let mut seen: Seen = ctx
        .db
        .get_sync_state(ctx.connection_id, &key)?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    if seen.has_nothing_new(post) {
        return Ok(true);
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
        unread_count: None,
        is_muted: false,
        metadata: Some(serde_json::json!({
            "source": "linkedin_post",
            "post_id": thread,
            "share_url": post.url(),
            "comment_counter": post.comment_count(),
        })),
    };
    ctx.db.upsert_conversation(&conv)?;

    let save = |seen: &Seen| {
        let json = serde_json::to_string(seen)?;
        ctx.db.set_sync_state(ctx.connection_id, &key, &json)?;
        anyhow::Ok(())
    };
    let position = seen.under_way.get_or_insert(Position {
        count: post.comment_count(),
        start: 0,
        thread: None,
        complete: true,
    });
    // More than there can be: LinkedIn would be giving the same page again.
    let most = |count: i64| usize::try_from(count).unwrap_or(0) + COMMENTS_PER_PAGE;
    let last_start = most(position.count.max(post.comment_count()));
    loop {
        if !budget.allows().await {
            return Ok(false);
        }
        let start = seen.under_way.as_ref().map_or(0, |p| p.start);
        let page = read_page(ctx, &post.social_detail.dash_entity_urn, start).await?;
        for comment in &page.comments {
            store(ctx, post, &conv, comment, None)?;
            let (id, replies) = (comment.id(), comment.reply_count());
            if replies == 0 || comment.social_detail.entity_urn.is_empty() {
                seen.replies.remove(id);
                continue;
            }
            if seen.replies.get(id) == Some(&replies) {
                continue;
            }
            let thread = seen.under_way.as_ref().and_then(|p| p.thread.as_ref());
            let mut start = thread.filter(|(of, _)| of == id).map_or(0, |(_, n)| *n);
            let mut complete = true;
            loop {
                if !budget.allows().await {
                    return Ok(false);
                }
                let page = read_page(ctx, &comment.social_detail.entity_urn, start).await?;
                for answer in &page.comments {
                    store(ctx, post, &conv, answer, Some(id))?;
                }
                complete &= page.skipped == 0;
                start += page.count;
                if page.count < COMMENTS_PER_PAGE || start >= most(replies) {
                    break;
                }
                // Something of it is to be read again from the start.
                if let Some(position) = seen.under_way.as_mut().filter(|_| complete) {
                    position.thread = Some((id.to_string(), start));
                    save(&seen)?;
                }
            }
            if complete {
                seen.replies.insert(id.to_string(), replies);
            }
            if let Some(position) = &mut seen.under_way {
                position.thread = None;
                position.complete &= complete;
            }
            save(&seen)?;
        }
        let Some(position) = &mut seen.under_way else {
            return Ok(true);
        };
        position.start += page.count;
        position.complete &= page.skipped == 0;
        if page.count < COMMENTS_PER_PAGE || position.start >= last_start {
            seen.count = position.count;
            seen.unreadable = match (position.complete, seen.unreadable) {
                (true, _) => None,
                (false, before) => Some((now_ms(), before.map_or(1, |(_, times)| times + 1))),
            };
            seen.under_way = None;
            save(&seen)?;
            return Ok(true);
        }
        save(&seen)?;
    }
}

/// Comments under a post or a comment.
struct CommentPage {
    /// Oldest first.
    comments: Vec<Comment>,
    /// With those that could not be read.
    count: usize,
    skipped: usize,
}

async fn read_page(
    ctx: &Walk<'_>,
    social_detail: &str,
    start: usize,
) -> anyhow::Result<CommentPage> {
    let page = ctx.client.comments(social_detail, start).await?;
    let mut comments = page.elements;
    let count = comments.len() + page.skipped;
    comments.retain(|c| !c.id().is_empty());
    comments.sort_by_key(|c| c.created_at);
    Ok(CommentPage {
        comments,
        count,
        skipped: page.skipped,
    })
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
    let own = who.id() == ctx.me.id();
    let archived = own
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
        is_from_me: ctx.is_me(who.id()),
        ..Message::new(
            CONNECTOR_ID,
            ctx.connection_id,
            &conv.id,
            format!("{}-comment-{id}", ctx.connection_id),
            external_id,
        )
    };
    if ctx.db.upsert_message(&message)? {
        let direction = if own { "sent" } else { "new" };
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

    /// Comment 9 is the member's.
    fn comment(id: u32, text: &str, replies: i64) -> serde_json::Value {
        let who = if id == 9 { "ME" } else { "BOB" };
        json!({
            "entityUrn": format!("urn:li:fsd_comment:({id},urn:li:ugcPost:12)"),
            "createdAt": 1_750_000_000_000_i64 + i64::from(id),
            "commentary": {"text": text},
            "commenter": {"title": {"text": "Bob Lee"}, "urn": "urn:li:member:2",
                "actor": {"profileUrn": {"entityUrn": format!("urn:li:fsd_profile:{who}")}}},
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
        let mut own = comment(9, "An answer", 0);
        own["commenter"]["actor"]["profileUrn"]["entityUrn"] = json!("urn:li:fsd_profile:ME");
        mount_comments(&server, "c7", 0, vec![own], 1).await;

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
        assert_eq!(answer.is_from_me, Some(true));
        assert_eq!(question.is_from_me, Some(false));
        let conv = db.get_conversation("li-post-ugcPost-12").unwrap().unwrap();
        assert_eq!(conv.name.as_deref(), Some("Big news"));
        for other in ["ugcPost-13", "ugcPost-14", "ugcPost-15"] {
            let conv = db.get_conversation(&format!("li-post-{other}")).unwrap();
            assert!(conv.is_none(), "{other}");
        }
    }

    /// A post with many comments that were answered needs more requests than
    /// there are in an hour: each walk goes on where the last one stopped, and
    /// leaves some for the messages.
    #[tokio::test]
    async fn a_popular_post_is_read_over_several_walks() {
        let now = chrono::Utc::now().timestamp_millis();
        let day = 24 * 3600 * 1000;
        let server = MockServer::start().await;
        // 25 comments, each with 12 replies: 3 + 25 * 2 requests.
        let total = 25 + 25 * 12;
        mount_posts(&server, vec![post(12, 1, now - day, total)]).await;
        Mock::given(method("GET"))
            .and(path("/voyager/api/graphql"))
            .respond_with(|r: &wiremock::Request| {
                let query = r.url.query_pairs().find(|(k, _)| k == "variables");
                let variables = query.unwrap().1.into_owned();
                let after = |name: &str| {
                    let rest = variables.split(name).nth(1).unwrap_or_default();
                    let digits = rest.chars().take_while(char::is_ascii_digit);
                    digits.collect::<String>().parse::<u32>().ok()
                };
                let start = after("start:").unwrap();
                let (count, first, replies) = match after("fsd_socialDetail:(c") {
                    Some(parent) => (12, parent * 100, 0),
                    None => (25, 100, 12),
                };
                let ids = (start..count).take(10).map(|i| first + i);
                let elements: Vec<_> = ids.map(|id| comment(id, "Bravo", replies)).collect();
                ResponseTemplate::new(200).set_body_json(json!({"data": {
                    "socialDashCommentsBySocialDetail": {"elements": elements}}}))
            })
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        let me = me();
        let stored = || {
            let all = db.list_messages("li-post-ugcPost-12", i64::MAX, None, None);
            all.unwrap().len() as i64
        };
        let mut walks = 0;
        loop {
            walks += 1;
            assert!(walks < 6, "{} comments", stored());
            let limits = Limits {
                min_gap: Duration::ZERO,
                jitter: Duration::ZERO,
                ..Limits::default()
            };
            let session = Session::parse("li_at=a; JSESSIONID=b").ok().unwrap();
            // Another hour.
            let client = VoyagerClient::new(&server.uri(), session, limits, None).unwrap();
            let ctx = Walk {
                client: &client,
                db: &db,
                connection_id: "li",
                me: &me,
                memory: &Default::default(),
            };
            let over = walk(&ctx, now - 15 * day).await.unwrap();
            // The half that is for the messages is left.
            let made = server.received_requests().await.unwrap().len();
            assert!(made <= walks * 20, "{made}");
            if over {
                break;
            }
        }
        assert_eq!((stored(), walks), (total, 3));

        // A page of comments, one of which void does not understand: once more
        // each time the wait is over, not at each walk.
        let server = MockServer::start().await;
        mount_posts(&server, vec![post(12, 1, now - day, 2)]).await;
        let odd = json!({"entityUrn": 1});
        mount_comments(&server, "p12", 0, vec![comment(100, "Bravo", 0), odd], 2).await;
        let client = client(&server);
        let ctx = Walk {
            client: &client,
            db: &db,
            connection_id: "li",
            me: &me,
            memory: &Default::default(),
        };
        let key = "linkedin_native_post_ugcPost-12";
        db.retain_sync_state("li", |k| k != key).unwrap();
        for _ in 0..3 {
            walk(&ctx, now - 15 * day).await.unwrap();
        }
        let seen = db.get_sync_state("li", key).unwrap().unwrap();
        let mut seen: Seen = serde_json::from_str(&seen).unwrap();
        seen.unreadable = Some((now - day, 1));
        let seen = serde_json::to_string(&seen).unwrap();
        db.set_sync_state("li", key, &seen).unwrap();
        for _ in 0..3 {
            walk(&ctx, now - 15 * day).await.unwrap();
        }

        // Read by 1.6.0, before there was a position.
        let old = r#"{"count":3,"replies":{"7":1}}"#;
        let seen: Seen = serde_json::from_str(old).unwrap();
        assert!(seen.count == 3 && seen.under_way.is_none());
    }
}
