//! [`InMemoryBudgetLedger`] construction, sliding-window bookkeeping, and its
//! [`BudgetLedger`] implementation.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwap;
use dashmap::DashMap;

use super::reservation::{HeldReservation, HoldKey};
use super::window::WindowEntry;
use super::{
    BudgetConfig, BudgetDimension, BudgetLedger, BudgetMetricsLabels, BudgetSnapshot, BudgetVerdict, CostCheckContext,
    CostRecordContext, DimensionLimits, LabelledPrincipals, Reservation, ReservationId, microcents_to_usd,
    usd_to_microcents,
};
use crate::types::Usage;

/// In-memory [`BudgetLedger`] backed by [`DashMap`]s with sliding-window reset.
///
/// Use [`InMemoryBudgetLedger::new`] for full control or
/// [`InMemoryBudgetLedger::from_config`] to build from an existing
/// [`BudgetConfig`] (for backward compatibility).
///
/// `limits` lives behind an [`ArcSwap`] rather than a plain field so that
/// [`InMemoryBudgetLedger::update_limits`] can hot-swap the configured caps —
/// e.g. on a config reload — without touching the per-tenant/per-user/
/// per-API-key spend already accumulated in the `DashMap`s below. This keeps
/// the read path (`check`/`snapshot`) lock-free: a swap is a single atomic
/// pointer load, matching the concurrency style the sliding-window
/// accumulators already use.
///
/// # Bounded dimensions
///
/// `per_user` is keyed by the request's free-text `user` field and
/// `per_api_key` by a caller-supplied API-key identifier — both are
/// attacker-controlled, arbitrary-cardinality inputs, so they are capped at
/// `max_principal_entries` entries (see [`Self::with_max_principal_entries`]
/// to override). `per_model` and `per_tenant` are keyed by operator-controlled
/// values (the deployment's configured model list / tenant roster) with
/// naturally bounded cardinality, so they are deliberately left uncapped —
/// capping them would add eviction-policy risk (see below) for a dimension
/// that was never the actual memory-exhaustion vector.
///
/// # Why eviction never touches recorded spend
///
/// This is a *spend ledger*, not a cache: an entry's value is money already
/// billed against a principal. Evicting a live (non-zero-spend) entry to make
/// room for a newcomer would silently forgive that spend, which is a budget
/// bypass — a caller could burn through their limit, get evicted by
/// cardinality pressure from other callers, and come back with a fresh
/// budget. So the cap (`entry_add_capped`) only ever reclaims entries
/// whose recorded spend reads as exactly zero, and once no such entries
/// remain it **declines to track new principals** rather than evict a live
/// one — the call still succeeds and global/per-model spend is still
/// recorded, but that one principal's per-user/per-API-key budget is
/// unenforced until capacity frees up. This is a known, deliberate trade-off:
/// bounded memory always wins, at the cost of enforcement granularity (never
/// of already-recorded spend) under sustained cardinality pressure.
#[derive(Debug)]
pub struct InMemoryBudgetLedger {
    pub(super) limits: ArcSwap<DimensionLimits>,
    pub(super) window: Duration,
    pub(super) global: Arc<WindowEntry>,
    pub(super) per_model: Arc<DashMap<String, WindowEntry>>,
    pub(super) per_tenant: Arc<DashMap<String, WindowEntry>>,
    pub(super) per_user: Arc<DashMap<String, WindowEntry>>,
    pub(super) per_api_key: Arc<DashMap<String, WindowEntry>>,
    pub(super) max_principal_entries: usize,
    // ~keep Only read by the `otel` block in `record`; a tower-only build would
    // ~keep otherwise warn that the setter's value is never used.
    #[cfg_attr(not(feature = "otel"), allow(dead_code))]
    pub(super) budget_metrics_labels: BudgetMetricsLabels,
    // ~keep Metric-label admission is separate from the reclaimable spend maps: a
    // ~keep series outlives the entry that admitted it, so reclamation must not
    // ~keep free a label slot for a different principal.
    #[cfg_attr(not(feature = "otel"), allow(dead_code))]
    pub(super) labelled_principals: LabelledPrincipals,
    // ~keep Serialises admission, settlement and release: a reserve and a hold-to-spend
    // ~keep update must never interleave, or both can observe the same headroom free.
    pub(super) admission: std::sync::Mutex<AdmissionState>,
    pub(super) holds: DashMap<ReservationId, HeldReservation>,
    pub(super) next_reservation_id: std::sync::atomic::AtomicU64,
}

/// Mutex-protected bookkeeping for outstanding holds.
///
/// `held_mc` keeps a running total per dimension so admission reads headroom in
/// O(1) instead of scanning every outstanding hold.
#[derive(Debug, Default)]
pub(super) struct AdmissionState {
    pub(super) held_mc: HashMap<HoldKey, u64>,
}

impl InMemoryBudgetLedger {
    /// Default cap on distinct entries tracked by `per_user` and
    /// `per_api_key`.
    ///
    /// Both maps are keyed by attacker-controlled, arbitrary-cardinality input
    /// (the request's free-text `user` field / a caller-supplied API-key id),
    /// so without a cap a caller can grow either map without bound simply by
    /// varying that field across requests — unbounded memory growth.
    /// `per_model`/`per_tenant` are operator-controlled and naturally
    /// bounded, so they are not capped. ~keep
    pub const DEFAULT_MAX_PRINCIPAL_ENTRIES: usize = 100_000;

    /// Create a new ledger with explicit limits and a shared window duration.
    ///
    /// The `window` controls how long spend is accumulated before the
    /// per-dimension counters reset (e.g. `Duration::from_secs(86400)` for
    /// daily budgets).
    #[must_use]
    pub fn new(limits: DimensionLimits, window: Duration) -> Self {
        Self {
            global: Arc::new(WindowEntry::new(window)),
            per_model: Arc::new(DashMap::new()),
            per_tenant: Arc::new(DashMap::new()),
            per_user: Arc::new(DashMap::new()),
            per_api_key: Arc::new(DashMap::new()),
            limits: ArcSwap::from_pointee(limits),
            window,
            max_principal_entries: Self::DEFAULT_MAX_PRINCIPAL_ENTRIES,
            budget_metrics_labels: BudgetMetricsLabels::default(),
            labelled_principals: super::LabelledPrincipals::default(),
            admission: std::sync::Mutex::new(AdmissionState::default()),
            holds: DashMap::new(),
            next_reservation_id: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Override the cap on tracked `per_user` / `per_api_key` entries.
    ///
    /// Opt-in escape hatch for deployments with either a much larger or much
    /// smaller expected principal cardinality than
    /// [`Self::DEFAULT_MAX_PRINCIPAL_ENTRIES`].
    #[must_use]
    pub fn with_max_principal_entries(mut self, max_principal_entries: usize) -> Self {
        self.max_principal_entries = max_principal_entries.max(1);
        self
    }

    /// Choose which principal identifiers `gen_ai.budget.spend_usd` carries.
    ///
    /// Defaults to [`BudgetMetricsLabels::TenantOnly`]. Opting into
    /// [`BudgetMetricsLabels::TrackedPrincipals`] adds `gen_ai.budget.user_id` and
    /// `gen_ai.budget.api_key_id` only for principals admitted once within
    /// [`Self::with_max_principal_entries`], so the metric series stay bounded by that cap.
    /// Admission is permanent: a reclaimed zero-spend entry does not free a label slot for a
    /// different principal, which is what keeps the series bounded while the maps recycle.
    #[must_use]
    pub fn with_budget_metrics_labels(mut self, labels: BudgetMetricsLabels) -> Self {
        self.budget_metrics_labels = labels;
        self
    }

    /// Replace the configured per-dimension limits in place, preserving every
    /// sliding-window spend entry already accumulated.
    ///
    /// This is the fix for a config-reload-time budget reset: rebuilding a
    /// fresh [`InMemoryBudgetLedger`] to pick up new limits used to discard
    /// all `DashMap` spend entries along with the stale limits. Swapping only
    /// the `limits` pointer leaves `global`/`per_model`/`per_tenant`/
    /// `per_user`/`per_api_key` untouched, so month-to-date spend survives a
    /// reload.
    ///
    /// # Behavior on lowered limits
    ///
    /// If a limit drops below a dimension's already-accumulated spend, the
    /// next [`BudgetLedger::check`] call sees the (unchanged) spend against
    /// the new, lower limit and rejects immediately — existing spend is never
    /// forgiven. This is deliberate: silently resetting spend on a limit
    /// change is the exact failure mode this method exists to close.
    ///
    /// # Behavior on removed dimension keys
    ///
    /// A tenant/user/API-key dropped from `limits` (e.g. a virtual key
    /// removed from config) keeps its `DashMap` window entry — only the
    /// enforced cap disappears, so the key becomes unconstrained until a
    /// limit is configured for it again. Spend history is retained in case
    /// the same key is re-added later, rather than being silently discarded.
    pub fn update_limits(&self, limits: DimensionLimits) {
        self.limits.store(Arc::new(limits));
    }

    /// Build from a legacy [`BudgetConfig`].
    ///
    /// Global and per-model limits from `config` are mapped directly.
    /// Tenant, user, and API-key limits are left empty.
    /// The sliding window defaults to 30 days (a calendar month approximation).
    #[must_use]
    pub fn from_config(config: &BudgetConfig) -> Self {
        let limits = DimensionLimits {
            global: config.global_limit,
            per_model: config.model_limits.clone(),
            ..Default::default()
        };
        Self::new(limits, Duration::from_secs(30 * 24 * 3600))
    }

    /// Export a CSV of the current spend snapshot to `writer`.
    ///
    /// The CSV has two columns: `dimension,spend_usd`.  Each tracked key is
    /// emitted as one row.  Designed for cron-job extraction into a chargeback
    /// pipeline.
    ///
    /// # Errors
    ///
    /// Returns `Err(io::Error)` if writing to `writer` fails.
    pub fn export_csv(&self, mut writer: impl io::Write) -> io::Result<()> {
        let snap = self.snapshot();
        writeln!(writer, "dimension,spend_usd")?;
        writeln!(writer, "global,{}", snap.global_spend_usd)?;
        for (model, spend) in &snap.per_model {
            writeln!(writer, "model:{model},{spend}")?;
        }
        for (tenant, spend) in &snap.per_tenant {
            writeln!(writer, "tenant:{tenant},{spend}")?;
        }
        for (user, spend) in &snap.per_user {
            writeln!(writer, "user:{user},{spend}")?;
        }
        for (key, spend) in &snap.per_api_key {
            writeln!(writer, "api_key:{key},{spend}")?;
        }
        Ok(())
    }

    /// Reset all dimension counters to zero (useful for tests and manual overrides).
    ///
    /// Outstanding reservations are kept: their calls are still in flight, so a
    /// completed call settles its actual cost against the reset counters and a
    /// cancelled one still releases its hold. Clearing them would let those
    /// calls' provider spend disappear from the ledger.
    pub fn reset(&self) {
        // ~keep Serialise the clears with `settle`'s hold-to-spend update: a reset landing
        // ~keep between the global and per-model writes would leave the totals inconsistent.
        let _admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = SystemTime::now();
        self.global.reset(now);

        self.per_model.clear();
        self.per_tenant.clear();
        self.per_user.clear();
        self.per_api_key.clear();
    }

    fn entry_spend(map: &DashMap<String, WindowEntry>, key: &str, now: SystemTime) -> f64 {
        map.get(key).map(|e| e.spend_usd(now)).unwrap_or(0.0)
    }

    fn entry_add(map: &DashMap<String, WindowEntry>, key: &str, usd: f64, window: Duration, now: SystemTime) {
        map.entry(key.to_owned())
            .or_insert_with(|| WindowEntry::new(window))
            .add(usd, now);
    }

    /// Like [`Self::entry_add`], but bounds `map` at `self.max_principal_entries`
    /// — used for `per_user` / `per_api_key`, whose keys are attacker-controlled.
    ///
    /// An already-tracked key always gets its spend recorded, regardless of
    /// how full `map` is: the cap only ever gates *new* keys, never starves an
    /// existing principal of accounting. See the [`InMemoryBudgetLedger`]
    /// doc comment for why a full map declines new principals instead of
    /// evicting a live one.
    fn entry_add_capped(
        &self,
        map: &DashMap<String, WindowEntry>,
        dimension_name: &'static str,
        key: &str,
        usd: f64,
        now: SystemTime,
    ) {
        let max_entries = self.max_principal_entries;
        let window = self.window;

        if !map.contains_key(key) && map.len() >= max_entries {
            Self::reclaim_zero_spend_entries(map, dimension_name, now);
        }

        if !map.contains_key(key) && map.len() >= max_entries {
            // ~keep Refuse to allocate tracking state for a brand-new principal rather
            // ~keep than evict a live one to make room — see the InMemoryBudgetLedger
            // ~keep doc comment. Global/per-model spend for this call is still recorded
            // ~keep by the caller; only this one dimension's enforcement is affected.
            tracing::warn!(
                dimension = dimension_name,
                cap = max_entries,
                "budget ledger at capacity; declining to track new principal, spend for this call was not recorded"
            );
            return;
        }

        map.entry(key.to_owned())
            .or_insert_with(|| WindowEntry::new(window))
            .add(usd, now);
    }

    /// Remove entries from `map` whose recorded spend reads as exactly zero,
    /// reclaiming capacity without ever discarding a live spend record.
    fn reclaim_zero_spend_entries(map: &DashMap<String, WindowEntry>, dimension_name: &'static str, now: SystemTime) {
        let mut evicted_live_spend_usd = 0.0_f64;

        map.retain(|_, entry| {
            let spend = entry.spend_usd(now);
            if spend > 0.0 {
                return true;
            }
            // ~keep Defensive invariant, not expected to ever be non-zero: this branch is
            // ~keep reached only when `spend <= 0.0`, so `evicted_live_spend_usd` should
            // ~keep never accumulate anything. Kept as a canary — if this ever fires, a
            // ~keep future change broke the "eviction never touches live spend" guarantee
            // ~keep this ledger relies on to avoid becoming a budget bypass.
            evicted_live_spend_usd += spend;
            false
        });

        if evicted_live_spend_usd > 0.0 {
            tracing::warn!(
                dimension = dimension_name,
                evicted_spend_usd = evicted_live_spend_usd,
                "budget ledger eviction reclaimed entries carrying non-zero spend; budget enforcement was weakened"
            );
        }
    }

    fn check_limit(spend: f64, limit: f64, dimension: BudgetDimension, key: &str) -> Option<BudgetVerdict> {
        if spend >= limit {
            Some(BudgetVerdict::Reject {
                reason: format!("{key} budget exceeded: spent ${spend:.6}, limit ${limit:.6}"),
                dimension,
            })
        } else {
            None
        }
    }

    /// Dimensions a hold for `ctx` covers: every dimension the call is
    /// attributed to, whether or not a limit is configured for it today. A
    /// limit added by [`Self::update_limits`] mid-flight then sees the hold
    /// instead of ignoring it.
    fn hold_keys(ctx: &CostCheckContext<'_>) -> Vec<HoldKey> {
        let mut keys = vec![HoldKey::Global, HoldKey::Model(ctx.model.to_owned())];
        if let Some(tenant) = ctx.tenant_id {
            keys.push(HoldKey::Tenant(tenant.to_owned()));
        }
        if let Some(user) = ctx.user_id {
            keys.push(HoldKey::User(user.to_owned()));
        }
        if let Some(key) = ctx.api_key_id {
            keys.push(HoldKey::ApiKey(key.to_owned()));
        }
        keys
    }

    /// Number of reservations currently holding headroom.
    #[cfg(test)]
    pub(crate) fn held_reservations(&self) -> usize {
        self.holds.len()
    }

    /// Remove a hold and subtract its amount from the per-dimension totals.
    ///
    /// Callers must hold the admission lock, so the hold and the spend it turns
    /// into are never both invisible to a concurrent reservation.
    fn take_hold(&self, admission: &mut AdmissionState, id: ReservationId) -> Option<HeldReservation> {
        let (_, held) = self.holds.remove(&id)?;
        for key in &held.keys {
            if let std::collections::hash_map::Entry::Occupied(mut entry) = admission.held_mc.entry(key.clone()) {
                let total = entry.get_mut();
                *total = total.saturating_sub(held.estimate_mc);
                if *total == 0 {
                    entry.remove();
                }
            }
        }
        Some(held)
    }

    /// Reject when recorded spend plus outstanding holds plus `estimate_mc`
    /// would exceed `limit_usd`.
    fn reserve_exceeded(
        spend_usd: f64,
        held_mc: u64,
        estimate_mc: u64,
        limit_usd: f64,
        dimension: BudgetDimension,
        label: &str,
    ) -> Option<BudgetVerdict> {
        let reserved_mc = usd_to_microcents(spend_usd).saturating_add(held_mc);
        let limit_mc = usd_to_microcents(limit_usd);
        // ~keep A zero estimate cannot close an exhausted budget, so keep check()'s
        // ~keep at-the-cap rejection; a positive estimate may land exactly on the cap.
        let exceeded = if estimate_mc == 0 {
            reserved_mc >= limit_mc
        } else {
            reserved_mc.saturating_add(estimate_mc) > limit_mc
        };
        if exceeded {
            Some(BudgetVerdict::Reject {
                reason: format!(
                    "{label} budget exceeded: reserved ${:.6}, limit ${limit_usd:.6}",
                    microcents_to_usd(reserved_mc.saturating_add(estimate_mc)),
                ),
                dimension,
            })
        } else {
            None
        }
    }

    /// Tenant and API-key caps that apply to `ctx`.
    ///
    /// Configured limits always win. A `budget_limit_usd` carried by the
    /// request is a per-key cap: it applies to the request's API-key dimension
    /// when it has one, so two keys of one tenant keep independent budgets, and
    /// to the tenant dimension when it does not. A configured tenant limit
    /// suppresses the request cap entirely, so a resolver cannot widen or
    /// bypass an operator-configured `[[keys]]` budget.
    fn effective_key_limits(limits: &DimensionLimits, ctx: &CostCheckContext<'_>) -> (Option<f64>, Option<f64>) {
        let tenant = ctx.tenant_id.and_then(|tenant| limits.per_tenant.get(tenant).copied());
        let request = ctx.budget_limit_usd.filter(|_| tenant.is_none());
        let api_key = ctx
            .api_key_id
            .and_then(|key| limits.per_api_key.get(key).copied())
            .or_else(|| request.filter(|_| ctx.api_key_id.is_some()));
        let tenant = tenant.or_else(|| request.filter(|_| ctx.api_key_id.is_none()));
        (tenant, api_key)
    }

    /// Check every configured dimension against recorded spend, outstanding
    /// holds and `estimate_mc`, returning the first rejection.
    fn reserve_verdict(
        &self,
        limits: &DimensionLimits,
        ctx: &CostCheckContext<'_>,
        held_mc: &HashMap<HoldKey, u64>,
        estimate_mc: u64,
        now: SystemTime,
    ) -> Option<BudgetVerdict> {
        let held_for = |key: &HoldKey| held_mc.get(key).copied().unwrap_or(0);
        let (tenant_limit, api_key_limit) = Self::effective_key_limits(limits, ctx);
        let global = limits.global.map(|limit| {
            (
                self.global.spend_usd(now),
                HoldKey::Global,
                limit,
                BudgetDimension::Global,
                "global".to_owned(),
            )
        });
        let model = limits.per_model.get(ctx.model).map(|&limit| {
            (
                Self::entry_spend(&self.per_model, ctx.model, now),
                HoldKey::Model(ctx.model.to_owned()),
                limit,
                BudgetDimension::Model(ctx.model.to_owned()),
                format!("model:{}", ctx.model),
            )
        });
        let tenant = ctx.tenant_id.zip(tenant_limit).map(|(tenant, limit)| {
            (
                Self::entry_spend(&self.per_tenant, tenant, now),
                HoldKey::Tenant(tenant.to_owned()),
                limit,
                BudgetDimension::Tenant(tenant.to_owned()),
                format!("tenant:{tenant}"),
            )
        });
        let user = ctx.user_id.and_then(|user| {
            limits.per_user.get(user).map(|&limit| {
                (
                    Self::entry_spend(&self.per_user, user, now),
                    HoldKey::User(user.to_owned()),
                    limit,
                    BudgetDimension::User(user.to_owned()),
                    format!("user:{user}"),
                )
            })
        });
        let api_key = ctx.api_key_id.zip(api_key_limit).map(|(key, limit)| {
            (
                Self::entry_spend(&self.per_api_key, key, now),
                HoldKey::ApiKey(key.to_owned()),
                limit,
                BudgetDimension::ApiKey(key.to_owned()),
                format!("api_key:{key}"),
            )
        });

        [global, model, tenant, user, api_key].into_iter().flatten().find_map(
            |(spend, key, limit, dimension, label)| {
                Self::reserve_exceeded(spend, held_for(&key), estimate_mc, limit, dimension, &label)
            },
        )
    }

    /// Add `ctx`'s cost to every registered spend dimension.
    fn add_spend(&self, ctx: &CostRecordContext<'_>) {
        let now = ctx.timestamp;
        self.global.add(ctx.cost_usd, now);
        Self::entry_add(&self.per_model, ctx.model, ctx.cost_usd, self.window, now);
        if let Some(tenant) = ctx.tenant_id {
            Self::entry_add(&self.per_tenant, tenant, ctx.cost_usd, self.window, now);
        }
        if let Some(user) = ctx.user_id {
            self.entry_add_capped(&self.per_user, "user", user, ctx.cost_usd, now);
        }
        if let Some(key) = ctx.api_key_id {
            self.entry_add_capped(&self.per_api_key, "api_key", key, ctx.cost_usd, now);
        }
    }

    /// Emit the spend metric for `ctx`. Kept out of the admission lock.
    fn record_metrics(&self, ctx: &CostRecordContext<'_>) {
        #[cfg(feature = "otel")]
        {
            use crate::tower::metrics;
            let (label_user, label_key) = super::tracked_principal_labels(
                self.budget_metrics_labels,
                ctx.user_id,
                ctx.api_key_id,
                &self.labelled_principals,
                self.max_principal_entries,
            );
            metrics::record_budget_spend(
                ctx.model,
                ctx.provider,
                ctx.tenant_id,
                label_user,
                label_key,
                ctx.cost_usd,
            );
        }
        #[cfg(not(feature = "otel"))]
        let _ = ctx;
    }
}

impl BudgetLedger for InMemoryBudgetLedger {
    fn record<'a>(&'a self, ctx: &'a CostRecordContext<'a>) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.add_spend(ctx);
            self.record_metrics(ctx);
        })
    }

    fn check<'a>(&'a self, ctx: &'a CostCheckContext<'a>) -> Pin<Box<dyn Future<Output = BudgetVerdict> + Send + 'a>> {
        Box::pin(async move {
            let now = ctx.timestamp;
            // ~keep load_full (owned Arc) rather than load (thread-local Guard) because this
            // ~keep async block must produce a Send future; an owned Arc<DimensionLimits> is
            // ~keep unambiguously Send, avoiding any question about Guard's Send-ness here.
            let limits = self.limits.load_full();
            let (tenant_limit, api_key_limit) = Self::effective_key_limits(&limits, ctx);

            if let Some(limit) = limits.global {
                let spend = self.global.spend_usd(now);
                if let Some(v) = Self::check_limit(spend, limit, BudgetDimension::Global, "global") {
                    return v;
                }
            }

            if let Some(&limit) = limits.per_model.get(ctx.model) {
                let spend = Self::entry_spend(&self.per_model, ctx.model, now);
                if let Some(v) = Self::check_limit(
                    spend,
                    limit,
                    BudgetDimension::Model(ctx.model.to_owned()),
                    &format!("model:{}", ctx.model),
                ) {
                    return v;
                }
            }

            if let Some(tenant) = ctx.tenant_id
                && let Some(limit) = tenant_limit
            {
                let spend = Self::entry_spend(&self.per_tenant, tenant, now);
                if let Some(v) = Self::check_limit(
                    spend,
                    limit,
                    BudgetDimension::Tenant(tenant.to_owned()),
                    &format!("tenant:{tenant}"),
                ) {
                    return v;
                }
            }

            if let Some(user) = ctx.user_id
                && let Some(&limit) = limits.per_user.get(user)
            {
                let spend = Self::entry_spend(&self.per_user, user, now);
                if let Some(v) = Self::check_limit(
                    spend,
                    limit,
                    BudgetDimension::User(user.to_owned()),
                    &format!("user:{user}"),
                ) {
                    return v;
                }
            }

            if let Some(key) = ctx.api_key_id
                && let Some(limit) = api_key_limit
            {
                let spend = Self::entry_spend(&self.per_api_key, key, now);
                if let Some(v) = Self::check_limit(
                    spend,
                    limit,
                    BudgetDimension::ApiKey(key.to_owned()),
                    &format!("api_key:{key}"),
                ) {
                    return v;
                }
            }

            BudgetVerdict::Allow
        })
    }

    fn snapshot(&self) -> BudgetSnapshot {
        let now = SystemTime::now();
        let limits = self.limits.load();

        let global_spend_usd = self.global.spend_usd(now);

        let per_model = self
            .per_model
            .iter()
            .map(|e| (e.key().clone(), e.value().spend_usd(now)))
            .collect();

        let per_tenant = self
            .per_tenant
            .iter()
            .map(|e| (e.key().clone(), e.value().spend_usd(now)))
            .collect();

        let per_user = self
            .per_user
            .iter()
            .map(|e| (e.key().clone(), e.value().spend_usd(now)))
            .collect();

        let per_api_key = self
            .per_api_key
            .iter()
            .map(|e| (e.key().clone(), e.value().spend_usd(now)))
            .collect();

        BudgetSnapshot {
            global_spend_usd,
            per_model,
            per_tenant,
            per_user,
            per_api_key,
            limit_global: limits.global,
            limits_per_user: limits.per_user.clone(),
            limits_per_api_key: limits.per_api_key.clone(),
            limits_per_tenant: limits.per_tenant.clone(),
        }
    }

    fn reserved_usd(&self, ctx: &CostCheckContext<'_>) -> f64 {
        let admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = Self::hold_keys(ctx)
            .iter()
            .filter_map(|key| admission.held_mc.get(key))
            .copied()
            .max()
            .unwrap_or(0);
        microcents_to_usd(held)
    }

    fn reserve<'a>(
        &'a self,
        ctx: &'a CostCheckContext<'a>,
        estimate_usd: f64,
    ) -> Pin<Box<dyn Future<Output = Reservation> + Send + 'a>> {
        Box::pin(async move {
            let now = ctx.timestamp;
            let estimate_mc = usd_to_microcents(estimate_usd);
            // ~keep The lock is held only across synchronous work; no await may sit between the
            // ~keep headroom check and the hold it authorises.
            let mut admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let limits = self.limits.load_full();

            if let Some(verdict) = self.reserve_verdict(&limits, ctx, &admission.held_mc, estimate_mc, now) {
                return Reservation::rejected(verdict, estimate_usd);
            }

            let id = self.next_reservation_id.fetch_add(1, Ordering::Relaxed);
            let keys = Self::hold_keys(ctx);
            for key in &keys {
                let total = admission.held_mc.entry(key.clone()).or_insert(0);
                *total = total.saturating_add(estimate_mc);
            }
            // ~keep Stored under the same lock the check ran under but read only by the test
            // ~keep helper; settlement looks the hold up by id through `take_hold`.
            self.holds.insert(id, HeldReservation { estimate_mc, keys });
            drop(admission);
            Reservation::attributed(id, estimate_usd, ctx)
        })
    }

    fn settle<'a>(
        &'a self,
        reservation: Reservation,
        actual_usd: Option<f64>,
        usage: Option<Usage>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let (id, estimate_usd, verdict, attribution) = reservation.into_parts();
            if matches!(verdict, BudgetVerdict::Reject { .. }) {
                return;
            }
            let Some(id) = id else {
                return;
            };
            if attribution.is_none() {
                // ~keep A hand-built `Reservation::held` carries no attribution; discharge its
                // ~keep hold without recording, so it cannot pin headroom forever.
                let mut admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = self.take_hold(&mut admission, id);
                return;
            }
            // ~keep Nothing was estimated and nothing was observed: recording zero would only
            // ~keep create empty spend entries, one per principal, for an unpriced call.
            let Some(cost_usd) = actual_usd.or((estimate_usd > 0.0).then_some(estimate_usd)) else {
                let mut admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = self.take_hold(&mut admission, id);
                return;
            };
            let attribution = attribution.expect("checked above");
            let ctx = attribution.record_context(cost_usd, usage.as_ref());
            // ~keep Remove the hold and record its spend under one lock: a reservation that
            // ~keep interleaved here must see either the hold or the recorded cost, never neither.
            {
                let mut admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.take_hold(&mut admission, id).is_none() {
                    // ~keep Settlement is exactly-once by contract; a release that raced this
                    // ~keep settle already discharged the hold, so there is nothing to charge.
                    tracing::debug!(reservation = id, "budget ledger: reservation already discharged");
                    return;
                }
                self.add_spend(&ctx);
            }
            self.record_metrics(&ctx);
        })
    }

    fn release<'a>(&'a self, reservation: Reservation) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if let Some(id) = reservation.id() {
                let mut admission = self.admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let _ = self.take_hold(&mut admission, id);
            }
        })
    }
}
