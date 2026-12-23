use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::poll::{run_polling, PollContext, PollHealth, PollOutcome, PollSpec};
use void_core::progress::BackfillProgress;

/// sync_state key: time of the last complete poll (absent until the first).
const LAST_SYNC_KEY: &str = "gn_last_sync";

use crate::api::{article_key, sanitize_id, strip_html, GoogleNewsClient, RssItem};

/// What one Google News connection searches for.
pub(super) struct Searches<'a> {
    pub connection_id: &'a str,
    pub keywords: &'a [String],
    pub when: &'a str,
    pub language: &'a str,
    pub country: &'a str,
}

/// Poll Google News every `poll_interval_secs` on the shared loop
/// (`void_core::poll`).
pub(super) async fn run_sync(
    db: &Arc<Database>,
    client: &GoogleNewsClient,
    searches: &Searches<'_>,
    poll_interval_secs: u64,
    health: PollHealth,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let connection_id = searches.connection_id;
    let spec = PollSpec::new(
        format!("googlenews:{connection_id}"),
        Duration::from_secs(poll_interval_secs),
    )
    .persist_in(Arc::clone(db), connection_id);
    run_polling(spec, cancel, health, |ctx: PollContext| async move {
        if ctx.catching_up {
            info!(connection_id, "Google News sync catching up");
        } else {
            info!(connection_id, "polling Google News");
        }
        poll_keywords(client, db, searches, &ctx.cancel, ctx.catching_up).await?;
        Ok(PollOutcome::Continue)
    })
    .await
}

fn ensure_feed_conversation(db: &Arc<Database>, connection_id: &str) -> anyhow::Result<()> {
    let conv_external_id = format!("googlenews_{connection_id}_feed");
    let conv = Conversation {
        id: format!("{connection_id}-feed"),
        connection_id: connection_id.to_string(),
        connector: "googlenews".to_string(),
        external_id: conv_external_id,
        name: Some("Google News".to_string()),
        kind: ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&conv)?;
    Ok(())
}

/// sync_state key: article ids returned by the last poll.
const SEEN_KEY: &str = "gn_seen";

/// Article ids of the last successful search, per keyword.
type Seen = std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;

/// Key of the ids stored before they were kept per keyword.
const ANY_KEYWORD: &str = "";

fn load_seen(db: &Database, connection_id: &str) -> anyhow::Result<Seen> {
    let Some(raw) = db.get_sync_state(connection_id, SEEN_KEY)? else {
        return Ok(Seen::new());
    };
    Ok(serde_json::from_str(&raw)
        .or_else(|_| {
            serde_json::from_str(&raw).map(|ids| Seen::from([(ANY_KEYWORD.to_string(), ids)]))
        })
        .unwrap_or_default())
}

fn save_seen(db: &Database, connection_id: &str, seen: &Seen) -> anyhow::Result<()> {
    db.set_sync_state(connection_id, SEEN_KEY, &serde_json::to_string(seen)?)?;
    Ok(())
}

/// One Google News poll: store the new articles of every keyword.
///
/// The first poll of a connection stores what is already there (history,
/// not news): it runs inside `without_hooks` so no `new_message` hook fires
/// for it (CORE-04).
pub(super) async fn poll_keywords(
    client: &GoogleNewsClient,
    db: &Arc<Database>,
    searches: &Searches<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<()> {
    let first_run = db
        .get_sync_state(searches.connection_id, LAST_SYNC_KEY)?
        .is_none();
    let poll = poll_keywords_stored(client, db, searches, cancel, show_progress);
    if first_run {
        void_core::hooks::without_hooks(poll).await
    } else {
        poll.await
    }
}

async fn poll_keywords_stored(
    client: &GoogleNewsClient,
    db: &Arc<Database>,
    searches: &Searches<'_>,
    cancel: &CancellationToken,
    show_progress: bool,
) -> anyhow::Result<()> {
    let Searches {
        connection_id,
        keywords,
        when,
        language,
        country,
    } = *searches;
    // No keywords configured: nothing to search for.
    let searches = keywords.iter().map(String::as_str);

    let conv_id = format!("{connection_id}-feed");

    let mut progress = show_progress.then(|| {
        BackfillProgress::new(&format!("googlenews:{connection_id}"), "articles")
            .with_secondary("ingested")
    });

    let mut previous = load_seen(db, connection_id)?;
    let previously_seen: HashSet<String> = previous.values().flatten().cloned().collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut found = Seen::new();
    let mut searched = 0usize;
    let mut failed = 0usize;
    let mut last_error: Option<anyhow::Error> = None;
    for keyword in searches {
        if cancel.is_cancelled() {
            break;
        }

        searched += 1;
        let items = match client.search(keyword, when, language, country).await {
            Ok(items) => items,
            Err(e) => {
                warn!(keyword, error = %e, "Google News search failed");
                failed += 1;
                last_error = Some(e);
                // It returned nothing: keep what it had, so its articles are
                // not taken for new ones next time.
                for key in [keyword, ANY_KEYWORD] {
                    if let Some(ids) = previous.remove(key) {
                        found.insert(key.to_string(), ids);
                    }
                }
                continue;
            }
        };

        let ids = found.entry(keyword.to_string()).or_default();
        for item in items {
            if cancel.is_cancelled() {
                break;
            }

            let Some(stable) = item.stable_id() else {
                continue;
            };
            let gid = article_key(stable);
            let external_id = format!("googlenews_{connection_id}_{gid}");
            // Rows stored before keys were made collision-free.
            let legacy = sanitize_id(stable);
            let legacy_external_id = format!("googlenews_{connection_id}_{legacy}");

            if let Some(ref mut p) = progress {
                p.inc(1);
            }

            // Seen in the previous results: already stored once, even if
            // retention has deleted the row since (an article older than
            // `retention_days` would otherwise come back every day).
            ids.insert(gid.clone());
            let first_sight = seen.insert(gid.clone())
                && !previously_seen.contains(&gid)
                && !previously_seen.contains(&legacy);
            if !first_sight
                || db.message_exists(connection_id, &external_id)?
                || (legacy != gid && db.message_exists(connection_id, &legacy_external_id)?)
            {
                continue;
            }

            let msg = build_message(&item, connection_id, &conv_id, &gid, keyword);
            // Re-asserted before every insert: the daily retention prune
            // deletes a conversation left empty.
            ensure_feed_conversation(db, connection_id)?;
            db.upsert_message(&msg)?;

            let when_str = chrono::DateTime::from_timestamp(msg.timestamp, 0)
                .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            let source = item.source_name().unwrap_or("Google News");
            let title = item.title.as_deref().unwrap_or("(untitled)");
            eprintln!("[googlenews:{connection_id}] {when_str} (new) {source} — {title}");

            if let Some(ref mut p) = progress {
                p.inc_secondary(1);
            }
        }
    }

    if let Some(p) = progress {
        p.finish();
    }

    // One failing keyword is skipped; all of them failing is a failed poll
    // (network down, blocked), reported to the loop and `health_check`.
    if let Some(e) = last_error {
        if failed == searched {
            return Err(e.context("every Google News search failed"));
        }
    }

    if !cancel.is_cancelled() {
        save_seen(db, connection_id, &found)?;
        db.set_sync_state(
            connection_id,
            LAST_SYNC_KEY,
            &chrono::Utc::now().timestamp().to_string(),
        )?;
    }

    Ok(())
}

/// Whether `snippet` holds nothing beyond the article title and source.
fn repeats_title_and_source(snippet: &str, title: &str, source: &str) -> bool {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let known: std::collections::HashSet<String> =
        words(title).into_iter().chain(words(source)).collect();
    words(snippet).iter().all(|w| known.contains(w))
}

fn build_message(
    item: &RssItem,
    connection_id: &str,
    conv_id: &str,
    gid: &str,
    keyword: &str,
) -> Message {
    let title = item.title.as_deref().unwrap_or("(untitled)");
    let source = item.source_name().unwrap_or("Google News");
    let link = item.link.as_deref().unwrap_or("").to_string();
    // Google's description is usually just `<a>Title</a>&nbsp;<font>Source</font>`:
    // keep it only when it says something the title and source do not.
    let snippet = item
        .description
        .as_deref()
        .map(strip_html)
        .filter(|s| !s.is_empty())
        .filter(|s| !repeats_title_and_source(s, title, source));

    let timestamp = item
        .pub_date
        .as_deref()
        .and_then(parse_pub_date)
        .unwrap_or_else(|| chrono::Utc::now().timestamp());

    let mut body = format!("{title}\n{source}");
    if !link.is_empty() {
        body.push('\n');
        body.push_str(&link);
    }
    if let Some(ref s) = snippet {
        body.push('\n');
        body.push_str(s);
    }

    let metadata = serde_json::json!({
        "link": link,
        "source": source,
        "guid": item.stable_id().unwrap_or(""),
        "keyword": keyword,
    });

    Message {
        sender: source.to_string(),
        sender_name: Some(source.to_string()),
        body: Some(body),
        timestamp,
        metadata: Some(metadata),
        ..Message::new(
            "googlenews",
            connection_id,
            conv_id,
            format!("{connection_id}-{gid}"),
            format!("googlenews_{connection_id}_{gid}"),
        )
    }
}

/// Parse an RSS `pubDate` (RFC 2822) into a Unix timestamp.
fn parse_pub_date(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(raw)
        .ok()
        .map(|dt| dt.timestamp())
}

#[cfg(test)]
mod poll_tests {
    use super::*;
    use crate::api::GoogleNewsClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(super) fn rss(items: &[(&str, &str)]) -> String {
        let items: String = items
            .iter()
            .map(|(guid, title)| {
                format!(
                    "<item><title>{title}</title><link>https://news.example/{guid}</link>\
                     <guid isPermaLink=\"false\">{guid}</guid>\
                     <pubDate>{}</pubDate><source url=\"https://src\">Src</source></item>",
                    chrono::Utc::now().to_rfc2822()
                )
            })
            .collect();
        format!("<rss version=\"2.0\"><channel><title>x</title>{items}</channel></rss>")
    }

    pub(super) async fn gn_server(items: &[(&str, &str)]) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rss/search"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(rss(items), "application/xml"))
            .mount(&server)
            .await;
        server
    }

    pub(super) fn client(server: &MockServer) -> GoogleNewsClient {
        GoogleNewsClient::with_base_url(format!("{}/rss/search", server.uri()))
    }

    pub(super) fn searches(keywords: &[String]) -> Searches<'_> {
        Searches {
            connection_id: "gn",
            keywords,
            when: "",
            language: "en",
            country: "US",
        }
    }

    /// CORE-04: the first poll stores the current results without firing
    /// hooks; an article that appears later fires one.
    #[tokio::test]
    async fn the_first_poll_is_stored_without_hooks() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let keywords = vec!["rust".to_string()];
        let cancel = CancellationToken::new();

        let server = gn_server(&[("AAA", "Old")]).await;
        poll_keywords(&client(&server), &db, &searches(&keywords), &cancel, false)
            .await
            .unwrap();
        assert!(runs.settled_runs().await.is_empty());

        let server = gn_server(&[("AAA", "Old"), ("BBB", "New")]).await;
        poll_keywords(&client(&server), &db, &searches(&keywords), &cancel, false)
            .await
            .unwrap();
        assert_eq!(runs.settled_runs().await, vec!["gn-BBB".to_string()]);
    }

    /// POLL-02: an article still returned by the search is not inserted (and
    /// notified) again after the retention prune deleted its row.
    #[tokio::test]
    async fn a_pruned_article_still_in_the_results_is_not_inserted_again() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keywords = vec!["rust".to_string()];
        let cancel = CancellationToken::new();
        let server = gn_server(&[("OLD", "Old news")]).await;

        poll_keywords(&client(&server), &db, &searches(&keywords), &cancel, false)
            .await
            .unwrap();
        db.prune_messages_before(i64::MAX).unwrap();
        poll_keywords(&client(&server), &db, &searches(&keywords), &cancel, false)
            .await
            .unwrap();
        assert!(!db.message_exists("gn", "googlenews_gn_OLD").unwrap());
    }

    /// POLL-01: the retention prune deletes the empty feed conversation; the
    /// next article must still be stored.
    #[tokio::test]
    async fn an_article_after_the_retention_prune_is_still_stored() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let keywords = vec!["rust".to_string()];
        let cancel = CancellationToken::new();

        let server = gn_server(&[("AAA", "First")]).await;
        poll_keywords(&client(&server), &db, &searches(&keywords), &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("gn", "googlenews_gn_AAA").unwrap());
        db.prune_messages_before(i64::MAX).unwrap();

        let server = gn_server(&[("BBB", "Second")]).await;
        poll_keywords(&client(&server), &db, &searches(&keywords), &cancel, false)
            .await
            .unwrap();
        assert!(db.message_exists("gn", "googlenews_gn_BBB").unwrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snippet_that_repeats_title_and_source_is_dropped() {
        assert!(repeats_title_and_source(
            "Big AI breakthrough Le Monde",
            "Big AI breakthrough - Le Monde",
            "Le Monde"
        ));
        assert!(!repeats_title_and_source(
            "Researchers trained a model on 10x less data",
            "Big AI breakthrough - Le Monde",
            "Le Monde"
        ));
    }
    use crate::api::{Guid, Source};

    fn make_item(id: &str, title: &str) -> RssItem {
        RssItem {
            title: Some(title.to_string()),
            link: Some("https://news.google.com/articles/abc".to_string()),
            guid: Some(Guid {
                value: id.to_string(),
            }),
            pub_date: Some("Mon, 09 Jun 2025 12:00:00 GMT".to_string()),
            description: Some("<a href=\"x\">A snippet</a>".to_string()),
            source: Some(Source {
                url: Some("https://www.lemonde.fr".to_string()),
                name: "Le Monde".to_string(),
            }),
        }
    }

    #[test]
    fn build_message_sets_ids_and_fields() {
        let item = make_item("CBMiQWh0", "Breaking AI news - Le Monde");
        let msg = build_message(&item, "gn", "gn-feed", "CBMiQWh0", "ai");
        assert_eq!(msg.id, "gn-CBMiQWh0");
        assert_eq!(msg.external_id, "googlenews_gn_CBMiQWh0");
        assert_eq!(msg.conversation_id, "gn-feed");
        assert_eq!(msg.connector, "googlenews");
        assert_eq!(msg.sender, "Le Monde");
        let body = msg.body.as_ref().unwrap();
        assert!(body.contains("Breaking AI news"));
        assert!(body.contains("Le Monde"));
        assert!(body.contains("A snippet"));
        let meta = msg.metadata.unwrap();
        assert_eq!(meta["keyword"], "ai");
        assert_eq!(meta["source"], "Le Monde");
    }

    #[test]
    fn pub_date_parses_rfc2822() {
        let ts = parse_pub_date("Mon, 09 Jun 2025 12:00:00 GMT").unwrap();
        // 2025-06-09T12:00:00Z
        assert_eq!(ts, 1_749_470_400);
    }

    #[test]
    fn pub_date_invalid_returns_none() {
        assert!(parse_pub_date("not a date").is_none());
    }

    #[test]
    fn build_message_tolerates_missing_fields() {
        let item = RssItem {
            guid: Some(Guid {
                value: "X".to_string(),
            }),
            ..Default::default()
        };
        let msg = build_message(&item, "gn", "gn-feed", "X", "rust");
        assert_eq!(msg.sender, "Google News");
        assert!(msg.body.as_ref().unwrap().contains("(untitled)"));
    }
}
