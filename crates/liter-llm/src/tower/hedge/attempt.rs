//! Accounting for a hedged attempt that loses the race, and its cache outcome.

use std::cell::Cell;
use std::future::Future;
use std::sync::Arc;

use super::HedgePolicy;
use crate::observability::usage::CacheState;
use crate::tower::budget::AttemptDispatch;
use crate::tower::cache::{CACHE_STATE_CELL, current_cache_state};
use crate::tower::types::LlmRequest;

/// Settles a dispatched hedged attempt's estimated cost when it loses the race.
pub(super) struct AttemptSettlement<P: HedgePolicy> {
    policy: Arc<P>,
    attempt: u32,
    req: LlmRequest,
    dispatch: Arc<AttemptDispatch>,
    armed: bool,
}

impl<P: HedgePolicy> AttemptSettlement<P> {
    pub(super) fn armed(policy: Arc<P>, attempt: u32, req: LlmRequest, dispatch: Arc<AttemptDispatch>) -> Self {
        Self {
            policy,
            attempt,
            req,
            dispatch,
            armed: true,
        }
    }

    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

impl<P: HedgePolicy> Drop for AttemptSettlement<P> {
    fn drop(&mut self) {
        // ~keep Notify every dispatched loser. Charging is decided by the policy: the budget
        // ~keep guard/record marks the attempt accounted and skips its estimate.
        if self.armed && self.dispatch.is_loser() {
            self.policy.on_attempt_cancelled(self.attempt, &self.req);
        }
    }
}

/// Run `future` with a fresh cache-state cell and return what it recorded.
///
/// Spawned hedge tasks do not inherit the parent's cell, so each attempt scopes
/// its own; the winner's outcome is published when it is selected.
pub(super) async fn run_with_cache_state<F: Future>(future: F) -> (CacheState, F::Output) {
    CACHE_STATE_CELL
        .scope(Cell::new(CacheState::Bypass), async move {
            let output = future.await;
            (current_cache_state(), output)
        })
        .await
}
