//! Changes a service cannot take now, kept to be made later.
//!
//! Archiving, marking as read, answering an invitation, or a reaction can wait and does no harm
//! when it is done twice, unlike sending a message. So when the service's limits, or a
//! network error, refuse such a change, it stays in the database and the sync
//! daemon makes it later. A conversation has one for its place in the inbox, one for its
//! read state, and one per emoji of a message for reactions: the last thing the user asked
//! for. They do not replace each other. See [`crate::connector::Connector::deferrable`].
//!
//! [`request`] is for the command, [`drain`] for the daemon.

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub use crate::db::{ChangeKind, NewChange, OwnReaction, RemoteChange};
use crate::db::{Database, Requested};

/// Pause of a connection after a request that failed; doubles each time in a
/// row, up to [`MAX_PAUSE_SECS`].
const PAUSE_SECS: i64 = 5 * 60;
const MAX_PAUSE_SECS: i64 = 3600;
/// Longest wait of one change that keeps failing while the others go through.
const MAX_CHANGE_PAUSE_SECS: i64 = 6 * 3600;

/// What was given up is shown for this long.
const GIVEN_UP_DAYS: i64 = 30;

/// `sync_state` key of the [`Pause`] after failed requests.
const PAUSE_KEY: &str = "remote_changes_pause";

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
struct Pause {
    failures: u32,
    until: i64,
}

/// Why a change was not made.
#[derive(Debug)]
pub enum Refusal {
    /// No request can be made for now, for any change: limits, or a session to
    /// renew (no `retry_in`).
    NotNow {
        error: String,
        retry_in: Option<Duration>,
    },
    /// The request failed. `sent`: the service may have got it.
    Failed { error: String, sent: bool },
    /// The service does not want it: asking again would change nothing.
    ForGood(String),
}

/// Makes changes on a service.
#[async_trait]
pub trait ApplyChange: Send + Sync {
    /// Make one, once. It may have been made before.
    async fn apply(&self, change: &RemoteChange) -> Result<(), Refusal>;
}

/// What became of a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The service is as the user wants.
    Done,
    /// A new message brought the conversation back in the inbox meanwhile.
    Overtaken,
    /// Stored, for `void sync` to make. No `retry_at` when it depends on the
    /// user, or on another process sending a change at this moment.
    Waiting {
        retry_at: Option<i64>,
        reason: String,
    },
    /// It will not be tried again.
    Refused(String),
}

pub fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn pause_of(db: &Database, connection_id: &str) -> anyhow::Result<Pause> {
    let stored = db.get_sync_state(connection_id, PAUSE_KEY)?;
    Ok(stored
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default())
}

fn backoff(failures: u32, max: i64) -> i64 {
    let doubled = 1i64 << failures.saturating_sub(1).min(16);
    PAUSE_SECS.saturating_mul(doubled).min(max)
}

/// Make a change now if the service takes it, or keep it for [`drain`]. It is
/// stored first, so that one interrupted is not lost.
pub async fn request(
    db: &Database,
    service: &dyn ApplyChange,
    new: &NewChange,
    now: &(dyn Fn() -> i64 + Sync),
) -> anyhow::Result<Applied> {
    let pause = pause_of(db, &new.connection_id)?;
    let hold = (pause.failures > 0).then_some(pause.until);
    let waiting = match db.request_change(new, hold, now())? {
        Requested::NothingToDo => return Ok(Applied::Done),
        Requested::Overtaken => return Ok(Applied::Overtaken),
        Requested::Claimed(change) => return attempt(db, service, &change, now).await,
        Requested::Waiting(change) => change,
    };
    Ok(Applied::Waiting {
        retry_at: waiting.retry_at.filter(|at| *at > now()),
        reason: waiting
            .error
            .unwrap_or_else(|| "a request is in progress, or the last one failed".into()),
    })
}

/// Make the waiting changes of a connection that are due, oldest first, with
/// `spacing` between two requests. Stops at the first sign that the service
/// takes no more for now.
///
/// `archives`: whether the inbox was just read. Otherwise a new message may be
/// there, which an archive would hide before the user sees it: archives wait.
pub async fn drain(
    db: &Database,
    connection_id: &str,
    service: &dyn ApplyChange,
    archives: bool,
    spacing: Duration,
    now: &(dyn Fn() -> i64 + Sync),
) -> anyhow::Result<()> {
    let mut made = 0;
    let mut started = false;
    if pause_of(db, connection_id)?.until > now() {
        return Ok(());
    }
    while let Some(change) = db.claim_next_change(connection_id, archives, now())? {
        if std::mem::replace(&mut started, true) {
            tokio::time::sleep(spacing).await;
        }
        match attempt(db, service, &change, now).await? {
            Applied::Done | Applied::Overtaken => made += 1,
            Applied::Refused(_) => {}
            Applied::Waiting { .. } => break,
        }
    }
    if made > 0 {
        info!(connection_id, made, "changes that were waiting are done");
        crate::status!("[{connection_id}] {made} waiting change(s) made on the service");
    }
    db.forget_given_up_changes(connection_id, now() - GIVEN_UP_DAYS * 86_400)?;
    Ok(())
}

/// Send a claimed change and store how it went.
async fn attempt(
    db: &Database,
    service: &dyn ApplyChange,
    change: &RemoteChange,
    now: &(dyn Fn() -> i64 + Sync),
) -> anyhow::Result<Applied> {
    let connection_id = &change.connection_id;
    let result = service.apply(change).await;
    let now = now();
    let pause = pause_of(db, connection_id)?;
    // The service answered: the pause after failures is over.
    if matches!(result, Ok(()) | Err(Refusal::ForGood(_))) && pause.failures > 0 {
        db.retain_sync_state(connection_id, |key| key != PAUSE_KEY)?;
    }
    let (retry_at, reason) = match result {
        Ok(()) => {
            db.change_done(change)?;
            return Ok(Applied::Done);
        }
        Err(Refusal::ForGood(error)) => {
            warn!(
                connection_id,
                conversation_id = %change.conversation_id,
                change = change.kind.as_str(),
                error,
                "change refused by the service, given up"
            );
            db.change_given_up(change, &error, now)?;
            return Ok(Applied::Refused(error));
        }
        Err(Refusal::NotNow { error, retry_in }) => {
            // Rounded up, not to come back just before.
            let wait = retry_in.map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX / 4) + 1);
            let retry_at = wait.map(|wait| now + wait);
            db.change_waits(change, retry_at, change.attempts, &error, false)?;
            if let Some(until) = retry_at {
                db.delay_changes(connection_id, until)?;
            }
            (retry_at, error)
        }
        Err(Refusal::Failed { error, sent }) => {
            let failures = pause.failures.saturating_add(1);
            let until = now + backoff(failures, MAX_PAUSE_SECS);
            let json = serde_json::to_string(&Pause { failures, until })?;
            db.set_sync_state(connection_id, PAUSE_KEY, &json)?;
            let attempts = change.attempts.saturating_add(1);
            let retry_at = until.max(now + backoff(attempts, MAX_CHANGE_PAUSE_SECS));
            db.change_waits(change, Some(retry_at), attempts, &error, sent)?;
            db.delay_changes(connection_id, until)?;
            (Some(retry_at), error)
        }
    };
    info!(
        connection_id,
        conversation_id = %change.conversation_id,
        change = change.kind.as_str(),
        retry_at,
        error = reason,
        "change kept for later"
    );
    Ok(Applied::Waiting { retry_at, reason })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Mutex;

    use super::*;

    /// Answers what the test says, then takes everything.
    #[derive(Default)]
    struct Service {
        answers: Mutex<VecDeque<Result<(), Refusal>>>,
        made: Mutex<Vec<(String, ChangeKind)>>,
    }

    impl Service {
        fn answering(answers: impl IntoIterator<Item = Result<(), Refusal>>) -> Self {
            Self {
                answers: Mutex::new(answers.into_iter().collect()),
                ..Self::default()
            }
        }

        fn made(&self) -> Vec<String> {
            let made = std::mem::take(&mut *self.made.lock().unwrap());
            made.into_iter()
                .map(|(id, kind)| format!("{} {id}", kind.as_str()))
                .collect()
        }
    }

    #[async_trait]
    impl ApplyChange for Service {
        async fn apply(&self, change: &RemoteChange) -> Result<(), Refusal> {
            let made = (change.conversation_id.clone(), change.kind);
            self.made.lock().unwrap().push(made);
            self.answers.lock().unwrap().pop_front().unwrap_or(Ok(()))
        }
    }

    fn change(id: &str, kind: ChangeKind) -> NewChange {
        NewChange {
            conversation_id: id.into(),
            connection_id: "li".into(),
            external_id: id.into(),
            kind,
            data: None,
            archived_up_to: 0,
            from_inbox: true,
            reaction: None,
        }
    }

    fn limited(secs: u64) -> Result<(), Refusal> {
        Err(Refusal::NotNow {
            error: "limit".into(),
            retry_in: Some(Duration::from_secs(secs)),
        })
    }

    fn failed() -> Result<(), Refusal> {
        Err(Refusal::Failed {
            error: "HTTP 503".into(),
            sent: true,
        })
    }

    struct Clock(AtomicI64);

    impl Clock {
        fn new() -> Self {
            Self(AtomicI64::new(1_000_000))
        }
        fn now(&self) -> i64 {
            self.0.load(Ordering::Relaxed)
        }
        fn pass(&self, secs: i64) {
            self.0.fetch_add(secs, Ordering::Relaxed);
        }
    }

    async fn ask(db: &Database, s: &Service, clock: &Clock, id: &str, kind: ChangeKind) -> Applied {
        let now = || clock.now();
        request(db, s, &change(id, kind), &now).await.unwrap()
    }

    async fn sync(db: &Database, s: &Service, clock: &Clock) {
        let now = || clock.now();
        drain(db, "li", s, true, Duration::ZERO, &now)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn what_the_limits_refuse_is_made_later_oldest_first() {
        let (db, clock) = (Database::open_in_memory().unwrap(), Clock::new());
        let s = Service::answering([limited(60), limited(60), limited(30)]);
        for id in ["b", "a"] {
            let Applied::Waiting { retry_at, .. } =
                ask(&db, &s, &clock, id, ChangeKind::Archive).await
            else {
                panic!("not waiting");
            };
            assert_eq!(retry_at, Some(clock.now() + 61));
        }
        s.made();
        // Not a request before the time.
        sync(&db, &s, &clock).await;
        clock.pass(60);
        sync(&db, &s, &clock).await;
        assert!(s.made().is_empty());
        // Still limited: one attempt, not one per change.
        clock.pass(1);
        sync(&db, &s, &clock).await;
        sync(&db, &s, &clock).await;
        assert_eq!(s.made(), ["archive b"]);
        clock.pass(31);
        sync(&db, &s, &clock).await;
        assert_eq!(s.made(), ["archive b", "archive a"]);
        assert!(db.remote_changes("li").unwrap().is_empty());
    }

    #[tokio::test]
    async fn failures_back_off_and_one_change_does_not_hold_the_others() {
        let (db, clock) = (Database::open_in_memory().unwrap(), Clock::new());
        // The network is down: only the first command makes a request.
        let s = Service::answering((0..4).map(|_| failed()));
        for id in ["a", "b", "c"] {
            let applied = ask(&db, &s, &clock, id, ChangeKind::Archive).await;
            assert!(matches!(applied, Applied::Waiting { .. }));
        }
        assert_eq!(s.made(), ["archive a"]);
        for (wait, requests) in [(299, 0), (1, 1), (599, 0), (1, 1), (1199, 0), (1, 1)] {
            clock.pass(wait);
            sync(&db, &s, &clock).await;
            assert_eq!(s.made().len(), requests, "after {wait} s more");
        }
        // Back: the others pass while the first waits longer.
        clock.pass(2400);
        sync(&db, &s, &clock).await;
        assert!(db.remote_changes("li").unwrap().len() < 3);
        clock.pass(MAX_CHANGE_PAUSE_SECS);
        sync(&db, &s, &clock).await;
        assert!(db.remote_changes("li").unwrap().is_empty());
        assert!(db.get_sync_state("li", PAUSE_KEY).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_refusal_is_recorded_and_the_rest_goes_on() {
        let (db, clock) = (Database::open_in_memory().unwrap(), Clock::new());
        let s = Service::answering([
            limited(1),
            limited(1),
            Err(Refusal::ForGood("HTTP 404".into())),
        ]);
        for id in ["a", "b"] {
            ask(&db, &s, &clock, id, ChangeKind::Archive).await;
        }
        s.made();
        clock.pass(2);
        sync(&db, &s, &clock).await;
        sync(&db, &s, &clock).await;
        assert_eq!(s.made(), ["archive a", "archive b"]);
        let left = db.remote_changes("li").unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].error.as_deref(), Some("HTTP 404"));
        assert_eq!(left[0].given_up_at, Some(clock.now()));
        clock.pass(GIVEN_UP_DAYS * 86_400 + 1);
        sync(&db, &s, &clock).await;
        assert!(db.remote_changes("li").unwrap().is_empty());
    }

    /// Without the inbox just read, an archive could hide a new message.
    #[tokio::test]
    async fn archives_wait_for_the_inbox() {
        let (db, clock) = (Database::open_in_memory().unwrap(), Clock::new());
        let s = Service::answering((0..3).map(|_| limited(1)));
        for (id, kind) in [
            ("a", ChangeKind::Archive),
            ("b", ChangeKind::Unarchive),
            ("c", ChangeKind::Ignore),
        ] {
            ask(&db, &s, &clock, id, kind).await;
        }
        s.made();
        clock.pass(2);
        let now = || clock.now();
        drain(&db, "li", &s, false, Duration::ZERO, &now)
            .await
            .unwrap();
        assert_eq!(s.made(), ["unarchive b", "ignore c"]);
        sync(&db, &s, &clock).await;
        assert_eq!(s.made(), ["archive a"]);
    }

    #[tokio::test]
    async fn without_a_session_changes_wait_for_the_login() {
        let (db, clock) = (Database::open_in_memory().unwrap(), Clock::new());
        let logged_out = || {
            Err(Refusal::NotNow {
                error: "log in".into(),
                retry_in: None,
            })
        };
        let s = Service::answering([logged_out(), logged_out(), logged_out()]);
        for id in ["a", "b"] {
            let applied = ask(&db, &s, &clock, id, ChangeKind::Archive).await;
            let expected = Applied::Waiting {
                retry_at: None,
                reason: "log in".into(),
            };
            assert_eq!(applied, expected);
        }
        sync(&db, &s, &clock).await;
        assert_eq!(s.made().len(), 3, "stops at the first");
        sync(&db, &s, &clock).await;
        assert_eq!(s.made(), ["archive a", "archive b"]);
    }

    #[tokio::test]
    async fn archive_then_unarchive_makes_no_request() {
        let (db, clock) = (Database::open_in_memory().unwrap(), Clock::new());
        let s = Service::answering([limited(60)]);
        ask(&db, &s, &clock, "a", ChangeKind::Archive).await;
        s.made();
        let undone = ask(&db, &s, &clock, "a", ChangeKind::Unarchive).await;
        assert_eq!(undone, Applied::Done);
        clock.pass(100);
        sync(&db, &s, &clock).await;
        assert!(s.made().is_empty());

        // Uncertain: the unarchive is sent too.
        let s = Service::answering([failed()]);
        ask(&db, &s, &clock, "a", ChangeKind::Archive).await;
        ask(&db, &s, &clock, "a", ChangeKind::Unarchive).await;
        clock.pass(300);
        sync(&db, &s, &clock).await;
        assert_eq!(s.made(), ["archive a", "unarchive a"]);
    }
}
