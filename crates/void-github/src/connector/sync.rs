use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::poll::{fatal, run_polling, PollContext, PollHealth, PollOutcome, PollSpec};

use super::done;
use crate::api::{
    repo_full_name_from_url, sso_warning, GhNotification, GitHubClient, InvalidToken,
};
use crate::reasons::label;

const NOTIFICATIONS_CURSOR_KEY: &str = "github_notifications_since";
/// `Last-Modified` of the last notifications answer (conditional requests).
const NOTIFICATIONS_LAST_MODIFIED_KEY: &str = "github_notifications_last_modified";

/// SSO organizations missing from the last notifications answer
/// (comma-separated ids).
const SSO_ORGS_KEY: &str = "github_sso_unauthorized_orgs";

/// Poll GitHub every `poll_interval_secs` on the shared loop
/// (`void_core::poll`). A rejected token ends the loop with an error so the
/// supervisor reports it, instead of failing every two minutes forever.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_sync(
    db: &Arc<Database>,
    connection_id: &str,
    client: &GitHubClient,
    reasons: &[&str],
    archive_marks_done: bool,
    poll_interval_secs: u64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    if let Err(e) = fill_missing_avatars(db, connection_id) {
        warn!(connection_id, error = %e, "could not fill in GitHub avatars");
    }
    let spec = PollSpec::new(
        format!("github:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        info!(
            connection_id,
            catching_up = ctx.catching_up,
            "polling GitHub"
        );
        let asked = poll_github(client, db, connection_id, reasons, &ctx.cancel)
            .await
            .map_err(|e| if e.is::<InvalidToken>() { fatal(e) } else { e })?;
        // After the poll: a thread with a new message is open again.
        if archive_marks_done {
            let synced = async {
                done::push(client, db, connection_id).await?;
                done::pull(client, db, connection_id).await
            };
            // The poll itself worked: this does not make it a failed one.
            match synced.await {
                Err(e) if e.is::<InvalidToken>() => return Err(fatal(e)),
                Err(e) => warn!(
                    connection_id,
                    "could not compare the archive with GitHub, will retry: {e:#}"
                ),
                Ok(()) => {}
            }
        } else {
            done::forget_all(db, connection_id)?;
        }
        // Never poll more often than GitHub's `X-Poll-Interval` asks.
        Ok(match asked {
            Some(secs) if secs > poll_interval_secs => {
                PollOutcome::NextIn(Duration::from_secs(secs))
            }
            _ => PollOutcome::Continue,
        })
    })
    .await
}

/// One GitHub poll: review requests, then notifications. The two are
/// independent: a failing search (rate limit, 422) no longer prevents the
/// notification sync. Returns GitHub's `X-Poll-Interval`, when given.
pub(super) async fn poll_github(
    client: &GitHubClient,
    db: &Arc<Database>,
    connection_id: &str,
    reasons: &[&str],
    cancel: &CancellationToken,
) -> anyhow::Result<Option<u64>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }

    // The first sync stores what is already pending (history, not news):
    // no `new_message` hook fires for it (CORE-04).
    let first_reviews = db.get_sync_state(connection_id, REVIEW_SEEN_KEY)?.is_none();
    let reviews = quiet_if(
        first_reviews,
        sync_review_requests(client, db, connection_id),
    )
    .await;
    if let Err(e) = &reviews {
        warn!(connection_id, "GitHub review-request sync failed: {e:#}");
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    // An empty inbox leaves an empty cursor; up to 1.6.0 it left none, but
    // `Last-Modified` tells that a sync completed.
    let first_notifications = db
        .get_sync_state(connection_id, NOTIFICATIONS_CURSOR_KEY)?
        .is_none()
        && db
            .get_sync_state(connection_id, NOTIFICATIONS_LAST_MODIFIED_KEY)?
            .is_none();
    let poll_interval = quiet_if(
        first_notifications,
        sync_notifications(client, db, connection_id, reasons),
    )
    .await?;
    reviews?;
    Ok(poll_interval)
}

/// Run `fut` inside `without_hooks` when `quiet`.
async fn quiet_if<F: std::future::Future>(quiet: bool, fut: F) -> F::Output {
    if quiet {
        void_core::hooks::without_hooks(fut).await
    } else {
        fut.await
    }
}

/// sync_state key: external ids of the review requests returned by the last
/// successful search. A request still listed is never inserted again, even
/// after the retention job deleted its row (which used to bring it back as
/// "new" every day while the PR stayed untouched).
const REVIEW_SEEN_KEY: &str = "github_review_requests_seen";

/// Ids stored under `key`, `None` when the key was never written.
fn load_seen(
    db: &Database,
    connection_id: &str,
    key: &str,
) -> anyhow::Result<Option<HashSet<String>>> {
    Ok(db
        .get_sync_state(connection_id, key)?
        .map(|raw| serde_json::from_str(&raw).unwrap_or_default()))
}

fn save_seen(
    db: &Database,
    connection_id: &str,
    key: &str,
    seen: &HashSet<String>,
) -> anyhow::Result<()> {
    let mut ids: Vec<&String> = seen.iter().collect();
    ids.sort();
    db.set_sync_state(connection_id, key, &serde_json::to_string(&ids)?)?;
    Ok(())
}

/// The message id for a review request listed now, or `None` when it needs
/// no new message.
///
/// A request still listed since the last search is the same request. One
/// that appears again after it left the list (the review was given, then
/// asked for again) is a new request: it gets its own message, keyed by the
/// time it was seen, instead of being dropped because the first one exists.
fn review_request_message_id(
    db: &Database,
    connection_id: &str,
    request_id: &str,
    previous: Option<&HashSet<String>>,
) -> anyhow::Result<Option<String>> {
    if previous.is_some_and(|p| p.contains(request_id)) {
        return Ok(None);
    }
    if !db.message_exists(connection_id, request_id)? {
        return Ok(Some(request_id.to_string()));
    }
    // Before the seen list existed (upgrade), a stored request is the same one.
    if previous.is_none() {
        return Ok(None);
    }
    Ok(Some(format!("{request_id}@{}", Utc::now().timestamp())))
}

async fn sync_review_requests(
    client: &GitHubClient,
    db: &Arc<Database>,
    connection_id: &str,
) -> anyhow::Result<()> {
    let (prs, complete) = client.review_requested_prs().await?;
    let previous = load_seen(db, connection_id, REVIEW_SEEN_KEY)?;
    let mut seen = HashSet::new();
    if !complete {
        // A request missing from a partial answer is not gone: without this
        // it would count as asked again once the search is complete.
        warn!(
            connection_id,
            "GitHub returned a partial list of review requests"
        );
        seen.extend(previous.iter().flatten().cloned());
    }
    for pr in prs {
        let repo_full_name = repo_full_name_from_url(&pr.repository_url)
            .unwrap_or_else(|| "unknown/unknown".to_string());

        let request_id = format!(
            "github_{connection_id}_review_{repo_full_name}_{}",
            pr.number
        );
        seen.insert(request_id.clone());
        let Some(external_id) =
            review_request_message_id(db, connection_id, &request_id, previous.as_ref())?
        else {
            continue;
        };
        let (conv_id, conv_external_id) =
            upsert_repo_conversation(db, connection_id, &repo_full_name)?;

        let body = format!(
            "Review requested: {}\n{}\nAuthor: @{}",
            pr.title, pr.html_url, pr.user.login
        );
        // The request is the event: date it when it was first seen, not by
        // the PR's last update (which can be weeks old and would make the
        // row expire at once under retention).
        let timestamp = Utc::now().timestamp();

        let msg = Message {
            sender: pr.user.login.clone(),
            sender_name: Some(pr.user.login.clone()),
            sender_avatar_url: pr
                .user
                .avatar_url
                .clone()
                .or_else(|| owner_avatar_url(&pr.user.login)),
            body: Some(body.clone()),
            timestamp,
            metadata: Some(serde_json::json!({
                "kind": "review_request",
                "pr_number": pr.number,
                "repo": repo_full_name,
                "html_url": pr.html_url,
                "pr_updated_at": pr.updated_at,
            })),
            context_id: Some(conv_external_id),
            // A notice from GitHub, whoever opened the pull request.
            is_from_me: Some(false),
            ..Message::new(
                "github",
                connection_id,
                conv_id,
                if external_id == request_id {
                    format!("{connection_id}-review-{}", pr.id)
                } else {
                    format!("{connection_id}-review-{}-{timestamp}", pr.id)
                },
                &external_id,
            )
        };
        // First: a message found stored is not tracked again.
        done::track(db, connection_id, &external_id)?;
        db.upsert_message(&msg)?;
        log_new_message(
            connection_id,
            &repo_full_name,
            "review request",
            &pr.user.login,
            &pr.title,
        );
    }
    save_seen(db, connection_id, REVIEW_SEEN_KEY, &seen)?;

    Ok(())
}

async fn sync_notifications(
    client: &GitHubClient,
    db: &Arc<Database>,
    connection_id: &str,
    reasons: &[&str],
) -> anyhow::Result<Option<u64>> {
    let since = db
        .get_sync_state(connection_id, NOTIFICATIONS_CURSOR_KEY)?
        .filter(|value| !value.is_empty());
    let last_modified = db.get_sync_state(connection_id, NOTIFICATIONS_LAST_MODIFIED_KEY)?;

    let page = client
        .notifications_since(since.as_deref(), last_modified.as_deref())
        .await?;
    if page.not_modified {
        return Ok(page.poll_interval_secs);
    }
    if let Some(warning) = new_sso_warning(db, connection_id, &page.unauthorized_orgs)? {
        warn!(connection_id, "GitHub notifications: {warning}");
    }
    let notifications = page.items;
    if page.truncated {
        warn!(
            connection_id,
            read = notifications.len(),
            oldest = notifications.last().map(|n| n.updated_at.as_str()),
            "first GitHub sync: too many unread notifications, the older ones are skipped"
        );
    }
    let mut latest_updated: Option<String> = since;

    for notification in notifications {
        // Advance the cursor for every notification (even filtered-out ones) so a
        // batch that contains only irrelevant notifications still moves `since`
        // forward instead of re-fetching the same window every poll.
        update_latest_cursor(&mut latest_updated, &notification.updated_at);

        // `review_requested` is never in `reasons`: `sync_review_requests`
        // stores those.
        if !reasons.contains(&notification.reason.as_str()) {
            continue;
        }

        // `id` names the thread: a new mention or comment in the same issue
        // or PR comes back with the same id and a newer `updated_at`. Each
        // update is its own message (it used to be dropped as a duplicate).
        let external_id = format!(
            "github_{connection_id}_notification_{}_{}",
            notification.id, notification.updated_at
        );
        if db.message_exists(connection_id, &external_id)?
            || stored_before_upgrade(db, connection_id, &notification)?
        {
            continue;
        }

        let repo_full_name = notification
            .repository
            .as_ref()
            .map(|repo| repo.full_name.clone())
            .unwrap_or_else(|| "github/mentions".to_string());

        let (conv_id, conv_external_id) =
            upsert_repo_conversation(db, connection_id, &repo_full_name)?;

        let reason_label = label(&notification.reason, &notification.subject.subject_type);
        let subject_url = notification.subject.url.clone().unwrap_or_default();
        let body = if subject_url.is_empty() {
            format!(
                "{}: {}\nReason: {}",
                reason_label, notification.subject.title, notification.reason
            )
        } else {
            format!(
                "{}: {}\nReason: {}\n{}",
                reason_label, notification.subject.title, notification.reason, subject_url
            )
        };

        let timestamp = parse_github_timestamp(&notification.updated_at);
        let sender = notification
            .repository
            .as_ref()
            .map(|repo| repo.full_name.clone())
            .unwrap_or_else(|| "github".to_string());

        let msg = Message {
            sender: sender.clone(),
            sender_name: Some(sender.clone()),
            sender_avatar_url: owner_avatar_url(&sender),
            body: Some(body.clone()),
            timestamp,
            metadata: Some(serde_json::json!({
                "kind": notification.reason,
                "subject_type": notification.subject.subject_type,
                "repo": repo_full_name,
                "subject_url": notification.subject.url,
            })),
            context_id: Some(conv_external_id),
            // A notice from GitHub, whoever opened the pull request.
            is_from_me: Some(false),
            ..Message::new(
                "github",
                connection_id,
                conv_id,
                format!(
                    "{connection_id}-notification-{}-{}",
                    notification.id,
                    parse_github_timestamp(&notification.updated_at)
                ),
                &external_id,
            )
        };
        // First: a message found stored is not tracked again.
        done::track(db, connection_id, &external_id)?;
        db.upsert_message(&msg)?;
        log_new_message(
            connection_id,
            &repo_full_name,
            reason_label,
            &sender,
            &notification.subject.title,
        );
    }

    // Written even when empty: the first sync is over.
    let latest = latest_updated.unwrap_or_default();
    db.set_sync_state(connection_id, NOTIFICATIONS_CURSOR_KEY, &latest)?;
    if let Some(value) = &page.last_modified {
        db.set_sync_state(connection_id, NOTIFICATIONS_LAST_MODIFIED_KEY, value)?;
    }

    Ok(page.poll_interval_secs)
}

/// The warning to log about SSO organizations left out, only when they
/// changed since the last answer: every answer names them.
fn new_sso_warning(
    db: &Database,
    connection_id: &str,
    orgs: &[String],
) -> anyhow::Result<Option<String>> {
    let ids = orgs.join(",");
    let known = db.get_sync_state(connection_id, SSO_ORGS_KEY)?;
    if known.unwrap_or_default() == ids {
        return Ok(None);
    }
    db.set_sync_state(connection_id, SSO_ORGS_KEY, &ids)?;
    Ok(sso_warning(orgs))
}

/// Rows written before thread updates were keyed by `updated_at` used the
/// thread id alone; the same update must not be stored twice.
fn stored_before_upgrade(
    db: &Database,
    connection_id: &str,
    notification: &GhNotification,
) -> anyhow::Result<bool> {
    let legacy = format!("github_{connection_id}_notification_{}", notification.id);
    Ok(db
        .find_message_by_external_id(connection_id, &legacy)?
        .is_some_and(|m| m.timestamp == parse_github_timestamp(&notification.updated_at)))
}

fn upsert_repo_conversation(
    db: &Arc<Database>,
    connection_id: &str,
    repo_full_name: &str,
) -> anyhow::Result<(String, String)> {
    let conv_external_id = format!("github_{connection_id}_{repo_full_name}");
    let conv_id = format!("{connection_id}-{repo_full_name}");
    let conv = Conversation {
        id: conv_id.clone(),
        connection_id: connection_id.to_string(),
        connector: "github".to_string(),
        external_id: conv_external_id.clone(),
        name: Some(repo_full_name.to_string()),
        kind: ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: owner_avatar_url(repo_full_name)
            .map(|url| serde_json::json!({ "avatar_url": url })),
    };
    db.upsert_conversation(&conv)?;
    Ok((conv_id, conv_external_id))
}

/// Picture of a user or organisation, given its login or one of its
/// repositories (`owner/repo`). GitHub serves it at a fixed address.
fn owner_avatar_url(name: &str) -> Option<String> {
    let owner = name.split('/').next()?;
    let valid = !owner.is_empty()
        && owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    valid.then(|| format!("https://github.com/{owner}.png?size=96"))
}

/// Give a picture to the messages and conversations stored without one.
fn fill_missing_avatars(db: &Database, connection_id: &str) -> anyhow::Result<()> {
    for sender in db.senders_missing_avatar(connection_id, "github")? {
        if let Some(url) = owner_avatar_url(&sender) {
            db.set_sender_avatar(connection_id, &[sender], Some(&url))?;
        }
    }
    for conv in db.list_conversations(Some(connection_id), Some("github"), i64::MAX, true)? {
        if conv.metadata.is_none() {
            let url = conv.name.as_deref().and_then(owner_avatar_url);
            db.set_conversation_avatar(&conv.id, url.as_deref())?;
        }
    }
    Ok(())
}

pub(super) fn parse_github_timestamp(value: &str) -> i64 {
    DateTime::parse_from_rfc3339(value)
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|_| Utc::now().timestamp())
}

fn update_latest_cursor(latest: &mut Option<String>, candidate: &str) {
    match latest {
        Some(current) if candidate <= current.as_str() => {}
        slot => *slot = Some(candidate.to_string()),
    }
}

fn log_new_message(connection_id: &str, repo: &str, kind: &str, sender: &str, preview: &str) {
    let preview = preview.chars().take(80).collect::<String>();
    eprintln!("[github:{connection_id}] (new) {repo} — {kind} — {sender}: {preview}");
}

#[cfg(test)]
mod loop_tests {
    use super::*;
    use crate::reasons::DEFAULT_REASONS;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A revoked token ends `run_sync` with an error (the supervisor reports
    /// it) instead of failing every interval forever.
    #[tokio::test]
    async fn a_rejected_token_ends_the_loop_with_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let client = GitHubClient::with_base_url(server.uri(), "revoked");
        let health = PollHealth::new();
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            run_sync(
                &db,
                "gh",
                &client,
                DEFAULT_REASONS,
                true,
                120,
                health.clone(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("loop ends")
        .unwrap_err();
        assert!(err.to_string().contains("invalid or expired"), "{err}");
        assert_eq!(health.status().consecutive_failures, 1);
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::reasons::DEFAULT_REASONS;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(super) async fn review_server(updated_at: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "items": [{
                    "id": 9, "number": 42, "title": "Fix bug",
                    "html_url": "https://github.com/o/r/pull/42",
                    "repository_url": "https://api.github.com/repos/o/r",
                    "user": { "login": "alice" },
                    "updated_at": updated_at
                }]
            })))
            .mount(&server)
            .await;
        server
    }

    /// POLL-16: the notification request is conditional; a `304` stores
    /// nothing and keeps the cursor.
    #[tokio::test]
    async fn an_unchanged_notification_list_is_a_free_304() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .and(wiremock::matchers::header_regex(
                "if-modified-since",
                "^Mon",
            ))
            .respond_with(ResponseTemplate::new(304).insert_header("x-poll-interval", "60"))
            .expect(1)
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.set_sync_state(
            "gh",
            NOTIFICATIONS_LAST_MODIFIED_KEY,
            "Mon, 01 Jan 2026 00:00:00 GMT",
        )
        .unwrap();
        let client = GitHubClient::with_base_url(server.uri(), "t");
        let asked = sync_notifications(&client, &db, "gh", DEFAULT_REASONS)
            .await
            .unwrap();
        assert_eq!(asked, Some(60));
        assert!(db
            .get_sync_state("gh", NOTIFICATIONS_CURSOR_KEY)
            .unwrap()
            .is_none());
    }

    /// POLL-16: a failing search does not prevent the notification sync, and
    /// the poll still reports the failure.
    #[tokio::test]
    async fn a_failing_search_does_not_block_notifications() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-reset", "1767225600"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("last-modified", "Tue, 02 Jan 2026 00:00:00 GMT")
                    .set_body_json(serde_json::json!([])),
            )
            .expect(1)
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let client = GitHubClient::with_base_url(server.uri(), "t");
        let err = poll_github(
            &client,
            &db,
            "gh",
            DEFAULT_REASONS,
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("rate limit exhausted"),
            "{err:#}"
        );
        assert_eq!(
            db.get_sync_state("gh", NOTIFICATIONS_LAST_MODIFIED_KEY)
                .unwrap()
                .as_deref(),
            Some("Tue, 02 Jan 2026 00:00:00 GMT")
        );
    }

    /// POLL-08: a review requested again after it left the list is a new
    /// message; one still listed is not.
    #[tokio::test]
    async fn a_second_review_request_on_the_same_pr_is_a_new_message() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let listed = review_server("2024-01-01T00:00:00Z").await;
        let empty = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/issues"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})),
            )
            .mount(&empty)
            .await;
        let listed = GitHubClient::with_base_url(listed.uri(), "t");
        let empty = GitHubClient::with_base_url(empty.uri(), "t");
        let count = |db: &Database| {
            db.list_messages("gh-o/r", 100, None, None)
                .unwrap()
                .iter()
                .filter(|m| m.external_id.starts_with("github_gh_review_o/r_42"))
                .count()
        };

        sync_review_requests(&listed, &db, "gh").await.unwrap();
        sync_review_requests(&listed, &db, "gh").await.unwrap();
        assert_eq!(count(&db), 1, "still listed: same request");
        sync_review_requests(&empty, &db, "gh").await.unwrap();
        sync_review_requests(&listed, &db, "gh").await.unwrap();
        assert_eq!(count(&db), 2, "requested again: a new message");
    }

    /// POLL-08: the same notification thread with a newer `updated_at` (a
    /// second mention in the same issue) is a second message.
    #[tokio::test]
    async fn each_update_of_a_notification_thread_is_a_message() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        for updated in ["2026-01-01T10:00:00Z", "2026-01-02T10:00:00Z"] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/notifications"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                        "id": "123", "reason": "mention", "updated_at": updated,
                        "subject": {"title": "Bug", "type": "Issue", "url": null},
                        "repository": {"full_name": "o/r"}
                    }])),
                )
                .mount(&server)
                .await;
            let client = GitHubClient::with_base_url(server.uri(), "t");
            sync_notifications(&client, &db, "gh", DEFAULT_REASONS)
                .await
                .unwrap();
        }
        let ids: Vec<String> = db
            .list_messages("gh-o/r", 100, None, None)
            .unwrap()
            .into_iter()
            .map(|m| m.external_id)
            .collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
    }

    /// #170: the connection's reasons are stored, the others are not, and a
    /// review request comes from the search only.
    #[tokio::test]
    async fn the_reasons_of_the_connection_are_stored() {
        let server = review_server("2026-01-01T00:00:00Z").await;
        let notification = |(id, reason, subject): &(&str, &str, &str)| {
            serde_json::json!({
                "id": id, "reason": reason, "updated_at": "2026-01-01T10:00:00Z",
                "subject": {"title": "T", "type": subject, "url": null},
                "repository": {"full_name": "o/r"}
            })
        };
        let all: Vec<_> = [
            ("1", "assign", "Issue"),
            ("2", "author", "Issue"),
            ("3", "comment", "Issue"),
            ("4", "team_mention", "PullRequest"),
            ("5", "state_change", "Issue"),
            ("6", "review_requested", "PullRequest"),
        ]
        .iter()
        .map(notification)
        .collect();
        Mock::given(path("/notifications"))
            .respond_with(ResponseTemplate::new(200).set_body_json(all))
            .mount(&server)
            .await;
        let client = GitHubClient::with_base_url(server.uri(), "t");
        for (reasons, expected) in [
            (
                DEFAULT_REASONS,
                vec![
                    "assign",
                    "author",
                    "comment",
                    "review_request",
                    "team_mention",
                ],
            ),
            (
                &["state_change"][..],
                vec!["review_request", "state_change"],
            ),
        ] {
            let db = Arc::new(Database::open_in_memory().unwrap());
            poll_github(&client, &db, "gh", reasons, &CancellationToken::new())
                .await
                .unwrap();
            let mut kinds: Vec<String> = db
                .list_messages("gh-o/r", 100, None, None)
                .unwrap()
                .into_iter()
                .map(|m| m.metadata.unwrap()["kind"].as_str().unwrap().to_string())
                .collect();
            kinds.sort();
            assert_eq!(kinds, expected);
        }
    }

    /// #172: when a later page fails, the cursor stays where it was, so the
    /// next poll reads everything again.
    #[tokio::test]
    async fn a_failing_later_page_loses_nothing() {
        let server = MockServer::start().await;
        let notification = |id: &str, updated: &str| {
            serde_json::json!([{
                "id": id, "reason": "mention", "updated_at": updated,
                "subject": {"title": "Bug", "type": "Issue", "url": null},
                "repository": {"full_name": "o/r"}
            }])
        };
        let next = format!("<{}/page2>; rel=\"next\"", server.uri());
        Mock::given(path("/notifications"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", next)
                    .insert_header("last-modified", "Fri, 02 Jan 2026 10:00:00 GMT")
                    .set_body_json(notification("2", "2026-01-02T10:00:00Z")),
            )
            .mount(&server)
            .await;
        Mock::given(path("/page2"))
            .respond_with(ResponseTemplate::new(403))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path("/page2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(notification("1", "2026-01-01T10:00:00Z")),
            )
            .mount(&server)
            .await;
        let db = Arc::new(Database::open_in_memory().unwrap());
        let client = GitHubClient::with_base_url(server.uri(), "t");
        let state = |key| db.get_sync_state("gh", key).unwrap();

        sync_notifications(&client, &db, "gh", DEFAULT_REASONS)
            .await
            .unwrap_err();
        assert_eq!(state(NOTIFICATIONS_CURSOR_KEY), None);
        assert_eq!(state(NOTIFICATIONS_LAST_MODIFIED_KEY), None);

        sync_notifications(&client, &db, "gh", DEFAULT_REASONS)
            .await
            .unwrap();
        let stored = db.list_messages("gh-o/r", 100, None, None).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(
            state(NOTIFICATIONS_CURSOR_KEY).as_deref(),
            Some("2026-01-02T10:00:00Z")
        );
    }

    /// CORE-04: the first sync stores pending review requests without firing
    /// hooks.
    #[tokio::test]
    async fn the_first_sync_is_stored_without_hooks() {
        let server = review_server("2024-01-01T00:00:00Z").await;
        Mock::given(method("GET"))
            .and(path("/notifications"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        let client = GitHubClient::with_base_url(server.uri(), "t");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);

        poll_github(
            &client,
            &db,
            "gh",
            DEFAULT_REASONS,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(db.message_exists("gh", "github_gh_review_o/r_42").unwrap());
        assert!(runs.settled_runs().await.is_empty());
    }

    /// GP-5: a request left out of a partial search answer is not a new one
    /// when it is listed again.
    #[tokio::test]
    async fn a_partial_search_does_not_repeat_review_requests() {
        let server = MockServer::start().await;
        let partial = serde_json::json!({"incomplete_results": true, "items": []});
        let db = Arc::new(Database::open_in_memory().unwrap());
        let full = review_server("2024-01-01T00:00:00Z").await;
        let full = GitHubClient::with_base_url(full.uri(), "t");
        sync_review_requests(&full, &db, "gh").await.unwrap();

        Mock::given(path("/search/issues"))
            .respond_with(ResponseTemplate::new(200).set_body_json(partial))
            .mount(&server)
            .await;
        let client = GitHubClient::with_base_url(server.uri(), "t");
        sync_review_requests(&client, &db, "gh").await.unwrap();
        sync_review_requests(&full, &db, "gh").await.unwrap();
        assert_eq!(db.list_messages("gh-o/r", 10, None, None).unwrap().len(), 1);
    }

    /// GP-4: the first sync found an empty inbox. The next notification is
    /// news, also when that sync was done by an earlier version, which left
    /// only `Last-Modified`.
    #[tokio::test]
    async fn the_first_notification_after_an_empty_inbox_fires_its_hook() {
        for earlier_version in [false, true] {
            let server = MockServer::start().await;
            Mock::given(path("/search/issues"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": []})),
                )
                .mount(&server)
                .await;
            if !earlier_version {
                Mock::given(path("/notifications"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                    .up_to_n_times(1)
                    .mount(&server)
                    .await;
            }
            Mock::given(path("/notifications"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                        "id": "1", "reason": "mention", "updated_at": "2026-01-01T10:00:00Z",
                        "subject": {"title": "Bug", "type": "Issue", "url": null},
                        "repository": {"full_name": "o/r"}
                    }])),
                )
                .mount(&server)
                .await;
            let db = Arc::new(Database::open_in_memory().unwrap());
            let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
            db.set_hook_runner(runner);
            let client = GitHubClient::with_base_url(server.uri(), "t");
            let cancel = CancellationToken::new();
            if earlier_version {
                let date = "Mon, 01 Jan 2026 00:00:00 GMT";
                db.set_sync_state("gh", NOTIFICATIONS_LAST_MODIFIED_KEY, date)
                    .unwrap();
            } else {
                poll_github(&client, &db, "gh", DEFAULT_REASONS, &cancel)
                    .await
                    .unwrap();
            }
            poll_github(&client, &db, "gh", DEFAULT_REASONS, &cancel)
                .await
                .unwrap();
            assert_eq!(runs.settled_runs().await.len(), 1, "{earlier_version}");
        }
    }

    /// POLL-02: a review request on a PR untouched for 40 days is stored
    /// once; after the retention prune deleted it, it is not inserted (and
    /// notified) again while the request is still listed.
    #[tokio::test]
    async fn a_pruned_review_request_is_not_inserted_again() {
        let server = review_server("2020-01-01T00:00:00Z").await;
        let client = GitHubClient::with_base_url(server.uri(), "t");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let id = "github_gh_review_o/r_42";

        sync_review_requests(&client, &db, "gh").await.unwrap();
        let stored = db.find_message_by_external_id("gh", id).unwrap().unwrap();
        assert!(
            stored.timestamp > Utc::now().timestamp() - 60,
            "dated when first seen, not by the PR's last update"
        );

        db.prune_messages_before(i64::MAX).unwrap();
        sync_review_requests(&client, &db, "gh").await.unwrap();
        assert!(!db.message_exists("gh", id).unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #169: logged once, and again when the organizations change.
    #[test]
    fn the_sso_warning_is_logged_once() {
        let db = Database::open_in_memory().unwrap();
        let logged = |orgs: &[&str]| {
            let orgs: Vec<String> = orgs.iter().map(|o| o.to_string()).collect();
            new_sso_warning(&db, "gh", &orgs).unwrap().is_some()
        };
        assert!(!logged(&[]));
        assert!(logged(&["11", "22"]));
        assert!(!logged(&["11", "22"]));
        assert!(logged(&["11"]));
        assert!(!logged(&[]), "authorized");
        assert!(logged(&["11"]));
    }

    #[test]
    fn update_latest_cursor_keeps_newest_timestamp() {
        let mut latest = Some("2024-01-01T00:00:00Z".to_string());
        update_latest_cursor(&mut latest, "2024-01-02T00:00:00Z");
        assert_eq!(latest.as_deref(), Some("2024-01-02T00:00:00Z"));

        update_latest_cursor(&mut latest, "2023-12-31T00:00:00Z");
        assert_eq!(latest.as_deref(), Some("2024-01-02T00:00:00Z"));
    }

    #[test]
    fn repo_full_name_parsed_for_search_issue() {
        use crate::api::GhSearchIssue;
        let issue = GhSearchIssue {
            id: 1,
            number: 7,
            title: "Fix".to_string(),
            html_url: "https://github.com/o/r/pull/7".to_string(),
            repository_url: "https://api.github.com/repos/o/r".to_string(),
            user: crate::api::GhSearchUser {
                login: "alice".to_string(),
                avatar_url: None,
            },
            updated_at: "2024-01-01T00:00:00Z".to_string(),
        };
        assert_eq!(
            repo_full_name_from_url(&issue.repository_url).as_deref(),
            Some("o/r")
        );
    }

    #[test]
    fn owners_have_a_picture_address() {
        let url = Some("https://github.com/octo-org.png?size=96".to_string());
        assert_eq!(owner_avatar_url("octo-org"), url);
        assert_eq!(owner_avatar_url("octo-org/repo.rs"), url);
        assert_eq!(owner_avatar_url("dependabot[bot]"), None);
        assert_eq!(owner_avatar_url(""), None);
    }

    #[test]
    fn stored_messages_and_repositories_get_their_picture() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_conversation(&Conversation {
            id: "gh-octo/r".into(),
            connection_id: "gh".into(),
            connector: "github".into(),
            external_id: "github_gh_octo/r".into(),
            name: Some("octo/r".into()),
            kind: ConversationKind::Channel,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        })
        .unwrap();
        db.upsert_message(&Message {
            sender: "octo/r".into(),
            ..Message::new("github", "gh", "gh-octo/r", "m", "m")
        })
        .unwrap();
        fill_missing_avatars(&db, "gh").unwrap();
        let url = "https://github.com/octo.png?size=96";
        let msg = db.get_message("m").unwrap().unwrap();
        assert_eq!(msg.sender_avatar_url.as_deref(), Some(url));
        let conv = db.get_conversation("gh-octo/r").unwrap().unwrap();
        assert_eq!(conv.metadata.unwrap()["avatar_url"], url);
    }
}
