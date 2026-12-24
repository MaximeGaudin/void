//! Sends the messages void holds when their time comes, run by the sync
//! daemon beside the connectors. The rules are in [`crate::scheduled`].

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use super::engine::{lock, Unhealthy};
use super::shutdown::{run_with_grace, IN_FLIGHT_GRACE};
use crate::connector::Connector;
use crate::db::{Claim, ClaimFor, Database, ScheduledEnd, ScheduledMessage, ScheduledStatus};
use crate::scheduled;

/// Longest sleep: the clock is read again after it (the machine may have
/// slept, or its clock changed), and so are the rows of the commands.
const POLL: Duration = Duration::from_secs(5);

/// `sync_state` key: when the last reading of everything missed started.
/// Absent while it has not since it started. Only used by `--unless-reply`.
const CAUGHT_UP_KEY: &str = "caught_up_at";
/// A connection that survived a sleep of the machine shows it within this
/// delay, and one that did not has started again by then.
const RESUMED_SECS: i64 = 300;
/// `sync_state` key of the daemon: when it noticed that the machine had slept.
const RESUMED_KEY: &str = "resumed_at";
/// The clock went this much further than the loops slept: so did the machine.
const SLEPT_SECS: i64 = 30;
const DAEMON: &str = "/daemon";

const SWEEP_FILES_EVERY: i64 = 3600;

static OWNER: LazyLock<String> =
    LazyLock::new(|| format!("daemon-{}", uuid::Uuid::new_v4().simple()));

/// Who claims the messages the daemon sends.
pub fn daemon_owner() -> &'static str {
    &OWNER
}

/// The connection has read everything written until `as_of`, when the reading
/// started (unix seconds). The machine may have slept before it ended: see
/// [`knows_replies`]. See also [`missed_something`].
pub fn caught_up(db: &Database, connection_id: &str, as_of: i64) {
    if let Err(e) = db.set_sync_state(connection_id, CAUGHT_UP_KEY, &as_of.to_string()) {
        warn!(connection_id, error = %e, "cannot record that the connection caught up");
    }
}

/// The connection starts, or lost its service for a while: replies may be
/// missing from the store until the next [`caught_up`].
pub fn missed_something(db: &Database, connection_id: &str) {
    if let Err(e) = db.set_sync_state(connection_id, CAUGHT_UP_KEY, "") {
        warn!(connection_id, error = %e, "cannot record that the connection has to catch up");
    }
}

fn time_in_state(db: &Database, connection_id: &str, key: &str) -> anyhow::Result<Option<i64>> {
    let stored = db.get_sync_state(connection_id, key)?;
    Ok(stored.and_then(|at| at.parse().ok()))
}

/// Whether the store would show a reply.
fn knows_replies(db: &Database, connection_id: &str, now: i64) -> anyhow::Result<bool> {
    let Some(caught_up) = time_in_state(db, connection_id, CAUGHT_UP_KEY)? else {
        return Ok(false);
    };
    let resumed = time_in_state(db, DAEMON, RESUMED_KEY)?;
    Ok(resumed.is_none_or(|at| caught_up >= at || now - at >= RESUMED_SECS))
}

pub(super) struct Sender<C> {
    pub db: Arc<Database>,
    pub connectors: Vec<Arc<dyn Connector>>,
    pub store: PathBuf,
    /// Seconds.
    pub max_late: i64,
    pub clock: C,
    /// Nothing is sent on these: a failure would be taken for a refusal.
    pub unhealthy: Unhealthy,
    pub last_look: LastLook,
}

/// The clock, and the time awake, when one of the loops last read them.
pub(super) type LastLook = Mutex<Option<(i64, tokio::time::Instant)>>;

impl<C: Fn() -> i64 + Clone + Send + Sync + 'static> Sender<C> {
    /// Start, before the connectors do: what they say from then on counts.
    pub fn start(self, cancel: CancellationToken) -> tokio::task::JoinHandle<()> {
        for conn in &self.connectors {
            missed_something(&self.db, conn.connection_id());
        }
        tokio::spawn(self.run(cancel))
    }

    /// Run until `cancel` fires. A message being sent then has a few seconds
    /// to end.
    async fn run(self, cancel: CancellationToken) {
        let this = Arc::new(self);
        let mut tasks = JoinSet::new();
        // One task per connection: a slow service delays its messages only.
        for conn in this.connectors.clone() {
            let (this, cancel) = (Arc::clone(&this), cancel.clone());
            tasks.spawn(async move { this.run_connection(conn, cancel).await });
        }
        this.run_sweeps(&cancel).await;
        while let Some(ended) = tasks.join_next().await {
            if let Err(e) = ended {
                error!(error = %e, "a sender of scheduled messages stopped");
            }
        }
    }

    async fn run_connection(&self, conn: Arc<dyn Connector>, cancel: CancellationToken) {
        loop {
            let wait = match self.send_next(&conn, &cancel).await {
                Ok(true) => Duration::ZERO,
                Ok(false) => self.until_next(conn.connection_id()),
                Err(e) => {
                    warn!(connection_id = conn.connection_id(), error = %e, "scheduled messages not checked");
                    POLL
                }
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    fn until_next(&self, connection_id: &str) -> Duration {
        let next = self.db.next_scheduled_time(connection_id).ok().flatten();
        let left = next.map(|at| at.saturating_sub((self.clock)()).max(1));
        left.and_then(|secs| u64::try_from(secs).ok())
            .map_or(POLL, |secs| Duration::from_secs(secs).min(POLL))
    }

    /// The time. After a sleep of the machine, whichever loop wakes first
    /// records it before anything else is decided: see [`knows_replies`].
    fn look_at_the_clock(&self) -> anyhow::Result<i64> {
        let mut last = self.last_look.lock().unwrap_or_else(|e| e.into_inner());
        let now = (self.clock)();
        if let Some((wall, awake)) = *last {
            let lived = i64::try_from(awake.elapsed().as_secs()).unwrap_or(i64::MAX);
            // On Windows the time awake includes the sleep, but the loops look
            // at least every `POLL`.
            if (now - wall - lived).abs() > SLEPT_SECS || lived > SLEPT_SECS {
                self.db
                    .set_sync_state(DAEMON, RESUMED_KEY, &now.to_string())?;
            }
        }
        *last = Some((now, tokio::time::Instant::now()));
        Ok(now)
    }

    /// Send the next message of a connection whose time has come. Whether
    /// another one may be sent at once.
    async fn send_next(
        &self,
        conn: &Arc<dyn Connector>,
        cancel: &CancellationToken,
    ) -> anyhow::Result<bool> {
        let id = conn.connection_id();
        let now = self.look_at_the_clock()?;
        // Past the limit they are missed, connected or not: `run_sweeps` says so.
        let broken = lock(&self.unhealthy).contains(id);
        if cancel.is_cancelled() || broken || !conn.ready_to_send() {
            return Ok(false);
        }
        // Those that wait to know the replies do not hold back the others.
        let all = knows_replies(&self.db, id, now)?;
        let Some(due) = self.db.next_due_scheduled(id, all, now)? else {
            return Ok(false);
        };
        let purpose = ClaimFor::Due {
            max_late: self.max_late,
        };
        let message = match self
            .db
            .claim_scheduled(&due.id, daemon_owner(), purpose, now)?
        {
            Claim::Claimed(message) => *message,
            Claim::Replied(row) => {
                scheduled::remove_files(&self.store, &row.id);
                crate::status!(
                    "[{}:{id}] scheduled message {} not sent: a reply came first",
                    row.connector,
                    row.id
                );
                return Ok(true);
            }
            Claim::Missed(row) => {
                tell(&row);
                return Ok(true);
            }
            Claim::Not(_) => return Ok(true),
        };
        let ended = self.deliver(conn, message, cancel).await?;
        if ended.status.is_problem() {
            tell(&ended);
        }
        Ok(true)
    }

    async fn deliver(
        &self,
        conn: &Arc<dyn Connector>,
        message: ScheduledMessage,
        cancel: &CancellationToken,
    ) -> anyhow::Result<ScheduledMessage> {
        // In a task: a connector that panics must not leave the row behind.
        let mut task = {
            let (db, conn) = (Arc::clone(&self.db), Arc::clone(conn));
            let (store, clock) = (self.store.clone(), self.clock.clone());
            let (message, max_late) = (message.clone(), self.max_late);
            tokio::spawn(async move {
                scheduled::deliver(&db, conn.as_ref(), &store, &message, max_late, &clock).await
            })
        };
        let why = match run_with_grace(cancel, IN_FLIGHT_GRACE, &mut task).await {
            Some(Ok(result)) => return result,
            Some(Err(e)) => format!("it may have left: sending it failed ({e})"),
            None => {
                task.abort();
                "it may have left: void sync was stopped while sending it".to_string()
            }
        };
        let end = ScheduledEnd::Unknown(why);
        Ok(self.db.finish_scheduled(&message, &end, (self.clock)())?)
    }

    /// Everything that depends on the time only.
    async fn run_sweeps(&self, cancel: &CancellationToken) {
        let mut files_at = i64::MIN;
        loop {
            let now = self.look_at_the_clock().unwrap_or_else(|e| {
                warn!(error = %e, "cannot record that the machine slept");
                (self.clock)()
            });
            match self
                .db
                .sweep_scheduled(Some(daemon_owner()), self.max_late, now)
            {
                Ok(problems) => problems.iter().for_each(tell),
                Err(e) => warn!(error = %e, "scheduled messages not checked"),
            }
            if now >= files_at {
                files_at = now.saturating_add(SWEEP_FILES_EVERY);
                let swept = self
                    .db
                    .prune_scheduled(now)
                    .map_err(anyhow::Error::from)
                    .and_then(|_| scheduled::sweep_files(&self.db, &self.store, now));
                if let Err(e) = swept {
                    warn!(error = %e, "old scheduled messages not removed");
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(POLL) => {}
            }
        }
    }
}

/// Say in the daemon's log that a message did not leave, or may not have.
/// `void sync status`, `void doctor` and `void inbox` say it too.
fn tell(message: &ScheduledMessage) {
    let what = match message.status {
        ScheduledStatus::Unknown => "may not have been sent",
        _ => "was NOT sent",
    };
    warn!(id = %message.id, status = message.status.as_str(), "scheduled message not sent");
    crate::status!(
        "[{}:{}] scheduled message {} {what} ({}): {}. See `void scheduled list`",
        message.connector,
        message.connection_id,
        message.id,
        message.status.as_str(),
        message.error.as_deref().unwrap_or("no reason given")
    );
}

#[cfg(test)]
mod tests;
