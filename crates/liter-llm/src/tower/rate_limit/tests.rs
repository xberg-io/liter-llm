use super::*;
use crate::tower::tests_common::{
    CACHE_PRICED_MODEL, CACHE_PRICED_USAGE_COST, InternalModelPricingSource, MockClient, cache_priced_usage, chat_req,
};

use crate::tower::service::LlmService;
use crate::tower::types::LlmRequest;

/// Test double proving the layers route through the trait object: delegates
/// to an in-memory store while counting every call it receives.
#[derive(Debug, Default)]
struct CountingStore {
    inner: InMemoryRateLimitStore,
    acquires: AtomicU64,
    records: AtomicU64,
}

impl RateLimitStore for CountingStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, RateLimitDecision> {
        self.acquires.fetch_add(1, Ordering::Relaxed);
        self.inner.acquire(key, limits, window)
    }

    fn record<'a>(&'a self, key: &'a str, tokens: u64, window: Duration) -> BoxFuture<'a, ()> {
        self.records.fetch_add(1, Ordering::Relaxed);
        self.inner.record(key, tokens, window)
    }

    fn observe<'a>(&'a self, key: &'a str, usd: f64, window: Duration) -> BoxFuture<'a, f64> {
        self.inner.observe(key, usd, window)
    }
}

/// Test double that rejects every acquire, so a test can tell the layer's
/// own config apart from the store's decision.
struct RejectAllStore;

impl RateLimitStore for RejectAllStore {
    fn acquire<'a>(
        &'a self,
        _key: &'a str,
        _limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, RateLimitDecision> {
        Box::pin(async move {
            RateLimitDecision::Reject {
                exceeded: RateLimitExceeded::Requests { limit: 0 },
                retry_after: window,
            }
        })
    }

    fn record<'a>(&'a self, _key: &'a str, _tokens: u64, _window: Duration) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn observe<'a>(&'a self, _key: &'a str, _usd: f64, _window: Duration) -> BoxFuture<'a, f64> {
        Box::pin(async { 0.0 })
    }
}

/// Test double reporting a fixed spend for every window.
struct FixedSpendStore(f64);

impl RateLimitStore for FixedSpendStore {
    fn acquire<'a>(
        &'a self,
        _key: &'a str,
        _limits: RateLimitLimits,
        _window: Duration,
    ) -> BoxFuture<'a, RateLimitDecision> {
        Box::pin(async { RateLimitDecision::Admit })
    }

    fn record<'a>(&'a self, _key: &'a str, _tokens: u64, _window: Duration) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn observe<'a>(&'a self, _key: &'a str, _usd: f64, _window: Duration) -> BoxFuture<'a, f64> {
        let spend = self.0;
        Box::pin(async move { spend })
    }
}

#[tokio::test]
async fn in_memory_store_satisfies_the_store_contract() {
    assert_rate_limit_store_contract(Arc::new(InMemoryRateLimitStore::new())).await;
}

/// Delegates to an in-memory store but reports what is left of the window,
/// as a store that subtracts the elapsed time from a rejection may.
#[derive(Debug, Default)]
struct RemainingWindowStore(InMemoryRateLimitStore);

impl RateLimitStore for RemainingWindowStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, RateLimitDecision> {
        Box::pin(async move {
            match self.0.acquire(key, limits, window).await {
                RateLimitDecision::Reject { exceeded, retry_after } => RateLimitDecision::Reject {
                    exceeded,
                    retry_after: retry_after.saturating_sub(Duration::from_secs(1)),
                },
                admit => admit,
            }
        })
    }

    fn record<'a>(&'a self, key: &'a str, tokens: u64, window: Duration) -> BoxFuture<'a, ()> {
        self.0.record(key, tokens, window)
    }

    fn observe<'a>(&'a self, key: &'a str, usd: f64, window: Duration) -> BoxFuture<'a, f64> {
        self.0.observe(key, usd, window)
    }
}

/// A conforming store may return only the remaining window as `retry_after`;
/// the contract checker must not require the full original duration.
#[tokio::test]
async fn contract_checker_accepts_a_remaining_window_retry_delay() {
    assert_rate_limit_store_contract(Arc::new(RemainingWindowStore::default())).await;
}

/// Two layers — what two replicas of a service would be — given one store
/// enforce one shared limit, and both go through the store for every
/// acquire and token record.
#[tokio::test]
async fn layers_sharing_a_store_share_one_limit() {
    let counting = Arc::new(CountingStore::default());
    let shared: Arc<dyn RateLimitStore> = counting.clone();
    let config = RateLimitConfig {
        rpm: Some(2),
        tpm: None,
        window: Duration::from_secs(60),
    };

    let mut first = ModelRateLimitLayer::new(config.clone())
        .with_store(Arc::clone(&shared))
        .layer(LlmService::new(MockClient::ok()));
    let mut second = ModelRateLimitLayer::new(config)
        .with_store(Arc::clone(&shared))
        .layer(LlmService::new(MockClient::ok()));

    for _ in 0..2 {
        first
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("requests under the shared limit should succeed");
    }

    let err = second
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the second layer must see the first layer's two requests");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited from the shared store, got {err:?}"
    );
    assert_eq!(
        counting.acquires.load(Ordering::Relaxed),
        3,
        "every decision must come from the store"
    );
    assert_eq!(
        counting.records.load(Ordering::Relaxed),
        2,
        "each admitted response must record its tokens through the store"
    );
}

/// The store decides, not the layer's config: an unlimited config still
/// rejects when the store does.
#[tokio::test]
async fn model_layer_reports_the_stores_rejection() {
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::new(RejectAllStore));
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("a rejecting store must reject even with no configured limit");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );
}

/// Window expiry follows the store's clock: advancing Tokio's paused clock
/// past the window admits again without sleeping.
#[tokio::test(start_paused = true)]
async fn model_window_resets_after_the_window_elapses() {
    let config = RateLimitConfig {
        rpm: Some(1),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the first request is under the limit");
    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("rpm=1 should already be exhausted");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );

    tokio::time::advance(Duration::from_secs(61)).await;

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the elapsed window must reset the counter");
}

/// Two layers over one store and one model but different windows must keep
/// independent counters: the store's unit is `(key, window)`, so an exhausted
/// minute window does not reject the hour layer's first request.
#[tokio::test]
async fn shared_store_keys_model_counters_by_window() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let per_minute = RateLimitConfig {
        rpm: Some(1),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let per_hour = RateLimitConfig {
        rpm: Some(1),
        tpm: None,
        window: Duration::from_secs(3600),
    };

    let mut minute_svc = ModelRateLimitLayer::new(per_minute)
        .with_store(Arc::clone(&store))
        .layer(LlmService::new(MockClient::ok()));
    let mut hour_svc = ModelRateLimitLayer::new(per_hour)
        .with_store(Arc::clone(&store))
        .layer(LlmService::new(MockClient::ok()));

    minute_svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the minute window admits its first request");
    hour_svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the hour window keeps its own counter, so its first request is admitted");
    hour_svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the hour window's own one-request cap is now reached");
}

/// The cost layer reads its windows from the configured store.
#[tokio::test]
async fn cost_layer_checks_the_configured_store() {
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(0.25),
        ..Default::default()
    };
    let layer = CostRateLimitLayer::new(config).with_store(Arc::new(FixedSpendStore(0.5)));
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the store's spend is over the configured minute limit");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );
}

#[tokio::test]
async fn allows_requests_under_rpm_limit() {
    let config = RateLimitConfig {
        rpm: Some(5),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    for _ in 0..5 {
        let resp = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
        assert!(resp.is_ok(), "requests under limit should succeed");
    }
}

#[tokio::test]
async fn rejects_requests_over_rpm_limit() {
    let config = RateLimitConfig {
        rpm: Some(2),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");
    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should be rate limited");
    assert!(matches!(err, LiterLlmError::RateLimited { .. }));
}

#[tokio::test]
async fn independent_models_have_separate_limits() {
    let config = RateLimitConfig {
        rpm: Some(1),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");
    svc.call(LlmRequest::Chat(chat_req("gpt-3.5-turbo")))
        .await
        .expect("service call should not fail");
}

#[tokio::test]
async fn tpm_limit_rejects_after_threshold() {
    let config = RateLimitConfig {
        rpm: None,
        tpm: Some(10),
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should be rate limited by TPM");
    assert!(matches!(err, LiterLlmError::RateLimited { .. }));
}

#[tokio::test]
async fn unlimited_config_allows_all_requests() {
    let config = RateLimitConfig::default();
    let layer = ModelRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    for _ in 0..100 {
        assert!(svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await.is_ok());
    }
}

/// When the accumulated cost in the minute window already exceeds the
/// configured `max_usd_per_minute`, the layer must reject the next request
/// without forwarding it to the inner service.
#[tokio::test]
async fn cost_rate_limit_rejects_when_projected_exceeds_max() {
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(0.01),
        max_usd_per_hour: None,
        max_usd_per_day: None,
    };
    let layer = CostRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    let config2 = CostRateLimitConfig {
        max_usd_per_minute: Some(0.000001),
        max_usd_per_hour: None,
        max_usd_per_day: None,
    };
    let layer2 = CostRateLimitLayer::new(config2);
    let inner2 = LlmService::new(MockClient::ok());
    let mut svc2 = layer2.layer(inner2);

    svc2.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("first call should succeed");

    let err = svc2
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should be rate limited by cost");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("request under cost limit should succeed");
}

/// The cost window prices spend through the client's source: a $0.02
/// response for a catalog-unknown model exhausts a $0.015/minute limit,
/// where the catalog-only layer would record nothing and never limit.
#[tokio::test]
async fn cost_rate_limit_uses_the_clients_pricing_source() {
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(0.015),
        max_usd_per_hour: None,
        max_usd_per_day: None,
    };
    let layer = CostRateLimitLayer::with_pricing_source(config, Arc::new(InternalModelPricingSource));
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    svc.call(LlmRequest::Chat(chat_req("internal-model")))
        .await
        .expect("first call should succeed and record the source-priced spend");

    let err = svc
        .call(LlmRequest::Chat(chat_req("internal-model")))
        .await
        .expect_err("the recorded spend should trip the configured limit");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );
}

/// An unlimited cost config allows arbitrarily many requests.
#[tokio::test]
async fn cost_rate_limit_unlimited_config_allows_all_requests() {
    let config = CostRateLimitConfig::default();
    let layer = CostRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::ok());
    let mut svc = layer.layer(inner);

    for _ in 0..20 {
        assert!(svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await.is_ok());
    }
}

/// Errors from the inner service are propagated without updating the cost window.
#[tokio::test]
async fn cost_rate_limit_propagates_inner_errors() {
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(100.0),
        max_usd_per_hour: None,
        max_usd_per_day: None,
    };
    let layer = CostRateLimitLayer::new(config);
    let inner = LlmService::new(MockClient::failing_timeout());
    let mut svc = layer.layer(inner);

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("inner error should propagate");
    assert!(matches!(err, LiterLlmError::Timeout));
}

/// Regression for the `CostWindow` rollover race: 200 parallel `add($0.10)`
/// calls at a rollover boundary must total exactly $20.00. Before the CAS
/// fix, `spend_usd` reset the counter unconditionally
/// (`self.spend_mc.store(0, ..)`) whenever it observed an elapsed window,
/// so two threads racing at the boundary could each zero the counter
/// independently, silently dropping any `fetch_add` from [`CostWindow::add`]
/// that landed between the two resets.
#[test]
fn cost_window_rollover_under_concurrent_threads_does_not_undercount() {
    use std::sync::Barrier;
    use std::thread;

    let window = Arc::new(CostWindow::new(Duration::from_secs(1)));
    let future_now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 2;

    const WRITERS: usize = 200;
    let barrier = Arc::new(Barrier::new(WRITERS));
    let mut handles = Vec::with_capacity(WRITERS);
    for _ in 0..WRITERS {
        let w = Arc::clone(&window);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            w.add(0.10, future_now);
        }));
    }
    for h in handles {
        h.join().expect("writer must not panic");
    }

    let total = window.spend_mc.load(Ordering::Relaxed) as f64 / 1_000_000.0;
    assert!(
        (total - 20.0_f64).abs() < 1e-4,
        "expected $20.00 total after 200 concurrent adds at rollover; got ${total:.6}"
    );
}

use std::collections::VecDeque;

use futures_core::Stream;

use crate::client::BoxStream;
use crate::types::ChatCompletionChunk;

struct ChunkStream(VecDeque<ChatCompletionChunk>);
impl Stream for ChunkStream {
    type Item = Result<ChatCompletionChunk>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.pop_front().map(Ok))
    }
}

fn usage_chunk(usage: Option<Usage>) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: "chunk".into(),
        object: "chat.completion.chunk".into(),
        created: 0,
        model: "gpt-4".into(),
        choices: vec![],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

#[derive(Clone)]
struct StreamingUsageService;
impl tower::Service<LlmRequest> for StreamingUsageService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;
    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        Box::pin(async move {
            let usage = Usage {
                prompt_tokens: 30,
                completion_tokens: 20,
                total_tokens: 50,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            };
            let chunks = VecDeque::from([usage_chunk(None), usage_chunk(Some(usage))]);
            let stream: BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(ChunkStream(chunks));
            Ok(LlmResponse::ChatStream(stream))
        })
    }
}

/// Regression for the "streaming bypasses rate-limit accounting" bug:
/// `LlmResponse::usage()` always returns `None` for `ChatStream`, so a
/// naive post-response check never sees a streamed call's token count and
/// `ModelRateLimitService` never updates its TPM window for it — a caller
/// could stream unlimited tokens through a TPM-limited model.
#[tokio::test]
async fn model_rate_limit_records_tokens_for_streamed_response() {
    use futures_util::StreamExt as _;

    let config = RateLimitConfig {
        rpm: None,
        tpm: Some(50),
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let mut svc = layer.layer(StreamingUsageService);

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    // The TPM window is now at exactly its 50-token limit; a second call must be rejected.
    let err = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect_err("second call must be rejected once the streamed call's 50 tokens are recorded");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited once streamed tokens push the window to its TPM limit; got {err:?}"
    );
}

/// A streamed call's spend is recorded when the stream completes, so the
/// next request sees it even though `LlmResponse::usage()` is `None` for
/// the `ChatStream` variant.
#[tokio::test]
async fn cost_rate_limit_records_spend_for_streamed_response() {
    use futures_util::StreamExt as _;

    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(0.000001),
        ..Default::default()
    };
    let mut svc = CostRateLimitLayer::new(config).layer(StreamingUsageService);

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    let err = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect_err("the streamed call's spend must be recorded");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited once streamed spend is recorded; got {err:?}"
    );
}

/// A network-backed store's `observe` suspends, so the cost windows are only
/// updated if the write outlives the caller.
#[derive(Debug, Default)]
struct SuspendingStore {
    inner: InMemoryRateLimitStore,
    observes: AtomicU64,
}

impl RateLimitStore for SuspendingStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, RateLimitDecision> {
        self.inner.acquire(key, limits, window)
    }

    fn record<'a>(&'a self, key: &'a str, tokens: u64, window: Duration) -> BoxFuture<'a, ()> {
        self.inner.record(key, tokens, window)
    }

    fn observe<'a>(&'a self, key: &'a str, usd: f64, window: Duration) -> BoxFuture<'a, f64> {
        self.observes.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            tokio::task::yield_now().await;
            self.inner.observe(key, usd, window).await
        })
    }
}

/// A caller that drops the response future must not leave the hour and day
/// windows short of spend the minute window already holds: `record_spend`
/// updates three windows, and the update has to finish on its own.
#[tokio::test]
async fn cost_spend_reaches_every_window_when_the_caller_is_dropped() {
    let store = Arc::new(SuspendingStore::default());
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(1_000.0),
        ..Default::default()
    };
    let mut svc = CostRateLimitLayer::new(config)
        .with_store(store.clone())
        .layer(LlmService::new(MockClient::ok()));

    let mut response = Box::pin(svc.call(LlmRequest::Chat(chat_req("gpt-4"))));
    // The first observe checks the minute window; the second is the recorded
    // spend. Once it has started, cancel the caller mid-update.
    let mut polls = 0;
    loop {
        let polled = futures_util::poll!(response.as_mut());
        if store.observes.load(Ordering::Relaxed) >= 2 {
            break;
        }
        assert!(
            matches!(polled, std::task::Poll::Pending),
            "the response resolved before the spend update started"
        );
        tokio::task::yield_now().await;
        polls += 1;
        assert!(polls < 16, "the spend update never started");
    }
    drop(response);

    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    for (window, label) in COST_WINDOWS {
        let spend = store.inner.observe(COST_KEY, 0.0, window).await;
        assert!(
            spend > 0.0,
            "the {label} window must keep the recorded spend, got ${spend}"
        );
    }
}

/// The cost rate limiter prices cache reads and writes through the same
/// path as every other layer, so its windows include the cache-write
/// surcharge.
#[tokio::test]
async fn record_cost_window_prices_cache_creation_tokens() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let usd = usage_spend(None, CACHE_PRICED_MODEL, &cache_priced_usage()).expect("the fixture model must be priced");
    assert!((usd - CACHE_PRICED_USAGE_COST).abs() < 1e-12);

    record_spend(Arc::clone(&store), usd).await;

    for (window, label) in COST_WINDOWS {
        let spend = store.observe(COST_KEY, 0.0, window).await;
        assert!(
            (spend - CACHE_PRICED_USAGE_COST).abs() < 1e-12,
            "the {label} window should hold ${CACHE_PRICED_USAGE_COST}, got ${spend}"
        );
    }
    assert_eq!(
        store.observe(COST_KEY, 0.0, Duration::from_secs(7)).await,
        0.0,
        "a window the layer never records must stay empty"
    );
}
