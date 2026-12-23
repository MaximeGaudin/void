//! Limits on the requests made to LinkedIn with the user's session.
//!
//! Every request goes through [`Limiter::acquire`]. The state is kept in a
//! file next to the cookies, so that restarting the daemon or running another
//! command does not reset the budget, a pause or a refusal.

use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::error::LinkedInError;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Shortest delay between two requests.
    pub min_gap: Duration,
    /// Random delay added to `min_gap`, up to this much.
    pub jitter: Duration,
    pub per_hour: usize,
    pub per_day: usize,
    /// Messages, downloads and archiving the user asks for: few and wanted now, they are
    /// counted apart so that reading a long history does not hold them back.
    pub sends_per_hour: usize,
    pub sends_per_day: usize,
    /// Pause after LinkedIn limits a request; doubles each time in a row.
    pub pause: Duration,
    pub max_pause: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            min_gap: Duration::from_secs(5),
            jitter: Duration::from_secs(7),
            per_hour: 40,
            per_day: 250,
            sends_per_hour: 20,
            sends_per_day: 80,
            pause: Duration::from_secs(2 * 3600),
            max_pause: Duration::from_secs(48 * 3600),
        }
    }
}

/// All times in epoch milliseconds.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// Requests of the last 24 hours, oldest first.
    requests: VecDeque<i64>,
    /// Same for sent messages.
    sends: VecDeque<i64>,
    paused_until: i64,
    /// Limited requests since the last one that worked.
    strikes: u32,
    /// When LinkedIn refused the session; no request until the cookies file
    /// is edited after that.
    refused_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Use {
    Read,
    /// What the user asks for: sending, downloading a file, archiving.
    Send,
    /// The next requests of one such action (its file, then the message),
    /// made at once as the browser does.
    FollowUp,
}

pub(super) struct Limiter {
    limits: Limits,
    cookies_file: Option<PathBuf>,
    state: State,
}

impl Limiter {
    pub(super) fn new(limits: Limits, cookies_file: Option<&Path>) -> Self {
        let mut limiter = Self {
            limits,
            cookies_file: cookies_file.map(Path::to_path_buf),
            state: State::default(),
        };
        limiter.reload();
        limiter
    }

    /// Why no request may be made now, if so.
    pub(super) fn check(&mut self, now: i64, usage: Use) -> Result<(), LinkedInError> {
        self.reload();
        if let Some(refused_at) = self.state.refused_at {
            if self.cookies_modified().is_some_and(|m| m > refused_at) {
                self.state = State {
                    requests: std::mem::take(&mut self.state.requests),
                    sends: std::mem::take(&mut self.state.sends),
                    ..State::default()
                };
            } else {
                return Err(LinkedInError::Auth(
                    "LinkedIn refused the session earlier: log in to linkedin.com, check for a \
                     security notice, then run `void setup` > Re-authenticate a connection"
                        .into(),
                ));
            }
        }
        if self.state.paused_until > now {
            return Err(wait_error(
                "after LinkedIn limited a request",
                self.state.paused_until - now,
            ));
        }
        let (made, caps) = match usage {
            Use::FollowUp => return Ok(()),
            Use::Read => (
                &mut self.state.requests,
                [
                    (
                        self.limits.per_hour,
                        HOUR_MS,
                        "hourly request limit reached",
                    ),
                    (self.limits.per_day, DAY_MS, "daily request limit reached"),
                ],
            ),
            Use::Send => (
                &mut self.state.sends,
                [
                    (
                        self.limits.sends_per_hour,
                        HOUR_MS,
                        "hourly limit of messages and downloads reached",
                    ),
                    (
                        self.limits.sends_per_day,
                        DAY_MS,
                        "daily limit of messages and downloads reached",
                    ),
                ],
            ),
        };
        while made.front().is_some_and(|t| *t <= now - DAY_MS) {
            made.pop_front();
        }
        for (cap, window, label) in caps {
            // The request that has to leave the window before a new one fits.
            let blocking = made.len().checked_sub(cap);
            if let Some(oldest) = blocking.and_then(|i| made.get(i)) {
                if oldest + window > now {
                    return Err(wait_error(label, oldest + window - now));
                }
            }
        }
        Ok(())
    }

    /// Whether less than half of the hourly and daily requests are used: what
    /// can wait only takes from that half, and never delays new messages.
    pub(super) fn has_spare_reads(&mut self, now: i64) -> bool {
        self.reload();
        let made = |window: i64| {
            let requests = self.state.requests.iter();
            requests.filter(|t| **t > now - window).count()
        };
        made(HOUR_MS) < self.limits.per_hour.div_ceil(2)
            && made(DAY_MS) < self.limits.per_day.div_ceil(2)
    }

    /// Wait for the next request's turn and count it, or say why it must not
    /// be made.
    pub(super) async fn acquire(&mut self, usage: Use) -> Result<(), LinkedInError> {
        if usage == Use::FollowUp {
            return self.check(now_ms(), usage);
        }
        let gap = self.limits.min_gap + random_up_to(self.limits.jitter);
        loop {
            // Reads the file again: the sync and a command share the limits,
            // and the other may have made a request while this one waited.
            self.check(now_ms(), usage)?;
            let last = self.state.requests.back().max(self.state.sends.back());
            let wait = last.map_or(0, |last| last + millis(gap) - now_ms());
            if wait <= 0 {
                break;
            }
            // Never more than one gap, even if the clock went back.
            let clock_went_back = wait > millis(gap);
            let wait = Duration::from_millis(wait.unsigned_abs()).min(gap);
            tokio::time::sleep(wait).await;
            if clock_went_back {
                break;
            }
        }
        // Counted before it is sent: a request that fails was still made.
        match usage {
            Use::Read => self.state.requests.push_back(now_ms()),
            Use::Send | Use::FollowUp => self.state.sends.push_back(now_ms()),
        }
        self.save()
    }

    pub(super) fn succeeded(&mut self) {
        if self.state.strikes > 0 {
            self.state.strikes = 0;
            self.save_or_warn();
        }
    }

    /// Pause. Returns how many requests in a row were limited.
    pub(super) fn limited(&mut self) -> u32 {
        let factor = 2u32.saturating_pow(self.state.strikes.min(16));
        let pause = self.limits.pause.saturating_mul(factor);
        self.state.strikes = self.state.strikes.saturating_add(1);
        self.state.paused_until = now_ms() + millis(pause.min(self.limits.max_pause));
        self.save_or_warn();
        self.state.strikes
    }

    /// Other cookies are about to be tried: an earlier refusal says nothing
    /// about them. The budget and a pause still hold.
    pub(super) fn new_session(&mut self) {
        self.reload();
        self.state.refused_at = None;
        self.save_or_warn();
    }

    pub(super) fn refused(&mut self) {
        self.state.refused_at = Some(now_ms());
        self.save_or_warn();
    }

    fn cookies_modified(&self) -> Option<i64> {
        let modified = std::fs::metadata(self.cookies_file.as_ref()?)
            .and_then(|m| m.modified())
            .ok()?;
        Some(chrono::DateTime::<chrono::Utc>::from(modified).timestamp_millis())
    }

    fn state_file(&self) -> Option<PathBuf> {
        let mut name = self.cookies_file.as_ref()?.as_os_str().to_owned();
        name.push(".limits.json");
        Some(PathBuf::from(name))
    }

    /// Another process may have made requests since.
    fn reload(&mut self) {
        let Some(text) = self
            .state_file()
            .and_then(|f| std::fs::read_to_string(f).ok())
        else {
            return;
        };
        match serde_json::from_str(&text) {
            Ok(state) => self.state = state,
            Err(e) => warn!(error = %e, "unreadable LinkedIn limits file, keeping the last state"),
        }
    }

    fn save(&self) -> Result<(), LinkedInError> {
        let Some(file) = self.state_file() else {
            return Ok(());
        };
        let tmp = file.with_extension("tmp");
        let json = serde_json::to_vec(&self.state).unwrap_or_default();
        std::fs::write(&tmp, json)
            .and_then(|()| std::fs::rename(&tmp, &file))
            .map_err(|e| {
                // Without the file the limits would not survive a restart.
                LinkedInError::Connection(format!("cannot write {}: {e}", file.display()))
            })
    }

    fn save_or_warn(&self) {
        if let Err(e) = self.save() {
            warn!(error = %e, "LinkedIn limits not saved");
        }
    }
}

fn wait_error(reason: &'static str, wait_ms: i64) -> LinkedInError {
    LinkedInError::Paused {
        reason,
        wait: Duration::from_millis(wait_ms.max(0).unsigned_abs()),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX / 4)
}

/// A random duration in `0..=max`: spreads requests, not for secrets.
pub(crate) fn random_up_to(max: Duration) -> Duration {
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let max = u64::try_from(max.as_millis()).unwrap_or(u64::MAX - 1);
    Duration::from_millis(random % (max + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            min_gap: Duration::ZERO,
            jitter: Duration::ZERO,
            per_hour: 2,
            per_day: 3,
            sends_per_hour: 1,
            sends_per_day: 2,
            pause: Duration::from_secs(3600),
            max_pause: Duration::from_secs(3 * 3600),
        }
    }

    fn cookies(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("cookies.txt");
        std::fs::write(&path, "x").unwrap();
        path
    }

    fn wait_of(r: Result<(), LinkedInError>) -> i64 {
        match r {
            Err(LinkedInError::Paused { wait, .. }) => millis(wait),
            other => panic!("expected a pause, got {other:?}"),
        }
    }

    #[test]
    fn hourly_and_daily_caps() {
        let mut l = Limiter::new(limits(), None);
        let now = 10 * DAY_MS;
        l.state.requests = [now - 30 * 60_000, now - 10 * 60_000].into();
        assert_eq!(wait_of(l.check(now, Use::Read)), 30 * 60_000);
        assert!(l.check(now + 31 * 60_000, Use::Read).is_ok());
        l.state.requests = [now - 20 * HOUR_MS, now - 5 * HOUR_MS, now - 4 * HOUR_MS].into();
        assert_eq!(wait_of(l.check(now, Use::Read)), 4 * HOUR_MS);
        assert!(l.check(now + 4 * HOUR_MS, Use::Read).is_ok());
    }

    #[test]
    fn half_of_the_budget_is_for_what_can_wait() {
        let mut l = Limiter::new(limits(), None);
        let now = 10 * DAY_MS;
        assert!(l.has_spare_reads(now));
        l.state.requests = [now - 60_000].into();
        assert!(!l.has_spare_reads(now));
        l.state.requests = [now - 5 * HOUR_MS].into();
        assert!(l.has_spare_reads(now));
        l.state.requests = [now - 6 * HOUR_MS, now - 5 * HOUR_MS].into();
        assert!(!l.has_spare_reads(now));
    }

    #[tokio::test]
    async fn the_budget_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = cookies(&dir);
        for _ in 0..2 {
            Limiter::new(limits(), Some(&file))
                .acquire(Use::Read)
                .await
                .unwrap();
        }
        wait_of(Limiter::new(limits(), Some(&file)).acquire(Use::Read).await);
    }

    #[test]
    fn pauses_double_up_to_the_maximum() {
        let mut l = Limiter::new(limits(), None);
        for hours in [1, 2, 3, 3] {
            l.limited();
            let wait = wait_of(l.check(now_ms(), Use::Read));
            assert!((wait - hours * HOUR_MS).abs() < 5_000, "{wait}");
        }
        l.succeeded();
        assert_eq!(l.state.strikes, 0);
    }

    #[test]
    fn a_refused_session_stays_refused_until_the_cookies_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = cookies(&dir);
        Limiter::new(limits(), Some(&file)).refused();
        let mut l = Limiter::new(limits(), Some(&file));
        assert!(matches!(
            l.check(now_ms(), Use::Read),
            Err(LinkedInError::Auth(_))
        ));

        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(l.check(now_ms(), Use::Read).is_ok());
    }

    #[tokio::test]
    async fn requests_are_spaced() {
        let mut l = Limiter::new(
            Limits {
                min_gap: Duration::from_millis(80),
                ..limits()
            },
            None,
        );
        l.acquire(Use::Read).await.unwrap();
        let start = std::time::Instant::now();
        l.acquire(Use::Read).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(70));
    }

    /// A message with a file is one action, but not during a pause.
    #[tokio::test]
    async fn follow_ups_are_neither_spaced_nor_counted() {
        let mut l = Limiter::new(
            Limits {
                min_gap: Duration::from_secs(60),
                ..limits()
            },
            None,
        );
        l.acquire(Use::Send).await.unwrap();
        l.acquire(Use::FollowUp).await.unwrap();
        l.acquire(Use::FollowUp).await.unwrap();
        assert_eq!(l.state.sends.len(), 1);
        l.limited();
        wait_of(l.acquire(Use::FollowUp).await);
    }

    #[tokio::test]
    async fn sending_has_its_own_budget_but_shares_pauses() {
        let mut l = Limiter::new(limits(), None);
        for _ in 0..2 {
            l.acquire(Use::Read).await.unwrap();
        }
        wait_of(l.acquire(Use::Read).await);
        l.acquire(Use::Send).await.unwrap();
        wait_of(l.acquire(Use::Send).await);

        let mut l = Limiter::new(limits(), None);
        l.limited();
        wait_of(l.acquire(Use::Send).await);
    }

    /// `void send` and the sync daemon are two processes on the same limits.
    #[tokio::test]
    async fn two_processes_do_not_forget_each_other_s_requests() {
        let dir = tempfile::tempdir().unwrap();
        let file = cookies(&dir);
        let spaced = Limits {
            min_gap: Duration::from_millis(60),
            per_hour: 100,
            per_day: 100,
            ..limits()
        };
        let mut sync = Limiter::new(spaced, Some(&file));
        let mut command = Limiter::new(spaced, Some(&file));
        sync.acquire(Use::Read).await.unwrap();
        let (a, b) = tokio::join!(sync.acquire(Use::Read), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            command.acquire(Use::Send).await
        });
        a.unwrap();
        b.unwrap();
        let state = Limiter::new(spaced, Some(&file)).state;
        assert_eq!((state.requests.len(), state.sends.len()), (2, 1));
    }
}
