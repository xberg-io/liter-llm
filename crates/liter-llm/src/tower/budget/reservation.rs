//! [`Reservation`] and the hold bookkeeping a native
//! [`BudgetLedger`](super::BudgetLedger) needs to implement
//! [`reserve`](super::BudgetLedger::reserve), [`settle`](super::BudgetLedger::settle) and
//! [`release`](super::BudgetLedger::release).

use std::time::SystemTime;

use super::{BudgetVerdict, CostCheckContext, CostRecordContext};
use crate::types::Usage;

/// Identifies a [`Reservation`] within the ledger that issued it.
///
/// Ids come from the issuing ledger's own namespace, so two reservations
/// created by different ledgers may share a value.
#[cfg_attr(alef, alef(skip))]
pub type ReservationId = u64;

/// An amount a [`BudgetLedger`](super::BudgetLedger) has set aside for one in-flight call.
///
/// Returned by [`reserve`](super::BudgetLedger::reserve) and consumed by exactly one of
/// [`settle`](super::BudgetLedger::settle) or
/// [`release`](super::BudgetLedger::release). It is deliberately not `Clone`:
/// moving it into settlement makes double-charging a compile-time problem
/// rather than a runtime one.
///
/// A ledger that enforces limits atomically returns a held reservation carrying
/// its own [`ReservationId`] (see [`Reservation::held`]). The default
/// [`reserve`](super::BudgetLedger::reserve) holds nothing; its reservation
/// carries the request attribution instead, so the default
/// [`settle`](super::BudgetLedger::settle) can still record the cost through
/// [`record`](super::BudgetLedger::record).
#[cfg_attr(alef, alef(skip))]
#[derive(Debug)]
pub struct Reservation {
    id: Option<ReservationId>,
    estimate_usd: f64,
    verdict: BudgetVerdict,
    attribution: Option<ReservationAttribution>,
}

impl Reservation {
    /// Build a reservation for `estimate_usd` the ledger has held under `id`.
    ///
    /// Implementations that override [`reserve`](super::BudgetLedger::reserve) return this for
    /// an admitted call. They must also override
    /// [`settle`](super::BudgetLedger::settle) and
    /// [`release`](super::BudgetLedger::release), which are the only methods
    /// that can discharge the hold.
    #[must_use]
    pub fn held(id: ReservationId, estimate_usd: f64) -> Self {
        Self {
            id: Some(id),
            estimate_usd,
            verdict: BudgetVerdict::Allow,
            attribution: None,
        }
    }

    /// Build a reservation the ledger refused because `verdict` rejected it.
    ///
    /// No amount is held; the layer returns the rejection without dispatching
    /// the call under hard enforcement.
    #[must_use]
    pub fn rejected(verdict: BudgetVerdict, estimate_usd: f64) -> Self {
        Self {
            id: None,
            estimate_usd,
            verdict,
            attribution: None,
        }
    }

    /// The ledger-assigned hold id, or `None` when no amount is held.
    #[must_use]
    pub fn id(&self) -> Option<ReservationId> {
        self.id
    }

    /// The pre-call cost estimate this reservation covers, in USD.
    #[must_use]
    pub fn estimate_usd(&self) -> f64 {
        self.estimate_usd
    }

    /// The verdict the ledger returned.
    #[must_use]
    pub fn verdict(&self) -> &BudgetVerdict {
        &self.verdict
    }

    /// Whether the ledger refused the reservation.
    #[must_use]
    pub fn is_rejected(&self) -> bool {
        matches!(self.verdict, BudgetVerdict::Reject { .. })
    }

    /// Reservation the default `reserve` returns: no hold, but the attribution
    /// the default `settle` records with.
    pub(super) fn default_hold(ctx: &CostCheckContext<'_>, estimate_usd: f64) -> Self {
        Self {
            id: None,
            estimate_usd,
            verdict: BudgetVerdict::Allow,
            attribution: Some(ReservationAttribution::from_check(ctx)),
        }
    }

    /// Reservation a native ledger returns after holding `estimate_usd`, with
    /// the attribution `settle` records the cost against.
    pub(super) fn attributed(id: ReservationId, estimate_usd: f64, ctx: &CostCheckContext<'_>) -> Self {
        Self {
            id: Some(id),
            estimate_usd,
            verdict: BudgetVerdict::Allow,
            attribution: Some(ReservationAttribution::from_check(ctx)),
        }
    }

    pub(super) fn into_parts(
        self,
    ) -> (
        Option<ReservationId>,
        f64,
        BudgetVerdict,
        Option<ReservationAttribution>,
    ) {
        (self.id, self.estimate_usd, self.verdict, self.attribution)
    }
}

/// Owned request attribution a reservation carries to settlement.
///
/// [`CostCheckContext`] borrows its fields, but a reservation outlives the
/// call's borrow of the request, so settlement needs owned copies.
#[derive(Debug)]
pub(super) struct ReservationAttribution {
    model: String,
    provider: String,
    tenant_id: Option<String>,
    user_id: Option<String>,
    api_key_id: Option<String>,
}

impl ReservationAttribution {
    fn from_check(ctx: &CostCheckContext<'_>) -> Self {
        Self {
            model: ctx.model.to_owned(),
            provider: ctx.provider.to_owned(),
            tenant_id: ctx.tenant_id.map(str::to_owned),
            user_id: ctx.user_id.map(str::to_owned),
            api_key_id: ctx.api_key_id.map(str::to_owned),
        }
    }

    pub(super) fn record_context(&self, cost_usd: f64, usage: Option<&Usage>) -> CostRecordContext<'_> {
        CostRecordContext {
            model: &self.model,
            provider: &self.provider,
            tenant_id: self.tenant_id.as_deref(),
            user_id: self.user_id.as_deref(),
            api_key_id: self.api_key_id.as_deref(),
            cost_usd,
            tokens_in: usage.map_or(0, |usage| usage.prompt_tokens),
            tokens_out: usage.map_or(0, |usage| usage.completion_tokens),
            timestamp: SystemTime::now(),
        }
    }
}

/// A budget dimension an outstanding reservation sets headroom aside on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum HoldKey {
    Global,
    Model(String),
    Tenant(String),
    User(String),
    ApiKey(String),
}

/// An amount a ledger has set aside for one call, keyed by the dimensions it
/// reserves headroom against.
#[derive(Debug)]
pub(super) struct HeldReservation {
    /// Held amount in microcents (USD × 1_000_000).
    pub(super) estimate_mc: u64,
    pub(super) keys: Vec<HoldKey>,
}
