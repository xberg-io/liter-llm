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
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        self.acquires.fetch_add(1, Ordering::Relaxed);
        self.inner.acquire(key, limits, window)
    }

    fn record<'a>(
        &'a self,
        key: &'a str,
        tokens: u64,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        self.records.fetch_add(1, Ordering::Relaxed);
        self.inner.record(key, tokens, window)
    }

    fn observe<'a>(
        &'a self,
        key: &'a str,
        usd: f64,
        window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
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
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        Box::pin(async move {
            Ok(RateLimitDecision::Reject {
                exceeded: RateLimitExceeded::Requests { limit: 0 },
                retry_after: window,
            })
        })
    }

    fn record<'a>(
        &'a self,
        _key: &'a str,
        _tokens: u64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn observe<'a>(
        &'a self,
        _key: &'a str,
        _usd: f64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
        Box::pin(async { Ok(0.0) })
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
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        Box::pin(async { Ok(RateLimitDecision::Admit) })
    }

    fn record<'a>(
        &'a self,
        _key: &'a str,
        _tokens: u64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn observe<'a>(
        &'a self,
        _key: &'a str,
        _usd: f64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
        let spend = self.0;
        Box::pin(async move { Ok(spend) })
    }
}

/// Test double whose backend is down: every call reports
/// [`RateLimitStoreError::Backend`].
struct FailingStore;

impl RateLimitStore for FailingStore {
    fn acquire<'a>(
        &'a self,
        _key: &'a str,
        _limits: RateLimitLimits,
        _window: Duration,
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        Box::pin(async { Err(RateLimitStoreError::Backend("connection refused".into())) })
    }

    fn record<'a>(
        &'a self,
        _key: &'a str,
        _tokens: u64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async { Err(RateLimitStoreError::Backend("connection refused".into())) })
    }

    fn observe<'a>(
        &'a self,
        _key: &'a str,
        _usd: f64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
        Box::pin(async { Err(RateLimitStoreError::Backend("connection refused".into())) })
    }
}

#[tokio::test]
async fn in_memory_store_satisfies_the_store_contract() {
    assert_rate_limit_store_contract(&InMemoryRateLimitStore::new()).await;
}

/// The `Retry-After` of a failed call delays the next admission, before the
/// provider has to answer 429 again.
#[tokio::test]
async fn provider_retry_after_delays_the_next_admission() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let client = MockClient::failing_rate_limited_for(Duration::from_secs(120));
    let calls = Arc::clone(&client.call_count);
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::clone(&store));
    let mut svc = layer.layer(LlmService::new(client));

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the provider answers 429");

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the recorded Retry-After must reject the next admission");
    let LiterLlmError::RateLimited { retry_after, .. } = err else {
        panic!("expected the layer's RateLimited, got {err:?}");
    };
    let retry_after = retry_after.expect("the rejection reports the wait");
    assert!(
        (119..=120).contains(&retry_after.as_secs()),
        "expected the provider's 120 s delay, got {retry_after:?}"
    );
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "the second call must be rejected before it reaches the provider"
    );
}

/// An error with no `Retry-After` leaves admission on the local window.
#[tokio::test]
async fn an_error_without_retry_after_falls_back_to_the_local_window() {
    let config = RateLimitConfig {
        rpm: Some(1),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config);
    let mut svc = layer.layer(LlmService::new(MockClient::failing_rate_limited()));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the client reports a 429 with no delay");
    assert!(
        matches!(err, LiterLlmError::RateLimited { retry_after: None, .. }),
        "the inner error must keep its absent delay, got {err:?}"
    );

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the local one-request window rejects");
    let LiterLlmError::RateLimited { retry_after, .. } = err else {
        panic!("expected the local window's RateLimited, got {err:?}");
    };
    assert_eq!(
        retry_after,
        Some(Duration::from_secs(60)),
        "without a provider report the local window is the only limit"
    );
}

/// Quota headers learned from a successful reply lower admission before the
/// provider has to answer 429.
#[tokio::test]
async fn quota_headers_lower_admission_before_a_429() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let headers = quota_headers(&[
        ("x-ratelimit-limit-requests", "100"),
        ("x-ratelimit-remaining-requests", "0"),
        ("x-ratelimit-reset-requests", "30s"),
    ]);
    observe_provider_headers(store.as_ref(), "gpt-4", &headers, Duration::from_secs(60))
        .await
        .expect("the in-memory store cannot fail");

    let client = MockClient::ok();
    let calls = Arc::clone(&client.call_count);
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::clone(&store));
    let mut svc = layer.layer(LlmService::new(client));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the provider reported no requests left");
    let LiterLlmError::RateLimited {
        message, retry_after, ..
    } = err
    else {
        panic!("expected RateLimited from the learned quota, got {err:?}");
    };
    assert!(
        message.contains("exceeded 100 requests"),
        "the rejection must name the provider's cap, got {message}"
    );
    assert!(
        (29..=30).contains(&retry_after.expect("the reset is reported").as_secs()),
        "expected the provider's 30 s reset, got {retry_after:?}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0, "the call must not reach the provider");
}

/// A remaining count of one admits the next request and rejects the one after
/// it, without waiting for a 429.
#[tokio::test]
async fn a_remaining_request_count_is_used_up_by_admission() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let headers = quota_headers(&[
        ("x-ratelimit-limit-requests", "10"),
        ("x-ratelimit-remaining-requests", "1"),
        ("x-ratelimit-reset-requests", "30s"),
    ]);
    observe_provider_headers(store.as_ref(), "gpt-4", &headers, Duration::from_secs(60))
        .await
        .expect("the in-memory store cannot fail");

    let client = MockClient::ok();
    let calls = Arc::clone(&client.call_count);
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::clone(&store));
    let mut svc = layer.layer(LlmService::new(client));

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the last reported request is admitted");
    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the reported allowance is used up");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited after the remaining count reached zero, got {err:?}"
    );
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "only the admitted request reaches the provider"
    );
}

/// A token exhaustion blocks until the token window resets, not the request one.
#[tokio::test]
async fn token_exhaustion_uses_the_token_reset() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let headers = quota_headers(&[
        ("x-ratelimit-limit-requests", "500"),
        ("x-ratelimit-remaining-requests", "99"),
        ("x-ratelimit-limit-tokens", "200000"),
        ("x-ratelimit-remaining-tokens", "0"),
        ("x-ratelimit-reset-requests", "1s"),
        ("x-ratelimit-reset-tokens", "6m0s"),
    ]);
    observe_provider_headers(store.as_ref(), "gpt-4", &headers, Duration::from_secs(60))
        .await
        .expect("the in-memory store cannot fail");

    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::clone(&store));
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the provider reported no tokens left");
    let LiterLlmError::RateLimited { retry_after, .. } = err else {
        panic!("expected RateLimited from the learned quota, got {err:?}");
    };
    assert!(
        (359..=360).contains(&retry_after.expect("the reset is reported").as_secs()),
        "the token block must use the token reset (6m), not the request reset (1s), got {retry_after:?}"
    );
}

/// An unusable quota header leaves the local window in charge.
#[tokio::test]
async fn an_invalid_quota_header_falls_back_to_the_local_window() {
    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let headers = quota_headers(&[
        ("x-ratelimit-remaining-requests", "not-a-number"),
        ("x-ratelimit-reset-requests", "tomorrow"),
    ]);
    observe_provider_headers(store.as_ref(), "gpt-4", &headers, Duration::from_secs(60))
        .await
        .expect("an unusable report is a no-op");

    let config = RateLimitConfig {
        rpm: Some(1),
        tpm: None,
        window: Duration::from_secs(60),
    };
    let layer = ModelRateLimitLayer::new(config).with_store(Arc::clone(&store));
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the local window admits its first request");
    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the local window rejects the second");
    let LiterLlmError::RateLimited { retry_after, .. } = err else {
        panic!("expected the local window's RateLimited, got {err:?}");
    };
    assert_eq!(
        retry_after,
        Some(Duration::from_secs(60)),
        "an unusable header must not change the local window's wait"
    );
}

/// A rate-limit event inside a stream is recorded once it passes through.
#[tokio::test]
async fn a_streamed_error_retry_after_is_recorded() {
    use futures_util::StreamExt as _;

    let store: Arc<dyn RateLimitStore> = Arc::new(InMemoryRateLimitStore::new());
    let client = MockClient::failing_stream_rate_limited_for(Duration::from_secs(120));
    let calls = Arc::clone(&client.call_count);
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::clone(&store));
    let mut svc = layer.layer(LlmService::new(client));

    let response = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("the stream is returned before its error");
    let LlmResponse::ChatStream(mut stream) = response else {
        panic!("expected a chat stream");
    };
    assert!(
        stream.next().await.expect("one item").is_err(),
        "the stream's only item is the rate-limit event"
    );
    assert!(stream.next().await.is_none(), "the stream ends after the error");

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the streamed Retry-After must delay the next admission");
    let LiterLlmError::RateLimited { retry_after, .. } = err else {
        panic!("expected RateLimited, got {err:?}");
    };
    assert!(
        (119..=120).contains(&retry_after.expect("the rejection reports the wait").as_secs()),
        "expected the streamed 120 s delay, got {retry_after:?}"
    );
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "the next call must be rejected before it reaches the provider"
    );
}

/// Build a header map from provider reply headers.
fn quota_headers(pairs: &[(&'static str, &'static str)]) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    for (name, value) in pairs {
        headers.insert(*name, http::HeaderValue::from_static(value));
    }
    headers
}

/// Tokens reported after the window they were admitted in elapsed count in the
/// window that starts now, not nowhere: `record` rolls the counter over instead
/// of treating the key as one it has never seen.
#[tokio::test(start_paused = true)]
async fn record_after_the_window_elapsed_counts_in_the_new_window() {
    let store = InMemoryRateLimitStore::new();
    let window = Duration::from_secs(60);
    let limits = RateLimitLimits {
        requests: None,
        tokens: Some(10),
    };

    let admitted = store
        .acquire("model:gpt-4", limits, window)
        .await
        .expect("the store cannot fail");
    assert_eq!(admitted, RateLimitDecision::Admit);

    tokio::time::advance(Duration::from_secs(61)).await;
    store
        .record("model:gpt-4", 10, window)
        .await
        .expect("the store cannot fail");

    let decision = store
        .acquire("model:gpt-4", limits, window)
        .await
        .expect("the store cannot fail");
    assert!(
        matches!(
            decision,
            RateLimitDecision::Reject {
                exceeded: RateLimitExceeded::Tokens { limit: 10 },
                ..
            }
        ),
        "a late token report must count against the window it lands in, got {decision:?}"
    );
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
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        Box::pin(async move {
            let decision = self.0.acquire(key, limits, window).await?;
            Ok(match decision {
                RateLimitDecision::Reject { exceeded, retry_after } => RateLimitDecision::Reject {
                    exceeded,
                    retry_after: retry_after.saturating_sub(Duration::from_secs(1)),
                },
                admit => admit,
            })
        })
    }

    fn record<'a>(
        &'a self,
        key: &'a str,
        tokens: u64,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        self.0.record(key, tokens, window)
    }

    fn observe<'a>(
        &'a self,
        key: &'a str,
        usd: f64,
        window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
        self.0.observe(key, usd, window)
    }
}

/// A conforming store may return only the remaining window as `retry_after`;
/// the contract checker must not require the full original duration.
#[tokio::test]
async fn contract_checker_accepts_a_remaining_window_retry_delay() {
    assert_rate_limit_store_contract(&RemainingWindowStore::default()).await;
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
    let future_now = now_nanos() + 2_000_000_000;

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

mod accounting;
