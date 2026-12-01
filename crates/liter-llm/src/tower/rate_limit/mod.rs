//! Per-model rate limiting middleware.
//!
//! [`ModelRateLimitLayer`] wraps any [`Service<LlmRequest>`] and enforces
//! per-model request-per-minute (RPM) and token-per-minute (TPM) limits using
//! a fixed window.  When a model exceeds its configured limit the middleware
//! returns [`LiterLlmError::RateLimited`] without forwarding the request to the
//! inner service.  After a successful response, token usage is extracted and
//! added to the running count.
//!
//! Rate state is tracked per model name so that independent models do not
//! interfere with each other.
//!
//! # Pluggable store
//!
//! Counters live behind a [`RateLimitStore`], an object-safe trait the layers
//! hold as `Arc<dyn RateLimitStore>`.  The default is
//! [`InMemoryRateLimitStore`], which keeps counters in this process; supply a
//! store backed by a shared service (Redis, a database) with
//! [`ModelRateLimitLayer::with_store`] or [`CostRateLimitLayer::with_store`] so
//! several replicas enforce one limit instead of one limit each.
//!
//! The store check is asynchronous, so the services move the polled-ready inner
//! service into their response future and leave a standby clone behind (Tower's
//! contract); the inner service must therefore implement [`Clone`].
//!
//! # Cost-based rate limiting
//!
//! [`CostRateLimitLayer`] adds a parallel rate-limit axis keyed on cost (USD)
//! rather than request or token counts.  It keeps a fixed-window spend total
//! per minute, hour, and day, and rejects a request when the spend already
//! recorded in a window has reached its configured `max_usd_per_minute`,
//! `max_usd_per_hour`, or `max_usd_per_day` threshold.
//!
//! Admission checks recorded spend, not projected cost: a call's own cost is
//! known only after it completes, so an admitted call may take the window's
//! total past its threshold by that call's cost.
//!
//! # Upstream limits
//!
//! A provider reports its own limits in its replies: `Retry-After` on a 429 or
//! 503, and quota headers such as `x-ratelimit-remaining-requests`.  The store
//! learns them through
//! [`observe_upstream`](RateLimitStore::observe_upstream), and later `acquire`
//! calls honour them: a provider with no requests or tokens left rejects until
//! its window resets, and each admitted request or recorded token uses what is
//! left.  [`ModelRateLimitLayer`] records the `Retry-After` of a returned error
//! — including one that arrives as an error item inside a chat stream — and
//! [`observe_provider_headers`] feeds a reply's limit headers to the store.
//!
//! # Store failures
//!
//! Admission is fail-closed: an `acquire` or `observe` that reports a
//! [`RateLimitStoreError`] fails the request with
//! [`LiterLlmError::InternalError`] rather than dispatching unguarded.  The
//! post-response writes — `record` for tokens, and the spend the cost layer
//! adds — happen after the caller already holds the response, so a failure
//! there is logged and the call stands.
//!
//! # Cache hits
//!
//! Token and cost windows skip a response served from the cache by default:
//! the cache stores the original `usage`, but no provider call billed it. The
//! layers read the cache outcome scoped by
//! [`crate::tower::cache::CacheStateLayer`],
//! [`crate::tower::hooks::HooksLayer`], or themselves when neither is present.
//! Call [`ModelRateLimitLayer::with_charge_cache_hits`] or
//! [`CostRateLimitLayer::with_charge_cache_hits`] with `true` to restore the
//! old accounting.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use dashmap::DashMap;
use tokio::time::Instant;
use tower::{Layer, Service};

use self::accounting::{
    SettlingStream, account_response, commit_write, dispatch, record_error_retry_after, store_error, write_slot,
};
use self::upstream::UpstreamWindow;
use super::cache::observe_cache_state;
use super::cost::observe_stream_usage;
use super::types::{LlmRequest, LlmResponse};
use crate::client::BoxFuture;
use crate::cost;
use crate::cost::PricingSource;
use crate::error::LiterLlmError;
use crate::error::Result as LiterResult;
use crate::types::Usage;

mod accounting;
mod contract;
mod upstream;

pub use contract::assert_rate_limit_store_contract;
pub use upstream::{ProviderQuota, observe_provider_headers};

/// Configuration for per-model rate limits.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RateLimitConfig {
    /// Maximum requests per window.  `None` means unlimited.
    pub rpm: Option<u32>,
    /// Maximum tokens per window.  `None` means unlimited.
    pub tpm: Option<u64>,
    /// Fixed window duration (defaults to 60 s).
    pub window: Duration,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            rpm: None,
            tpm: None,
            window: Duration::from_secs(60),
        }
    }
}

/// The caps a [`RateLimitStore`] enforces for one key's fixed window.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RateLimitLimits {
    /// Maximum requests per window.  `None` means unlimited.
    pub requests: Option<u32>,
    /// Maximum tokens per window.  `None` means unlimited.
    pub tokens: Option<u64>,
}

/// The cap a [`RateLimitStore`] rejected a request against.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitExceeded {
    /// The request cap had already been reached.
    Requests {
        /// The configured request cap.
        limit: u32,
    },
    /// The token cap had already been reached.
    Tokens {
        /// The configured token cap.
        limit: u64,
    },
    /// The provider reported that its own limit is reached.
    Upstream,
}

/// A [`RateLimitStore`]'s answer to [`RateLimitStore::acquire`].
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitDecision {
    /// The request is admitted and has been counted against the window.
    Admit,
    /// The request must be rejected.
    Reject {
        /// The cap that was reached.
        exceeded: RateLimitExceeded,
        /// How long the caller should wait before retrying.
        retry_after: Duration,
    },
}

/// Failure reported by a [`RateLimitStore`] backend.
///
/// A backend that cannot answer — a lost connection, a timeout, an unparsable
/// reply — reports this error, keeping the failure distinct from
/// [`RateLimitDecision::Reject`], which states that a configured cap was
/// reached.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, thiserror::Error)]
pub enum RateLimitStoreError {
    /// The backing service failed, timed out, or returned an unusable answer.
    #[error("rate limit store backend error: {0}")]
    Backend(String),
}

/// Pluggable backend for the fixed-window counters the rate-limit layers keep.
///
/// Implement this trait to share rate-limit state between processes or
/// replicas — for example over Redis — instead of each replica enforcing its
/// own copy of every limit.  The default implementation is
/// [`InMemoryRateLimitStore`], which keeps its counters in process memory.
///
/// Every method returns a pinned, boxed future so the trait is object safe and
/// the layers can hold an `Arc<dyn RateLimitStore>`.
///
/// # Keys
///
/// Keys are opaque to a store.  [`ModelRateLimitLayer`] uses
/// `model:<model>` and [`CostRateLimitLayer`] uses `cost`, so a store shared
/// by both sees no collision.  A `(key, window)` pair identifies one counter:
/// the same key used with two windows is two independent windows.
///
/// # Contract
///
/// [`assert_rate_limit_store_contract`] asserts most of these rules; run it
/// against every implementation.
///
/// - [`acquire`](Self::acquire) atomically rolls over an elapsed window,
///   checks `limits.requests` and then `limits.tokens`, and counts the request
///   only when it returns [`RateLimitDecision::Admit`].  A rejected acquire
///   must not consume capacity.
/// - [`record`](Self::record) adds tokens to `key`'s `window` and must not
///   create a window for a key that was never acquired with it.  Tokens arrive
///   after the response they belong to, so they can arrive after that window
///   elapsed: they must then count in the window that starts now, which is what
///   [`InMemoryRateLimitStore`] does by rolling the counter over on write.
///   Only a key that was never acquired is a no-op, so an implementation that
///   deletes expired entries must keep enough state to tell the two apart.
/// - [`observe`](Self::observe) adds spend and returns the window total;
///   `usd == 0.0` reads the total without adding.  Totals are only as precise
///   as the store says: [`InMemoryRateLimitStore`] keeps whole microdollars, so
///   a positive amount below half a microdollar adds nothing.
/// - Concurrent callers — service clones, or separate replicas for an external
///   store — must observe limits consistently.  An implementation that is not
///   atomic can admit more than the configured cap; the contract checker only
///   runs sequentially, so test atomic admission and rollover separately.
/// - A backend failure is reported as [`RateLimitStoreError`], never as a
///   decision or a spend total.
/// - [`observe_upstream`](Self::observe_upstream) records what a provider said
///   about its own limit for a key.  `acquire` must then reject while the
///   provider reports no capacity left, with the wait until its window resets,
///   and use one unit of that report per admitted request or recorded token.
///   A store that keeps no upstream state leaves the default no-op in place and
///   admits on its own counters alone.
///
/// # Executor
///
/// The layers drive store futures on the task that called the service, and hand
/// post-response writes to that task's Tokio runtime so a cancelled caller
/// cannot drop them.  A store whose futures need a Tokio reactor must be used
/// from within a Tokio runtime; outside one, a write that suspends is finished
/// only while the caller's own executor keeps polling it.
#[cfg_attr(alef, alef(skip))]
pub trait RateLimitStore: Send + Sync + 'static {
    /// Check `key`'s window against `limits` and count one request when it is
    /// admitted.
    #[cfg_attr(alef, alef(skip))]
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>>;

    /// Add `tokens` to `key`'s `window`.
    ///
    /// A key that was never acquired with `window` is a no-op.  Tokens that
    /// arrive after the window elapsed count in the window that starts now;
    /// see the contract above.
    #[cfg_attr(alef, alef(skip))]
    fn record<'a>(
        &'a self,
        key: &'a str,
        tokens: u64,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>>;

    /// Add `usd` to `key`'s `window` and return the accumulated spend.
    ///
    /// Passing `0.0` reads the current total without recording.  The store
    /// decides the precision of the total: [`InMemoryRateLimitStore`] keeps
    /// whole microdollars, so a positive amount below half a microdollar adds
    /// nothing.
    #[cfg_attr(alef, alef(skip))]
    fn observe<'a>(
        &'a self,
        key: &'a str,
        usd: f64,
        window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>>;

    /// Record what the provider reported about its own limit for `key`.
    ///
    /// `window` is the layer's window, used when a report says nothing about
    /// when the provider's window resets.  A store that honours the report
    /// rejects later acquires while the provider has no capacity left.
    ///
    /// The default ignores the report: a store added before upstream limits
    /// existed keeps admitting on its own counters.  [`InMemoryRateLimitStore`]
    /// implements it.
    #[cfg_attr(alef, alef(skip))]
    fn observe_upstream<'a>(
        &'a self,
        _key: &'a str,
        _quota: ProviderQuota,
        _window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Interval counters for one key's fixed window.
///
/// `window_start` uses [`tokio::time::Instant`], which honours
/// `#[tokio::test(start_paused = true)]`, so window expiry is tested by
/// advancing the clock instead of sleeping.
#[derive(Debug)]
struct ModelRateState {
    request_count: u64,
    token_count: u64,
    window_start: Instant,
}

impl ModelRateState {
    fn new() -> Self {
        Self {
            request_count: 0,
            token_count: 0,
            window_start: Instant::now(),
        }
    }

    /// Reset counters if the current window has elapsed.
    fn maybe_reset(&mut self, window: Duration) {
        if self.window_start.elapsed() >= window {
            self.request_count = 0;
            self.token_count = 0;
            self.window_start = Instant::now();
        }
    }
}

/// In-process [`RateLimitStore`], the default for [`ModelRateLimitLayer`] and
/// [`CostRateLimitLayer`].
///
/// Request and token windows use the monotonic clock; spend windows use
/// wall-clock nanoseconds so a long-running process observes the same
/// boundaries as a reader of [`SystemTime`].  Every window is keyed by
/// `(key, window)`, so one key limited over two windows keeps two independent
/// counters — including two windows that differ by less than a second.  Spend
/// is kept in whole microdollars (`USD × 1_000_000`, rounded), so a positive
/// amount below half a microdollar adds nothing.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Default)]
pub struct InMemoryRateLimitStore {
    models: DashMap<(String, Duration), ModelRateState>,
    spend: DashMap<(String, Duration), CostWindow>,
    upstream: DashMap<String, UpstreamWindow>,
}

impl InMemoryRateLimitStore {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg_attr(alef, alef(skip))]
impl RateLimitStore for InMemoryRateLimitStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        Box::pin(async move {
            let now = Instant::now();
            // ~keep Hold the provider report across the local check so a remaining
            // ~keep count of one cannot admit two concurrent callers.
            let mut upstream = self.upstream.get_mut(key);
            if let Some(report) = upstream.as_mut() {
                report.refresh(now);
                if let Some((exceeded, retry_after)) = report.rejection(now) {
                    return Ok(RateLimitDecision::Reject { exceeded, retry_after });
                }
            }

            // ~keep The entry guard makes reset-check-increment atomic, so
            // ~keep concurrent callers cannot both slip under the cap.
            let mut entry = self
                .models
                .entry((key.to_owned(), window))
                .or_insert_with(ModelRateState::new);
            entry.maybe_reset(window);

            if let Some(limit) = limits.requests
                && entry.request_count >= u64::from(limit)
            {
                return Ok(RateLimitDecision::Reject {
                    exceeded: RateLimitExceeded::Requests { limit },
                    retry_after: window,
                });
            }

            if let Some(limit) = limits.tokens
                && entry.token_count >= limit
            {
                return Ok(RateLimitDecision::Reject {
                    exceeded: RateLimitExceeded::Tokens { limit },
                    retry_after: window,
                });
            }

            if let Some(report) = upstream.as_mut() {
                report.consume_request(window, now);
            }
            entry.request_count += 1;
            Ok(RateLimitDecision::Admit)
        })
    }

    fn record<'a>(
        &'a self,
        key: &'a str,
        tokens: u64,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async move {
            if let Some(mut entry) = self.models.get_mut(&(key.to_owned(), window)) {
                entry.maybe_reset(window);
                entry.token_count += tokens;
            }
            if let Some(mut report) = self.upstream.get_mut(key) {
                report.consume_tokens(tokens, window, Instant::now());
            }
            Ok(())
        })
    }

    fn observe_upstream<'a>(
        &'a self,
        key: &'a str,
        quota: ProviderQuota,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async move {
            if quota.is_empty() {
                return Ok(());
            }
            self.upstream
                .entry(key.to_owned())
                .or_default()
                .apply(quota, window, Instant::now());
            Ok(())
        })
    }

    fn observe<'a>(
        &'a self,
        key: &'a str,
        usd: f64,
        window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
        Box::pin(async move {
            let now = now_nanos();
            let entry = self
                .spend
                .entry((key.to_owned(), window))
                .or_insert_with(|| CostWindow::new(window));
            let mut spend = entry.spend_usd(now);
            if usd > 0.0 {
                entry.add(usd, now);
                spend = entry.spend_usd(now);
            }
            Ok(spend)
        })
    }
}

/// Nanoseconds since the Unix epoch.
///
/// Wall clock rather than monotonic so every replica of a shared store agrees on
/// the boundaries; nanosecond resolution keeps a sub-second window from
/// expiring during its own write.
fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Tower [`Layer`] that enforces per-model rate limits.
#[cfg_attr(alef, alef(skip))]
pub struct ModelRateLimitLayer {
    config: RateLimitConfig,
    store: Arc<dyn RateLimitStore>,
    charge_cache_hits: bool,
}

impl ModelRateLimitLayer {
    /// Create a new rate-limit layer with the given configuration, backed by a
    /// fresh [`InMemoryRateLimitStore`].
    #[must_use]
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            config,
            store: Arc::new(InMemoryRateLimitStore::new()),
            charge_cache_hits: false,
        }
    }

    /// Back this layer with `store` instead of its own in-memory counters.
    ///
    /// Pass the same `Arc` to several layers — or to a store an external
    /// service backs — so they enforce one limit instead of one limit each.
    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn RateLimitStore>) -> Self {
        self.store = store;
        self
    }

    /// Count a cache hit's stored tokens against the model's token window.
    /// Defaults to `false`: a hit consumes no provider tokens, so it records
    /// none. Set to `true` to restore the pre-cache-aware accounting.
    #[must_use]
    pub fn with_charge_cache_hits(mut self, charge: bool) -> Self {
        self.charge_cache_hits = charge;
        self
    }
}

impl<S> Layer<S> for ModelRateLimitLayer {
    type Service = ModelRateLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ModelRateLimitService {
            inner,
            config: self.config.clone(),
            store: Arc::clone(&self.store),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

/// Tower service produced by [`ModelRateLimitLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct ModelRateLimitService<S> {
    inner: S,
    config: RateLimitConfig,
    store: Arc<dyn RateLimitStore>,
    charge_cache_hits: bool,
}

impl<S: Clone> Clone for ModelRateLimitService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            config: self.config.clone(),
            store: Arc::clone(&self.store),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

impl<S> Service<LlmRequest> for ModelRateLimitService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, LiterResult<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<LiterResult<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().unwrap_or("unknown").to_owned();
        let config = self.config.clone();
        let store = Arc::clone(&self.store);
        let charge_cache_hits = self.charge_cache_hits;
        // ~keep Post-response writes run on the runtime that called the service:
        // ~keep a stream is polled, and abandoned, elsewhere.
        let runtime = tokio::runtime::Handle::try_current().ok();

        // ~keep The store check is async, so the polled-ready inner service moves into
        // ~keep the returned future and a standby clone takes its place (Tower contract).
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            let key = format!("model:{model}");
            let limits = RateLimitLimits {
                requests: config.rpm,
                tokens: config.tpm,
            };
            let decision = store.acquire(&key, limits, config.window).await.map_err(store_error)?;
            if let RateLimitDecision::Reject { exceeded, retry_after } = decision {
                return Err(rate_limited_error(&model, config.window, exceeded, retry_after));
            }

            let (resp, served_from_cache) = observe_cache_state(inner.call(req)).await;
            let resp = match resp {
                Ok(resp) => resp,
                Err(error) => {
                    record_error_retry_after(&store, &key, &error, config.window).await;
                    return Err(error);
                }
            };
            // ~keep A hit carries the usage stored with the cache entry, which no provider
            // ~keep call billed; recording it again would drain the token window per hit.
            let cache_hit = served_from_cache && !charge_cache_hits;
            account_response(resp, &store, key, config.window, cache_hit, runtime).await
        })
    }
}

/// Map a store rejection onto the error returned to the caller.
fn rate_limited_error(
    model: &str,
    window: Duration,
    exceeded: RateLimitExceeded,
    retry_after: Duration,
) -> LiterLlmError {
    let message = match exceeded {
        RateLimitExceeded::Requests { limit } => {
            format!(
                "model {model} exceeded {limit} requests per {:.0}s window",
                window.as_secs_f64()
            )
        }
        RateLimitExceeded::Tokens { limit } => {
            format!(
                "model {model} exceeded {limit} tokens per {:.0}s window",
                window.as_secs_f64()
            )
        }
        RateLimitExceeded::Upstream => {
            format!("provider reports no capacity left for model {model}")
        }
    };
    LiterLlmError::RateLimited {
        message,
        retry_after: Some(retry_after),
        upstream: None,
    }
}

/// Configuration for the cost-based rate-limit axis.
///
/// Requests are rejected before dispatch when the accumulated spend in the
/// relevant fixed window has reached the configured threshold.  `None`
/// means that dimension is unlimited.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CostRateLimitConfig {
    /// Maximum cumulative spend in USD per 60-second window.  `None` means
    /// unlimited.
    pub max_usd_per_minute: Option<f64>,
    /// Maximum cumulative spend in USD per 3600-second window.  `None` means
    /// unlimited.
    pub max_usd_per_hour: Option<f64>,
    /// Maximum cumulative spend in USD per 86400-second window.  `None` means
    /// unlimited.
    pub max_usd_per_day: Option<f64>,
}

/// Atomic fixed-window accumulator for a single cost window.
///
/// Spend is stored in microcents (`USD × 1_000_000`) to avoid floating-point
/// atomics.  The window resets lazily when the first access after expiry occurs.
#[derive(Debug)]
struct CostWindow {
    spend_mc: AtomicU64,
    window_start_nanos: AtomicU64,
    window_nanos: u64,
}

impl CostWindow {
    fn new(window: Duration) -> Self {
        Self {
            spend_mc: AtomicU64::new(0),
            window_start_nanos: AtomicU64::new(now_nanos()),
            window_nanos: u64::try_from(window.as_nanos()).unwrap_or(u64::MAX),
        }
    }

    /// Return current spend in USD, resetting if the window has elapsed.
    ///
    /// Uses a `compare_exchange` CAS so that under concurrent calls exactly
    /// one thread wins the rollover, mirroring
    /// [`super::budget::WindowEntry::spend_usd`]. The previous
    /// unconditional `store(0, ..)` let every thread that observed an
    /// elapsed window reset the counter independently — two threads racing
    /// at the boundary could each zero `spend_mc` after the other's
    /// `fetch_add` in [`Self::add`] had already landed, silently dropping
    /// that contribution (a torn read/write, not just a redundant reset).
    fn spend_usd(&self, now_nanos: u64) -> f64 {
        let start = self.window_start_nanos.load(Ordering::Acquire);
        if now_nanos.saturating_sub(start) >= self.window_nanos {
            // ~keep Snapshot before CAS so racing increments after this point are preserved.
            let old_mc = self.spend_mc.load(Ordering::Acquire);

            // ~keep Only the CAS winner performs rollover; losers keep the winner's reset.
            if self
                .window_start_nanos
                .compare_exchange(start, now_nanos, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // ~keep Subtract only the old-window amount so new-window racing increments remain.
                self.spend_mc.fetch_sub(old_mc, Ordering::AcqRel);
            }
        }
        self.spend_mc.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    /// Add `usd` to the window accumulator.
    fn add(&self, usd: f64, now_nanos: u64) {
        let _ = self.spend_usd(now_nanos);
        if usd > 0.0 {
            let mc = (usd * 1_000_000.0).round() as u64;
            self.spend_mc.fetch_add(mc, Ordering::AcqRel);
        }
    }
}

/// Spend windows the cost layer checks, in evaluation order.
const COST_WINDOWS: [(Duration, &str); 3] = [
    (Duration::from_secs(60), "minute"),
    (Duration::from_secs(3600), "hour"),
    (Duration::from_secs(86_400), "day"),
];

/// Store key holding the cost layer's spend windows.
const COST_KEY: &str = "cost";

/// Reject the request when any configured cost window has reached its limit.
///
/// A store failure is an error rather than an admission: the layer cannot tell
/// how much the window holds, so it does not dispatch the call.
async fn check_cost(store: &dyn RateLimitStore, config: &CostRateLimitConfig) -> LiterResult<()> {
    let limits = [
        config.max_usd_per_minute,
        config.max_usd_per_hour,
        config.max_usd_per_day,
    ];

    for ((window, label), limit) in COST_WINDOWS.iter().zip(limits) {
        let Some(limit) = limit else { continue };
        let spend = store.observe(COST_KEY, 0.0, *window).await.map_err(store_error)?;
        if spend >= limit {
            return Err(LiterLlmError::RateLimited {
                message: format!("cost rate limit exceeded: ${spend:.6} >= ${limit:.6} per {label}"),
                retry_after: Some(*window),
                upstream: None,
            });
        }
    }

    Ok(())
}

/// Add `usd` to every cost window.  Windows are always accumulated, whether or
/// not the config currently limits them, so raising a limit at runtime sees
/// the spend that already happened.
///
/// The response already reached the caller, so a failed write has nowhere to be
/// returned; the call stands and the shortfall is reported in the log.
async fn record_spend(store: Arc<dyn RateLimitStore>, usd: f64) {
    for (window, _) in COST_WINDOWS {
        if let Err(error) = store.observe(COST_KEY, usd, window).await {
            tracing::warn!(%error, "rate limit store: cost accounting failed");
        }
    }
}

/// Cost of `usage` for `model`, or `None` when the model has no pricing data.
fn usage_spend(pricing: Option<&dyn PricingSource>, model: &str, usage: &Usage) -> Option<f64> {
    cost::usage_cost_with_source(pricing, model, usage)
}

/// Tower [`Layer`] that enforces cost-based rate limits (USD per time window).
///
/// Rejects requests with [`LiterLlmError::RateLimited`] when any configured
/// window threshold is exceeded.  Cost is accumulated after each successful
/// response; the pre-flight check uses the running window total.
#[cfg_attr(alef, alef(skip))]
pub struct CostRateLimitLayer {
    config: CostRateLimitConfig,
    store: Arc<dyn RateLimitStore>,
    pricing: Option<Arc<dyn PricingSource>>,
    charge_cache_hits: bool,
}

impl CostRateLimitLayer {
    /// Create a new cost-rate-limit layer with the given configuration, backed
    /// by a fresh [`InMemoryRateLimitStore`].
    #[must_use]
    pub fn new(config: CostRateLimitConfig) -> Self {
        Self {
            config,
            store: Arc::new(InMemoryRateLimitStore::new()),
            pricing: None,
            charge_cache_hits: false,
        }
    }

    /// Create a cost-rate-limit layer that prices spend through `pricing`,
    /// falling back to the embedded catalog when it returns `None`.
    #[must_use]
    pub fn with_pricing_source(config: CostRateLimitConfig, pricing: Arc<dyn PricingSource>) -> Self {
        Self {
            config,
            store: Arc::new(InMemoryRateLimitStore::new()),
            pricing: Some(pricing),
            charge_cache_hits: false,
        }
    }

    /// Back this layer with `store` instead of its own in-memory windows.
    ///
    /// Pass the same `Arc` to every layer that must enforce one spend limit.
    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn RateLimitStore>) -> Self {
        self.store = store;
        self
    }

    /// Charge a cache hit's stored cost to the minute/hour/day windows.
    /// Defaults to `false`: a hit costs no provider call, so it records no
    /// spend. Set to `true` to restore the pre-cache-aware accounting.
    #[must_use]
    pub fn with_charge_cache_hits(mut self, charge: bool) -> Self {
        self.charge_cache_hits = charge;
        self
    }
}

impl<S> Layer<S> for CostRateLimitLayer {
    type Service = CostRateLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CostRateLimitService {
            inner,
            config: self.config.clone(),
            store: Arc::clone(&self.store),
            pricing: self.pricing.clone(),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

/// Tower service produced by [`CostRateLimitLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct CostRateLimitService<S> {
    inner: S,
    config: CostRateLimitConfig,
    store: Arc<dyn RateLimitStore>,
    pricing: Option<Arc<dyn PricingSource>>,
    charge_cache_hits: bool,
}

impl<S: Clone> Clone for CostRateLimitService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            config: self.config.clone(),
            store: Arc::clone(&self.store),
            pricing: self.pricing.clone(),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

impl<S> Service<LlmRequest> for CostRateLimitService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, LiterResult<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<LiterResult<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().unwrap_or("unknown").to_owned();
        let config = self.config.clone();
        let store = Arc::clone(&self.store);
        let pricing = self.pricing.clone();
        let charge_cache_hits = self.charge_cache_hits;
        // ~keep Post-response writes run on the runtime that called the service:
        // ~keep a stream is polled, and abandoned, elsewhere.
        let runtime = tokio::runtime::Handle::try_current().ok();

        // ~keep The store check is async, so the polled-ready inner service moves into
        // ~keep the returned future and a standby clone takes its place (Tower contract).
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            check_cost(store.as_ref(), &config).await?;

            let (resp, served_from_cache) = observe_cache_state(inner.call(req)).await;
            let resp = resp?;
            // ~keep A hit carries the usage stored with the cache entry, which no provider
            // ~keep call billed; recording it again would drain the cost windows per hit.
            let cache_hit = served_from_cache && !charge_cache_hits;

            match resp {
                // ~keep LlmResponse::usage() always returns None for ChatStream; record once the stream
                // ~keep completes instead of silently skipping every streamed request's cost.
                LlmResponse::ChatStream(stream) => {
                    let slot = write_slot();
                    let callback_slot = Arc::clone(&slot);
                    let store = Arc::clone(&store);
                    let pricing = pricing.clone();
                    let model = model.clone();
                    let stream_runtime = runtime.clone();
                    let observed = observe_stream_usage(stream, move |usage| {
                        let Some(usage) = usage else { return };
                        let Some(usd) = usage_spend(pricing.as_deref(), &model, &usage) else {
                            return;
                        };
                        // ~keep The callback is synchronous and also runs while an
                        // ~keep abandoned stream drains, so the write starts here and the
                        // ~keep stream wrapper settles it once the stream ends.
                        let spend = Box::pin(record_spend(Arc::clone(&store), usd));
                        dispatch(&callback_slot, spend, stream_runtime.as_ref());
                    });
                    Ok(LlmResponse::ChatStream(Box::pin(SettlingStream::new(observed, slot))))
                }
                other => {
                    if !cache_hit
                        && let Some(usage) = other.usage()
                        && let Some(usd) = usage_spend(pricing.as_deref(), &model, usage)
                    {
                        let spend = Box::pin(record_spend(Arc::clone(&store), usd));
                        commit_write(spend, runtime.as_ref()).await;
                    }
                    Ok(other)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests;
