//! [`UnknownCostPolicy`]: what a [`BudgetLedgerLayer`](super::BudgetLedgerLayer)
//! does with a call it cannot price.

use super::{BudgetLedger, BudgetLedgerLayer};

/// Behaviour when a call's cost cannot be determined: the model has no pricing
/// entry, or a successful response (or completed stream) carries no usage.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum UnknownCostPolicy {
    /// Dispatch the call and charge nothing. This is the default and preserves
    /// the behaviour of a budget that cannot price a call.
    #[default]
    Allow,
    /// Refuse the call before dispatch under hard enforcement when the model has
    /// no pricing entry.
    ///
    /// Soft enforcement never rejects, so this behaves as [`Self::Allow`] there.
    Reject,
    /// Charge this many US dollars for a call the crate cannot price, whether
    /// the model is unpriced or the response carries no usage.
    ChargeEstimate(f64),
}

impl UnknownCostPolicy {
    /// The amount to record for a call whose cost is unknown, or `None` to
    /// charge nothing.
    pub(super) fn charge_usd(self) -> Option<f64> {
        match self {
            // ~keep A non-positive or non-finite amount would record an empty entry or
            // ~keep saturate the ledger's microcent counter; treat it as no charge.
            Self::ChargeEstimate(usd) if usd.is_finite() && usd > 0.0 => Some(usd),
            Self::ChargeEstimate(_) | Self::Allow | Self::Reject => None,
        }
    }
}

impl<L: BudgetLedger> BudgetLedgerLayer<L> {
    /// Handle a call whose cost cannot be determined according to `policy`.
    /// Defaults to [`UnknownCostPolicy::Allow`], which dispatches the call and
    /// charges nothing.
    ///
    /// Under hard enforcement [`UnknownCostPolicy::Reject`] refuses a model with
    /// no pricing entry before the inner service is invoked; soft enforcement
    /// never rejects. [`UnknownCostPolicy::ChargeEstimate`] records the
    /// configured amount for an unpriced model and for a successful response or
    /// completed stream that carries no usage. A free cache hit is never charged
    /// an estimate.
    // ~keep See the `alef(skip)` note on the layer's `new`.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn with_unknown_cost_policy(mut self, policy: UnknownCostPolicy) -> Self {
        self.unknown_cost = policy;
        self
    }
}
