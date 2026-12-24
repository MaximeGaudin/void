//! What the polls leave out, because they only read the conversations active
//! within `linkedin_backfill_days`: the message requests still waiting for an
//! answer, whatever their age, and the missing period once that window is
//! made larger.
//!
//! It goes through the lists of conversations once, page by page, over as many
//! polls as needed: it only uses the requests the polls can spare. As long as
//! there are message requests it is done again every week, to find out which
//! ones were answered on LinkedIn.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use void_core::models::Conversation;

use super::native::{days_ago, is_request, Failures, Synced, Walk, DAY_MS, HOUR_MS};
use crate::clock::now_ms;
use crate::error::LinkedInError;
use crate::voyager::Category;
use crate::CONNECTOR_ID;

/// The pass under way, a [`Pass`].
pub(super) const PASS_KEY: &str = "linkedin_native_history";
/// Start of the period the last complete pass read.
const FROM_KEY: &str = "linkedin_native_history_from_ms";
/// When to look at the message requests again.
const CHECK_KEY: &str = "linkedin_native_history_check_ms";
/// No pass before this, after one that failed.
const RETRY_KEY: &str = "linkedin_native_history_retry_ms";

/// Whether the last pass was lost because LinkedIn refused the cursor kept
/// since the poll before.
const LOST_KEY: &str = "linkedin_native_history_lost";

/// Passes in a row that could not read everything.
const INCOMPLETE_KEY: &str = "linkedin_native_history_incomplete";

const CHECK_EVERY_MS: i64 = 7 * DAY_MS;

/// With the key that says that their first sync is over.
const LISTS: [(Category, &str); 3] = [
    (Category::Primary, "linkedin_native_backfill_done"),
    (Category::Secondary, "linkedin_native_other_backfill_done"),
    (Category::Archived, "linkedin_native_archived_backfill_done"),
];

#[derive(Serialize, Deserialize)]
struct Pass {
    started: i64,
    /// Conversations active since then are read.
    oldest: i64,
    /// Index in [`LISTS`].
    list: usize,
    cursor: Option<String>,
    left_out: usize,
    /// Conversation ids of the message requests found.
    requests: BTreeSet<String>,
    /// Whether everything could be read.
    complete: bool,
}

pub(super) async fn run(ctx: &Walk<'_>, backfill_days: u64) -> anyhow::Result<()> {
    for (_, done_key) in LISTS {
        if ctx.number(done_key)?.is_none() {
            return Ok(());
        }
    }
    let now = now_ms();
    if ctx.number(RETRY_KEY)?.is_some_and(|retry| retry > now) {
        return Ok(());
    }
    let oldest = days_ago(i64::try_from(backfill_days).unwrap_or(i64::MAX));
    let under_way = ctx
        .db
        .get_sync_state(ctx.connection_id, PASS_KEY)?
        .and_then(|json| serde_json::from_str::<Pass>(&json).ok())
        // Otherwise the window was made larger since.
        .filter(|pass| pass.oldest <= oldest);
    let missing = ctx.number(FROM_KEY)?.is_none_or(|from| from > oldest);
    let mut pass = match under_way {
        Some(pass) => pass,
        None => {
            let due = ctx.number(CHECK_KEY)?.is_none_or(|check| check <= now);
            if !missing && !(due && !stored_requests(ctx)?.is_empty()) {
                return Ok(());
            }
            Pass {
                started: now,
                oldest,
                list: 0,
                cursor: None,
                left_out: 0,
                requests: BTreeSet::new(),
                complete: true,
            }
        }
    };

    // Cursors do not last. But if that is what stopped two passes in a row,
    // say so.
    let was_lost = ctx.number(LOST_KEY)? == Some(1);
    let mut old_cursor = pass.cursor.is_some();
    while let Some((category, _)) = LISTS.get(pass.list) {
        match read_page(ctx, &mut pass, *category, old_cursor && !was_lost).await {
            Ok(true) => {
                old_cursor = false;
                let json = serde_json::to_string(&pass)?;
                ctx.db.set_sync_state(ctx.connection_id, PASS_KEY, &json)?;
            }
            // The rest at the next poll.
            Ok(false) => return Ok(()),
            // Maybe because of a cursor kept too long: start over, later.
            Err(e) => match e.downcast_ref() {
                Some(LinkedInError::ApiChanged(_)) => {
                    if old_cursor {
                        ctx.set_number(LOST_KEY, 1)?;
                    }
                    return forget(ctx, Some(now + DAY_MS));
                }
                Some(LinkedInError::Throttled) => {
                    forget(ctx, Some(now + DAY_MS))?;
                    return Err(e);
                }
                Some(LinkedInError::Connection(_)) => {
                    tracing::warn!(error = %e, "cannot read older LinkedIn conversations");
                    ctx.set_number(RETRY_KEY, now + 2 * HOUR_MS)?;
                    return Ok(());
                }
                _ => return Err(e),
            },
        }
    }

    if missing && pass.left_out > 0 {
        void_core::status!(
            "[linkedin:{}] {} conversations left out: no activity for {backfill_days} days, and \
             not a message request. Raise linkedin_backfill_days to read them",
            ctx.connection_id,
            pass.left_out
        );
    }
    // Of a conversation that came to a list once the pass had read it: the next
    // one finds it.
    if !pass.complete || ctx.has_history_left(oldest)? {
        // Again, but less and less often: it reads all the lists.
        let failed = ctx.number(INCOMPLETE_KEY)?.unwrap_or(0);
        ctx.set_number(INCOMPLETE_KEY, failed + 1)?;
        let wait = (DAY_MS << failed.clamp(0, 3)).min(CHECK_EVERY_MS);
        return forget(ctx, Some(now + wait));
    }
    ctx.set_number(INCOMPLETE_KEY, 0)?;
    for conversation in stored_requests(ctx)? {
        let id = conversation.id.strip_prefix(ctx.connection_id);
        let id = id.and_then(|id| id.strip_prefix('-')).unwrap_or_default();
        let before = conversation.last_message_at.unwrap_or(0) < pass.started / 1000;
        if before && !pass.requests.contains(id) {
            ctx.replace_conversation(&Conversation {
                metadata: None,
                ..conversation
            })?;
        }
    }
    if was_lost {
        ctx.set_number(LOST_KEY, 0)?;
    }
    ctx.set_number(FROM_KEY, pass.oldest)?;
    ctx.set_number(CHECK_KEY, now + CHECK_EVERY_MS)?;
    forget(ctx, None)
}

/// Read one page of the list, and move to the next one. Returns `false`, with
/// `pass` still at the same page, when no request can be spared.
async fn read_page(
    ctx: &Walk<'_>,
    pass: &mut Pass,
    category: Category,
    old_cursor: bool,
) -> anyhow::Result<bool> {
    if !ctx.client.has_spare_reads().await {
        return Ok(false);
    }
    let page = ctx
        .client
        .older_conversations(ctx.me.id(), category, pass.cursor.as_deref(), old_cursor)
        .await?;
    // Archived requests are out of the inbox: they are not looked for.
    let inbox = category != Category::Archived;
    let mut left_out = 0;
    let mut failures = Failures::default();
    for conversation in page.elements.iter().filter(|c| !c.id().is_empty()) {
        ctx.remember_members(conversation)?;
        let request = inbox && conversation.is_request();
        if inbox {
            ctx.refresh_request(conversation)?;
        }
        if request {
            pass.requests.insert(conversation.id().to_string());
        }
        if conversation.last_activity_at < pass.oldest && !request {
            left_out += 1;
            continue;
        }
        if !ctx.client.has_spare_reads().await {
            return Ok(false);
        }
        let synced = ctx
            .try_conversation(conversation, category, pass.oldest, true, &mut failures)
            .await?;
        match synced {
            Synced::Cut => return Ok(false),
            Synced::LeftAlone => pass.complete = false,
            // The walks read again what void does not understand.
            Synced::Unchanged | Synced::Read | Synced::Partly | Synced::Failed => {}
        }
    }
    if ctx.memory.count(&failures) {
        return Ok(false);
    }
    pass.complete &= failures.ids.is_empty();
    pass.complete &= page.skipped == 0;
    if inbox {
        pass.left_out += left_out;
    }
    let last = page
        .elements
        .last()
        .is_none_or(|c| !inbox && c.last_activity_at < pass.oldest);
    let next = page.metadata.next_cursor.filter(|c| !c.is_empty());
    if last || next.is_none() || next == pass.cursor {
        pass.list += 1;
        pass.cursor = None;
    } else {
        pass.cursor = next;
    }
    Ok(true)
}

/// Drop the pass under way. With `retry`, there is none before that time.
fn forget(ctx: &Walk<'_>, retry: Option<i64>) -> anyhow::Result<()> {
    if let Some(retry) = retry {
        ctx.set_number(RETRY_KEY, retry)?;
    }
    ctx.db
        .retain_sync_state(ctx.connection_id, |key| key != PASS_KEY)?;
    Ok(())
}

fn stored_requests(ctx: &Walk<'_>) -> anyhow::Result<Vec<Conversation>> {
    let connection = Some(ctx.connection_id);
    let mut all = ctx
        .db
        .list_conversations(connection, Some(CONNECTOR_ID), i64::MAX, true)?;
    all.retain(is_request);
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::super::native::tests::{client, walk};
    use super::*;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use void_core::db::Database;
    use void_core::models::Message;
    use wiremock::matchers::{method, query_param_contains};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn conversation(id: &str, days: i64, state: Option<&str>) -> Value {
        json!({"entityUrn": format!("urn:li:msg_conversation:(urn:li:fsd_profile:ME,{id})"),
               "lastActivityAt": days_ago(days), "state": state})
    }

    /// The pages of a list; the cursor of each one is the index of the next.
    async fn mount_list(server: &MockServer, category: &str, pages: &[Vec<Value>]) {
        for (i, elements) in pages.iter().enumerate().rev() {
            let next = (i + 1 < pages.len()).then(|| format!("c{}", i + 1));
            let mut mock = Mock::given(method("GET")).and(query_param_contains(
                "variables",
                format!("category:{category})"),
            ));
            if i > 0 {
                mock = mock.and(query_param_contains(
                    "variables",
                    format!("nextCursor:c{i})"),
                ));
            }
            mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerConversationsByCategoryQuery": {
                    "metadata": {"nextCursor": next}, "elements": elements}}})))
                .with_priority(if i > 0 { 1 } else { 2 })
                .mount(server)
                .await;
        }
    }

    /// The messages of a conversation, by age in days.
    async fn mount_messages(server: &MockServer, id: &str, days: &[i64]) {
        let elements: Vec<_> = days
            .iter()
            .map(|d| {
                json!({"entityUrn": format!("urn:li:msg_message:(urn:li:fsd_profile:ME,{id}-{d})"),
                       "body": {"text": "hello"}, "deliveredAt": days_ago(*d)})
            })
            .collect();
        Mock::given(method("GET"))
            .and(query_param_contains("queryId", "messengerMessages"))
            .and(query_param_contains("variables", format!(",{id})")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
                "messengerMessagesByAnchorTimestamp": {"elements": elements}}})))
            .mount(server)
            .await;
    }

    /// Neither posts nor invitations.
    async fn mount_the_rest(server: &MockServer) {
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex(
                "/voyager/api/(identity/profileUpdatesV2|relationships/invitationViews)",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"elements": []})))
            .mount(server)
            .await;
    }

    fn message(db: &Database, id: &str) -> Option<Message> {
        let external_id = format!("linkedin_li_{id}");
        db.find_message_by_external_id("li", &external_id).unwrap()
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn requests_of_any_age_are_kept_until_answered() {
        let server = MockServer::start().await;
        let old = conversation("2-old", 40, None);
        let request = |state| vec![vec![old.clone()], vec![conversation("2-req", 200, state)]];
        mount_list(&server, "PRIMARY_INBOX", &request(Some("PENDING"))).await;
        for list in ["SECONDARY_INBOX", "ARCHIVE"] {
            mount_list(&server, list, &[vec![]]).await;
        }
        mount_messages(&server, "2-req", &[200]).await;
        mount_the_rest(&server).await;
        let db = Database::open_in_memory().unwrap();
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let c = client(&server, 100);
        walk(&c, &db).poll(15).await.unwrap();

        assert!(message(&db, "2-old-40").is_none());
        let stored = message(&db, "2-req-200").unwrap();
        assert_eq!(stored.metadata.unwrap()["message_request"], true);
        let conv = db.get_conversation("li-2-req").unwrap().unwrap();
        assert_eq!(conv.metadata.unwrap()["message_request"], true);
        assert!(runs.settled_runs().await.is_empty());
        db.prune_messages_before(days_ago(15) / 1000).unwrap();
        assert!(message(&db, "2-req-200").is_some());

        // Nothing more until the weekly check.
        let before = requests(&server).await;
        walk(&c, &db).poll(15).await.unwrap();
        assert_eq!(requests(&server).await - before, 1);

        server.reset().await;
        mount_list(&server, "PRIMARY_INBOX", &request(None)).await;
        for list in ["SECONDARY_INBOX", "ARCHIVE"] {
            mount_list(&server, list, &[vec![]]).await;
        }
        db.set_sync_state("li", CHECK_KEY, "0").unwrap();
        walk(&c, &db).poll(15).await.unwrap();
        let conv = db.get_conversation("li-2-req").unwrap().unwrap();
        assert_eq!(conv.metadata, None);
        let stored = message(&db, "2-req-200").unwrap().metadata.unwrap();
        assert!(stored.get("message_request").is_none());
        db.prune_messages_before(days_ago(15) / 1000).unwrap();
        assert!(message(&db, "2-req-200").is_none());
    }

    /// A synced account whose window grows gets what is missing, in the
    /// conversations it knows and in those it left out, without any hook.
    #[tokio::test]
    async fn a_larger_window_reads_the_missing_period() {
        let server = MockServer::start().await;
        let pages = [
            vec![conversation("2-a", 2, None)],
            vec![
                conversation("2-b", 40, None),
                conversation("2-c", 200, None),
            ],
        ];
        mount_list(&server, "PRIMARY_INBOX", &pages).await;
        for list in ["SECONDARY_INBOX", "ARCHIVE"] {
            mount_list(&server, list, &[vec![]]).await;
        }
        mount_messages(&server, "2-a", &[2, 30, 100]).await;
        mount_messages(&server, "2-b", &[40]).await;
        mount_the_rest(&server).await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let c = client(&server, 100);
        walk(&c, &db).poll(15).await.unwrap();
        assert!(message(&db, "2-a-2").is_some());
        for id in ["2-a-30", "2-b-40"] {
            assert!(message(&db, id).is_none(), "{id}");
        }
        // As synced by a version that did not keep the window.
        db.retain_sync_state("li", |key| !key.contains("_from_") && key != FROM_KEY)
            .unwrap();

        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        db.set_conversation_archived("li-2-a", true).unwrap();
        walk(&c, &db).poll(90).await.unwrap();
        // An archived conversation stays archived.
        for (id, archived) in [("2-a-30", true), ("2-b-40", false)] {
            assert_eq!(message(&db, id).unwrap().is_archived, archived, "{id}");
        }
        assert!(message(&db, "2-a-100").is_none());
        assert!(db.get_conversation("li-2-c").unwrap().is_none());
        assert!(runs.settled_runs().await.is_empty());
        let before = requests(&server).await;
        walk(&c, &db).poll(90).await.unwrap();
        assert_eq!(requests(&server).await - before, 1);
    }

    /// The history is not over when a conversation was read less far back, was
    /// cut, or is left to the walks: there is another pass later.
    #[tokio::test]
    async fn a_conversation_left_behind_calls_for_another_pass() {
        let rest = json!([{"before": days_ago(5), "since": days_ago(15), "history": true}]);
        let is_new = "a new conversation";
        for (key, value, over) in [
            ("nothing", String::new(), true),
            ("linkedin_native_from_2-x", days_ago(10).to_string(), false),
            ("linkedin_native_rest_2-x", rest.to_string(), false),
            (is_new, String::new(), false),
        ] {
            let server = MockServer::start().await;
            let listed = match key == is_new {
                true => vec![conversation("2-new", 0, None)],
                false => vec![],
            };
            mount_list(&server, "PRIMARY_INBOX", &[listed]).await;
            for list in ["SECONDARY_INBOX", "ARCHIVE"] {
                mount_list(&server, list, &[vec![]]).await;
            }
            let db = Database::open_in_memory().unwrap();
            for (_, done_key) in LISTS {
                db.set_sync_state("li", done_key, "1").unwrap();
            }
            db.set_sync_state("li", key, &value).unwrap();
            let c = client(&server, 100);
            run(&walk(&c, &db), 15).await.unwrap();
            let state = |key| db.get_sync_state("li", key).unwrap().is_some();
            assert_eq!((state(FROM_KEY), state(RETRY_KEY)), (over, !over), "{key}");
        }
    }

    /// Only spare requests are used, and the next poll goes on.
    #[tokio::test]
    async fn a_pass_goes_on_where_it_stopped() {
        let server = MockServer::start().await;
        let page = |id| vec![conversation(id, 40, None)];
        let pages = [page("2-a"), page("2-b"), page("2-c"), page("2-d")];
        mount_list(&server, "PRIMARY_INBOX", &pages).await;
        for list in ["SECONDARY_INBOX", "ARCHIVE"] {
            mount_list(&server, list, &[vec![]]).await;
        }
        mount_the_rest(&server).await;
        let db = Database::open_in_memory().unwrap();
        // The poll makes 5 requests, which leaves 2 of the spare half.
        walk(&client(&server, 14), &db).poll(15).await.unwrap();
        assert_eq!(requests(&server).await, 7);
        let state = || db.get_sync_state("li", PASS_KEY).unwrap();
        let pass: Pass = serde_json::from_str(&state().unwrap()).unwrap();
        assert_eq!((pass.cursor.as_deref(), pass.left_out), (Some("c2"), 2));

        walk(&client(&server, 100), &db).poll(15).await.unwrap();
        // The focused inbox, its last two pages, and the other two lists.
        assert_eq!(requests(&server).await, 7 + 5);
        assert!(state().is_none());
        assert!(db.get_sync_state("li", FROM_KEY).unwrap().is_some());
    }

    /// A cursor LinkedIn refuses stops neither the inbox nor the other lists.
    #[tokio::test]
    async fn a_refused_cursor_only_delays_the_older_conversations() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param_contains("variables", "nextCursor"))
            .respond_with(ResponseTemplate::new(400))
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        let pages = [vec![conversation("2-a", 40, None)], vec![]];
        mount_list(&server, "PRIMARY_INBOX", &pages).await;
        for list in ["SECONDARY_INBOX", "ARCHIVE"] {
            mount_list(&server, list, &[vec![]]).await;
        }
        mount_the_rest(&server).await;
        let db = Database::open_in_memory().unwrap();
        let c = client(&server, 100);
        for _ in 0..2 {
            walk(&c, &db).poll(15).await.unwrap();
        }
        assert!(c.api_report().await.is_breaking());
        assert!(c.check_limits().await.is_ok());
    }

    /// A cursor kept since the last poll may have expired: that is no change
    /// of the API, unless it happens again.
    #[tokio::test]
    async fn an_expired_cursor_is_not_reported_the_first_time() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param_contains("variables", "nextCursor"))
            .respond_with(ResponseTemplate::new(400))
            .with_priority(1)
            .expect(2)
            .mount(&server)
            .await;
        for list in ["PRIMARY_INBOX", "SECONDARY_INBOX", "ARCHIVE"] {
            mount_list(&server, list, &[vec![]]).await;
        }
        mount_the_rest(&server).await;
        let db = Database::open_in_memory().unwrap();
        let c = client(&server, 100);
        for reported in [false, true] {
            db.set_sync_state("li", RETRY_KEY, "0").unwrap();
            let pass = Pass {
                started: days_ago(0),
                oldest: days_ago(20),
                list: 0,
                cursor: Some("c1".into()),
                left_out: 0,
                requests: BTreeSet::new(),
                complete: true,
            };
            let pass = serde_json::to_string(&pass).unwrap();
            db.set_sync_state("li", PASS_KEY, &pass).unwrap();
            walk(&c, &db).poll(15).await.unwrap();
            assert_eq!(c.api_report().await.is_breaking(), reported);
            assert!(db.get_sync_state("li", PASS_KEY).unwrap().is_none());
        }
    }
}
