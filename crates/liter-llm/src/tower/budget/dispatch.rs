//! Cross-layer signals for budgeted, hedged attempts.
//!
//! Two task-local scopes travel with a request:
//!
//! - [`AttemptDispatch`] is installed by [`crate::tower::hedge`] around each
//!   attempt. [`BudgetLedgerService`](super::BudgetLedgerService) clears it
//!   while it reserves and provider-facing layers set it once the provider call
//!   starts. A losing attempt is charged its estimate only when the flag is set,
//!   so an attempt cancelled in budget preflight or a cache lookup owes nothing.
//! - [`BudgetAdmission`] is installed by the budget layer for a rejected
//!   hard-enforcement call. Cache and provider layers consult it, so a cache
//!   hit can still answer while a call that would reach the provider is
//!   refused without dispatching it.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::{BudgetDimension, BudgetVerdict};
use crate::error::LiterLlmError;

/// Whether one hedged attempt's provider call has started, whether it lost, and
/// whether another component already owns its accounting.
#[derive(Debug)]
pub(crate) struct AttemptDispatch {
    dispatched: AtomicBool,
    accounted: AtomicBool,
    selected: AtomicBool,
    policy_estimate_bits: AtomicU64,
    race_won: Arc<AtomicBool>,
}

impl AttemptDispatch {
    fn new(race_won: Arc<AtomicBool>) -> Self {
        // ~keep Default to dispatched: a stack without a budget layer never clears the flag,
        // ~keep and its attempt did reach the provider.
        Self {
            dispatched: AtomicBool::new(true),
            accounted: AtomicBool::new(false),
            selected: AtomicBool::new(false),
            policy_estimate_bits: AtomicU64::new(0.0_f64.to_bits()),
            race_won,
        }
    }

    pub(crate) fn begin_preflight(&self) {
        self.dispatched.store(false, Ordering::Release);
    }

    pub(crate) fn dispatched(&self) {
        self.dispatched.store(true, Ordering::Release);
    }

    pub(crate) fn is_dispatched(&self) -> bool {
        self.dispatched.load(Ordering::Acquire)
    }

    /// Record that a reservation guard or detached record owns this attempt's
    /// charge, so the hedge hook must not add an estimate on top.
    pub(crate) fn mark_accounted(&self) {
        self.accounted.store(true, Ordering::Release);
    }

    /// Whether another component already owns this attempt's accounting.
    pub(crate) fn is_accounted(&self) -> bool {
        self.accounted.load(Ordering::Acquire)
    }

    /// Mark this attempt as the winning hedge result.
    pub(crate) fn mark_selected(&self) {
        self.selected.store(true, Ordering::Release);
    }

    /// A dispatched attempt that lost the race and was not selected.
    pub(crate) fn is_loser(&self) -> bool {
        self.is_dispatched() && self.race_won() && !self.selected.load(Ordering::Acquire)
    }

    /// Record the hedge policy's estimate for one copy of the request.
    pub(crate) fn set_policy_estimate(&self, estimate_usd: f64) {
        self.policy_estimate_bits
            .store(estimate_usd.to_bits(), Ordering::Release);
    }

    /// The hedge policy's estimate for this attempt, or `0.0`.
    pub(crate) fn policy_estimate(&self) -> f64 {
        f64::from_bits(self.policy_estimate_bits.load(Ordering::Acquire))
    }

    pub(crate) fn race_won(&self) -> bool {
        self.race_won.load(Ordering::Acquire)
    }
}

tokio::task_local! {
    /// Dispatch state of the hedged attempt running in the current task.
    pub(crate) static ATTEMPT_DISPATCH: Arc<AttemptDispatch>;
}

/// Create the dispatch state for one hedged attempt.
pub(crate) fn attempt_dispatch(race_won: Arc<AtomicBool>) -> Arc<AttemptDispatch> {
    Arc::new(AttemptDispatch::new(race_won))
}

/// Run `future` under an existing attempt's dispatch state.
///
/// Spawned tasks do not inherit task-locals, so an outer budget admission is
/// re-scoped here too; otherwise a denial from a budget layer outside the hedge
/// would be invisible to the provider boundary inside it.
pub(crate) fn scope_attempt<F: Future>(dispatch: Arc<AttemptDispatch>, future: F) -> impl Future<Output = F::Output> {
    let admission = current_budget_admission();
    ATTEMPT_DISPATCH.scope(dispatch, async move {
        match admission {
            Some(admission) => BUDGET_ADMISSION.scope(admission, future).await,
            None => future.await,
        }
    })
}

/// The dispatch state of the current hedged attempt, if a hedge scoped one.
pub(crate) fn current_attempt_dispatch() -> Option<Arc<AttemptDispatch>> {
    ATTEMPT_DISPATCH.try_with(Arc::clone).ok()
}

/// Mark the current hedged attempt as reserving, before it reaches the provider.
pub(crate) fn begin_attempt_preflight() {
    let _ = ATTEMPT_DISPATCH.try_with(|state| state.begin_preflight());
}

/// Mark the current hedged attempt as having started its provider call.
pub(crate) fn mark_attempt_dispatched() {
    let _ = ATTEMPT_DISPATCH.try_with(|state| state.dispatched());
}

/// Mark the current hedged attempt as having its charge owned elsewhere.
pub(crate) fn mark_attempt_accounted() {
    let _ = ATTEMPT_DISPATCH.try_with(|state| state.mark_accounted());
}

/// Whether the current hedged attempt's charge is already owned.
pub(crate) fn current_attempt_accounted() -> bool {
    ATTEMPT_DISPATCH.try_with(|state| state.is_accounted()).unwrap_or(false)
}

/// Admission outcome shared with cache and provider layers for one call.
#[derive(Debug, Default)]
pub(crate) struct BudgetAdmission {
    denied: Mutex<Option<BudgetVerdict>>,
}

impl BudgetAdmission {
    pub(crate) fn deny(&self, verdict: BudgetVerdict) {
        *self.denied.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(verdict);
    }

    pub(crate) fn denial(&self) -> Option<BudgetVerdict> {
        self.denied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

tokio::task_local! {
    /// Admission state of the call running in the current task.
    pub(crate) static BUDGET_ADMISSION: Arc<BudgetAdmission>;
}

/// Run `future` under `admission`, so inner layers can honour a rejection.
///
/// Any denial already visible from an outer budget layer is carried into the
/// nested scope; otherwise an inner layer's empty admission would hide it.
pub(crate) fn scope_budget_admission<F: Future>(
    admission: Arc<BudgetAdmission>,
    future: F,
) -> impl Future<Output = F::Output> {
    if let Some(existing) = budget_denial() {
        admission.deny(existing);
    }
    BUDGET_ADMISSION.scope(admission, future)
}

/// The admission rejection for the current call, when it was denied.
pub(crate) fn budget_denial() -> Option<BudgetVerdict> {
    BUDGET_ADMISSION.try_with(|admission| admission.denial()).ok().flatten()
}

/// The admission state of the current call, if a budget layer scoped one.
pub(crate) fn current_budget_admission() -> Option<Arc<BudgetAdmission>> {
    BUDGET_ADMISSION.try_with(Arc::clone).ok()
}

/// Build the error a rejected admission returns to the caller.
pub(crate) fn rejection_error(reason: &str, dimension: &BudgetDimension) -> LiterLlmError {
    let model = match dimension {
        BudgetDimension::Model(model) => Some(model.clone()),
        _ => None,
    };
    LiterLlmError::BudgetExceeded {
        message: reason.to_owned(),
        model,
    }
}
