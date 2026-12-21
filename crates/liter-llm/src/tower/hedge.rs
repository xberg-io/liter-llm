//! Hedged-retry Tower middleware.
//!
//! # Overview
//!
//! [`HedgeLayer`] races multiple copies of the same request against each other.
//! After a configurable delay, a second (or third, …) request is launched.
//! The first response that arrives wins; all losers are cancelled via
//! [`tokio_util::sync::CancellationToken`].
//!
//! This pattern is particularly effective for tail-latency reduction: most
//! requests complete before the hedge fires, but slow outliers get a
//! second chance without incurring extra cost in the common case.
//!
//! # Trait-first design
//!
//! The [`HedgePolicy`] trait is the extension point.  Supply a custom
//! implementation to use latency-based delays (e.g. p99 latency), adaptive
//! delays per model, or request-property-based hedging.
//!
//! # Note on `CancellationToken`
//!
//! This module depends on `tokio_util`.  Because `tokio_util` is not yet a
//! workspace dependency, it is referenced via `tokio`'s re-export
//! (`tokio_util::sync::CancellationToken` is available through
//! `tokio-util = "0.7"` which `tokio` 1.x exposes indirectly).  We use a
//! bespoke `AbortHandle` via `tokio::task::JoinSet` instead to avoid adding
//! a hard dependency here — the cancellation is implemented with
//! `tokio::select!` and `AbortHandle`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use tower::{Layer, Service};

use super::budget::{
    AttemptDispatch, BudgetLedger, CostCheckContext, CostRecordContext, attempt_dispatch, current_attempt_accounted,
    provider_of, scope_attempt, should_hedge, user_id_of,
};
use super::cache::record_cache_state;
use super::types::{LlmRequest, LlmResponse};
use crate::client::BoxFuture;
use crate::error::{LiterLlmError, Result};
use crate::observability::usage::CacheState;

mod attempt;

use attempt::{AttemptSettlement, run_with_cache_state};

/// Policy that controls when and how many hedged requests are launched.
///
/// Implement this trait to provide custom hedging strategies such as
/// latency-percentile-based delays or per-model adaptive delays.
#[cfg_attr(alef, alef(skip))]
pub trait HedgePolicy: Send + Sync + 'static {
    /// Returns the delay before launching attempt `attempt` (1-indexed; attempt
    /// 1 is the initial request, attempt 2 is the first hedge, etc.).
    ///
    /// - `attempt`: 1-indexed attempt number.
    /// - `latency_so_far`: elapsed time since the first request was dispatched.
    ///
    /// Return `None` to skip this attempt (and all subsequent ones).
    fn delay_for_attempt(&self, attempt: u32, latency_so_far: Duration) -> Option<Duration>;

    /// Maximum number of concurrent attempts (including the original request).
    ///
    /// Must be ≥ 1.  Values above 3 are rarely useful and increase provider
    /// costs significantly.
    fn max_attempts(&self) -> u32;

    /// Return `false` to suppress launching any *additional* (attempt ≥ 2)
    /// hedge for `req`.
    ///
    /// `max_attempts`/`delay_for_attempt` bound the number of concurrent
    /// copies structurally, but neither is aware of spend: a policy that
    /// allows, say, 3 attempts will always fire all 3 (each one a full
    /// billed upstream call) regardless of how close the caller already is
    /// to a budget limit. Override this hook — or wrap the policy in
    /// [`BudgetAwareHedge`] — to consult a [`crate::tower::budget::BudgetLedger`]
    /// (or any other signal) before every extra attempt.
    ///
    /// Default implementation always returns `true` (no budget awareness),
    /// preserving prior behaviour for existing [`HedgePolicy`] implementations.
    fn allow_hedge(&self, _req: &LlmRequest) -> bool {
        true
    }

    /// Called once for each dispatched hedged attempt that loses the race and
    /// is cancelled.
    ///
    /// Delivery happens when the cancelled attempt's future is dropped, after
    /// the winner has been selected and the abort requested — not before the
    /// abort. `attempt` is 1-indexed. A losing attempt reaches the provider, so
    /// its cost is real but no response path ever records it. A policy backed by
    /// a [`BudgetLedger`] overrides this to settle the attempt at its estimated
    /// cost; the default is a no-op.
    fn on_attempt_cancelled(&self, _attempt: u32, _req: &LlmRequest) {}

    /// Estimated cost of **one** copy of the request, in USD.
    ///
    /// Used by the budget layer to charge a discarded losing stream whose usage
    /// never arrived, when no reservation guard owns the attempt. Defaults to
    /// `0.0` (no estimate).
    fn estimated_cost_usd(&self) -> f64 {
        0.0
    }
}

/// A simple [`HedgePolicy`] that fires hedges at fixed intervals.
///
/// # Example
///
/// ```rust,ignore
/// use std::sync::Arc;
/// use std::time::Duration;
/// use liter_llm::tower::hedge::{FixedDelayHedge, HedgeLayer};
///
/// // Fire a second request 200 ms after the first; allow up to 2 attempts.
/// let policy = Arc::new(FixedDelayHedge::new(Duration::from_millis(200), 2));
/// let layer = HedgeLayer::new(policy);
/// ```
#[cfg_attr(alef, alef(skip))]
pub struct FixedDelayHedge {
    /// Fixed delay between attempts.
    delay: Duration,
    /// Maximum concurrent attempts including the first request.
    max_attempts: u32,
}

impl FixedDelayHedge {
    /// Create a new policy.
    ///
    /// - `delay`: how long to wait before launching each additional attempt.
    /// - `max_attempts`: maximum concurrent copies of the request (≥ 1).
    #[must_use]
    pub fn new(delay: Duration, max_attempts: u32) -> Self {
        Self {
            delay,
            max_attempts: max_attempts.max(1),
        }
    }
}

impl HedgePolicy for FixedDelayHedge {
    fn delay_for_attempt(&self, attempt: u32, _latency_so_far: Duration) -> Option<Duration> {
        if attempt > self.max_attempts {
            return None;
        }
        Some(self.delay * (attempt - 1))
    }

    fn max_attempts(&self) -> u32 {
        self.max_attempts
    }
}

/// Wraps any [`HedgePolicy`] with a per-request budget-headroom check, so that
/// hedge attempts (each one a full, separately-billed upstream call) are
/// suppressed once firing another would risk pushing spend over a configured
/// [`crate::tower::budget::BudgetLedger`] limit.
///
/// # Why this exists
///
/// [`crate::tower::budget::should_hedge`] is a fully-built, independently
/// tested helper for exactly this purpose, but nothing in the hedge path
/// ever called it — `HedgeService` fires every attempt the wrapped policy's
/// `max_attempts`/`delay_for_attempt` schedule regardless of remaining
/// budget headroom. `BudgetAwareHedge` is the missing wiring: it delegates
/// `delay_for_attempt`/`max_attempts` to the inner policy unchanged, and
/// implements [`HedgePolicy::allow_hedge`] via `should_hedge`.
///
/// # Context extraction
///
/// Uses the same conventions as [`crate::tower::budget::BudgetLedgerLayer`]:
/// `provider` is the `<provider>/` prefix of the model name, `tenant_id`
/// comes from [`LlmRequest::tenant_id`], `user_id` comes from the `user`
/// field on `Chat`/`ChatStream`/`Embed` requests, and `api_key_id` is always
/// `None` (no source field exists on [`LlmRequest`] yet).
#[cfg_attr(alef, alef(skip))]
pub struct BudgetAwareHedge<P, L: BudgetLedger> {
    inner: P,
    ledger: Arc<L>,
    /// Estimated cost in USD of **one** copy of the hedged request.
    /// `should_hedge` doubles this to account for the speculative duplicate.
    estimated_cost_usd: f64,
    /// Fraction of each limit to reserve before suppressing hedges (see
    /// [`crate::tower::budget::should_hedge`]).
    safety_margin_pct: f64,
}

impl<P: HedgePolicy, L: BudgetLedger> BudgetAwareHedge<P, L> {
    /// Wrap `inner` with a budget-headroom check backed by `ledger`.
    // ~keep Redundant with the `alef(skip)` on the type itself: alef does not propagate a
    // ~keep type-level skip to that type's impl blocks, so it still reports this generic
    // ~keep constructor as an unrepresentable public item and fails generation outright.
    #[cfg_attr(alef, alef(skip))]
    #[must_use]
    pub fn new(inner: P, ledger: Arc<L>, estimated_cost_usd: f64, safety_margin_pct: f64) -> Self {
        Self {
            inner,
            ledger,
            estimated_cost_usd,
            safety_margin_pct,
        }
    }
}

impl<P: HedgePolicy, L: BudgetLedger> HedgePolicy for BudgetAwareHedge<P, L> {
    fn delay_for_attempt(&self, attempt: u32, latency_so_far: Duration) -> Option<Duration> {
        self.inner.delay_for_attempt(attempt, latency_so_far)
    }

    fn max_attempts(&self) -> u32 {
        self.inner.max_attempts()
    }

    fn estimated_cost_usd(&self) -> f64 {
        self.estimated_cost_usd
    }

    fn allow_hedge(&self, req: &LlmRequest) -> bool {
        if !self.inner.allow_hedge(req) {
            return false;
        }

        let model = req.model().unwrap_or("");
        let provider = provider_of(model);
        let ctx = CostCheckContext {
            model,
            provider,
            tenant_id: req.tenant_id().map(|t| t.as_ref()),
            user_id: user_id_of(req),
            api_key_id: req.context().and_then(|ctx| ctx.key_id.as_deref()),
            budget_limit_usd: req
                .context()
                .and_then(|ctx| ctx.limits)
                .and_then(|limits| limits.budget_usd),
            timestamp: SystemTime::now(),
        };
        should_hedge(
            self.ledger.as_ref(),
            &ctx,
            self.estimated_cost_usd,
            self.safety_margin_pct,
        )
    }

    /// Forward the cancellation to the wrapped policy, then charge a dispatched
    /// attempt that has no reservation owner.
    ///
    /// In hard mode the budget layer's guard owns the hold and settles it at the
    /// estimate, so recording here would double-charge. Soft mode creates no
    /// guard, but its dispatched attempt still reached the provider, so record
    /// the policy's estimated cost through the ledger.
    fn on_attempt_cancelled(&self, attempt: u32, req: &LlmRequest) {
        self.inner.on_attempt_cancelled(attempt, req);
        if current_attempt_accounted() || self.estimated_cost_usd <= 0.0 {
            return;
        }
        let model = req.model().unwrap_or("").to_owned();
        let provider = provider_of(&model).to_owned();
        let tenant_id = req.tenant_id().map(|tenant| tenant.as_ref().to_owned());
        let user_id = user_id_of(req).map(str::to_owned);
        let ledger = Arc::clone(&self.ledger);
        let estimate = self.estimated_cost_usd;

        let settle = async move {
            let ctx = CostRecordContext {
                model: &model,
                provider: &provider,
                tenant_id: tenant_id.as_deref(),
                user_id: user_id.as_deref(),
                api_key_id: None,
                cost_usd: estimate,
                // ~keep The loser was aborted before usage arrived; only its estimate is known.
                tokens_in: 0,
                tokens_out: 0,
                timestamp: SystemTime::now(),
            };
            ledger.record(&ctx).await;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(settle);
            }
            Err(_) => tracing::warn!(
                attempt,
                "hedge: no Tokio runtime to settle a cancelled attempt's estimated cost"
            ),
        }
    }
}

/// Tower [`Layer`] that wraps a service with hedged request racing.
///
/// The layer clones the inner service for each additional attempt.
#[cfg_attr(alef, alef(skip))]
pub struct HedgeLayer<P> {
    policy: Arc<P>,
}

impl<P: HedgePolicy> HedgeLayer<P> {
    /// Create a new hedge layer.
    #[must_use]
    pub fn new(policy: Arc<P>) -> Self {
        Self { policy }
    }
}

impl<P: HedgePolicy, S> Layer<S> for HedgeLayer<P> {
    type Service = HedgeService<P, S>;

    fn layer(&self, inner: S) -> Self::Service {
        HedgeService {
            inner,
            policy: Arc::clone(&self.policy),
        }
    }
}

/// Tower service produced by [`HedgeLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct HedgeService<P, S> {
    inner: S,
    policy: Arc<P>,
}

impl<P: HedgePolicy, S: Clone> Clone for HedgeService<P, S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            policy: Arc::clone(&self.policy),
        }
    }
}

impl<P, S> Service<LlmRequest> for HedgeService<P, S>
where
    P: HedgePolicy + 'static,
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + Clone + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let policy = Arc::clone(&self.policy);
        let max_attempts = policy.max_attempts();

        // ~keep Use the poll-ready instance for attempt #1 so permits are consumed correctly.
        // ~keep Hedge attempts use standby clones and call ready() to avoid double-consuming permits.
        let standby = self.inner.clone();
        let primary = std::mem::replace(&mut self.inner, standby);
        let inner_for_hedges = self.inner.clone();

        Box::pin(async move {
            tracing::debug!(hedge.max_attempts = max_attempts, "starting hedged request");
            hedge_race(req, primary, inner_for_hedges, policy, max_attempts).await
        })
    }
}

/// Core hedging logic: spawn attempts with increasing delays and race them.
///
/// Uses `JoinSet` with `abort_all()` to cancel losing tasks.
///
/// # Tower readiness contract
///
/// `primary` is the service instance on which `poll_ready` was already called
/// by [`HedgeService::poll_ready`].  It is used directly for attempt #1 so
/// that any permit acquired during readiness (e.g. a `ConcurrencyLimit`
/// semaphore slot) is properly consumed.
///
/// Hedged attempts (#2‥N) each receive a *fresh clone* of `inner_for_hedges`
/// and call `ServiceExt::ready()` inside their spawned task before calling
/// the service.  This means hedged attempts may wait for permits to become
/// available, which is the correct behaviour — hedging is not a mechanism to
/// bypass concurrency controls.
async fn hedge_race<S>(
    req: LlmRequest,
    mut primary: S,
    inner_for_hedges: S,
    policy: Arc<impl HedgePolicy>,
    max_attempts: u32,
) -> Result<LlmResponse>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + Clone + 'static,
    S::Future: Send + 'static,
{
    use std::time::Instant;

    let dispatch_time = Instant::now();

    if max_attempts == 1 {
        tracing::debug!("hedge fast path: max_attempts=1, calling primary directly");
        return primary.call(req).await;
    }

    let mut join_set = tokio::task::JoinSet::new();
    // ~keep Only a lost race settles; a cancelled top-level call lets the budget layer release.
    let race_won = Arc::new(AtomicBool::new(false));

    spawn_primary_attempt(
        &mut join_set,
        primary,
        req.clone(),
        Arc::clone(&policy),
        Arc::clone(&race_won),
    );

    // ~keep Later hedge attempts must call ready() so concurrency and buffer permits are respected.
    for attempt in 2..=max_attempts {
        // ~keep Budget-aware policies veto once headroom runs out; it does not recover mid-request.
        if !policy.allow_hedge(&req) {
            tracing::debug!(attempt, "hedge suppressed: policy vetoed additional attempt");
            break;
        }

        let latency_so_far = dispatch_time.elapsed();
        let Some(hedge_delay) = policy.delay_for_attempt(attempt, latency_so_far) else {
            break;
        };

        let dispatch = attempt_dispatch(Arc::clone(&race_won));
        dispatch.set_policy_estimate(policy.estimated_cost_usd());
        let dispatch_for_run = Arc::clone(&dispatch);
        join_set.spawn(scope_attempt(
            dispatch,
            run_hedged_attempt(
                attempt,
                hedge_delay,
                req.clone(),
                inner_for_hedges.clone(),
                Arc::clone(&policy),
                dispatch_for_run,
            ),
        ));
    }

    first_success(join_set, &race_won).await
}

/// Spawn attempt #1 on the instance that already reported readiness.
fn spawn_primary_attempt<S, P>(
    join_set: &mut tokio::task::JoinSet<(u32, CacheState, Arc<AttemptDispatch>, Result<LlmResponse>)>,
    mut primary: S,
    req: LlmRequest,
    policy: Arc<P>,
    race_won: Arc<AtomicBool>,
) where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + 'static,
    S::Future: Send + 'static,
    P: HedgePolicy + 'static,
{
    // ~keep The scope carries this attempt's dispatch state to the budget layer, so a
    // ~keep cancellation during budget preflight or a cache lookup is not charged.
    let dispatch = attempt_dispatch(race_won);
    dispatch.set_policy_estimate(policy.estimated_cost_usd());
    let dispatch_for_result = Arc::clone(&dispatch);
    join_set.spawn(scope_attempt(dispatch, async move {
        let settlement = AttemptSettlement::armed(policy, 1, req.clone(), Arc::clone(&dispatch_for_result));
        let (cache, result) = run_with_cache_state(async move { primary.call(req).await }).await;
        settlement.disarm();
        (1u32, cache, dispatch_for_result, result)
    }));
}

async fn run_hedged_attempt<S, P>(
    attempt: u32,
    hedge_delay: Duration,
    req: LlmRequest,
    mut svc: S,
    policy: Arc<P>,
    dispatch: Arc<AttemptDispatch>,
) -> (u32, CacheState, Arc<AttemptDispatch>, Result<LlmResponse>)
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + 'static,
    S::Future: Send + 'static,
    P: HedgePolicy,
{
    use tower::ServiceExt as _;

    if hedge_delay > Duration::ZERO {
        tokio::time::sleep(hedge_delay).await;
    }
    tracing::debug!(attempt, "launching hedged request");

    let model = req.model().unwrap_or("").to_owned();
    let system = model.split_once('/').map(|(p, _)| p.to_owned()).unwrap_or_default();
    super::metrics::record_retry_attempt(&system, &model, req.operation_name());

    // ~keep ready() acquires any per-instance permits before the hedged call.
    let ready_result = svc.ready().await;
    let (cache, result) = match ready_result {
        Ok(ready_svc) => {
            // ~keep Armed only once the call is dispatched: an attempt cancelled while waiting
            // ~keep for readiness never reached the provider and owes nothing.
            let settlement = AttemptSettlement::armed(policy, attempt, req.clone(), Arc::clone(&dispatch));
            let (cache, result) = run_with_cache_state(async move { ready_svc.call(req).await }).await;
            settlement.disarm();
            (cache, result)
        }
        Err(e) => (CacheState::Bypass, Err(e)),
    };
    (attempt, cache, dispatch, result)
}

async fn first_success(
    mut join_set: tokio::task::JoinSet<(u32, CacheState, Arc<AttemptDispatch>, Result<LlmResponse>)>,
    race_won: &AtomicBool,
) -> Result<LlmResponse> {
    let mut last_err: Option<LiterLlmError> = None;

    while let Some(join_result) = join_set.join_next().await {
        match join_result {
            Ok((attempt, cache, dispatch, Ok(resp))) => {
                tracing::debug!(attempt, "hedged request succeeded first");
                // ~keep Select before aborting: a dropped losing stream must see it was not selected.
                dispatch.mark_selected();
                record_cache_state(cache);
                race_won.store(true, Ordering::Release);
                join_set.abort_all();
                return Ok(resp);
            }
            Ok((attempt, _cache, _dispatch, Err(e))) => {
                tracing::debug!(attempt, error = %e, "hedged attempt failed");
                last_err = Some(e);
            }
            Err(join_err) if join_err.is_cancelled() => {}
            Err(join_err) => {
                tracing::error!(error = %join_err, "hedged task panicked");
                last_err = Some(LiterLlmError::InternalError {
                    message: format!("hedge task panicked: {join_err}"),
                });
            }
        }
    }

    Err(last_err.unwrap_or(LiterLlmError::InternalError {
        message: "all hedged attempts failed with no error recorded".into(),
    }))
}

#[cfg(test)]
mod tests;
