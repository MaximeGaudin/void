//! Process-shared Gmail quota bucket (CLI + sync daemon, same store).

use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, warn};
use void_core::db::Database;

/// The bucket counts Gmail quota units, not requests: a `threads.get` in full
/// format costs 120 units while `history.list` costs 2 (see [`super::quota`]).
/// Google allows 6,000 units per user per minute for one OAuth project; the
/// CLI and the daemon share this bucket (same store), and other clients of
/// the same project may draw on the user's quota too, so 80 % of it is used.
const CAPACITY: f64 = super::quota::PER_USER_UNITS_PER_MINUTE as f64 * 0.8;
const REFILL_PER_SEC: f64 = CAPACITY / 60.0;
const KEY: &str = "gmail_rate_limit";
const MAX_WAIT: Duration = Duration::from_secs(60);

/// Token bucket persisted in SQLite `sync_state`.
pub struct StoreRateLimiter {
    db: Arc<Database>,
    connection_id: String,
    /// Quota units charged per [`Self::acquire`].
    units: u32,
}

impl StoreRateLimiter {
    /// `db` is shared: a connector opens the store once, not once per call.
    /// Charges one unit per call until [`Self::charging`] says otherwise.
    pub fn new(db: Arc<Database>, connection_id: String) -> Self {
        Self {
            db,
            connection_id,
            units: 1,
        }
    }

    /// The same bucket, charging `units` per call.
    pub fn charging(&self, units: u32) -> Self {
        Self {
            db: self.db.clone(),
            connection_id: self.connection_id.clone(),
            units,
        }
    }

    /// Wait until the call's units are available. Errors (and a missing
    /// store) fail open.
    pub async fn acquire(&self) {
        loop {
            match self.db.take_rate_tokens(
                &self.connection_id,
                KEY,
                self.units as f64,
                CAPACITY,
                REFILL_PER_SEC,
            ) {
                Ok(wait) if wait.is_zero() => return,
                Ok(wait) => {
                    let sleep = wait.min(MAX_WAIT);
                    debug!(
                        wait_ms = sleep.as_millis() as u64,
                        connection_id = %self.connection_id,
                        "gmail: waiting for rate-limit token"
                    );
                    tokio::time::sleep(sleep).await;
                }
                Err(e) => {
                    warn!(error = %e, "gmail: rate limiter failed open");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn acquire_returns_at_once_while_tokens_remain() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let limiter = StoreRateLimiter::new(db.clone(), "g".into());
        let started = std::time::Instant::now();
        for _ in 0..10 {
            limiter.acquire().await;
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        // The bucket is shared through the store: another limiter on the
        // same connection draws from it too.
        let other = StoreRateLimiter::new(db, "g".into());
        other.acquire().await;
    }

    #[test]
    fn the_bucket_counts_quota_units() {
        let db = Database::open_in_memory().unwrap();
        // A fresh bucket serves 40 full thread reads (40 x 120 = 4,800
        // units, 80 % of the per-minute quota), then asks the 41st to wait.
        for _ in 0..40 {
            let wait = db
                .take_rate_tokens("g", KEY, 120.0, CAPACITY, REFILL_PER_SEC)
                .unwrap();
            assert!(wait.is_zero());
        }
        let wait = db
            .take_rate_tokens("g", KEY, 120.0, CAPACITY, REFILL_PER_SEC)
            .unwrap();
        assert!(wait > Duration::from_secs(1), "{wait:?}");
        assert_eq!(CAPACITY, 4_800.0);
    }
}
