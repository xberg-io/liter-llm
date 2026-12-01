//! Per-virtual-key budget ledger used by the default proxy path.

use std::time::Duration;

use liter_llm::tower::{
    BudgetLedger, BudgetSnapshot, BudgetVerdict, CostCheckContext, CostRecordContext, DimensionLimits,
    InMemoryBudgetLedger,
};

use super::build_budget_limits;
use crate::config::VirtualKeyConfig;

/// Calendar-month sliding-window budget in USD, per virtual key.
///
/// `VirtualKeyConfig::budget_limit` used to feed a process-lifetime counter
/// in `KeyLimitService` that never rolled over and never reset. This ledger
/// implements `liter_llm::tower::BudgetLedger` by delegating every call to a
/// real `liter_llm::tower::InMemoryBudgetLedger`, keyed on the `per_tenant`
/// dimension with a 30-day window — a calendar-month approximation, matching
/// the convention `InMemoryBudgetLedger::from_config` already documents for
/// the core crate's own legacy `BudgetConfig` path.
///
/// Pair with `liter_llm::tower::BudgetLedgerLayer` in the Tower stack; see
/// `service_pool::build_service_stack`.
pub struct PerKeyBudgetLedger {
    inner: InMemoryBudgetLedger,
}

/// Calendar-month approximation used for the default per-key budget window.
pub(crate) const CALENDAR_MONTH_APPROXIMATION: Duration = Duration::from_secs(30 * 24 * 3600);

impl PerKeyBudgetLedger {
    /// Build a ledger from the configured virtual keys, using the default
    /// 30-day (calendar-month approximation) window.
    #[must_use]
    pub fn new(keys: &[VirtualKeyConfig]) -> Self {
        Self::new_with_window(keys, CALENDAR_MONTH_APPROXIMATION)
    }

    /// Build a ledger with an explicit window. Exposed at `pub(crate)` so
    /// callers can prove rollover behaviour without waiting 30 real days.
    #[must_use]
    pub(crate) fn new_with_window(keys: &[VirtualKeyConfig], window: Duration) -> Self {
        Self {
            inner: Self::build_ledger(keys, window),
        }
    }

    fn build_ledger(keys: &[VirtualKeyConfig], window: Duration) -> InMemoryBudgetLedger {
        let limits = DimensionLimits {
            per_tenant: build_budget_limits(keys),
            ..Default::default()
        };
        InMemoryBudgetLedger::new(limits, window)
    }

    /// Replace the live per-key budget limits, taking effect for every
    /// request handled after this call returns — no `ServicePool` rebuild
    /// needed.
    ///
    /// Delegates to `InMemoryBudgetLedger::update_limits`, which swaps only
    /// the configured caps and leaves accumulated month-to-date spend
    /// untouched — a config reload no longer resets a tenant's budget.
    pub fn update_limits(&self, keys: &[VirtualKeyConfig]) {
        let limits = DimensionLimits {
            per_tenant: build_budget_limits(keys),
            ..Default::default()
        };
        self.inner.update_limits(limits);
    }
}

impl BudgetLedger for PerKeyBudgetLedger {
    fn record<'a>(
        &'a self,
        ctx: &'a CostRecordContext<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        self.inner.record(ctx)
    }

    fn check<'a>(
        &'a self,
        ctx: &'a CostCheckContext<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BudgetVerdict> + Send + 'a>> {
        self.inner.check(ctx)
    }

    fn snapshot(&self) -> BudgetSnapshot {
        self.inner.snapshot()
    }
}
