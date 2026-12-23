//! Received invitations to connect, through Unipile. See [`invitations`].

use std::collections::HashSet;

use void_core::db::Database;

use super::invitations::{self, Invitation, EVERY_MS};
use crate::api::{UnipileClient, UnipileInvitation};

const NEXT_KEY: &str = "linkedin_invitations_next_ms";
const DONE_KEY: &str = "linkedin_invitations_done";
const PAGE_LIMIT: u32 = 100;
const MAX_PAGES: usize = 10;

/// Read the invitations every [`EVERY_MS`]. Returns whether they were read.
pub(super) async fn sync(
    client: &UnipileClient,
    account_id: &str,
    db: &Database,
    connection_id: &str,
) -> anyhow::Result<bool> {
    let now = chrono::Utc::now().timestamp_millis();
    let next = db.get_sync_state(connection_id, NEXT_KEY)?;
    if next.is_some_and(|n| n.parse::<i64>().is_ok_and(|n| n > now)) {
        return Ok(false);
    }
    // Before the request: one that fails waits for its turn too.
    db.set_sync_state(connection_id, NEXT_KEY, &(now + EVERY_MS).to_string())?;

    let walk = walk(client, account_id, db, connection_id);
    if db.get_sync_state(connection_id, DONE_KEY)?.is_some() {
        walk.await?;
        return Ok(true);
    }
    void_core::hooks::without_hooks(walk).await?;
    db.set_sync_state(connection_id, DONE_KEY, "1")?;
    Ok(true)
}

async fn walk(
    client: &UnipileClient,
    account_id: &str,
    db: &Database,
    connection_id: &str,
) -> anyhow::Result<()> {
    let mut listed = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = client
            .list_received_invitations(account_id, cursor.as_deref(), PAGE_LIMIT)
            .await?;
        for item in page.items {
            let invitation = read(item);
            invitations::store(db, connection_id, &invitation)?;
            listed.insert(invitation.id);
        }
        let next = page.cursor.filter(|c| !c.is_empty());
        if next.is_none() {
            return invitations::end_unlisted(db, connection_id, &listed);
        }
        if next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(())
}

fn read(item: UnipileInvitation) -> Invitation {
    let text = |s: Option<String>| s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let from = item.inviter.unwrap_or_default();
    Invitation {
        id: item.id,
        secret: text(item.specifics.and_then(|s| s.shared_secret)),
        member_id: text(from.inviter_id),
        name: text(from.inviter_name),
        headline: text(from.inviter_description),
        profile_url: text(from.inviter_public_identifier)
            .map(|id| format!("https://www.linkedin.com/in/{id}")),
        // Unipile does not give it here.
        avatar_url: None,
        note: text(item.invitation_text),
        sent_at: item
            .parsed_datetime
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .map(|at| at.timestamp()),
        mutual: None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::sync::poll_tests::client;
    use super::*;
    use crate::error::LinkedInError;
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn item(id: &str) -> Value {
        json!({"object": "InvitationReceived", "id": id, "date": "2 days ago",
               "invited_user": null, "invitation_text": null,
               "parsed_datetime": "2026-03-14T10:12:34.000Z",
               "inviter": {"inviter_name": "Bob Lee", "inviter_id": "ACoBOB",
                           "inviter_public_identifier": "bob", "inviter_description": null},
               "specifics": {"provider": "LINKEDIN", "shared_secret": "s3cret"}})
    }

    async fn mount(server: &MockServer, body: Value) {
        Mock::given(method("GET"))
            .and(path("/api/v1/users/invite/received"))
            .and(query_param("account_id", "acc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn invitations_come_and_go() {
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let c = client(&server);
        let again = || db.set_sync_state("li", NEXT_KEY, "0").unwrap();
        let ids = || {
            let mut ids: Vec<_> = invitations::pending(&db, Some("li")).unwrap();
            ids.sort_by(|a, b| a.id.cmp(&b.id));
            ids.into_iter().map(|c| c.id).collect::<Vec<_>>()
        };

        mount(&server, json!({"items": [item("1")], "cursor": null})).await;
        assert!(sync(&c, "acc", &db, "li").await.unwrap());
        // Not at every poll.
        assert!(!sync(&c, "acc", &db, "li").await.unwrap());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(ids(), ["li-invitation-1"]);
        assert!(runs.settled_runs().await.is_empty(), "the first import");

        server.reset().await;
        mount(&server, json!({"items": [item("2")]})).await;
        again();
        sync(&c, "acc", &db, "li").await.unwrap();
        assert_eq!(ids(), ["li-invitation-2"]);
        assert_eq!(runs.settled_runs().await, ["li-invitation-2-message"]);

        // An answer void does not know ends nothing.
        server.reset().await;
        mount(&server, json!({"invitations": []})).await;
        again();
        let err = sync(&c, "acc", &db, "li").await.unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(LinkedInError::Decode(_))));
        assert_eq!(ids(), ["li-invitation-2"]);
    }

    #[tokio::test]
    async fn an_answer_is_sent_once() {
        for status in [200, 422, 503] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/api/v1/users/invite/received/1"))
                .and(body_json(
                    json!({"provider": "LINKEDIN", "account_id": "acc",
                    "shared_secret": "s3cret", "action": "decline"}),
                ))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let answer = client(&server)
                .answer_invitation("acc", "1", "s3cret", false)
                .await;
            let expected = match status {
                200 => answer.is_ok(),
                422 => matches!(answer, Err(LinkedInError::Rejected(_))),
                _ => matches!(answer, Err(LinkedInError::Unconfirmed(_))),
            };
            assert!(expected, "{status}: {answer:?}");
        }
    }
}
