//! The time, which `connector::native_model` simulates.

/// Epoch milliseconds.
pub(crate) fn now_ms() -> i64 {
    #[cfg(test)]
    if let Some(now) = simulated::now() {
        return now;
    }
    chrono::Utc::now().timestamp_millis()
}

/// Epoch seconds.
pub(crate) fn unix_now() -> i64 {
    now_ms() / 1000
}

#[cfg(test)]
pub(crate) mod simulated {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;

    thread_local! {
        static CLOCK: RefCell<Option<Arc<AtomicI64>>> = const { RefCell::new(None) };
    }

    /// From now on, this thread has the time of `clock`.
    pub(crate) fn follow(clock: Arc<AtomicI64>) {
        CLOCK.set(Some(clock));
    }

    pub(super) fn now() -> Option<i64> {
        CLOCK.with_borrow(|clock| Some(clock.as_ref()?.load(Ordering::SeqCst)))
    }
}
