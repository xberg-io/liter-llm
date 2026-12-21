//! Pre-flight headroom check a hedge policy uses to suppress extra attempts.

use super::{BudgetLedger, BudgetSnapshot, CostCheckContext};

/// Advise the hedge layer wiring whether to issue a speculative duplicate
/// request for the given pre-flight context.
///
/// Returns `false` (suppress hedging) when issuing a second speculative copy
/// of the request would push any budget dimension over its limit.  The hedge
/// wiring callsite should consult this before enabling the hedge policy.
///
/// # Parameters
///
/// * `ledger` — the live budget ledger to consult.
/// * `ctx` — pre-flight context identifying the user / key / model.
/// * `estimated_cost_usd` — expected cost of **one** copy of the request.  A
///   hedged call doubles this cost, so the check uses `2 × estimated_cost`.
/// * `safety_margin_pct` — fraction of each limit to reserve before blocking
///   hedging (e.g. `0.10` stops hedging when spend would exceed 90 % of the
///   limit).  Must be in `[0.0, 1.0)`.
///
/// # Logic
///
/// For each budget dimension that is both tracked in the ledger snapshot and
/// has a configured limit on `ledger`, hedging is suppressed when:
///
/// ```text
/// current_spend + outstanding_reservations + 2 × estimated_cost
///     >= limit × (1 − safety_margin_pct)
/// ```
///
/// `outstanding_reservations` comes from [`BudgetLedger::reserved_usd`], so a
/// hedge copy cannot use headroom an already-admitted call holds.
/// A `budget_limit_usd` carried by `ctx` counts as a per-key cap when the
/// ledger has no configured limit for that key or, when the request has no key
/// id, for its tenant.
/// Returns `true` only if **all** applicable dimensions have sufficient
/// headroom for two copies of the call.
#[must_use]
pub fn should_hedge<L: BudgetLedger>(
    ledger: &L,
    ctx: &CostCheckContext<'_>,
    estimated_cost_usd: f64,
    safety_margin_pct: f64,
) -> bool {
    let snap = ledger.snapshot();
    let held = ledger.reserved_usd(ctx);
    let hedge_cost = 2.0 * estimated_cost_usd;
    let margin = safety_margin_pct.clamp(0.0, 0.999);

    let has_headroom = |spend: f64, limit: f64| -> bool {
        let effective_limit = limit * (1.0 - margin);
        spend + held + hedge_cost < effective_limit
    };

    if let Some(global_limit) = snap.limit_global
        && !has_headroom(snap.global_spend_usd, global_limit)
    {
        return false;
    }

    if let Some(user) = ctx.user_id
        && let Some(&user_limit) = snap.limits_per_user.get(user)
    {
        let user_spend = snap.per_user.get(user).copied().unwrap_or(0.0);
        if !has_headroom(user_spend, user_limit) {
            return false;
        }
    }

    key_and_tenant_have_headroom(&snap, ctx, has_headroom)
}

/// Check the API-key and tenant dimensions, including a request's own budget cap.
fn key_and_tenant_have_headroom(
    snap: &BudgetSnapshot,
    ctx: &CostCheckContext<'_>,
    has_headroom: impl Fn(f64, f64) -> bool,
) -> bool {
    let tenant_configured = ctx
        .tenant_id
        .and_then(|tenant| snap.limits_per_tenant.get(tenant).copied());
    // ~keep A request cap is a per-key cap, matching the ledger's admission: it
    // ~keep applies to the API-key dimension when the request has one, and to
    // ~keep the tenant dimension otherwise. A configured tenant limit wins.
    let request_cap = ctx.budget_limit_usd.filter(|_| tenant_configured.is_none());

    if let Some(key) = ctx.api_key_id {
        let key_limit = snap.limits_per_api_key.get(key).copied().or(request_cap);
        if let Some(limit) = key_limit {
            let key_spend = snap.per_api_key.get(key).copied().unwrap_or(0.0);
            if !has_headroom(key_spend, limit) {
                return false;
            }
        }
    }

    if let Some(tenant) = ctx.tenant_id {
        let tenant_limit = tenant_configured.or_else(|| request_cap.filter(|_| ctx.api_key_id.is_none()));
        if let Some(limit) = tenant_limit {
            let tenant_spend = snap.per_tenant.get(tenant).copied().unwrap_or(0.0);
            if !has_headroom(tenant_spend, limit) {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::super::{BudgetLedger, CostRecordContext, DimensionLimits, InMemoryBudgetLedger};
    use super::*;

    /// Regression for #531: a resolver-supplied cap must gate hedging even when
    /// no configured limit exists. $1 cap, $0.90 spend, $0.10 copy
    /// → $0.90 + 2×$0.10 = $1.10 ≥ $1.00 → suppressed.
    #[tokio::test]
    async fn should_hedge_respects_request_budget_cap() {
        let ledger = InMemoryBudgetLedger::new(DimensionLimits::default(), Duration::from_secs(3600));

        ledger
            .record(&CostRecordContext {
                model: "gpt-4",
                provider: "openai",
                tenant_id: Some("acme"),
                user_id: None,
                api_key_id: Some("key-a"),
                cost_usd: 0.90,
                tokens_in: 100,
                tokens_out: 50,
                timestamp: SystemTime::now(),
            })
            .await;

        let ctx = CostCheckContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: Some("acme"),
            user_id: None,
            api_key_id: Some("key-a"),
            budget_limit_usd: Some(1.0),
            timestamp: SystemTime::now(),
        };

        assert!(
            !should_hedge(&ledger, &ctx, 0.10, 0.0),
            "the request cap must suppress hedging once spend plus two copies would exceed it"
        );
    }

    /// A configured limit for the same dimension still wins over the request cap,
    /// so a resolver cannot widen an operator-configured budget.
    #[tokio::test]
    async fn should_hedge_configured_limit_wins_over_request_cap() {
        let mut limits = DimensionLimits::default();
        limits.per_api_key.insert("key-a".to_owned(), 10.0);
        let ledger = InMemoryBudgetLedger::new(limits, Duration::from_secs(3600));

        ledger
            .record(&CostRecordContext {
                model: "gpt-4",
                provider: "openai",
                tenant_id: Some("acme"),
                user_id: None,
                api_key_id: Some("key-a"),
                cost_usd: 0.90,
                tokens_in: 100,
                tokens_out: 50,
                timestamp: SystemTime::now(),
            })
            .await;

        let ctx = CostCheckContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: Some("acme"),
            user_id: None,
            api_key_id: Some("key-a"),
            budget_limit_usd: Some(0.001),
            timestamp: SystemTime::now(),
        };

        assert!(
            should_hedge(&ledger, &ctx, 0.10, 0.0),
            "the configured $10 cap must win over the tiny request cap"
        );
    }
}
