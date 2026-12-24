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

use super::report::sidecar;
use crate::clock::now_ms;
use crate::error::LinkedInError;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// Reason of a pause LinkedIn caused. The others are void's own limits, which
/// a long sync reaches when all is well.
pub const LIMITED: &str = "after LinkedIn limited a request";

/// Suffix of the file locked while the state changes.
const LOCK_FILE: &str = "limits.lock";

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Shortest delay between two requests.
    pub min_gap: Duration,
    /// Random delay added to `min_gap`, up to this much.
    pub jitter: Duration,
    pub per_hour: usize,
    pub per_day: usize,
    /// Messages, downloads, archiving and answered invitations the user asks
    /// for: few, they are counted apart so that reading a long history does
    /// not hold them back. Those that can wait only take half of it.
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
    /// What the user asks for and wants now: sending, downloading a file.
    Send,
    /// What the user asks for and can wait: archiving, answering an
    /// invitation. Made only while less than half of what `Send` may use is
    /// used, so that a reply can always follow.
    Change,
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
            return Err(wait_error(LIMITED, self.state.paused_until - now));
        }
        let (made, caps) = match usage {
            Use::FollowUp => return Ok(()),
            Use::Change => (
                &mut self.state.sends,
                [
                    (
                        self.limits.sends_per_hour.div_ceil(2),
                        HOUR_MS,
                        "hourly share of archives and invitations reached",
                    ),
                    (
                        self.limits.sends_per_day.div_ceil(2),
                        DAY_MS,
                        "daily share of archives and invitations reached",
                    ),
                ],
            ),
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
        let mut longest: Option<(i64, &'static str)> = None;
        for (cap, window, label) in caps {
            // The request that has to leave the window before a new one fits.
            let blocking = made.len().checked_sub(cap);
            if let Some(oldest) = blocking.and_then(|i| made.get(i)) {
                let wait = oldest + window - now;
                if wait > longest.map_or(0, |(longest, _)| longest) {
                    longest = Some((wait, label));
                }
            }
        }
        longest.map_or(Ok(()), |(wait, label)| Err(wait_error(label, wait)))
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
        let mut clock_went_back = false;
        loop {
            let wait = {
                // The sync and a command share the limits: from the check to
                // the count, the other must not make a request.
                let _lock = self.lock()?;
                // Reads the file again: it may have made one while this one waited.
                self.check(now_ms(), usage)?;
                let last = self.state.requests.back().max(self.state.sends.back());
                let wait = last.map_or(0, |last| last + millis(gap) - now_ms());
                if wait <= 0 || clock_went_back {
                    // Counted before it is sent: a request that fails was still made.
                    match usage {
                        Use::Read => self.state.requests.push_back(now_ms()),
                        Use::Send | Use::Change | Use::FollowUp => {
                            self.state.sends.push_back(now_ms());
                        }
                    }
                    return self.save();
                }
                wait
            };
            // Never more than one gap, even if the clock went back.
            clock_went_back = wait > millis(gap);
            let wait = Duration::from_millis(wait.unsigned_abs()).min(gap);
            tokio::time::sleep(wait).await;
        }
    }

    /// Change the state, with what another process wrote since.
    fn update(&mut self, change: impl FnOnce(&mut State)) {
        let lock = self.lock();
        if let Err(e) = &lock {
            warn!(error = %e, "LinkedIn limits not locked");
        }
        self.reload();
        change(&mut self.state);
        self.save_or_warn();
    }

    /// Keep other processes from changing the state, until dropped.
    /// Not twice at the same time: it would wait for itself.
    pub(super) fn lock(&self) -> Result<Option<std::fs::File>, LinkedInError> {
        let Some(file) = &self.cookies_file else {
            return Ok(None);
        };
        let path = sidecar(file, LOCK_FILE);
        std::fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .and_then(|lock| lock.lock().map(|()| Some(lock)))
            .map_err(|e| LinkedInError::Connection(format!("cannot lock {}: {e}", path.display())))
    }

    pub(super) fn succeeded(&mut self) {
        if self.state.strikes > 0 {
            self.update(|state| state.strikes = 0);
        }
    }

    /// Pause. Returns how many requests in a row were limited.
    pub(super) fn limited(&mut self) -> u32 {
        let limits = self.limits;
        self.update(|state| {
            let factor = 2u32.saturating_pow(state.strikes.min(16));
            let pause = limits.pause.saturating_mul(factor);
            state.strikes = state.strikes.saturating_add(1);
            state.paused_until = now_ms() + millis(pause.min(limits.max_pause));
        });
        self.state.strikes
    }

    /// Other cookies are about to be tried: an earlier refusal says nothing
    /// about them. The budget and a pause still hold. Returns when the session
    /// in use was refused, for [`Self::restore_refusal`].
    pub(super) fn new_session(&mut self) -> Option<i64> {
        let mut refused_at = None;
        self.update(|state| refused_at = state.refused_at.take());
        refused_at
    }

    /// The other cookies were not kept.
    pub(super) fn restore_refusal(&mut self, refused_at: Option<i64>) {
        self.update(|state| state.refused_at = refused_at);
    }

    /// LinkedIn refused the session, unless `is_replaced` says that there is
    /// another one by now. Returns whether that is so.
    pub(super) fn refused(&mut self, is_replaced: impl FnOnce() -> bool) -> bool {
        let mut replaced = false;
        self.update(|state| {
            replaced = is_replaced();
            if !replaced {
                state.refused_at = Some(now_ms());
            }
        });
        replaced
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
        Limiter::new(limits(), Some(&file)).refused(|| false);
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

    /// Archives stop at half of the hour or the day, whatever used it.
    #[test]
    fn what_can_wait_leaves_half_to_messages() {
        let mut l = Limiter::new(Limits::default(), None);
        let now = 10 * DAY_MS;
        l.state.sends = (0..10).map(|i| now - 50 * 60_000 + i * 60_000).collect();
        assert_eq!(wait_of(l.check(now, Use::Change)), 10 * 60_000);
        assert!(l.check(now, Use::Send).is_ok());
        assert!(l.check(now + 10 * 60_000, Use::Change).is_ok());
        // Both limits: the longest wait is the one that counts.
        l.state.sends = (0..40).map(|i| now - 5 * HOUR_MS + i * 460_000).collect();
        assert_eq!(wait_of(l.check(now, Use::Change)), 19 * HOUR_MS);
        assert!(l.check(now, Use::Send).is_ok());
    }

    /// Many requests at once, each from its own process: none is forgotten.
    #[test]
    fn the_limit_holds_when_requests_are_made_together() {
        let dir = tempfile::tempdir().unwrap();
        let file = cookies(&dir);
        let limits = Limits {
            sends_per_hour: 8,
            sends_per_day: 100,
            ..limits()
        };
        let one = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut limiter = Limiter::new(limits, Some(&file));
            runtime.block_on(limiter.acquire(Use::Change)).is_ok()
        };
        let made = std::thread::scope(|scope| {
            let all: Vec<_> = (0..12).map(|_| scope.spawn(one)).collect();
            all.into_iter()
                .map(|t| t.join().unwrap())
                .filter(|ok| *ok)
                .count()
        });
        assert_eq!(made, 4);
        assert_eq!(Limiter::new(limits, Some(&file)).state.sends.len(), 4);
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
