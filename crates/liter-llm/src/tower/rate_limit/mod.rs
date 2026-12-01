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
//! rather than request or token counts.  It consults a sliding-window spend
//! accumulator and rejects requests when the projected spend would exceed the
//! configured `max_usd_per_minute`, `max_usd_per_hour`, or `max_usd_per_day`
//! threshold.  Because exact call cost is only known after the response, the
//! layer uses `cost_estimate_usd` as a conservative pre-flight guard.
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

use super::cache::observe_cache_state;
use super::cost::observe_stream_usage;
use super::types::{LlmRequest, LlmResponse};
use crate::client::BoxFuture;
use crate::cost;
use crate::cost::PricingSource;
use crate::error::{LiterLlmError, Result};
use crate::types::Usage;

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
/// [`assert_rate_limit_store_contract`] asserts these rules; run it against
/// every implementation.
///
/// - [`acquire`](Self::acquire) atomically rolls over an elapsed window,
///   checks `limits.requests` and then `limits.tokens`, and counts the request
///   only when it returns [`RateLimitDecision::Admit`].  A rejected acquire
///   must not consume capacity.
/// - [`record`](Self::record) adds tokens to an existing window and must not
///   create one: tokens arrive after a response, and a response cannot exist
///   without a preceding acquire.  It is a no-op when `key` has no window.
/// - [`observe`](Self::observe) adds spend and returns the window total;
///   `usd == 0.0` reads the total without adding.
/// - Concurrent callers — service clones, or separate replicas for an external
///   store — must observe limits consistently.  An implementation that is not
///   atomic can admit more than the configured cap.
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
    ) -> BoxFuture<'a, RateLimitDecision>;

    /// Add `tokens` to `key`'s window.
    #[cfg_attr(alef, alef(skip))]
    fn record<'a>(&'a self, key: &'a str, tokens: u64, window: Duration) -> BoxFuture<'a, ()>;

    /// Add `usd` to `key`'s `window` and return the accumulated spend.
    ///
    /// Passing `0.0` reads the current total without recording.
    #[cfg_attr(alef, alef(skip))]
    fn observe<'a>(&'a self, key: &'a str, usd: f64, window: Duration) -> BoxFuture<'a, f64>;
}

/// Run the conformance checks every [`RateLimitStore`] implementation must
/// satisfy.
///
/// Pass a fresh, empty store; the checks use dedicated keys, so running them
/// against a store already in use is safe but unnecessary.
///
/// # Panics
///
/// Panics with the violated rule when `store` does not conform.  Suitable for
/// a test that pins a custom store's behavior.
#[cfg_attr(alef, alef(skip))]
pub async fn assert_rate_limit_store_contract(store: Arc<dyn RateLimitStore>) {
    let window = Duration::from_secs(3600);
    let requests = RateLimitLimits {
        requests: Some(2),
        tokens: None,
    };

    for attempt in 1..=2 {
        let decision = store.acquire("contract/requests", requests, window).await;
        assert_eq!(
            decision,
            RateLimitDecision::Admit,
            "acquire #{attempt} under a 2-request cap must be admitted"
        );
    }
    let rejected = store.acquire("contract/requests", requests, window).await;
    assert_rejected(
        rejected,
        RateLimitExceeded::Requests { limit: 2 },
        window,
        "a third acquire against a 2-request window must reject with the request cap",
    );

    assert_eq!(
        store.acquire("contract/other-key", requests, window).await,
        RateLimitDecision::Admit,
        "keys must not share a window"
    );

    assert_window_scoped_counter(store.as_ref(), "contract/requests", requests).await;

    let tokens = RateLimitLimits {
        requests: None,
        tokens: Some(10),
    };
    assert_eq!(
        store.acquire("contract/tokens", tokens, window).await,
        RateLimitDecision::Admit,
        "the first acquire against a token cap must be admitted"
    );
    store.record("contract/tokens", 10, window).await;
    assert_rejected(
        store.acquire("contract/tokens", tokens, window).await,
        RateLimitExceeded::Tokens { limit: 10 },
        window,
        "record must add tokens that count against the token cap",
    );

    let orphans = RateLimitLimits {
        requests: None,
        tokens: Some(5),
    };
    store.record("contract/orphan", 1_000, window).await;
    assert_eq!(
        store.acquire("contract/orphan", orphans, window).await,
        RateLimitDecision::Admit,
        "record must not create a window: it is a no-op for an unknown key"
    );

    assert!(
        (store.observe("contract/spend", 0.5, window).await - 0.5).abs() < 1e-12,
        "observe must return the accumulated spend"
    );
    assert!(
        (store.observe("contract/spend", 0.25, window).await - 0.75).abs() < 1e-12,
        "observe must add to the accumulated spend"
    );
    assert!(
        (store.observe("contract/spend", 0.0, window).await - 0.75).abs() < 1e-12,
        "observe with zero usd must read without adding"
    );
    assert!(
        store.observe("contract/spend", 0.0, Duration::from_secs(60)).await < 1e-12,
        "spend windows of different lengths must not share a counter"
    );
}

/// Assert that `decision` rejects for `exceeded` with a retry delay inside
/// `window`.
///
/// The delay is a wait, not a property of the window: a store may report the
/// full window or only what is left of it, so only its bounds are checked.
fn assert_rejected(decision: RateLimitDecision, exceeded: RateLimitExceeded, window: Duration, context: &str) {
    let RateLimitDecision::Reject {
        exceeded: actual,
        retry_after,
    } = decision
    else {
        panic!("{context}: expected a rejection, got {decision:?}");
    };
    assert_eq!(
        actual, exceeded,
        "{context}: the rejection must name the cap that was reached"
    );
    assert!(
        !retry_after.is_zero() && retry_after <= window,
        "{context}: retry_after {retry_after:?} must be a positive wait within the {window:?} window"
    );
}

/// Assert that `key`'s counters are per window: `key`'s `window` is already
/// exhausted, and the same key over another window must still be admitted.
async fn assert_window_scoped_counter(store: &dyn RateLimitStore, key: &str, limits: RateLimitLimits) {
    assert_eq!(
        store.acquire(key, limits, Duration::from_secs(60)).await,
        RateLimitDecision::Admit,
        "one key used with two windows must be two independent counters"
    );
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

/// In-process [`RateLimitStore`], the default for every rate-limit layer.
///
/// Request and token windows use the monotonic clock; spend windows use
/// wall-clock seconds so a long-running process observes the same boundaries
/// as a reader of [`SystemTime`].  Every window is keyed by `(key, window)`, so
/// one key limited over two windows keeps two independent counters.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Default)]
pub struct InMemoryRateLimitStore {
    models: DashMap<(String, Duration), ModelRateState>,
    spend: DashMap<(String, u64), CostWindow>,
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
    ) -> BoxFuture<'a, RateLimitDecision> {
        Box::pin(async move {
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
                return RateLimitDecision::Reject {
                    exceeded: RateLimitExceeded::Requests { limit },
                    retry_after: window,
                };
            }

            if let Some(limit) = limits.tokens
                && entry.token_count >= limit
            {
                return RateLimitDecision::Reject {
                    exceeded: RateLimitExceeded::Tokens { limit },
                    retry_after: window,
                };
            }

            entry.request_count += 1;
            RateLimitDecision::Admit
        })
    }

    fn record<'a>(&'a self, key: &'a str, tokens: u64, window: Duration) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(mut entry) = self.models.get_mut(&(key.to_owned(), window)) {
                entry.maybe_reset(window);
                entry.token_count += tokens;
            }
        })
    }

    fn observe<'a>(&'a self, key: &'a str, usd: f64, window: Duration) -> BoxFuture<'a, f64> {
        Box::pin(async move {
            let now = now_secs();
            let entry = self
                .spend
                .entry((key.to_owned(), window.as_secs()))
                .or_insert_with(|| CostWindow::new(window));
            let mut spend = entry.spend_usd(now);
            if usd > 0.0 {
                entry.add(usd, now);
                spend = entry.spend_usd(now);
            }
            spend
        })
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().unwrap_or("unknown").to_owned();
        let config = self.config.clone();
        let store = Arc::clone(&self.store);
        let charge_cache_hits = self.charge_cache_hits;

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
            if let RateLimitDecision::Reject { exceeded, retry_after } =
                store.acquire(&key, limits, config.window).await
            {
                return Err(rate_limited_error(&model, config.window, exceeded, retry_after));
            }

            let (resp, served_from_cache) = observe_cache_state(inner.call(req)).await;
            let resp = resp?;
            // ~keep A hit carries the usage stored with the cache entry, which no provider
            // ~keep call billed; recording it again would drain the token window per hit.
            let cache_hit = served_from_cache && !charge_cache_hits;

            match resp {
                // ~keep LlmResponse::usage() always returns None for ChatStream; record once the stream
                // ~keep completes instead of silently skipping every streamed request's token count.
                LlmResponse::ChatStream(stream) => {
                    let store = Arc::clone(&store);
                    let key = key.clone();
                    let window = config.window;
                    let wrapped = observe_stream_usage(stream, move |usage| {
                        let Some(usage) = usage else { return };
                        let tokens = usage.prompt_tokens + usage.completion_tokens;
                        // ~keep record is async but this callback runs synchronously inside poll_next.
                        let store = Arc::clone(&store);
                        let key = key.clone();
                        complete_or_spawn(Box::pin(async move {
                            store.record(&key, tokens, window).await;
                        }));
                    });
                    Ok(LlmResponse::ChatStream(wrapped))
                }
                other => {
                    if !cache_hit && let Some(usage) = other.usage() {
                        let tokens = usage.prompt_tokens + usage.completion_tokens;
                        store.record(&key, tokens, config.window).await;
                    }
                    Ok(other)
                }
            }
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
    };
    LiterLlmError::RateLimited {
        message,
        retry_after: Some(retry_after),
    }
}

/// Complete `fut` if it is ready, otherwise run it on the current runtime.
///
/// Post-response accounting runs where the caller may drop the future — the
/// stream consumer's synchronous callback, and the tail of the response future
/// itself — so a pending store write must finish on its own. The default
/// [`InMemoryRateLimitStore`] resolves its futures immediately, so polling once
/// keeps the old exact accounting: the record is visible to the very next
/// request. A pending future, which only an external store produces, is spawned
/// so it neither blocks the caller nor dies with it.
fn complete_or_spawn(mut fut: BoxFuture<'static, ()>) {
    let waker = futures_util::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    if fut.as_mut().poll(&mut cx).is_ready() {
        return;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(fut);
        }
        Err(_) => {
            tracing::warn!("rate limit store: no Tokio runtime available to record streamed usage; it was not counted")
        }
    }
}

/// Configuration for the cost-based rate-limit axis.
///
/// Requests are rejected before dispatch when the accumulated spend in the
/// relevant sliding window already exceeds the configured threshold.  `None`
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

/// Atomic sliding-window accumulator for a single cost window.
///
/// Spend is stored in microcents (`USD × 1_000_000`) to avoid floating-point
/// atomics.  The window resets lazily when the first access after expiry occurs.
#[derive(Debug)]
struct CostWindow {
    spend_mc: AtomicU64,
    window_start_secs: AtomicU64,
    window_secs: u64,
}

impl CostWindow {
    fn new(window: Duration) -> Self {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            spend_mc: AtomicU64::new(0),
            window_start_secs: AtomicU64::new(now),
            window_secs: window.as_secs(),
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
    fn spend_usd(&self, now_secs: u64) -> f64 {
        let start = self.window_start_secs.load(Ordering::Acquire);
        if now_secs.saturating_sub(start) >= self.window_secs {
            // ~keep Snapshot before CAS so racing increments after this point are preserved.
            let old_mc = self.spend_mc.load(Ordering::Acquire);

            // ~keep Only the CAS winner performs rollover; losers keep the winner's reset.
            if self
                .window_start_secs
                .compare_exchange(start, now_secs, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // ~keep Subtract only the old-window amount so new-window racing increments remain.
                self.spend_mc.fetch_sub(old_mc, Ordering::AcqRel);
            }
        }
        self.spend_mc.load(Ordering::Acquire) as f64 / 1_000_000.0
    }

    /// Add `usd` to the window accumulator.
    fn add(&self, usd: f64, now_secs: u64) {
        let _ = self.spend_usd(now_secs);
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
async fn check_cost(store: &dyn RateLimitStore, config: &CostRateLimitConfig) -> Option<LiterLlmError> {
    let limits = [
        config.max_usd_per_minute,
        config.max_usd_per_hour,
        config.max_usd_per_day,
    ];

    for ((window, label), limit) in COST_WINDOWS.iter().zip(limits) {
        let Some(limit) = limit else { continue };
        let spend = store.observe(COST_KEY, 0.0, *window).await;
        if spend >= limit {
            return Some(LiterLlmError::RateLimited {
                message: format!("cost rate limit exceeded: ${spend:.6} >= ${limit:.6} per {label}"),
                retry_after: Some(*window),
            });
        }
    }

    None
}

/// Add `usd` to every cost window.  Windows are always accumulated, whether or
/// not the config currently limits them, so raising a limit at runtime sees
/// the spend that already happened.
async fn record_spend(store: Arc<dyn RateLimitStore>, usd: f64) {
    for (window, _) in COST_WINDOWS {
        store.observe(COST_KEY, usd, window).await;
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
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().unwrap_or("unknown").to_owned();
        let config = self.config.clone();
        let store = Arc::clone(&self.store);
        let pricing = self.pricing.clone();
        let charge_cache_hits = self.charge_cache_hits;

        // ~keep The store check is async, so the polled-ready inner service moves into
        // ~keep the returned future and a standby clone takes its place (Tower contract).
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            if let Some(err) = check_cost(store.as_ref(), &config).await {
                return Err(err);
            }

            let (resp, served_from_cache) = observe_cache_state(inner.call(req)).await;
            let resp = resp?;
            // ~keep A hit carries the usage stored with the cache entry, which no provider
            // ~keep call billed; recording it again would drain the cost windows per hit.
            let cache_hit = served_from_cache && !charge_cache_hits;

            match resp {
                // ~keep LlmResponse::usage() always returns None for ChatStream; record once the stream
                // ~keep completes instead of silently skipping every streamed request's cost.
                LlmResponse::ChatStream(stream) => {
                    let store = Arc::clone(&store);
                    let pricing = pricing.clone();
                    let model = model.clone();
                    let wrapped = observe_stream_usage(stream, move |usage| {
                        let Some(usage) = usage else { return };
                        let Some(usd) = usage_spend(pricing.as_deref(), &model, &usage) else {
                            return;
                        };
                        // ~keep record_spend is async but this callback runs synchronously inside poll_next.
                        complete_or_spawn(Box::pin(record_spend(Arc::clone(&store), usd)));
                    });
                    Ok(LlmResponse::ChatStream(wrapped))
                }
                other => {
                    if !cache_hit
                        && let Some(usage) = other.usage()
                        && let Some(usd) = usage_spend(pricing.as_deref(), &model, usage)
                    {
                        // ~keep A store whose observe suspends would otherwise lose the
                        // ~keep hour and day windows when the caller drops this future
                        // ~keep after the minute window landed; complete_or_spawn finishes
                        // ~keep the whole update regardless of the caller.
                        complete_or_spawn(Box::pin(record_spend(Arc::clone(&store), usd)));
                    }
                    Ok(other)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests;
