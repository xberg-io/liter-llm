//! Budget enforcement middleware.
//!
//! [`BudgetLayer`] wraps any [`Service<LlmRequest>`] and enforces spending
//! limits (global and per-model) in USD.  Cost is calculated after each
//! successful response using [`crate::cost::usage_cost`] and accumulated
//! atomically in [`BudgetState`].
//!
//! Two enforcement modes are supported:
//!
//! - **Hard** — pre-request check rejects with [`LiterLlmError::BudgetExceeded`]
//!   when the accumulated spend is at or above the configured limit.  Note that
//!   hard enforcement is **best-effort** under concurrent load: because cost is
//!   recorded after the response, concurrent in-flight requests may collectively
//!   overshoot the limit.  See [`check_budget`] for details.
//! - **Soft** — requests are never rejected; a `tracing::warn!` is emitted when
//!   the limit is exceeded.
//!
//! # Pluggable ledger
//!
//! [`BudgetLedger`] is the extension point for custom per-key / per-user cost
//! tracking and multi-dimensional budgets.  The built-in [`InMemoryBudgetLedger`]
//! tracks spend across the global, per-model, per-tenant, per-user, and
//! per-API-key dimensions using sliding-window accumulators backed by
//! [`DashMap`]s.  Supply any type implementing [`BudgetLedger`] to plug in a
//! database-backed or remote ledger.
//!
//! [`BudgetLedgerLayer`] reserves a pre-call estimate through
//! [`BudgetLedger::reserve`] and settles it with the observed cost, so a
//! ledger that holds the estimate enforces its limit atomically across
//! concurrent calls. The default `reserve`/`settle`/`release` methods delegate
//! to `check`/`record`, keeping ledgers that only implement those compiling.
//! A call that fails or is cancelled before it settles releases its hold; a
//! stream that completes or is dropped without a usage chunk is released too,
//! because no provider cost could be observed.
//!
//! # Calls with no known cost
//!
//! [`BudgetLedgerLayer::with_unknown_cost_policy`] makes a model with no price,
//! or a response with no usage, explicit: [`UnknownCostPolicy`] can refuse it or
//! charge a configured estimate. The default charges nothing.
//!
//! # Cache hits
//!
//! Both budget layers skip charging a response served from the cache by
//! default: the cache stores the original `usage`, but no provider call billed
//! it, so charging again would drain the budget on every hit. The layer reads
//! the cache outcome scoped by [`crate::tower::cache::CacheStateLayer`],
//! [`crate::tower::hooks::HooksLayer`], or itself when neither is present. Call
//! [`BudgetLayer::with_charge_cache_hits`] or
//! [`BudgetLedgerLayer::with_charge_cache_hits`] with `true` to restore the old
//! accounting.
//!
//! # Example
//!
//! ```rust,ignore
//! use liter_llm::tower::{BudgetConfig, BudgetLayer, BudgetState, Enforcement, LlmService};
//! use tower::ServiceBuilder;
//! use std::sync::Arc;
//!
//! let state = Arc::new(BudgetState::new());
//! let config = BudgetConfig {
//!     global_limit: Some(10.0),
//!     model_limits: Default::default(),
//!     enforcement: Enforcement::Hard,
//! };
//!
//! let client = liter_llm::DefaultClient::new(cfg, None)?;
//! let service = ServiceBuilder::new()
//!     .layer(BudgetLayer::new(config, Arc::clone(&state)))
//!     .service(LlmService::new(client));
//! ```

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::SystemTime;

use dashmap::DashMap;
use tower::{Layer, Service};

use super::cache::observe_cache_state;
use super::cost::observe_stream_usage;
use super::types::{LlmRequest, LlmRequestKind, LlmResponse};
use crate::client::BoxFuture;
use crate::cost;
use crate::cost::PricingSource;
use crate::error::{LiterLlmError, Result};
use crate::types::Usage;

/// Cross-layer admission and dispatch signals, re-exported for the budget,
/// hedge, cache and provider layers.
pub(crate) use dispatch::{
    AttemptDispatch, BudgetAdmission, attempt_dispatch, begin_attempt_preflight, budget_denial,
    current_attempt_accounted, current_attempt_dispatch, mark_attempt_accounted, mark_attempt_dispatched,
    rejection_error, scope_attempt, scope_budget_admission,
};

/// The dimension along which a budget rejection was triggered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetDimension {
    /// Cumulative spend across all dimensions.
    Global,
    /// Spend for a specific model.
    Model(String),
    /// Spend for a tenant (organisation-level grouping).
    Tenant(String),
    /// Spend for an individual end-user.
    User(String),
    /// Spend for a specific API key.
    ApiKey(String),
}

/// Decision returned by [`BudgetLedger::check`].
#[derive(Debug, Clone)]
pub enum BudgetVerdict {
    /// The request may proceed.
    Allow,
    /// The request should be rejected because a budget limit was exceeded.
    Reject {
        /// Human-readable reason.
        reason: String,
        /// Which limit was triggered.
        dimension: BudgetDimension,
    },
}

/// Which principal identifiers `gen_ai.budget.spend_usd` may carry as metric
/// attributes.
///
/// The `user` field and caller-supplied API-key ids have unbounded
/// cardinality: every distinct value would become a new metric series. Only
/// include them when the deployment accepts that cardinality, and only for as
/// many complete `(user, key)` pairs as [`InMemoryBudgetLedger`] admits within
/// its `max_principal_entries` cap.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BudgetMetricsLabels {
    /// Emit only `gen_ai.budget.tenant_id`, bounded by the operator's tenant
    /// set. This is the default.
    #[default]
    TenantOnly,
    /// Also emit `gen_ai.budget.user_id` / `gen_ai.budget.api_key_id`, but
    /// only for complete `(user, key)` pairs the ledger admitted within its cap.
    TrackedPrincipals,
}

/// Contextual metadata passed to [`BudgetLedger::record`] after a successful
/// completion.
pub struct CostRecordContext<'a> {
    /// The model name (e.g. `"gpt-4"`).
    pub model: &'a str,
    /// The provider name (e.g. `"openai"`).
    pub provider: &'a str,
    /// Optional organisation / tenant identifier.
    pub tenant_id: Option<&'a str>,
    /// Optional end-user identifier.
    pub user_id: Option<&'a str>,
    /// Optional API-key identifier (not the raw secret — an opaque handle).
    pub api_key_id: Option<&'a str>,
    /// Actual cost of this call in US dollars.
    pub cost_usd: f64,
    /// Number of prompt (input) tokens consumed.
    pub tokens_in: u64,
    /// Number of completion (output) tokens consumed.
    pub tokens_out: u64,
    /// Wall-clock time at which the response was received.
    pub timestamp: SystemTime,
}

/// Contextual metadata passed to [`BudgetLedger::check`] before a call is
/// dispatched.  Identical to [`CostRecordContext`] except that `cost_usd`,
/// `tokens_in`, and `tokens_out` are not yet known.
pub struct CostCheckContext<'a> {
    /// The model name (e.g. `"gpt-4"`).
    pub model: &'a str,
    /// The provider name (e.g. `"openai"`).
    pub provider: &'a str,
    /// Optional organisation / tenant identifier.
    pub tenant_id: Option<&'a str>,
    /// Optional end-user identifier.
    pub user_id: Option<&'a str>,
    /// Optional API-key identifier (not the raw secret — an opaque handle).
    pub api_key_id: Option<&'a str>,
    /// Per-request spending cap in USD from the request's key resolver, applied
    /// to `api_key_id` when present, else the tenant. Configured limits win.
    pub budget_limit_usd: Option<f64>,
    /// Wall-clock time at which the pre-flight check is performed.
    pub timestamp: SystemTime,
}

pub use ledger::InMemoryBudgetLedger;
pub use reservation::{Reservation, ReservationId};
pub use unknown_cost::UnknownCostPolicy;

/// A point-in-time snapshot of cumulative spend across all tracked dimensions.
///
/// Used for observability dashboards and as the primitive for chargeback-ready
/// CSV export via [`InMemoryBudgetLedger::export_csv`].  The `limits_*` fields
/// carry the configured caps so that helpers such as [`should_hedge`] can make
/// limit-aware decisions without requiring access to ledger internals.
#[derive(Debug, Clone, Default)]
pub struct BudgetSnapshot {
    /// Total spend across all dimensions, in USD.
    pub global_spend_usd: f64,
    /// Per-model spend, keyed by model name, in USD.
    pub per_model: HashMap<String, f64>,
    /// Per-tenant spend, keyed by tenant identifier, in USD.
    pub per_tenant: HashMap<String, f64>,
    /// Per-user spend, keyed by user identifier, in USD.
    pub per_user: HashMap<String, f64>,
    /// Per-API-key spend, keyed by API-key identifier, in USD.
    pub per_api_key: HashMap<String, f64>,
    /// Configured global spending cap in USD, if any.
    pub limit_global: Option<f64>,
    /// Configured per-user spending caps in USD.
    pub limits_per_user: HashMap<String, f64>,
    /// Configured per-API-key spending caps in USD.
    pub limits_per_api_key: HashMap<String, f64>,
    /// Configured per-tenant spending caps in USD.
    pub limits_per_tenant: HashMap<String, f64>,
}

/// Pluggable cost-tracking and budget-enforcement backend.
///
/// Implement this trait to plug in a database-backed, Redis-backed, or remote
/// ledger.  The built-in implementation is [`InMemoryBudgetLedger`].
///
/// # Reservations
///
/// [`check`][BudgetLedger::check] reads spend before the call and
/// [`record`][BudgetLedger::record] writes it after, so concurrent calls can
/// all pass the check and collectively overshoot a limit by one request's
/// cost each. [`reserve`][BudgetLedger::reserve] closes that window for
/// ledgers that can hold an amount: it atomically checks the limit and sets
/// the estimate aside, [`settle`][BudgetLedger::settle] replaces the hold with
/// the observed cost, and [`release`][BudgetLedger::release] gives it back.
///
/// The three methods have default implementations over `check` and `record`,
/// so a ledger written against the pre-reservation trait still compiles and
/// behaves exactly as before: its `reserve` only checks, its `settle` records
/// the cost, and `release` is a no-op. That default is as best-effort as
/// `check`; override all three (returning [`Reservation::held`] from
/// `reserve`) to enforce a limit atomically.
///
/// Implementations that override `reserve` must consume every reservation it
/// returns in exactly one `settle` or `release`, including reservations for
/// calls that error or are cancelled. [`BudgetLedgerLayer`] releases a
/// reservation whose future is dropped by spawning the release onto the
/// current Tokio runtime, so a fully remote ledger must make `release`
/// idempotent: a release can race a settlement that already happened.
///
/// A dropped `reserve` future is the harder case: the remote ledger may have
/// committed a hold before its acknowledgement reached the caller, and the
/// caller has no [`Reservation`] to release. Implementations must therefore
/// recover such an orphaned hold themselves — for example by deriving the hold
/// from a caller-known operation id and reconciling it, or by giving the hold a
/// bounded lease that expires. The caller cannot do it after cancellation.
///
/// # Object safety
///
/// The trait is object-safe; you can store it as `Arc<dyn BudgetLedger>`.
pub trait BudgetLedger: Send + Sync + 'static {
    /// Record the cost of a successful call against all relevant ledgers.
    ///
    /// This is called **after** the inner service returns a successful response.
    /// Implementations must be non-blocking; long-running work should be
    /// spawned as a background task.
    fn record<'a>(&'a self, ctx: &'a CostRecordContext<'a>) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

    /// Check whether the *next* call would exceed any configured budget limit.
    ///
    /// This is called **before** the inner service is invoked.  Return
    /// [`BudgetVerdict::Reject`] to short-circuit the call without forwarding
    /// to the upstream provider.
    fn check<'a>(&'a self, ctx: &'a CostCheckContext<'a>) -> Pin<Box<dyn Future<Output = BudgetVerdict> + Send + 'a>>;

    /// Return a point-in-time snapshot of all tracked spend dimensions.
    ///
    /// Callers use this for dashboards and for the cost-aware rate-limiter.
    /// Held reservations are not spend and are not included.
    fn snapshot(&self) -> BudgetSnapshot;

    /// Return the largest outstanding reservation held for `ctx`, in USD.
    ///
    /// [`should_hedge`] uses this so a speculative copy is not admitted while
    /// existing reservations already consume the headroom. The default is
    /// `0.0` for ledgers that do not track holds; an atomic implementation
    /// returns the largest per-dimension hold total that applies to `ctx`
    /// (conservative when several dimensions hold different amounts).
    fn reserved_usd(&self, _ctx: &CostCheckContext<'_>) -> f64 {
        0.0
    }

    /// Set `estimate_usd` aside for one call before it is dispatched.
    ///
    /// `estimate_usd` is a pre-call estimate, not a proven upper bound: the
    /// built-in estimator assumes 1,024 completion tokens for an uncapped chat,
    /// and a longer reply can cost more. An atomic implementation checks every
    /// configured limit against recorded spend **plus** outstanding holds plus
    /// this estimate, and records the hold before returning, so concurrent
    /// calls cannot all pass the way they can with [`BudgetLedger::check`]. It
    /// bounds the sum of recorded spend and outstanding reservations, not the
    /// final provider bill.
    ///
    /// The default implementation only runs [`BudgetLedger::check`]; it keeps
    /// existing ledgers compatible but provides no atomicity.
    fn reserve<'a>(
        &'a self,
        ctx: &'a CostCheckContext<'a>,
        estimate_usd: f64,
    ) -> Pin<Box<dyn Future<Output = Reservation> + Send + 'a>> {
        Box::pin(async move {
            match self.check(ctx).await {
                BudgetVerdict::Allow => Reservation::default_hold(ctx, estimate_usd),
                verdict @ BudgetVerdict::Reject { .. } => Reservation::rejected(verdict, estimate_usd),
            }
        })
    }

    /// Discharge `reservation`, charging `actual_usd` when known and the held
    /// estimate when not.
    ///
    /// `usage` is the observed usage of a completed call. The default
    /// implementation forwards its token counts to [`BudgetLedger::record`], so
    /// a ledger that tracks tokens keeps seeing them.
    ///
    /// Called after a successful call. A stream that completes or is dropped
    /// without a usage chunk calls [`BudgetLedger::release`] instead: nothing
    /// was observed, so nothing is charged. The default implementation records
    /// the amount through [`BudgetLedger::record`].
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
            let Some(attribution) = attribution else {
                if id.is_some() {
                    tracing::warn!(
                        "budget ledger: a reservation reached the default settle with no attribution; \
                         a ledger that overrides reserve must also override settle and release"
                    );
                }
                return;
            };
            // ~keep Nothing was estimated and nothing was observed: recording zero would only
            // ~keep create empty spend entries, one per principal, for an unpriced call.
            if actual_usd.is_none() && estimate_usd == 0.0 {
                return;
            }
            let ctx = attribution.record_context(actual_usd.unwrap_or(estimate_usd), usage.as_ref());
            self.record(&ctx).await;
        })
    }

    /// Give `reservation`'s held amount back without recording spend.
    ///
    /// Called when a call fails before the provider bills it, when a response
    /// is served from the cache, and when a stream ends without usage. The
    /// default implementation holds nothing, so it is a no-op.
    fn release<'a>(&'a self, _reservation: Reservation) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {})
    }
}

/// Per-dimension limits configuration used by [`InMemoryBudgetLedger`].
#[derive(Debug, Clone, Default)]
pub struct DimensionLimits {
    /// Global spending cap in USD.  `None` means unlimited.
    pub global: Option<f64>,
    /// Per-model spending caps in USD.
    pub per_model: HashMap<String, f64>,
    /// Per-tenant spending caps in USD.
    pub per_tenant: HashMap<String, f64>,
    /// Per-user spending caps in USD.
    pub per_user: HashMap<String, f64>,
    /// Per-API-key spending caps in USD.
    pub per_api_key: HashMap<String, f64>,
}

/// Complete `(user_id, api_key_id)` pairs admitted to metric labels.
///
/// The cap applies to the pair, not to each identifier: a cap on each id separately would
/// still allow `cap * cap` distinct attribute sets from their combinations.
type LabelledPrincipals = Mutex<HashSet<(Option<String>, Option<String>)>>;

/// Admit the complete `(user_id, api_key_id)` label pair, permanently and atomically.
///
/// The cap counts complete attribute sets, not each identifier: a cap per identifier would
/// still allow `cap * cap` series from their combinations. Admission outlives the sliding
/// window, because the series outlives the spend entry that admitted it, so reclamation
/// never frees a label slot. Once the cap is reached, the pair stays unlabelled and shares
/// the aggregate series.
#[cfg(any(feature = "otel", test))]
fn admit_principal_pair<'a>(
    admitted: &LabelledPrincipals,
    user_id: Option<&'a str>,
    api_key_id: Option<&'a str>,
    cap: usize,
) -> (Option<&'a str>, Option<&'a str>) {
    if user_id.is_none() && api_key_id.is_none() {
        return (None, None);
    }
    let pair = (user_id.map(str::to_owned), api_key_id.map(str::to_owned));
    let mut admitted = admitted.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if admitted.contains(&pair) || admitted.len() < cap {
        admitted.insert(pair);
        (user_id, api_key_id)
    } else {
        (None, None)
    }
}

/// Return the `user_id` / `api_key_id` values eligible to label a
/// `gen_ai.budget.spend_usd` observation.
///
/// `BudgetMetricsLabels::TenantOnly` (the default) never returns a principal label.
/// `TrackedPrincipals` admits each complete `(user, key)` pair once, bounded by
/// `max_principal_entries`; a pair the cap declined shares the unlabelled series instead of
/// minting a new one. Admission is permanent, so reclaiming a zero-spend entry never lets a
/// new pair mint a label in its place.
#[cfg(any(feature = "otel", test))]
fn tracked_principal_labels<'a>(
    labels: BudgetMetricsLabels,
    user_id: Option<&'a str>,
    api_key_id: Option<&'a str>,
    admitted: &LabelledPrincipals,
    max_principal_entries: usize,
) -> (Option<&'a str>, Option<&'a str>) {
    if labels == BudgetMetricsLabels::TenantOnly {
        return (None, None);
    }
    admit_principal_pair(admitted, user_id, api_key_id, max_principal_entries)
}

pub use should_hedge::should_hedge;

/// Derive the OpenTelemetry GenAI `gen_ai.system` provider prefix from a
/// model identifier (e.g. `"openai"` from `"openai/gpt-4o"`), matching the
/// convention [`crate::tower::tracing::TracingService`] uses. Returns `""`
/// when the model has no `<provider>/` prefix.
pub(crate) fn provider_of(model: &str) -> &str {
    model.split_once('/').map_or("", |(prefix, _)| prefix)
}

/// Extract the end-user identifier from a `Chat`/`ChatStream`/`Embed`
/// request's `user` field.
///
/// Returns `None` for request kinds that carry no `user` field (image,
/// audio, moderation, etc.) or when the field is unset.
pub(crate) fn user_id_of(req: &LlmRequest) -> Option<&str> {
    match &req.kind {
        LlmRequestKind::Chat(r) | LlmRequestKind::ChatStream(r) => r.user.as_deref(),
        LlmRequestKind::Embed(r) => r.user.as_deref(),
        _ => None,
    }
}

/// Tower [`Layer`] that enforces and records spend via a pluggable
/// [`BudgetLedger`], adding per-tenant / per-user / per-API-key budget
/// dimensions on top of what [`BudgetLayer`] provides.
///
/// # Why this layer exists
///
/// [`BudgetLedger`] (and its default [`InMemoryBudgetLedger`] implementation)
/// is a fully-built, independently tested trait for multi-dimensional spend
/// tracking — but nothing in the Tower stack ever constructed a `Service`
/// around it: [`BudgetLayer`] only ever touches the simpler [`BudgetState`]
/// atomic counters, which track just the global and per-model dimensions.
/// `BudgetLedgerLayer` is the missing wiring. Compose it alongside (or
/// instead of) [`BudgetLayer`] to get tenant/user-scoped enforcement and
/// recording.
///
/// # Context extraction
///
/// - `model` / `provider` come from [`LlmRequest::model`] (`provider` is the
///   `<provider>/` prefix, see [`provider_of`]).
/// - `tenant_id` comes from [`LlmRequest::tenant_id`].
/// - `user_id` comes from the `user` field on `Chat`/`ChatStream`/`Embed`
///   requests (see [`user_id_of`]).
/// - `api_key_id` is always `None` — [`LlmRequest`] does not currently carry
///   an API-key identifier anywhere in its public surface. This dimension is
///   therefore inert (never checked, never recorded) until a caller extends
///   `LlmRequest` (or a wrapping layer) with one.
///
/// # Streaming
///
/// Like [`BudgetLayer`], the pre-flight reservation applies uniformly to every
/// request kind. Settlement uses
/// [`observe_stream_usage`][crate::tower::cost::observe_stream_usage] so
/// `ChatStream` responses settle once the stream completes instead of being
/// silently skipped — settlement happens on a spawned task since
/// [`BudgetLedger::settle`] is async but the stream's completion callback is
/// synchronous. A stream that ends without usage releases its reservation, and
/// dropping the call before it settles releases the reservation through a
/// `Drop` guard. The guard captures the Tokio runtime handle when it is
/// created, so a call dropped on a thread outside Tokio still schedules the
/// release; the runtime must stay alive until that spawned release runs (drop
/// or cancel calls before shutting the runtime down).
///
/// # Admission limits
///
/// The reserved amount is a heuristic pre-call estimate, not a proven upper
/// bound: non-chat requests reserve nothing and an uncapped chat reply can cost
/// more. A hard rejection normally returns without invoking the inner service;
/// with [`BudgetLedgerLayer::with_deferred_cache_admission`] enabled, a free
/// cache hit may still answer and only a dispatch that would reach the provider
/// is refused.
#[cfg_attr(alef, alef(skip))]
pub struct BudgetLedgerLayer<L: BudgetLedger> {
    ledger: Arc<L>,
    enforcement: Enforcement,
    pricing: Option<Arc<dyn PricingSource>>,
    charge_cache_hits: bool,
    defer_cache_admission: bool,
    unknown_cost: UnknownCostPolicy,
}

impl<L: BudgetLedger> BudgetLedgerLayer<L> {
    /// Create a new layer backed by `ledger`.
    // ~keep Redundant with the `alef(skip)` on the type itself: alef does not propagate a
    // ~keep type-level skip to that type's impl blocks, so it still reports this generic
    // ~keep constructor as an unrepresentable public item and fails generation outright.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn new(ledger: Arc<L>, enforcement: Enforcement) -> Self {
        Self {
            ledger,
            enforcement,
            pricing: None,
            charge_cache_hits: false,
            defer_cache_admission: false,
            unknown_cost: UnknownCostPolicy::Allow,
        }
    }

    /// Create a layer backed by `ledger` that prices through `pricing`, falling
    /// back to the embedded catalog when it returns `None`.
    // ~keep See the `alef(skip)` note on `new`.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn with_pricing_source(ledger: Arc<L>, enforcement: Enforcement, pricing: Arc<dyn PricingSource>) -> Self {
        Self {
            ledger,
            enforcement,
            pricing: Some(pricing),
            charge_cache_hits: false,
            defer_cache_admission: false,
            unknown_cost: UnknownCostPolicy::Allow,
        }
    }

    /// Let a hard rejection defer to an inner cache before refusing the
    /// dispatch. Defaults to `false`.
    ///
    /// With `false` a rejected call returns [`LiterLlmError::BudgetExceeded`]
    /// without invoking the inner service, which is safe for any service. With
    /// `true` the inner stack runs so a free cache hit can answer; a call that
    /// would reach the provider must honour the denial marker — the crate's
    /// [`crate::tower::cache::CacheLayer`] and
    /// [`crate::tower::service::LlmService`] do, and `CacheService` performs
    /// its lookup before checking it. A custom provider service that ignores
    /// the marker would dispatch anyway, so enable this only when the inner
    /// stack is cache-first or understands deferred admission.
    // ~keep See the `alef(skip)` note on `new`.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn with_deferred_cache_admission(mut self, defer: bool) -> Self {
        self.defer_cache_admission = defer;
        self
    }

    /// Charge a cache hit's stored usage to the ledger. Defaults to `false`:
    /// a hit costs no provider call, so it records no spend. Set to `true` to
    /// restore the pre-cache-aware accounting.
    // ~keep See the `alef(skip)` note on `new`.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn with_charge_cache_hits(mut self, charge: bool) -> Self {
        self.charge_cache_hits = charge;
        self
    }
}

impl<L: BudgetLedger, S> Layer<S> for BudgetLedgerLayer<L> {
    type Service = BudgetLedgerService<L, S>;

    fn layer(&self, inner: S) -> Self::Service {
        BudgetLedgerService {
            inner,
            ledger: Arc::clone(&self.ledger),
            enforcement: self.enforcement,
            pricing: self.pricing.clone(),
            charge_cache_hits: self.charge_cache_hits,
            defer_cache_admission: self.defer_cache_admission,
            unknown_cost: self.unknown_cost,
        }
    }
}

/// Tower service produced by [`BudgetLedgerLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct BudgetLedgerService<L: BudgetLedger, S> {
    inner: S,
    ledger: Arc<L>,
    enforcement: Enforcement,
    pricing: Option<Arc<dyn PricingSource>>,
    charge_cache_hits: bool,
    defer_cache_admission: bool,
    unknown_cost: UnknownCostPolicy,
}

impl<L: BudgetLedger, S: Clone> Clone for BudgetLedgerService<L, S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            ledger: Arc::clone(&self.ledger),
            enforcement: self.enforcement,
            pricing: self.pricing.clone(),
            charge_cache_hits: self.charge_cache_hits,
            defer_cache_admission: self.defer_cache_admission,
            unknown_cost: self.unknown_cost,
        }
    }
}

/// How budget limits are enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Enforcement {
    /// Reject requests that would exceed the budget with
    /// [`LiterLlmError::BudgetExceeded`].
    Hard,
    /// Allow requests through but emit a `tracing::warn!` when the budget is
    /// exceeded.
    Soft,
}

/// Configuration for budget enforcement.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BudgetConfig {
    /// Maximum total spend across all models, in USD.  `None` means unlimited.
    pub global_limit: Option<f64>,
    /// Per-model spending limits in USD.  Models not listed here are only
    /// constrained by `global_limit`.
    pub model_limits: HashMap<String, f64>,
    /// Whether to reject requests or merely warn when a limit is exceeded.
    pub enforcement: Enforcement,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            global_limit: None,
            model_limits: HashMap::new(),
            enforcement: Enforcement::Hard,
        }
    }
}

/// Shared, thread-safe budget accumulator.
///
/// All values are stored in **microcents** (USD * 1_000_000) as `AtomicU64` to
/// avoid floating-point atomics while retaining sub-cent precision.
#[derive(Debug)]
pub struct BudgetState {
    /// Total spend across all models (microcents).
    global_spend: AtomicU64,
    /// Per-model spend (microcents).
    model_spend: DashMap<String, AtomicU64>,
}

impl BudgetState {
    /// Create a new, zeroed budget state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            global_spend: AtomicU64::new(0),
            model_spend: DashMap::new(),
        }
    }

    /// Return the total global spend in USD.
    #[must_use]
    pub fn global_spend(&self) -> f64 {
        microcents_to_usd(self.global_spend.load(Ordering::Relaxed))
    }

    /// Return the spend for a specific model in USD, or `0.0` if the model has
    /// not been seen.
    #[must_use]
    pub fn model_spend(&self, model: &str) -> f64 {
        self.model_spend
            .get(model)
            .map(|v| microcents_to_usd(v.load(Ordering::Relaxed)))
            .unwrap_or(0.0)
    }

    /// Reset all counters to zero.
    pub fn reset(&self) {
        self.global_spend.store(0, Ordering::Relaxed);
        self.model_spend.clear();
    }

    /// Add `usd` to the global and per-model counters.
    fn record(&self, model: &str, usd: f64) {
        let mc = usd_to_microcents(usd);
        self.global_spend.fetch_add(mc, Ordering::Relaxed);
        self.model_spend
            .entry(model.to_owned())
            .or_insert_with(|| AtomicU64::new(0))
            .fetch_add(mc, Ordering::Relaxed);
    }
}

#[cfg_attr(alef, alef(skip))]
impl Default for BudgetState {
    fn default() -> Self {
        Self::new()
    }
}

fn usd_to_microcents(usd: f64) -> u64 {
    if usd <= 0.0 {
        return 0;
    }
    (usd * 1_000_000.0).round() as u64
}

fn microcents_to_usd(mc: u64) -> f64 {
    mc as f64 / 1_000_000.0
}

/// Tower [`Layer`] that enforces spending budgets.
#[cfg_attr(alef, alef(skip))]
pub struct BudgetLayer {
    config: BudgetConfig,
    state: Arc<BudgetState>,
    pricing: Option<Arc<dyn PricingSource>>,
    charge_cache_hits: bool,
}

#[cfg_attr(alef, alef(skip))]
impl BudgetLayer {
    /// Create a new budget layer with the given configuration and shared state.
    ///
    /// The caller retains an `Arc<BudgetState>` for runtime introspection
    /// (e.g. dashboard queries, manual resets).
    #[must_use]
    pub fn new(config: BudgetConfig, state: Arc<BudgetState>) -> Self {
        Self {
            config,
            state,
            pricing: None,
            charge_cache_hits: false,
        }
    }

    /// Create a budget layer that prices spend through `pricing`, falling back
    /// to the embedded catalog when it returns `None`.
    #[must_use]
    pub fn with_pricing_source(config: BudgetConfig, state: Arc<BudgetState>, pricing: Arc<dyn PricingSource>) -> Self {
        Self {
            config,
            state,
            pricing: Some(pricing),
            charge_cache_hits: false,
        }
    }

    /// Charge a cache hit's stored usage to the budget. Defaults to `false`:
    /// a hit costs no provider call, so it records no spend. Set to `true` to
    /// restore the pre-cache-aware accounting.
    #[must_use]
    pub fn with_charge_cache_hits(mut self, charge: bool) -> Self {
        self.charge_cache_hits = charge;
        self
    }
}

impl<S> Layer<S> for BudgetLayer {
    type Service = BudgetService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        BudgetService {
            inner,
            config: self.config.clone(),
            state: Arc::clone(&self.state),
            pricing: self.pricing.clone(),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

/// Tower service produced by [`BudgetLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct BudgetService<S> {
    inner: S,
    config: BudgetConfig,
    state: Arc<BudgetState>,
    pricing: Option<Arc<dyn PricingSource>>,
    charge_cache_hits: bool,
}

impl<S: Clone> Clone for BudgetService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            config: self.config.clone(),
            state: Arc::clone(&self.state),
            pricing: self.pricing.clone(),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

impl<S> Service<LlmRequest> for BudgetService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().unwrap_or("unknown").to_owned();
        let config = self.config.clone();
        let state = Arc::clone(&self.state);
        let pricing = self.pricing.clone();
        let charge_cache_hits = self.charge_cache_hits;

        if config.enforcement == Enforcement::Hard
            && let Some(err) = check_budget(&config, &state, &model)
        {
            return Box::pin(async move { Err(err) });
        }

        let fut = self.inner.call(req);

        Box::pin(async move {
            let (resp, served_from_cache) = observe_cache_state(fut).await;
            let resp = resp?;
            // ~keep A hit carries the usage stored with the cache entry, which no provider
            // ~keep call billed; recording it again would drain budget and tpm per hit.
            let cache_hit = served_from_cache && !charge_cache_hits;

            match resp {
                // ~keep LlmResponse::usage() always returns None for ChatStream (usage isn't known until the
                // ~keep stream completes), so recording must happen in the stream's completion callback instead.
                LlmResponse::ChatStream(stream) => {
                    let model_for_completion = model.clone();
                    let state_for_completion = Arc::clone(&state);
                    let config_for_completion = config.clone();
                    let pricing_for_completion = pricing.clone();
                    let wrapped = observe_stream_usage(stream, move |usage| {
                        record_usage(
                            &config_for_completion,
                            &state_for_completion,
                            &model_for_completion,
                            usage.as_ref(),
                            pricing_for_completion.as_deref(),
                        );
                    });
                    Ok(LlmResponse::ChatStream(wrapped))
                }
                other => {
                    if !cache_hit {
                        record_usage(&config, &state, &model, other.usage(), pricing.as_deref());
                    }
                    Ok(other)
                }
            }
        })
    }
}

/// Compute the cost of `usage` and record it against `state`, emitting soft
/// enforcement warnings if configured. No-op when `usage` is `None` or the
/// model has no pricing data.
///
/// Shared by the non-streaming response path (usage known immediately) and
/// the `ChatStream` completion callback (usage only known once the stream is
/// fully consumed).
fn record_usage(
    config: &BudgetConfig,
    state: &BudgetState,
    model: &str,
    usage: Option<&Usage>,
    pricing: Option<&dyn PricingSource>,
) {
    let Some(usage) = usage else { return };
    let Some(usd) = cost::usage_cost_with_source(pricing, model, usage) else {
        return;
    };

    state.record(model, usd);

    if config.enforcement == Enforcement::Soft {
        emit_soft_warnings(config, state, model);
    }
}

/// Check whether the current spend exceeds any configured limit.  Returns
/// `Some(LiterLlmError)` if the budget is exceeded under hard enforcement.
///
/// **Concurrency note:** This check is best-effort under concurrent load.
/// Because the budget is checked (read) before the request and recorded
/// (write) after the response, concurrent requests may all pass the
/// pre-flight check before any of them record their cost.  This means
/// hard enforcement can slightly overshoot the configured limit by up to
/// `N * max_single_request_cost` where `N` is the number of concurrent
/// in-flight requests.  For strict dollar-accurate enforcement, use an
/// external budget service with transactional semantics.
fn check_budget(config: &BudgetConfig, state: &BudgetState, model: &str) -> Option<LiterLlmError> {
    if let Some(limit) = config.global_limit
        && state.global_spend() >= limit
    {
        return Some(LiterLlmError::BudgetExceeded {
            message: format!(
                "global budget exceeded: spent ${:.6}, limit ${:.6}",
                state.global_spend(),
                limit,
            ),
            model: None,
        });
    }

    if let Some(&limit) = config.model_limits.get(model)
        && state.model_spend(model) >= limit
    {
        return Some(LiterLlmError::BudgetExceeded {
            message: format!(
                "model {model} budget exceeded: spent ${:.6}, limit ${:.6}",
                state.model_spend(model),
                limit,
            ),
            model: Some(model.to_owned()),
        });
    }

    None
}

/// Emit `tracing::warn!` messages for any exceeded limits (soft mode).
fn emit_soft_warnings(config: &BudgetConfig, state: &BudgetState, model: &str) {
    if let Some(limit) = config.global_limit
        && state.global_spend() >= limit
    {
        tracing::warn!(
            spend = state.global_spend(),
            limit,
            "global budget exceeded (soft enforcement)"
        );
    }

    if let Some(&limit) = config.model_limits.get(model)
        && state.model_spend(model) >= limit
    {
        tracing::warn!(
            model,
            spend = state.model_spend(model),
            limit,
            "model budget exceeded (soft enforcement)"
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod contract;
mod dispatch;
mod ledger;
mod ledger_service;
mod reservation;
mod should_hedge;
mod unknown_cost;
mod window;

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod ledger_tests;
#[cfg(test)]
mod reservation_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod unknown_cost_tests;
