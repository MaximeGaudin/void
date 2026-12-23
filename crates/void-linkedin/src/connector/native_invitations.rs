//! Received invitations to connect, without Unipile. See [`invitations`].

use std::collections::HashSet;

use super::invitations::{self, Invitation};
use super::native::Walk;
use crate::voyager::{ReceivedInvitation, INVITATIONS_PER_PAGE};

/// More than that is not read, and nothing is then taken out of the inbox.
const MAX_PAGES: usize = 10;

/// Whether the last listing ended before the number LinkedIn announced.
const SHORT_KEY: &str = "linkedin_native_invitations_short";

pub(super) async fn walk(ctx: &Walk<'_>) -> anyhow::Result<()> {
    let mut listed = HashSet::new();
    // Whether every pending invitation was seen.
    let mut complete = false;
    let mut all_read = true;
    let mut start = 0;
    let mut total = None;
    let was_short = ctx.number(SHORT_KEY)? == Some(1);
    let mut short = false;
    for _ in 0..MAX_PAGES {
        let page = ctx.client.invitations(start).await?;
        let count = page.elements.len() + page.skipped;
        all_read &= page.skipped == 0;
        // Newsletters, pages and events have their own invitations.
        for view in page.elements.iter().filter(|v| v.is_connection()) {
            let Some(mut invitation) = read(&view.invitation) else {
                all_read = false;
                continue;
            };
            invitation.mutual = view.mutual_connections();
            invitations::store(ctx.db, ctx.connection_id, &invitation)?;
            listed.insert(invitation.id);
        }
        start += count;
        let announced = page.metadata.total.and_then(|t| usize::try_from(t).ok());
        total = announced.or(total);
        if count == 0 {
            short = total.is_some_and(|t| t > start);
            // LinkedIn may count some it never lists: twice is then the end.
            complete = !short || start > 0 && was_short;
            break;
        }
        // A short page may not be the last one: only the total says so.
        if count < INVITATIONS_PER_PAGE && total.is_some_and(|t| t >= count && start >= t) {
            complete = true;
            break;
        }
    }
    if short != was_short {
        ctx.set_number(SHORT_KEY, i64::from(short))?;
    }
    if complete && all_read {
        invitations::end_unlisted(ctx.db, ctx.connection_id, &listed)?;
    }
    Ok(())
}

fn read(received: &ReceivedInvitation) -> Option<Invitation> {
    let id = received.id();
    if id.is_empty() {
        return None;
    }
    let text = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let from = &received.from_member;
    Some(Invitation {
        id: id.to_string(),
        secret: received.shared_secret.clone().filter(|s| !s.is_empty()),
        member_id: text(from.id()),
        name: text(&format!(
            "{} {}",
            from.first_name.trim(),
            from.last_name.trim()
        )),
        headline: from.occupation.as_deref().and_then(text),
        profile_url: from.profile_url(),
        avatar_url: from.avatar_url(),
        note: received.message.as_deref().and_then(text),
        sent_at: received.sent_time.map(|ms| ms / 1000),
        mutual: None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::native::tests::{client, walk as walk_of};
    use super::*;
    use serde_json::{json, Value};
    use void_core::db::Database;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn view(id: u32) -> Value {
        json!({"invitation": {
            "entityUrn": format!("urn:li:fs_relInvitation:{id}"),
            "sharedSecret": "s", "sentTime": 1_750_000_000_000_i64,
            "fromMember": {"entityUrn": "urn:li:fs_miniProfile:ACoBOB", "firstName": "Bob",
                           "lastName": "Lee", "publicIdentifier": "bob"}}})
    }

    async fn mount(server: &MockServer, start: usize, elements: Vec<Value>, total: Option<usize>) {
        Mock::given(method("GET"))
            .and(path("/voyager/api/relationships/invitationViews"))
            .and(query_param("q", "receivedInvitation"))
            .and(query_param("start", start.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "elements": elements, "paging": {"start": start, "total": total}})))
            .mount(server)
            .await;
    }

    /// The ids still pending after one more listing.
    async fn pending_after(db: &Database, server: &MockServer) -> Vec<String> {
        let c = client(server, 100);
        walk(&walk_of(&c, db)).await.unwrap();
        server.reset().await;
        let mut ids: Vec<_> = invitations::pending(db, Some("li"))
            .unwrap()
            .into_iter()
            .map(|c| c.id.replace("li-invitation-", ""))
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn only_a_complete_listing_ends_an_invitation() {
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        let mut newsletter = view(9);
        newsletter["genericInvitationType"] = json!("CONTENT_SERIES");
        mount(&server, 0, vec![view(1), view(2), newsletter], Some(3)).await;
        assert_eq!(pending_after(&db, &server).await, ["1", "2"]);

        // Something could not be read, or is missing: nothing is concluded.
        mount(&server, 0, vec![view(1), json!({})], Some(2)).await;
        assert_eq!(pending_after(&db, &server).await, ["1", "2"]);
        mount(&server, 0, vec![], Some(2)).await;
        assert_eq!(pending_after(&db, &server).await, ["1", "2"]);

        // Without a total, up to an empty page.
        mount(&server, 0, vec![view(1)], None).await;
        mount(&server, 1, vec![view(3)], None).await;
        mount(&server, 2, vec![], None).await;
        assert_eq!(pending_after(&db, &server).await, ["1", "3"]);
        mount(&server, 0, vec![], Some(0)).await;
        assert!(pending_after(&db, &server).await.is_empty());
    }

    /// An empty page before the announced end may be a failure of LinkedIn, or
    /// all there is.
    #[tokio::test]
    async fn an_early_end_is_believed_the_second_time() {
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        let listing = async |ids: &[u32], total| {
            let views = ids.iter().map(|id| view(*id)).collect();
            mount(&server, 0, views, total).await;
            mount(&server, ids.len(), vec![], None).await;
            pending_after(&db, &server).await
        };
        assert_eq!(listing(&[1, 2, 3], Some(3)).await, ["1", "2", "3"]);
        assert_eq!(listing(&[1], Some(3)).await, ["1", "2", "3"]);
        // A whole listing in between: it starts over.
        assert_eq!(listing(&[1, 2, 3], Some(3)).await, ["1", "2", "3"]);
        assert_eq!(listing(&[1], Some(3)).await, ["1", "2", "3"]);
        assert_eq!(listing(&[1], Some(3)).await, ["1"]);
    }

    #[tokio::test]
    async fn a_failed_listing_ends_nothing() {
        let server = MockServer::start().await;
        let db = Database::open_in_memory().unwrap();
        mount(&server, 0, vec![view(1)], None).await;
        Mock::given(method("GET"))
            .and(query_param("start", "1"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let c = client(&server, 100);
        assert!(walk(&walk_of(&c, &db)).await.is_err());
        assert_eq!(invitations::pending(&db, None).unwrap().len(), 1);
    }
}
