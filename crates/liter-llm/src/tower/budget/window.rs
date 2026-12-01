//! Sliding-window spend accumulator shared by the in-memory ledger's
//! dimensions.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::{microcents_to_usd, usd_to_microcents};

/// Sliding-window accumulator for a single budget dimension.
///
/// Each dimension (global, model, tenant, user, API-key) maintains its own
/// pair of `(spend_microcents, window_start)`.  When the window elapses the
/// counters are atomically zeroed so that the limit applies fresh each period.
///
/// All values are stored in **microcents** (`USD × 1_000_000`) to avoid
/// floating-point atomics while retaining sub-cent precision.
#[derive(Debug)]
pub(super) struct WindowEntry {
    /// Accumulated spend in microcents (USD × 1_000_000).
    pub(super) spend_mc: AtomicU64,
    /// Epoch seconds at which the current window started.
    pub(super) window_start_secs: AtomicU64,
    /// Window duration in seconds.
    pub(super) window_secs: u64,
    /// Serialises rollover against [`WindowEntry::reset`].
    ///
    /// Only the rollover path takes it (once per window), so the hot read path
    /// stays lock-free. Without it a reset landing between the rollover's
    /// window change and its old-spend subtraction could subtract pre-reset
    /// spend from spend recorded in the new window.
    rollover: Mutex<()>,
}

impl WindowEntry {
    pub(super) fn new(window: Duration) -> Self {
        let now_secs = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            spend_mc: AtomicU64::new(0),
            window_start_secs: AtomicU64::new(now_secs),
            window_secs: window.as_secs(),
            rollover: Mutex::new(()),
        }
    }

    fn now_secs(now: SystemTime) -> u64 {
        now.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs()
    }

    /// Return current spend in USD, resetting if the window has elapsed.
    ///
    /// The rollover winner subtracts the snapshot of `spend_mc` taken **before**
    /// it advances the window, so concurrent `fetch_add` calls that land after
    /// the snapshot are preserved in the counter. The rollover mutex makes that
    /// identity change and subtraction atomic against [`Self::reset`].
    pub(super) fn spend_usd(&self, now: SystemTime) -> f64 {
        let now_secs = Self::now_secs(now);
        let start = self.window_start_secs.load(Ordering::Acquire);
        if now_secs.saturating_sub(start) >= self.window_secs {
            let _rollover = self.rollover.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // ~keep Re-read under the lock: a concurrent rollover or reset may have
            // ~keep already advanced the window.
            let start = self.window_start_secs.load(Ordering::Acquire);
            if now_secs.saturating_sub(start) >= self.window_secs {
                // ~keep Snapshot before advancing so racing increments after this point survive.
                let old_mc = self.spend_mc.load(Ordering::Acquire);
                self.window_start_secs.store(now_secs, Ordering::Release);
                // ~keep Safe `fetch_sub`: only `reset` could clear the counter, and it
                // ~keep shares this mutex; every other update only adds.
                self.spend_mc.fetch_sub(old_mc, Ordering::AcqRel);
            }
        }
        microcents_to_usd(self.spend_mc.load(Ordering::Acquire))
    }

    /// Add `usd` to this entry, respecting the sliding window.
    pub(super) fn add(&self, usd: f64, now: SystemTime) {
        let _ = self.spend_usd(now);
        self.spend_mc.fetch_add(usd_to_microcents(usd), Ordering::AcqRel);
    }

    /// Clear this entry and start a fresh window at `now`.
    ///
    /// Shares the rollover mutex, so a pending rollover cannot subtract
    /// pre-reset spend from a value recorded after this reset.
    pub(super) fn reset(&self, now: SystemTime) {
        let _rollover = self.rollover.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.spend_mc.store(0, Ordering::Release);
        self.window_start_secs.store(Self::now_secs(now), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spend recorded after a reset must survive the next window read; the
    /// rollover must not subtract the pre-reset amount from it.
    #[test]
    fn reset_does_not_let_a_later_rollover_subtract_new_spend() {
        let entry = WindowEntry::new(Duration::from_secs(3600));
        let now = SystemTime::now();

        entry.add(0.02, now);
        entry.reset(now);
        entry.add(0.01, now);

        assert!(
            (entry.spend_usd(now) - 0.01).abs() < 1e-9,
            "new spend must remain after a reset"
        );
    }
}
