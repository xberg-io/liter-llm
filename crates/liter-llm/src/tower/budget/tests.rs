use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::tower::service::LlmService;
use crate::tower::tests_common::{
    CACHE_PRICED_MODEL, CACHE_PRICED_USAGE_COST, InternalModelPricingSource, MockClient, StreamingClient,
    cache_priced_usage, chat_req,
};
use crate::tower::types::LlmRequest;

/// Helper: build a budget layer + service with the given config.
fn build_service(config: BudgetConfig, state: Arc<BudgetState>) -> BudgetService<LlmService<MockClient>> {
    let layer = BudgetLayer::new(config, state);
    let inner = LlmService::new(MockClient::ok());
    layer.layer(inner)
}

/// A caller-supplied source changes what a budget records for one client: the
/// catalog does not price `"internal-model"`, so the default layer records
/// nothing while a sourced layer records the source's $0.02 for the mock
/// client's 10 prompt + 5 completion tokens ($0.001 and $0.002 per token).
#[tokio::test]
async fn budget_layer_records_spend_priced_by_the_clients_source() {
    let sourced_state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(1.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };
    let layer =
        BudgetLayer::with_pricing_source(config, Arc::clone(&sourced_state), Arc::new(InternalModelPricingSource));
    let mut sourced = layer.layer(LlmService::new(MockClient::ok()));
    sourced
        .call(LlmRequest::Chat(chat_req("internal-model")))
        .await
        .expect("priced call should succeed");

    assert!(
        (sourced_state.global_spend() - 0.02).abs() < 1e-9,
        "expected $0.02 from the caller source, got ${}",
        sourced_state.global_spend()
    );

    let catalog_state = Arc::new(BudgetState::new());
    let mut catalog = build_service(
        BudgetConfig {
            global_limit: Some(1.0),
            enforcement: Enforcement::Hard,
            ..Default::default()
        },
        Arc::clone(&catalog_state),
    );
    catalog
        .call(LlmRequest::Chat(chat_req("internal-model")))
        .await
        .expect("unpriced call should still succeed");

    assert_eq!(
        catalog_state.global_spend(),
        0.0,
        "the catalog-only layer must record no spend for an unknown model"
    );
}

#[tokio::test]
async fn hard_enforcement_rejects_when_global_limit_exceeded() {
    let state = Arc::new(BudgetState::new());
    state.global_spend.store(usd_to_microcents(10.0), Ordering::Relaxed);

    let config = BudgetConfig {
        global_limit: Some(5.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };

    let mut svc = build_service(config, state);
    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should reject over-budget request");
    assert!(matches!(err, LiterLlmError::BudgetExceeded { .. }));
}

#[tokio::test]
async fn hard_enforcement_rejects_when_model_limit_exceeded() {
    let state = Arc::new(BudgetState::new());
    state
        .model_spend
        .entry("gpt-4".to_owned())
        .or_insert_with(|| AtomicU64::new(0))
        .store(usd_to_microcents(2.0), Ordering::Relaxed);

    let mut limits = HashMap::new();
    limits.insert("gpt-4".into(), 1.0);

    let config = BudgetConfig {
        global_limit: None,
        model_limits: limits,
        enforcement: Enforcement::Hard,
    };

    let mut svc = build_service(config, state);
    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should reject over-budget model request");

    match &err {
        LiterLlmError::BudgetExceeded { model, .. } => {
            assert_eq!(model.as_deref(), Some("gpt-4"));
        }
        other => panic!("expected BudgetExceeded, got {other:?}"),
    }
}

#[tokio::test]
async fn hard_enforcement_allows_requests_under_limit() {
    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(100.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };

    let mut svc = build_service(config, state);
    let resp = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(resp.is_ok(), "request under budget should succeed");
}

#[tokio::test]
async fn soft_enforcement_allows_requests_over_global_limit() {
    let state = Arc::new(BudgetState::new());
    state.global_spend.store(usd_to_microcents(100.0), Ordering::Relaxed);

    let config = BudgetConfig {
        global_limit: Some(5.0),
        enforcement: Enforcement::Soft,
        ..Default::default()
    };

    let mut svc = build_service(config, state);
    let resp = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(resp.is_ok(), "soft mode should never reject");
}

#[tokio::test]
async fn soft_enforcement_allows_requests_over_model_limit() {
    let state = Arc::new(BudgetState::new());
    state
        .model_spend
        .entry("gpt-4".to_owned())
        .or_insert_with(|| AtomicU64::new(0))
        .store(usd_to_microcents(10.0), Ordering::Relaxed);

    let mut limits = HashMap::new();
    limits.insert("gpt-4".into(), 1.0);

    let config = BudgetConfig {
        global_limit: None,
        model_limits: limits,
        enforcement: Enforcement::Soft,
    };

    let mut svc = build_service(config, state);
    let resp = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(resp.is_ok(), "soft mode should never reject");
}

#[tokio::test]
async fn accumulates_cost_after_response() {
    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(100.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };

    let mut svc = build_service(config, Arc::clone(&state));
    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("service call should not fail");

    assert!(state.global_spend() > 0.0, "global spend should be recorded");
    assert!(state.model_spend("gpt-4") > 0.0, "model spend should be recorded");
}

#[tokio::test]
async fn per_model_limits_are_independent() {
    let state = Arc::new(BudgetState::new());
    state
        .model_spend
        .entry("gpt-4".to_owned())
        .or_insert_with(|| AtomicU64::new(0))
        .store(usd_to_microcents(5.0), Ordering::Relaxed);

    let mut limits = HashMap::new();
    limits.insert("gpt-4".into(), 1.0);

    let config = BudgetConfig {
        global_limit: None,
        model_limits: limits,
        enforcement: Enforcement::Hard,
    };

    let mut svc = build_service(config, state);

    let err = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(err.is_err(), "gpt-4 should be rejected");

    let ok = svc.call(LlmRequest::Chat(chat_req("gpt-3.5-turbo"))).await;
    assert!(ok.is_ok(), "gpt-3.5-turbo should not be limited");
}

#[tokio::test]
async fn reset_clears_all_counters() {
    let state = Arc::new(BudgetState::new());
    state.global_spend.store(usd_to_microcents(50.0), Ordering::Relaxed);
    state
        .model_spend
        .entry("gpt-4".to_owned())
        .or_insert_with(|| AtomicU64::new(0))
        .store(usd_to_microcents(25.0), Ordering::Relaxed);

    assert!(state.global_spend() > 0.0);
    assert!(state.model_spend("gpt-4") > 0.0);

    state.reset();

    assert_eq!(state.global_spend(), 0.0, "global spend should be zero after reset");
    assert_eq!(
        state.model_spend("gpt-4"),
        0.0,
        "model spend should be zero after reset"
    );
}

#[tokio::test]
async fn reset_allows_previously_blocked_requests() {
    let state = Arc::new(BudgetState::new());
    state.global_spend.store(usd_to_microcents(10.0), Ordering::Relaxed);

    let config = BudgetConfig {
        global_limit: Some(5.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };

    let mut svc = build_service(config, Arc::clone(&state));

    let err = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(err.is_err());

    state.reset();
    let ok = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
    assert!(ok.is_ok(), "should succeed after reset");
}

#[tokio::test]
async fn unlimited_config_allows_all_requests() {
    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig::default();

    let mut svc = build_service(config, state);
    for _ in 0..20 {
        assert!(svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await.is_ok());
    }
}

#[tokio::test]
async fn propagates_inner_service_errors() {
    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(100.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };

    let layer = BudgetLayer::new(config, state);
    let inner = LlmService::new(MockClient::failing_timeout());
    let mut svc = layer.layer(inner);

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should propagate inner error");
    assert!(matches!(err, LiterLlmError::Timeout));
}

/// A minimal inner `Service` that returns a `ChatStream` response carrying
/// usage on its final chunk, so `BudgetService`'s streaming-accounting path
/// can be exercised without pulling in the full `LlmClient` mock surface.
#[derive(Clone)]
struct StreamingUsageService {
    prompt_tokens: u64,
    completion_tokens: u64,
}

fn usage_chunk(model: &str, usage: Option<Usage>) -> crate::types::ChatCompletionChunk {
    crate::types::ChatCompletionChunk {
        id: "chunk".into(),
        object: "chat.completion.chunk".into(),
        created: 0,
        model: model.into(),
        choices: vec![],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

struct ChunkStream(std::collections::VecDeque<crate::types::ChatCompletionChunk>);

impl futures_core::Stream for ChunkStream {
    type Item = Result<crate::types::ChatCompletionChunk>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.pop_front().map(Ok))
    }
}

impl tower::Service<LlmRequest> for StreamingUsageService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let model = req.model().unwrap_or("gpt-4").to_owned();
        let usage = Usage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            total_tokens: self.prompt_tokens + self.completion_tokens,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        };
        Box::pin(async move {
            let chunks =
                std::collections::VecDeque::from([usage_chunk(&model, None), usage_chunk(&model, Some(usage))]);
            let stream: crate::client::BoxStream<'static, Result<crate::types::ChatCompletionChunk>> =
                Box::pin(ChunkStream(chunks));
            Ok(LlmResponse::ChatStream(stream))
        })
    }
}

/// Regression for the "streaming bypasses budget accounting" bug:
/// `LlmResponse::usage()` always returns `None` for `ChatStream`, so a
/// naive post-response check (`resp.usage()`) never sees the tokens a
/// streamed call actually consumed, and `BudgetState` is never updated —
/// a caller could stream unlimited tokens through a budget-limited
/// endpoint at zero recorded cost.
#[tokio::test]
async fn budget_service_records_cost_for_streamed_response() {
    use futures_util::StreamExt as _;

    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(1000.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };
    let layer = BudgetLayer::new(config, Arc::clone(&state));
    let mut svc = layer.layer(StreamingUsageService {
        prompt_tokens: 1000,
        completion_tokens: 500,
    });

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };

    // Drain the stream fully so the completion callback (which records cost) fires.
    while stream.next().await.is_some() {}

    assert!(
        state.global_spend() > 0.0,
        "cost of a streamed response must be recorded in global spend"
    );
    assert!(
        state.model_spend("gpt-4") > 0.0,
        "cost of a streamed response must be recorded per-model"
    );
}

/// Abandoned streams settle on a spawned drain task; wait for it without sleeping.
async fn wait_for_global_spend(state: &BudgetState) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while state.global_spend() <= 0.0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("abandoned stream spend must settle");
}

/// Spend must still be recorded when the caller abandons the stream.
///
/// Accounting is settle-only, and settlement used to happen exclusively in
/// the stream's terminal poll — so a client that started a stream and
/// dropped it consumed real provider tokens while the ledger stayed at zero.
/// Repeating that in a loop is unmetered usage.
#[tokio::test]
async fn abandoned_stream_still_records_spend() {
    use futures_util::StreamExt as _;

    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(1000.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };
    let layer = BudgetLayer::new(config, Arc::clone(&state));
    let mut svc = layer.layer(StreamingUsageService {
        prompt_tokens: 1000,
        completion_tokens: 500,
    });

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };

    // ~keep Take one chunk and walk away — the usage-bearing final chunk is never polled.
    let _ = stream.next().await;
    drop(stream);
    wait_for_global_spend(&state).await;

    assert!(
        state.global_spend() > 0.0,
        "spend must be recorded even though the stream was dropped before it ended"
    );
    assert!(
        state.model_spend("gpt-4") > 0.0,
        "per-model spend must be recorded for an abandoned stream"
    );
}

/// Dropping without polling at all must also settle.
#[tokio::test]
async fn stream_dropped_without_a_single_poll_records_spend() {
    let state = Arc::new(BudgetState::new());
    let config = BudgetConfig {
        global_limit: Some(1000.0),
        enforcement: Enforcement::Hard,
        ..Default::default()
    };
    let layer = BudgetLayer::new(config, Arc::clone(&state));
    let mut svc = layer.layer(StreamingUsageService {
        prompt_tokens: 1000,
        completion_tokens: 500,
    });

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };

    drop(stream);
    wait_for_global_spend(&state).await;

    assert!(
        state.global_spend() > 0.0,
        "spend must be recorded for a stream that was never polled"
    );
}

fn ledger_service<L: BudgetLedger, S>(ledger: Arc<L>, inner: S) -> BudgetLedgerService<L, S> {
    BudgetLedgerLayer::new(ledger, Enforcement::Hard).layer(inner)
}

/// Wait for reservations spawned by a cancelled or failed call to be released.
async fn wait_for_no_holds(ledger: &InMemoryBudgetLedger) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while ledger.held_reservations() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the reservation must be released");
}

/// An inner service that never completes, signalling once its call is
/// dispatched so a test can cancel a call that is genuinely in flight.
#[derive(Clone)]
struct PendingService {
    started: Arc<std::sync::atomic::AtomicBool>,
}

impl tower::Service<LlmRequest> for PendingService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!("the pending call is cancelled before it resolves")
        })
    }
}

/// A failed call must give its hold back: the provider billed nothing, and a
/// leaked reservation would keep rejecting that caller until the process ends.
#[tokio::test]
async fn failed_call_releases_its_reservation() {
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        std::time::Duration::from_secs(3600),
    ));
    let mut svc = ledger_service(Arc::clone(&ledger), LlmService::new(MockClient::failing_timeout()));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the inner call fails");
    assert!(matches!(err, LiterLlmError::Timeout));

    wait_for_no_holds(&ledger).await;
    assert_eq!(
        ledger.snapshot().global_spend_usd,
        0.0,
        "a failed call records no spend"
    );
}

/// Cancelling an in-flight call must release its reservation.
#[tokio::test]
async fn cancelled_call_releases_its_reservation() {
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        std::time::Duration::from_secs(3600),
    ));
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut svc = ledger_service(
        Arc::clone(&ledger),
        PendingService {
            started: Arc::clone(&started),
        },
    );

    let call = tokio::spawn(async move { svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the inner call must be dispatched");
    assert_eq!(
        ledger.held_reservations(),
        1,
        "the in-flight call must hold its estimate"
    );

    call.abort();
    let _ = call.await;
    wait_for_no_holds(&ledger).await;
}

/// The pre-flight reservation rejects a call whose estimate alone exceeds the
/// limit, before the provider is called.
#[tokio::test]
async fn reservation_rejects_before_dispatch_when_the_estimate_exceeds_the_limit() {
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits {
            global: Some(0.001),
            ..Default::default()
        },
        std::time::Duration::from_secs(3600),
    ));
    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let mut svc = ledger_service(Arc::clone(&ledger), LlmService::new(mock));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the estimate exceeds the limit");
    assert!(matches!(err, LiterLlmError::BudgetExceeded { .. }));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "a rejected reservation must not reach the provider"
    );
    assert!(ledger.held_reservations() == 0, "a rejected reservation holds nothing");
}

/// A streamed call settles once, at the cost the final usage chunk reports.
#[tokio::test]
async fn streamed_call_settles_once_with_the_actual_cost() {
    use futures_util::StreamExt as _;

    let usage = Usage {
        prompt_tokens: 100,
        completion_tokens: 50,
        total_tokens: 150,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    let expected = crate::cost::usage_cost("gpt-4", &usage).expect("gpt-4 must have pricing");
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        std::time::Duration::from_secs(3600),
    ));
    let mut svc = ledger_service(
        Arc::clone(&ledger),
        LlmService::new(StreamingClient::new(usage.clone())),
    );

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("the streamed call should start");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let spend = ledger.snapshot().global_spend_usd;
            if spend > 0.0 && ledger.held_reservations() == 0 {
                assert!(
                    (spend - expected).abs() < 1e-12,
                    "settled spend must be the actual cost once, expected ${expected}, got ${spend}"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the stream's reservation must settle");
}

/// A stream that ends without a usage chunk bills nothing it can account for,
/// so its reservation is released rather than charged at the estimate.
#[tokio::test]
async fn stream_without_usage_releases_its_reservation() {
    use futures_util::StreamExt as _;

    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        std::time::Duration::from_secs(3600),
    ));
    let mut svc = ledger_service(Arc::clone(&ledger), LlmService::new(MockClient::ok()));

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("the streamed call should start");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    wait_for_no_holds(&ledger).await;
    assert_eq!(
        ledger.snapshot().global_spend_usd,
        0.0,
        "a stream with no usage chunk must release its reservation, not charge the estimate"
    );
}

/// A ledger written before reservations existed — only `check`, `record` and
/// `snapshot` — keeps working: the default `reserve` checks, the default
/// `settle` records, and `release` is a no-op.
#[tokio::test]
async fn legacy_ledger_without_reservation_methods_still_records_spend() {
    struct LegacyLedger {
        records: std::sync::Mutex<Vec<(f64, u64, u64)>>,
    }

    impl BudgetLedger for LegacyLedger {
        fn record<'a>(&'a self, ctx: &'a CostRecordContext<'a>) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            Box::pin(async move {
                self.records
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((ctx.cost_usd, ctx.tokens_in, ctx.tokens_out));
            })
        }

        fn check<'a>(
            &'a self,
            _ctx: &'a CostCheckContext<'a>,
        ) -> Pin<Box<dyn Future<Output = BudgetVerdict> + Send + 'a>> {
            Box::pin(async { BudgetVerdict::Allow })
        }

        fn snapshot(&self) -> BudgetSnapshot {
            BudgetSnapshot::default()
        }
    }

    let expected_usage = Usage {
        prompt_tokens: 10,
        completion_tokens: 5,
        total_tokens: 15,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    let ledger = Arc::new(LegacyLedger {
        records: std::sync::Mutex::new(Vec::new()),
    });
    let mut svc = ledger_service(Arc::clone(&ledger), LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the legacy ledger must not reject");

    let records = ledger.records.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(records.len(), 1, "the default settle must record exactly once");
    let (cost, tokens_in, tokens_out) = records[0];
    assert!(cost > 0.0, "the recorded cost must be the call's actual cost");
    assert_eq!(
        tokens_in, expected_usage.prompt_tokens,
        "settlement must keep the observed prompt tokens"
    );
    assert_eq!(
        tokens_out, expected_usage.completion_tokens,
        "settlement must keep the observed completion tokens"
    );
}

/// The budget layer prices cache reads and writes through the same path as
/// every other layer, so the recorded spend includes the cache-write surcharge.
#[test]
fn record_usage_prices_cache_creation_tokens() {
    let state = BudgetState::new();
    record_usage(
        &BudgetConfig::default(),
        &state,
        CACHE_PRICED_MODEL,
        Some(&cache_priced_usage()),
        None,
    );

    assert!((state.global_spend() - CACHE_PRICED_USAGE_COST).abs() < 1e-12);
    assert!((state.model_spend(CACHE_PRICED_MODEL) - CACHE_PRICED_USAGE_COST).abs() < 1e-12);
}
