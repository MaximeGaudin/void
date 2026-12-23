//! Profile pictures that take one request per person: ask for the missing
//! ones a few at a time, remember every answer ("no picture" included) in
//! `sync_state`, and renew it before it is out of date.

use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::db::Database;

const HOUR: i64 = 3600;
/// An answer is checked again after this long at most.
pub const MAX_AGE_SECS: i64 = 3 * 24 * HOUR;
/// Renew a signed URL this long before it expires.
const EXPIRY_MARGIN_SECS: i64 = 24 * HOUR;
/// A person the service did not answer for is asked about again after this
/// long, so that they do not hold up everyone else at each round.
const RETRY_SECS: i64 = HOUR;
/// Failed requests in a row that end a round (connection lost, rate limit).
const MAX_FAILURES_IN_A_ROW: usize = 3;

/// What the service last said about a person or a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Answer {
    /// `None`: no picture, or not shared with this account.
    url: Option<String>,
    refresh_at: i64,
}

/// Where the picture of one person or group is shown.
#[derive(Debug, Default, Clone)]
pub struct Usage {
    /// Stable id of the person, used to remember the answer.
    pub key: String,
    /// Id to ask the service about.
    pub ask: String,
    /// `sender` values of their messages.
    pub senders: Vec<String>,
    /// Ids of the conversations showing this picture.
    pub conversations: Vec<String>,
}

/// Limits of one [`run_round`].
#[derive(Debug, Clone, Copy)]
pub struct Round {
    pub now: i64,
    pub max_requests: usize,
    /// Pause between two requests.
    pub spacing: Duration,
}

/// Pseudo-connection holding the answers, so that `void sync --status` does
/// not list one entry per contact.
fn namespace(connection_id: &str) -> String {
    format!("{connection_id}/avatar")
}

fn load(db: &Database, connection_id: &str, key: &str) -> Option<Answer> {
    let raw = db
        .get_sync_state(&namespace(connection_id), key)
        .ok()
        .flatten()?;
    serde_json::from_str(&raw).ok()
}

/// The picture already known for `key`, for a message being stored.
pub fn cached_url(db: &Database, connection_id: &str, key: &str) -> Option<String> {
    load(db, connection_id, key)?.url
}

fn apply(
    db: &Database,
    connection_id: &str,
    usage: &Usage,
    url: Option<&str>,
) -> anyhow::Result<()> {
    db.set_sender_avatar(connection_id, &usage.senders, url)?;
    for id in &usage.conversations {
        db.set_conversation_avatar(id, url)?;
    }
    Ok(())
}

/// Show the known pictures, also on the messages stored since the last round.
fn show_known(
    db: &Database,
    connection_id: &str,
    usages: &[Usage],
    known: &[Option<Answer>],
) -> anyhow::Result<()> {
    let mut senders = Vec::new();
    for (usage, answer) in usages.iter().zip(known) {
        let Some(answer) = answer else { continue };
        let url = answer.url.as_deref();
        senders.extend(usage.senders.iter().map(|s| (s.as_str(), url)));
        for id in &usage.conversations {
            db.set_conversation_avatar(id, url)?;
        }
    }
    db.set_sender_avatars(connection_id, &senders)?;
    Ok(())
}

/// When to ask again for the picture at `url`. A signed URL of Meta's CDN
/// tells when it expires (`oe`, hexadecimal Unix time).
fn refresh_at(url: Option<&str>, now: i64) -> i64 {
    url.and_then(|u| u.split(['?', '&']).find_map(|p| p.strip_prefix("oe=")))
        .and_then(|hex| i64::from_str_radix(hex, 16).ok())
        .map_or(now + MAX_AGE_SECS, |at| {
            (at - EXPIRY_MARGIN_SECS).clamp(now + HOUR, now + MAX_AGE_SECS)
        })
}

/// Show the known pictures and ask for those due, in the order of `usages`.
/// Returns the number of requests made. After a failed request the known
/// picture is kept; three failures in a row end the round.
pub async fn run_round<F, Fut>(
    db: &Database,
    connection_id: &str,
    usages: Vec<Usage>,
    round: Round,
    fetch: F,
) -> anyhow::Result<usize>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = anyhow::Result<Option<String>>>,
{
    let Round { now, .. } = round;
    let mut requests = 0;
    let mut failures = 0;
    // Forget the people whose messages are gone (retention).
    let current: std::collections::HashSet<&str> = usages.iter().map(|u| u.key.as_str()).collect();
    db.retain_sync_state(&namespace(connection_id), |key| current.contains(key))?;
    let known: Vec<Option<Answer>> = usages
        .iter()
        .map(|u| load(db, connection_id, &u.key))
        .collect();
    show_known(db, connection_id, &usages, &known)?;
    let due = usages
        .iter()
        .zip(known)
        .filter(|(_, known)| known.as_ref().is_none_or(|a| a.refresh_at <= now))
        .take(round.max_requests);
    for (usage, known) in due {
        if requests > 0 {
            tokio::time::sleep(round.spacing).await;
        }
        requests += 1;
        let result = fetch(usage.ask.clone()).await;
        let answer = match &result {
            Ok(url) => Answer {
                refresh_at: refresh_at(url.as_deref(), now),
                url: url.clone(),
            },
            Err(_) => Answer {
                refresh_at: now + RETRY_SECS,
                url: known.and_then(|a| a.url),
            },
        };
        apply(db, connection_id, usage, answer.url.as_deref())?;
        db.set_sync_state(
            &namespace(connection_id),
            &usage.key,
            &serde_json::to_string(&answer)?,
        )?;
        match result {
            Ok(_) => failures = 0,
            Err(e) => {
                failures += 1;
                if failures >= MAX_FAILURES_IN_A_ROW {
                    return Err(e);
                }
                debug!(connection_id, error = %e, "profile picture request failed");
            }
        }
    }
    Ok(requests)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn urls_are_renewed_before_they_expire() {
        let url = |at: i64| format!("https://pps.whatsapp.net/v/1.jpg?ccb=1&oe={at:X}&_nc_sid=e");
        let day = 24 * HOUR;
        assert_eq!(refresh_at(Some(&url(NOW + 2 * day)), NOW), NOW + day);
        assert_eq!(refresh_at(Some(&url(NOW + 30 * day)), NOW), NOW + 3 * day);
        assert_eq!(refresh_at(Some(&url(NOW - day)), NOW), NOW + HOUR);
        assert_eq!(refresh_at(Some("https://p/x.jpg"), NOW), NOW + 3 * day);
        assert_eq!(refresh_at(None, NOW), NOW + 3 * day);
    }
}
