//! Profile pictures of WhatsApp senders and chats.
//!
//! WhatsApp hands out a signed picture URL that expires, one request per
//! person or group. A background task fetches the missing ones and renews the
//! others before they expire (see `void_core::avatars`).
//!
//! wa-rs 0.2 declares `Event::PictureUpdate` but never emits it: a changed
//! picture shows up at the next renewal, `MAX_AGE_SECS` at the latest.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use void_core::avatars::{self, Round, Usage};
use void_core::db::Database;
use wa_rs::client::Client;
use wa_rs::request::IqError;
use wa_rs::Jid;

use super::jid_alias;
use super::send::parse_jid;

/// Time between two rounds, and before the first one.
const ROUND_INTERVAL: Duration = Duration::from_secs(10 * 60);
const FIRST_ROUND_DELAY: Duration = Duration::from_secs(30);
/// Requests per round and the pause between two of them.
const MAX_REQUESTS_PER_ROUND: usize = 60;
const REQUEST_SPACING: Duration = Duration::from_secs(1);

/// `123:4@lid` is device 4 of `123@lid`; pictures belong to the account.
fn without_device(jid: &str) -> String {
    match jid.split_once('@') {
        Some((user, server)) => {
            let user = user.split(':').next().unwrap_or(user);
            format!("{user}@{server}")
        }
        None => jid.to_string(),
    }
}

/// One key per person: the phone JID when the LID's is known. `None` for what
/// has no picture (status broadcasts, newsletters, an unknown sender).
fn person_key(db: &Database, connection_id: &str, jid: &str) -> Option<String> {
    let jid = without_device(jid);
    if jid.ends_with("@lid") {
        return Some(jid_alias::lookup(db, connection_id, &jid).unwrap_or(jid));
    }
    (jid.ends_with("@s.whatsapp.net") || jid.ends_with("@g.us")).then_some(jid)
}

/// The picture URL already known for `jid`, for a message being stored.
pub(super) fn cached_url(db: &Database, connection_id: &str, jid: &str) -> Option<String> {
    avatars::cached_url(db, connection_id, &person_key(db, connection_id, jid)?)
}

/// Everyone seen in the stored messages, most recent first, then the chats.
fn usages(db: &Database, connection_id: &str) -> anyhow::Result<Vec<Usage>> {
    let mut order = Vec::new();
    let mut found: HashMap<String, Usage> = HashMap::new();
    let mut add = |jid: &str, sender: Option<String>, conversation: Option<String>| {
        let Some(key) = person_key(db, connection_id, jid) else {
            return;
        };
        let usage = found.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Usage {
                key,
                ..Usage::default()
            }
        });
        // Ask about the LID when there is one.
        if usage.ask.is_empty() || jid.ends_with("@lid") {
            usage.ask = without_device(jid);
        }
        usage.senders.extend(sender);
        usage.conversations.extend(conversation);
    };
    for sender in db.list_senders(connection_id)? {
        add(&sender, Some(sender.clone()), None);
    }
    for conv in db.list_conversations(Some(connection_id), Some("whatsapp"), i64::MAX, true)? {
        add(&conv.external_id, None, Some(conv.id));
    }
    Ok(order
        .into_iter()
        .filter_map(|key| found.remove(&key))
        .collect())
}

/// Ask WhatsApp for the thumbnail URL. "No picture" and "not allowed to see
/// it" are answers, not errors.
async fn fetch_url(client: &Client, jid: Jid) -> anyhow::Result<Option<String>> {
    match client.contacts().get_profile_picture(&jid, true).await {
        Ok(picture) => Ok(picture.map(|p| p.url)),
        Err(e) if is_no_picture(&e) => {
            debug!(error = %e, "no WhatsApp profile picture");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn is_no_picture(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<IqError>(),
        Some(
            IqError::ServerError {
                code: 401 | 403 | 404 | 410,
                ..
            } | IqError::ParseError(_)
        )
    )
}

async fn run_round<F, Fut>(
    db: &Database,
    connection_id: &str,
    round: Round,
    fetch: F,
) -> anyhow::Result<usize>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<String>>>,
{
    let usages = usages(db, connection_id)?;
    avatars::run_round(db, connection_id, usages, round, fetch).await
}

/// Keep the pictures up to date until sync is cancelled. Spawned once per
/// `start_sync`, like the presence refresher.
pub(super) fn spawn_refresher(
    client_holder: Arc<Mutex<Option<Arc<Client>>>>,
    db: Arc<Database>,
    connection_id: String,
    cancel: CancellationToken,
) {
    let rounds = async move {
        tokio::time::sleep(FIRST_ROUND_DELAY).await;
        loop {
            let client = client_holder.lock().await.clone();
            if let Some(client) = client.filter(|c| c.is_connected() && c.is_logged_in()) {
                let round = Round {
                    now: chrono::Utc::now().timestamp(),
                    max_requests: MAX_REQUESTS_PER_ROUND,
                    spacing: REQUEST_SPACING,
                };
                let client = &client;
                let fetch = |jid: String| async move { fetch_url(client, parse_jid(&jid)?).await };
                match run_round(&db, &connection_id, round, fetch).await {
                    Ok(requests) => {
                        debug!(connection_id, requests, "WhatsApp profile pictures checked");
                    }
                    Err(e) => {
                        warn!(connection_id, error = %e, "could not fetch WhatsApp profile pictures, retrying later");
                    }
                }
            }
            tokio::time::sleep(ROUND_INTERVAL).await;
        }
    };
    tokio::spawn(async move {
        tokio::select! {
            () = cancel.cancelled() => {}
            () = rounds => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use void_core::models::{Conversation, ConversationKind, Message};

    use void_core::avatars::MAX_AGE_SECS;

    use super::*;

    const CONN: &str = "wa";
    const HOUR: i64 = 3600;
    const NOW: i64 = 1_800_000_000;

    fn chat(db: &Database, jid: &str, kind: ConversationKind) -> String {
        let id = format!("wa_{CONN}_{jid}");
        db.upsert_conversation(&Conversation {
            id: id.clone(),
            connection_id: CONN.into(),
            connector: "whatsapp".into(),
            external_id: jid.into(),
            name: None,
            kind,
            last_message_at: Some(1),
            unread_count: None,
            is_muted: false,
            metadata: Some(serde_json::json!({"kept": 1})),
        })
        .unwrap();
        id
    }

    fn message(db: &Database, id: &str, chat: &str, sender: &str, timestamp: i64) {
        db.upsert_message(&Message {
            sender: sender.into(),
            timestamp,
            ..Message::new("whatsapp", CONN, chat, id, id)
        })
        .unwrap();
    }

    fn avatar(db: &Database, id: &str) -> Option<String> {
        db.get_message(id).unwrap().unwrap().sender_avatar_url
    }

    async fn round(
        db: &Database,
        now: i64,
        answer: impl Fn(&str) -> anyhow::Result<Option<String>>,
    ) -> (Vec<String>, bool) {
        let asked = RefCell::new(Vec::new());
        let round = Round {
            now,
            max_requests: MAX_REQUESTS_PER_ROUND,
            spacing: Duration::ZERO,
        };
        let result = run_round(db, CONN, round, |jid| {
            let reply = answer(&jid);
            asked.borrow_mut().push(jid);
            async move { reply }
        })
        .await;
        (asked.into_inner(), result.is_ok())
    }

    #[tokio::test]
    async fn one_request_per_person_whatever_the_id_form() {
        let db = Database::open_in_memory().unwrap();
        let dm = chat(&db, "111@lid", ConversationKind::Dm);
        let group = chat(&db, "9@g.us", ConversationKind::Group);
        jid_alias::remember(&db, CONN, "111@lid", "33612345678@s.whatsapp.net");
        message(&db, "m1", &dm, "111@lid", 1);
        message(&db, "m2", &group, "111:7@lid", 2);
        message(&db, "m3", &group, "33612345678@s.whatsapp.net", 3);

        let (mut asked, ok) = round(&db, NOW, |jid| Ok(Some(format!("https://p/{jid}")))).await;
        asked.sort();
        assert!(ok);
        assert_eq!(asked, ["111@lid", "9@g.us"]);
        for id in ["m1", "m2", "m3"] {
            assert_eq!(avatar(&db, id).as_deref(), Some("https://p/111@lid"));
        }
        let meta = |id: &str| db.get_conversation(id).unwrap().unwrap().metadata.unwrap();
        assert_eq!(meta(&dm)["avatar_url"], "https://p/111@lid");
        assert_eq!(meta(&group)["avatar_url"], "https://p/9@g.us");
        assert_eq!(meta(&group)["kept"], 1);
        assert_eq!(
            cached_url(&db, CONN, "111:2@lid").as_deref(),
            Some("https://p/111@lid")
        );
    }

    #[tokio::test]
    async fn answers_are_remembered_and_renewed() {
        let db = Database::open_in_memory().unwrap();
        let group = chat(&db, "9@g.us", ConversationKind::Group);
        message(&db, "m1", &group, "1@lid", 1);
        message(&db, "m2", &group, "2@lid", 2);
        let old = |jid: &str| Ok((jid == "1@lid").then(|| "https://p/old".to_string()));
        assert_eq!(round(&db, NOW, old).await.0.len(), 3);

        // Nothing is asked again, "no picture" included; a new message of a
        // known sender still gets the picture.
        message(&db, "m3", &group, "1@lid", 3);
        assert!(round(&db, NOW + HOUR, old).await.0.is_empty());
        assert_eq!(avatar(&db, "m3").as_deref(), Some("https://p/old"));
        assert_eq!(avatar(&db, "m2"), None);

        // Later the picture was removed: the old URL goes too.
        let (asked, _) = round(&db, NOW + MAX_AGE_SECS, |_| Ok(None)).await;
        assert_eq!(asked.len(), 3);
        assert_eq!(avatar(&db, "m1"), None);
    }

    #[tokio::test]
    async fn failures_keep_the_picture_and_do_not_block_others() {
        let db = Database::open_in_memory().unwrap();
        let group = chat(&db, "9@g.us", ConversationKind::Group);
        for n in 1..=4 {
            message(&db, &format!("m{n}"), &group, &format!("{n}@lid"), n);
        }
        let answer = |jid: &str| Ok(Some(format!("https://p/{jid}")));
        round(&db, NOW, answer).await;

        // One silent contact: everyone else is still asked.
        let later = NOW + MAX_AGE_SECS;
        let (asked, ok) = round(&db, later, |jid| match jid {
            "4@lid" => anyhow::bail!("timed out"),
            _ => Ok(Some("https://p/new".into())),
        })
        .await;
        assert_eq!((asked.len(), ok), (5, true));
        assert_eq!(avatar(&db, "m4").as_deref(), Some("https://p/4@lid"));
        assert_eq!(avatar(&db, "m1").as_deref(), Some("https://p/new"));

        // Everything fails: stop early, keep what is known.
        let later = later + MAX_AGE_SECS;
        let (asked, ok) = round(&db, later, |_| anyhow::bail!("not connected")).await;
        assert_eq!((asked.len(), ok), (3, false));
        assert_eq!(avatar(&db, "m4").as_deref(), Some("https://p/4@lid"));
    }

    #[test]
    fn only_a_refusal_means_no_picture() {
        let server = |code| {
            anyhow::Error::from(IqError::ServerError {
                code,
                text: String::new(),
            })
        };
        assert!(is_no_picture(&server(404)));
        assert!(is_no_picture(&server(401)));
        assert!(!is_no_picture(&server(429)));
        assert!(!is_no_picture(&IqError::Timeout.into()));
    }
}
