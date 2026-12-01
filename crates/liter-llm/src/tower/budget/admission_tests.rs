//! Budget-layer admission, cancellation and cache scenarios.

use std::sync::atomic::Ordering;

use super::*;
use crate::tower::service::LlmService;
use crate::tower::tests_common::{MockClient, chat_req, make_chat_response};
use crate::tower::types::LlmRequest;

/// A ledger written before reservations never blocked soft-mode dispatch;
/// skipping the pre-flight reservation keeps `check` off the soft path.
#[tokio::test]
async fn soft_enforcement_does_not_wait_on_the_ledger_check() {
    struct BlockingCheckLedger {
        checks: Arc<std::sync::atomic::AtomicUsize>,
        records: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BudgetLedger for BlockingCheckLedger {
        fn record<'a>(&'a self, _ctx: &'a CostRecordContext<'a>) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let records = Arc::clone(&self.records);
            Box::pin(async move {
                records.fetch_add(1, Ordering::SeqCst);
            })
        }

        fn check<'a>(
            &'a self,
            _ctx: &'a CostCheckContext<'a>,
        ) -> Pin<Box<dyn Future<Output = BudgetVerdict> + Send + 'a>> {
            let checks = Arc::clone(&self.checks);
            Box::pin(async move {
                checks.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<BudgetVerdict>().await
            })
        }

        fn snapshot(&self) -> BudgetSnapshot {
            BudgetSnapshot::default()
        }
    }

    let ledger = Arc::new(BlockingCheckLedger {
        checks: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        records: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let mut svc =
        BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Soft).layer(LlmService::new(MockClient::ok()));

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        svc.call(LlmRequest::Chat(chat_req("gpt-4"))),
    )
    .await
    .expect("soft enforcement must not wait on the ledger's check")
    .expect("the soft call must succeed");

    assert_eq!(
        ledger.checks.load(Ordering::SeqCst),
        0,
        "soft enforcement must not consult the legacy check before dispatch"
    );
    assert_eq!(
        ledger.records.load(Ordering::SeqCst),
        1,
        "the response must still be recorded"
    );
}

/// Cancelling the caller while a slow settlement is in flight must not cancel
/// the settlement itself, or a remote ledger's reservation would leak.
#[tokio::test]
async fn settlement_survives_caller_cancellation() {
    struct SlowSettleLedger {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        settled: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl BudgetLedger for SlowSettleLedger {
        fn record<'a>(&'a self, _ctx: &'a CostRecordContext<'a>) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            Box::pin(async {})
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

        fn settle<'a>(
            &'a self,
            _reservation: Reservation,
            _actual_usd: Option<f64>,
            _usage: Option<Usage>,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let settled = Arc::clone(&self.settled);
            Box::pin(async move {
                started.notify_one();
                // ~keep Hold settlement in flight until the test cancels the caller.
                release.notified().await;
                settled.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    let ledger = Arc::new(SlowSettleLedger {
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
        settled: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let mut svc =
        BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(LlmService::new(MockClient::ok()));

    let call = tokio::spawn(async move { svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), ledger.started.notified())
        .await
        .expect("settlement must start before the caller is cancelled");
    call.abort();
    let _ = call.await;

    ledger.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while ledger.settled.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the spawned settlement must commit after the caller is cancelled");
}

/// A free cache hit must be served even when the request's provider estimate
/// exceeds the remaining headroom; only a miss that would dispatch is rejected.
#[tokio::test]
async fn hard_admission_serves_a_free_cache_hit_and_refuses_a_dispatch() {
    use crate::tower::cache::{CacheConfig, CacheLayer};

    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let cache = CacheLayer::new(CacheConfig::default()).layer(LlmService::new(mock));

    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(1);

    // Warm the cache outside the budget layer so the same request hits.
    let warm = cache
        .clone()
        .call(LlmRequest::Chat(chat.clone()))
        .await
        .expect("warm-up");
    drop(warm);
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "the warm-up must reach the provider"
    );

    let estimate = super::ledger_service::estimate_request_cost_usd(&LlmRequest::Chat(chat.clone()), None);
    assert!(estimate > 0.0, "the fixture request must estimate a cost");
    let limit = estimate * 1.5;
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits {
            global: Some(limit),
            ..Default::default()
        },
        std::time::Duration::from_secs(3600),
    ));
    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            cost_usd: estimate * 0.6,
            tokens_in: 0,
            tokens_out: 0,
            timestamp: SystemTime::now(),
        })
        .await;

    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard)
        .with_deferred_cache_admission(true)
        .layer(cache);
    let resp = svc
        .call(LlmRequest::Chat(chat))
        .await
        .expect("a free cache hit must not be rejected for provider headroom");
    assert!(matches!(resp, LlmResponse::Chat(_)));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "a cache hit must not reach the provider"
    );
    assert!(
        (ledger.snapshot().global_spend_usd - estimate * 0.6).abs() < 1e-9,
        "a free cache hit records no spend"
    );

    // A miss on the same exhausted ledger must be refused before dispatch.
    let mut miss = chat_req("gpt-4");
    miss.max_tokens = Some(2);
    let err = svc
        .call(LlmRequest::Chat(miss))
        .await
        .expect_err("a denied miss must be rejected");
    assert!(matches!(err, LiterLlmError::BudgetExceeded { .. }));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "a denied miss must not reach the provider"
    );
}

/// Build a ledger with no headroom for `req`'s estimate, plus that estimate.
async fn exhausted_ledger(req: &LlmRequest) -> (Arc<InMemoryBudgetLedger>, f64) {
    let estimate = super::ledger_service::estimate_request_cost_usd(req, None);
    assert!(estimate > 0.0, "the fixture request must estimate a cost");
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits {
            global: Some(estimate * 1.5),
            ..Default::default()
        },
        std::time::Duration::from_secs(3600),
    ));
    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            cost_usd: estimate * 0.6,
            tokens_in: 0,
            tokens_out: 0,
            timestamp: SystemTime::now(),
        })
        .await;
    (ledger, estimate)
}

/// A nested soft budget layer must not replace an outer denial: the provider
/// boundary still refuses the dispatch.
#[tokio::test]
async fn nested_soft_layer_preserves_an_outer_denial() {
    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(1);
    let req = LlmRequest::Chat(chat);
    let (ledger, _) = exhausted_ledger(&req).await;

    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Soft).layer(LlmService::new(mock));
    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard)
        .with_deferred_cache_admission(true)
        .layer(inner);

    let err = svc.call(req).await.expect_err("the outer layer must reject");
    assert!(matches!(err, LiterLlmError::BudgetExceeded { .. }));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "an inner soft layer must not hide the outer denial from the provider"
    );
}

/// A budget layer outside a hedge must carry its denial into the spawned
/// attempts; otherwise a rejected request still reaches the provider.
#[tokio::test]
async fn outer_denial_reaches_spawned_hedge_attempts() {
    use crate::tower::hedge::{FixedDelayHedge, HedgeLayer};

    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(1);
    let req = LlmRequest::Chat(chat);
    let (ledger, _) = exhausted_ledger(&req).await;

    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let hedge =
        HedgeLayer::new(Arc::new(FixedDelayHedge::new(std::time::Duration::ZERO, 2))).layer(LlmService::new(mock));
    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard)
        .with_deferred_cache_admission(true)
        .layer(hedge);

    let err = svc.call(req).await.expect_err("the layer must reject");
    assert!(matches!(err, LiterLlmError::BudgetExceeded { .. }));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        0,
        "a denial must reach the provider boundary inside each spawned attempt"
    );
}

/// Deferred admission is opt-in: without it a rejected call must not invoke an
/// inner service that could start work synchronously in `call`.
#[tokio::test]
async fn default_rejection_does_not_invoke_the_inner_service() {
    #[derive(Clone)]
    struct EagerService {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl tower::Service<LlmRequest> for EagerService {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = BoxFuture<'static, Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: LlmRequest) -> Self::Future {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                Ok(LlmResponse::Chat(crate::tower::tests_common::make_chat_response(
                    "gpt-4",
                )))
            })
        }
    }

    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(1);
    let req = LlmRequest::Chat(chat);
    let (ledger, _) = exhausted_ledger(&req).await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(EagerService {
        calls: Arc::clone(&calls),
    });
    let err = svc.call(req).await.expect_err("the layer must reject");
    assert!(matches!(err, LiterLlmError::BudgetExceeded { .. }));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "without deferred admission the inner service must not be invoked"
    );
}

/// A successful response with no usage must remain uncharged, matching the
/// pre-reservation behaviour, rather than billing the preflight estimate.
#[tokio::test]
async fn successful_response_without_usage_keeps_legacy_no_charge() {
    #[derive(Clone)]
    struct NoUsageService;

    impl tower::Service<LlmRequest> for NoUsageService {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = BoxFuture<'static, Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: LlmRequest) -> Self::Future {
            let mut response = make_chat_response("gpt-4");
            response.usage = None;
            Box::pin(async move { Ok(LlmResponse::Chat(response)) })
        }
    }

    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        std::time::Duration::from_secs(3600),
    ));
    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(NoUsageService);
    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("the response must succeed");

    assert_eq!(ledger.snapshot().global_spend_usd, 0.0, "no usage means no charge");
    assert_eq!(ledger.held_reservations(), 0, "the hold must be released");
}

/// A warm cache hit reached inside a hedge attempt must publish its outcome to
/// the outer budget layer, or deferred admission rejects a free response.
#[tokio::test]
async fn hedge_publishes_the_winning_cache_hit_to_the_outer_budget_layer() {
    use crate::tower::cache::{CacheConfig, CacheLayer};
    use crate::tower::hedge::{FixedDelayHedge, HedgeLayer};

    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let cache = CacheLayer::new(CacheConfig::default()).layer(LlmService::new(mock));

    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(1);
    let warm = cache
        .clone()
        .call(LlmRequest::Chat(chat.clone()))
        .await
        .expect("warm-up must reach the provider");
    drop(warm);
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    let req = LlmRequest::Chat(chat);
    let (ledger, _) = exhausted_ledger(&req).await;
    let hedge = HedgeLayer::new(Arc::new(FixedDelayHedge::new(std::time::Duration::ZERO, 2))).layer(cache);
    let mut svc = BudgetLedgerLayer::new(ledger, Enforcement::Hard)
        .with_deferred_cache_admission(true)
        .layer(hedge);

    let resp = svc
        .call(req)
        .await
        .expect("the winning cache hit must be served, not rejected");
    assert!(matches!(resp, LlmResponse::Chat(_)));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "the winning attempt must be a cache hit, not a provider call"
    );
}

/// A `u64::MAX` completion cap must not overflow the estimated total before
/// dispatch (soft mode also estimates).
#[test]
fn estimate_saturates_a_maximal_completion_cap() {
    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(u64::MAX);
    let req = LlmRequest::Chat(chat);

    let estimate = super::ledger_service::estimate_request_cost_usd(&req, None);
    assert!(
        estimate.is_finite() && estimate > 0.0,
        "the estimate must stay finite, got {estimate}"
    );
}

/// A cache service that records its hit synchronously in `call` must still be
/// visible to the attempt's cache scope; the winner is then a free hit.
#[tokio::test]
async fn synchronous_cache_hit_in_call_is_published_by_the_hedge() {
    use crate::observability::usage::CacheState;
    use crate::tower::cache::record_cache_state;
    use crate::tower::hedge::{FixedDelayHedge, HedgeLayer};

    #[derive(Clone)]
    struct SyncCacheHitService;

    impl tower::Service<LlmRequest> for SyncCacheHitService {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = BoxFuture<'static, Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: LlmRequest) -> Self::Future {
            // ~keep Recorded before the returned future is polled.
            record_cache_state(CacheState::ExactHit);
            Box::pin(async { Ok(LlmResponse::Chat(make_chat_response("gpt-4"))) })
        }
    }

    let mut chat = chat_req("gpt-4");
    chat.max_tokens = Some(1);
    let req = LlmRequest::Chat(chat);
    let (ledger, _) = exhausted_ledger(&req).await;

    let hedge =
        HedgeLayer::new(Arc::new(FixedDelayHedge::new(std::time::Duration::ZERO, 2))).layer(SyncCacheHitService);
    let mut svc = BudgetLedgerLayer::new(ledger, Enforcement::Hard)
        .with_deferred_cache_admission(true)
        .layer(hedge);

    let resp = svc
        .call(req)
        .await
        .expect("the synchronous cache hit must be served, not rejected");
    assert!(matches!(resp, LlmResponse::Chat(_)));
}

/// A deferred denial must not skip a semantic hit when the embedding provider
/// is local and free.
#[tokio::test]
async fn deferred_denial_still_serves_a_free_semantic_hit() {
    use crate::embedding::{EmbeddingProvider, NoOpEmbeddingProvider};
    use crate::tower::cache::{CacheConfig, CacheLayer};
    use crate::tower::cache_policy::StandardCachePolicy;
    use crate::types::{Message, SystemMessage};
    use crate::vectorstore::{InMemoryVectorStore, VectorStore};

    let config = CacheConfig {
        max_entries: 20,
        ttl: std::time::Duration::from_secs(60),
        ..Default::default()
    };
    let vs: Arc<dyn VectorStore> = Arc::new(InMemoryVectorStore::new(1));
    let ep: Arc<dyn EmbeddingProvider> = Arc::new(NoOpEmbeddingProvider { dim: 1 });
    let policy = Arc::new(StandardCachePolicy {
        semantic_ttl: Some(std::time::Duration::from_secs(60)),
        similarity_threshold: 0.0,
        ..Default::default()
    });
    let cache = CacheLayer::new(config).with_policy(policy).with_semantic_cache(ep, vs);

    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let cache = cache.layer(LlmService::new(mock));

    let warm = cache
        .clone()
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("warm-up must populate the cache");
    drop(warm);
    assert_eq!(call_count.load(Ordering::SeqCst), 1);

    let mut other = chat_req("gpt-4");
    other.messages = vec![Message::System(SystemMessage {
        content: "a different prompt".into(),
        name: None,
        cache_control: None,
    })];
    let req = LlmRequest::Chat(other);
    let (ledger, _) = exhausted_ledger(&req).await;

    let mut svc = BudgetLedgerLayer::new(ledger, Enforcement::Hard)
        .with_deferred_cache_admission(true)
        .layer(cache);
    let resp = svc
        .call(req)
        .await
        .expect("a free semantic hit must still be served under denial");
    assert!(matches!(resp, LlmResponse::Chat(_)));
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "the semantic hit must not reach the provider"
    );
}
