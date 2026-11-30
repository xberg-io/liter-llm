use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::observability::UsageSink;
use crate::observability::usage::{UsageEvent, UsageSinkError};
use crate::tower::service::LlmService;
use crate::tower::tests_common::{
    CACHE_PRICED_MODEL, CACHE_PRICED_USAGE_COST, MockClient, cache_priced_usage, chat_req, make_chat_response,
};
use crate::tower::types::{LlmRequest, LlmResponse};
use crate::types::CompletionTokensDetails;

/// In-test sink that records every received event.
#[derive(Default)]
struct VecSink {
    events: Arc<std::sync::Mutex<Vec<UsageEvent>>>,
}

impl VecSink {
    #[allow(dead_code)]
    fn collected(&self) -> Vec<UsageEvent> {
        self.events.lock().expect("lock poisoned").clone()
    }
}

impl UsageSink for VecSink {
    async fn emit(&self, event: UsageEvent) -> std::result::Result<(), UsageSinkError> {
        self.events.lock().expect("lock poisoned").push(event);
        Ok(())
    }
}

/// Sink that waits 500 ms before completing — used to verify non-blocking
/// behaviour on the response path.
#[derive(Default)]
struct SlowSink {
    events: Arc<std::sync::Mutex<Vec<UsageEvent>>>,
}

impl UsageSink for SlowSink {
    async fn emit(&self, event: UsageEvent) -> std::result::Result<(), UsageSinkError> {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        self.events.lock().expect("lock poisoned").push(event);
        Ok(())
    }
}

/// A hook that records how many times each callback was invoked.
struct CountingHook {
    on_request_count: AtomicUsize,
    on_response_count: AtomicUsize,
    on_error_count: AtomicUsize,
}

impl CountingHook {
    fn new() -> Self {
        Self {
            on_request_count: AtomicUsize::new(0),
            on_response_count: AtomicUsize::new(0),
            on_error_count: AtomicUsize::new(0),
        }
    }
}

impl LlmHook for CountingHook {
    fn on_request(&self, _req: &LlmRequest) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        self.on_request_count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn on_response(&self, _req: &LlmRequest, _resp: &LlmResponse) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.on_response_count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn on_error(&self, _req: &LlmRequest, _err: &LiterLlmError) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.on_error_count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// A hook that rejects all requests (guardrail).
struct RejectAllHook;

impl LlmHook for RejectAllHook {
    fn on_request(&self, _req: &LlmRequest) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async {
            Err(LiterLlmError::HookRejected {
                message: "rejected by guardrail".into(),
            })
        })
    }
}

/// A hook that records its invocation order into a shared vector.
struct OrderTrackingHook {
    id: usize,
    order: Arc<std::sync::Mutex<Vec<usize>>>,
}

impl LlmHook for OrderTrackingHook {
    fn on_request(&self, _req: &LlmRequest) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        self.order.lock().expect("lock poisoned").push(self.id);
        Box::pin(async { Ok(()) })
    }

    fn on_response(&self, _req: &LlmRequest, _resp: &LlmResponse) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.order.lock().expect("lock poisoned").push(self.id + 100);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn on_request_hook_is_called() {
    let hook = Arc::new(CountingHook::new());
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::single(Arc::clone(&hook) as Arc<dyn LlmHook>).layer(inner);

    let _resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("should succeed");

    assert_eq!(hook.on_request_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn on_response_hook_is_called_on_success() {
    let hook = Arc::new(CountingHook::new());
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::single(Arc::clone(&hook) as Arc<dyn LlmHook>).layer(inner);

    let _resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("should succeed");

    assert_eq!(hook.on_response_count.load(Ordering::SeqCst), 1);
    assert_eq!(hook.on_error_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn on_error_hook_is_called_on_failure() {
    let hook = Arc::new(CountingHook::new());
    let inner = LlmService::new(MockClient::failing_timeout());
    let mut svc = HooksLayer::single(Arc::clone(&hook) as Arc<dyn LlmHook>).layer(inner);

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should fail");

    assert!(matches!(err, LiterLlmError::Timeout));
    assert_eq!(hook.on_error_count.load(Ordering::SeqCst), 1);
    assert_eq!(hook.on_response_count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn guardrail_rejection_short_circuits_inner_service() {
    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = LlmService::new(mock);
    let mut svc = HooksLayer::single(Arc::new(RejectAllHook) as Arc<dyn LlmHook>).layer(inner);

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("should be rejected by guardrail");

    assert!(matches!(err, LiterLlmError::HookRejected { .. }));
    assert_eq!(call_count.load(Ordering::SeqCst), 0);
}

/// Records the cache state visible inside `on_response`, and optionally writes one, standing
/// in for the nested LLM call a real hook may await.
struct CacheStateHook {
    observed: Arc<std::sync::Mutex<Vec<CacheState>>>,
    write: Option<CacheState>,
}

impl LlmHook for CacheStateHook {
    fn on_response(&self, _req: &LlmRequest, _resp: &LlmResponse) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let observed = Arc::clone(&self.observed);
        let write = self.write;
        Box::pin(async move {
            observed.lock().expect("lock poisoned").push(current_cache_state());
            if let Some(state) = write {
                crate::tower::cache::record_cache_state(state);
            }
        })
    }
}

/// A hook's nested LLM call must not inherit the enclosing request's cache outcome: under an
/// outer cache hit, a nested provider call would otherwise be treated as a hit and its spend
/// skipped by the budget layer.
#[tokio::test]
async fn on_response_hook_does_not_inherit_the_enclosing_cache_outcome() {
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook = Arc::new(CacheStateHook {
        observed: Arc::clone(&observed),
        write: None,
    });
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::single(hook as Arc<dyn LlmHook>).layer(inner);

    CACHE_STATE_CELL
        .scope(Cell::new(CacheState::ExactHit), async move {
            svc.call(LlmRequest::Chat(chat_req("gpt-4")))
                .await
                .expect("should succeed");
        })
        .await;

    assert_eq!(
        *observed.lock().expect("lock poisoned"),
        vec![CacheState::Bypass],
        "hook-visible cache state must start fresh, not inherit the enclosing hit"
    );
}

/// A nested cache write inside `on_response` must not replace the outcome the enclosing
/// budget, rate-limit and cost layers read after the hooks return.
#[tokio::test]
async fn on_response_hook_cannot_overwrite_the_enclosing_cache_outcome() {
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook = Arc::new(CacheStateHook {
        observed,
        write: Some(CacheState::ExactHit),
    });
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::single(hook as Arc<dyn LlmHook>).layer(inner);

    let state = CACHE_STATE_CELL
        .scope(Cell::new(CacheState::Miss), async move {
            svc.call(LlmRequest::Chat(chat_req("gpt-4")))
                .await
                .expect("should succeed");
            current_cache_state()
        })
        .await;

    assert_eq!(
        state,
        CacheState::Miss,
        "a nested cache write must not replace the enclosing request's outcome"
    );
}

/// Writes the cache state from the synchronous body of `on_request`, before it returns its
/// future, standing in for a hook that does work at call time.
struct SyncWriteHook;

impl LlmHook for SyncWriteHook {
    fn on_request(&self, _req: &LlmRequest) -> Pin<Box<dyn Future<Output = crate::error::Result<()>> + Send + '_>> {
        crate::tower::cache::record_cache_state(CacheState::ExactHit);
        Box::pin(async { Ok(()) })
    }
}

/// A hook's synchronous work before it returns its future must not change the enclosing
/// request's cache outcome either; only the future used to run in an isolated cell.
#[tokio::test]
async fn on_request_hook_synchronous_work_cannot_change_the_enclosing_cache_outcome() {
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::single(Arc::new(SyncWriteHook) as Arc<dyn LlmHook>).layer(inner);

    let state = CACHE_STATE_CELL
        .scope(Cell::new(CacheState::Miss), async move {
            svc.call(LlmRequest::Chat(chat_req("gpt-4")))
                .await
                .expect("should succeed");
            current_cache_state()
        })
        .await;

    assert_eq!(
        state,
        CacheState::Miss,
        "a hook's synchronous work must not change the enclosing request's cache outcome"
    );
}

/// A layer that does its accounting in the *synchronous* body of `call`, the way
/// `ModelRateLimitService` increments its RPM counter, rather than inside the returned
/// future. `MockClient` counts inside its async body, so it cannot observe whether the
/// inner service was entered — only a synchronous counter can.
#[derive(Clone)]
struct SyncCountingService {
    entered: Arc<AtomicUsize>,
    inner: LlmService<MockClient>,
}

impl SyncCountingService {
    fn new(entered: Arc<AtomicUsize>) -> Self {
        Self {
            entered,
            inner: LlmService::new(MockClient::ok()),
        }
    }
}

impl Service<LlmRequest> for SyncCountingService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.inner.call(req)
    }
}

/// Regression test: `call` used to invoke `self.inner.call(req)` before the `on_request`
/// loop, so a hook rejection still ran every inner layer's synchronous body. Under the
/// real stack that meant a hook-rejected request consumed an RPM slot, letting a burst of
/// rejected traffic starve legitimate requests.
///
/// Revert line: move `let mut inner = std::mem::replace(...)` back to
/// `let fut = self.inner.call(req);` above the `Box::pin`, and call `fut.await` below.
#[tokio::test]
async fn hook_rejection_does_not_enter_the_inner_service() {
    let entered = Arc::new(AtomicUsize::new(0));
    let inner = SyncCountingService::new(Arc::clone(&entered));
    let mut svc = HooksLayer::single(Arc::new(RejectAllHook) as Arc<dyn LlmHook>).layer(inner);

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the hook rejects every request");

    assert!(matches!(err, LiterLlmError::HookRejected { .. }));
    assert_eq!(
        entered.load(Ordering::SeqCst),
        0,
        "a hook-rejected request must not enter the inner service at all"
    );
}

/// The counterpart: a request the hooks allow must still reach the inner service exactly
/// once, so the fix above cannot be satisfied by never calling inner at all.
#[tokio::test]
async fn accepted_request_enters_the_inner_service_exactly_once() {
    let entered = Arc::new(AtomicUsize::new(0));
    let inner = SyncCountingService::new(Arc::clone(&entered));
    let mut svc = HooksLayer::new(Vec::new()).layer(inner);

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("no hooks are registered, so the request must pass through");

    assert_eq!(entered.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multiple_hooks_called_in_registration_order() {
    let order = Arc::new(std::sync::Mutex::new(Vec::new()));

    let hooks: Vec<Arc<dyn LlmHook>> = vec![
        Arc::new(OrderTrackingHook {
            id: 1,
            order: Arc::clone(&order),
        }),
        Arc::new(OrderTrackingHook {
            id: 2,
            order: Arc::clone(&order),
        }),
        Arc::new(OrderTrackingHook {
            id: 3,
            order: Arc::clone(&order),
        }),
    ];

    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::new(hooks).layer(inner);

    let _resp = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("should succeed");

    let recorded = order.lock().expect("lock poisoned").clone();
    assert_eq!(recorded, vec![1, 2, 3, 101, 102, 103]);
}

/// Verify that a slow sink does not block the caller's response path.
///
/// The `SlowSink` sleeps 500 ms in `emit`; the request must return in
/// under 100 ms because the sink is spawned detached.
#[tokio::test]
async fn sink_does_not_block_response_path() {
    let sink = Arc::new(SlowSink::default());
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HooksLayer::new(vec![]).with_usage_sink(Arc::clone(&sink)).layer(inner);

    let t0 = tokio::time::Instant::now();
    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("should succeed");
    let elapsed = t0.elapsed();

    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "response should return in <100 ms even with a slow sink; got {elapsed:?}"
    );
}

/// When the response future is dropped before completion, the
/// `CancellationGuard` must fire exactly one `Cancelled` event.
#[tokio::test]
async fn cancelled_outcome_emitted_when_future_dropped() {
    use std::task::{Context, Poll};

    use tower::Service as _;

    #[derive(Clone)]
    struct PendingService;

    impl tower::Service<LlmRequest> for PendingService {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = BoxFuture<'static, Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: LlmRequest) -> Self::Future {
            Box::pin(std::future::pending())
        }
    }

    let sink = Arc::new(VecSink::default());
    let events_ref = Arc::clone(&sink.events);

    let mut svc = HooksLayer::new(vec![]).with_usage_sink(sink).layer(PendingService);

    let handle = tokio::spawn(async move { svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await });

    tokio::task::yield_now().await;

    handle.abort();
    let _ = handle.await;

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let collected = events_ref.lock().expect("lock poisoned").clone();
    assert_eq!(collected.len(), 1, "exactly one Cancelled event must be emitted");
    assert_eq!(
        collected[0].outcome,
        crate::observability::UsageEventOutcome::Cancelled,
        "outcome must be Cancelled"
    );
}

/// The usage event prices cache reads and writes through the same path as
/// every other layer, so its `cost_usd` carries the cache-write surcharge.
#[test]
fn usage_event_prices_cache_creation_tokens() {
    let req = LlmRequest::Chat(chat_req(CACHE_PRICED_MODEL));
    let mut resp = make_chat_response(CACHE_PRICED_MODEL);
    resp.usage = Some(cache_priced_usage());

    let event = build_usage_event(
        &req,
        &LlmResponse::Chat(resp),
        0,
        crate::observability::UsageEventOutcome::Success,
        crate::observability::CacheState::Bypass,
    );

    let cost_usd: f64 = event
        .cost_usd
        .to_string()
        .parse()
        .expect("a priced usage must produce a decimal cost");
    assert!(
        (cost_usd - CACHE_PRICED_USAGE_COST).abs() < 1e-12,
        "expected {}, got {cost_usd}",
        CACHE_PRICED_USAGE_COST
    );
}

/// The event carries the cache-write and reasoning token breakdowns, not
/// just the aggregate prompt/completion counts.
#[test]
fn usage_event_reports_cache_creation_and_reasoning_tokens() {
    let req = LlmRequest::Chat(chat_req(CACHE_PRICED_MODEL));
    let mut resp = make_chat_response(CACHE_PRICED_MODEL);
    let mut usage = cache_priced_usage();
    usage.completion_tokens_details = Some(CompletionTokensDetails { reasoning_tokens: 7 });
    resp.usage = Some(usage);

    let event = build_usage_event(
        &req,
        &LlmResponse::Chat(resp),
        0,
        crate::observability::UsageEventOutcome::Success,
        crate::observability::CacheState::Bypass,
    );

    assert_eq!(event.cache_creation_tokens, 100);
    assert_eq!(event.reasoning_tokens, 7);
}

/// Events serialized before the cache-creation and reasoning fields existed
/// must still deserialize, with both fields defaulting to zero.
#[test]
fn usage_event_deserializes_without_new_token_fields() {
    let req = LlmRequest::Chat(chat_req(CACHE_PRICED_MODEL));
    let event = build_error_usage_event(
        &req,
        0,
        crate::observability::UsageEventOutcome::Success,
        crate::observability::CacheState::Bypass,
    );

    let mut value = serde_json::to_value(&event).expect("event must serialize");
    let object = value.as_object_mut().expect("event serializes as an object");
    object.remove("cache_creation_tokens");
    object.remove("reasoning_tokens");

    let decoded: UsageEvent = serde_json::from_value(value).expect("older events must still deserialize");
    assert_eq!(decoded.cache_creation_tokens, 0);
    assert_eq!(decoded.reasoning_tokens, 0);
}
