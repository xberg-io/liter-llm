use super::*;

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;

use futures_core::Stream;

use crate::client::BoxStream;
use crate::tower::service::LlmService;
use crate::tower::tests_common::{MockClient, chat_req};
use crate::tower::types::LlmRequest;
use crate::types::ChatCompletionChunk;

/// How long a test waits for accounting it expects to finish.
const ACCOUNTING_TIMEOUT: Duration = Duration::from_secs(5);

/// Await `signal`, panicking with `what` when accounting never gets there.
///
/// Accounting runs on its own task once the caller is gone, so a test that
/// waits a fixed number of yields can report a lost write while the task is
/// still scheduled; the write itself signals completion instead.
async fn await_accounting<T>(signal: impl std::future::Future<Output = T>, what: &str) -> T {
    tokio::time::timeout(ACCOUNTING_TIMEOUT, signal)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

struct ChunkStream(VecDeque<ChatCompletionChunk>);
impl Stream for ChunkStream {
    type Item = LiterResult<ChatCompletionChunk>;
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
    type Future = BoxFuture<'static, LiterResult<LlmResponse>>;
    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<LiterResult<()>> {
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
            let stream: BoxStream<'static, LiterResult<ChatCompletionChunk>> = Box::pin(ChunkStream(chunks));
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
///
/// `gate` keeps an accounting write pending until the test opens it, which makes
/// the ordering between the write and the response observable instead of a race.
#[derive(Debug)]
struct SuspendingStore {
    inner: InMemoryRateLimitStore,
    observes: AtomicU64,
    gate: Arc<AtomicBool>,
    writes: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl Default for SuspendingStore {
    fn default() -> Self {
        Self::open()
    }
}

impl SuspendingStore {
    /// A store whose accounting writes start pending.
    fn gated() -> Self {
        Self {
            inner: InMemoryRateLimitStore::new(),
            observes: AtomicU64::new(0),
            gate: Arc::new(AtomicBool::new(false)),
            writes: None,
        }
    }

    /// A store whose writes start (and stay) open.
    fn open() -> Self {
        Self {
            gate: Arc::new(AtomicBool::new(true)),
            ..Self::gated()
        }
    }

    fn open_gate(&self) {
        self.gate.store(true, Ordering::Release);
    }

    /// Signal every completed spend write on `writes`.
    fn reporting(mut self, writes: tokio::sync::mpsc::UnboundedSender<()>) -> Self {
        self.writes = Some(writes);
        self
    }
}

impl RateLimitStore for SuspendingStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        self.inner.acquire(key, limits, window)
    }

    fn record<'a>(
        &'a self,
        key: &'a str,
        tokens: u64,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        self.inner.record(key, tokens, window)
    }

    fn observe<'a>(
        &'a self,
        key: &'a str,
        usd: f64,
        window: Duration,
    ) -> BoxFuture<'a, Result<f64, RateLimitStoreError>> {
        self.observes.fetch_add(1, Ordering::Relaxed);
        let gate = Arc::clone(&self.gate);
        let writes = self.writes.clone();
        Box::pin(async move {
            if usd > 0.0 {
                while !gate.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
            }
            tokio::task::yield_now().await;
            let spend = self.inner.observe(key, usd, window).await;
            // ~keep Only a charged window is a write; the admission check reads with 0.0.
            if usd > 0.0
                && let Some(writes) = &writes
            {
                let _ = writes.send(());
            }
            spend
        })
    }
}

/// A caller that drops the response future must not leave the hour and day
/// windows short of spend the minute window already holds: `record_spend`
/// updates three windows, and the update has to finish on its own.
#[tokio::test]
async fn cost_spend_reaches_every_window_when_the_caller_is_dropped() {
    let (writes, mut completed) = tokio::sync::mpsc::unbounded_channel();
    let store = Arc::new(SuspendingStore::default().reporting(writes));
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

    for window in 0..COST_WINDOWS.len() {
        await_accounting(
            completed.recv(),
            "the dropped caller's spend update never reached every window",
        )
        .await
        .unwrap_or_else(|| panic!("the store must report the write to window {window}"));
    }

    for (window, label) in COST_WINDOWS {
        let spend = store
            .inner
            .observe(COST_KEY, 0.0, window)
            .await
            .expect("the in-memory store cannot fail");
        assert!(
            spend > 0.0,
            "the {label} window must keep the recorded spend, got ${spend}"
        );
    }
}

/// A non-streaming caller must not receive the response before its spend reaches
/// the store: a sequential next request would read the old total and be admitted
/// even though this response already took the window to its cap.
#[tokio::test]
async fn unary_spend_commits_before_the_response_resolves() {
    let store = Arc::new(SuspendingStore::gated());
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(1_000.0),
        ..Default::default()
    };
    let mut svc = CostRateLimitLayer::new(config)
        .with_store(store.clone())
        .layer(LlmService::new(MockClient::ok()));

    let mut response = Box::pin(svc.call(LlmRequest::Chat(chat_req("gpt-4"))));
    // The first observe reads the minute window for admission; the second is
    // the write. Both have started before the response may resolve.
    let mut polls = 0;
    loop {
        match futures_util::poll!(response.as_mut()) {
            std::task::Poll::Pending => {
                if store.observes.load(Ordering::Relaxed) >= 2 {
                    break;
                }
            }
            std::task::Poll::Ready(result) => {
                panic!("the response resolved before its spend committed: {result:?}")
            }
        }
        tokio::task::yield_now().await;
        polls += 1;
        assert!(polls < 64, "the spend write never started");
    }

    store.open_gate();
    response.await.expect("the call succeeds once its spend is committed");

    for (window, label) in COST_WINDOWS {
        let spend = store
            .inner
            .observe(COST_KEY, 0.0, window)
            .await
            .expect("the in-memory store cannot fail");
        assert!(
            spend > 0.0,
            "the {label} window must hold the response's spend once it resolves, got ${spend}"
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
        let spend = store
            .observe(COST_KEY, 0.0, window)
            .await
            .expect("the in-memory store cannot fail");
        assert!(
            (spend - CACHE_PRICED_USAGE_COST).abs() < 1e-12,
            "the {label} window should hold ${CACHE_PRICED_USAGE_COST}, got ${spend}"
        );
    }
    let unused_window = store
        .observe(COST_KEY, 0.0, Duration::from_secs(7))
        .await
        .expect("the in-memory store cannot fail");
    assert_eq!(unused_window, 0.0, "a window the layer never records must stay empty");
}

/// `(key, window)` identifies one spend counter: durations that differ by less
/// than a second are distinct windows, and a sub-second window does not expire
/// during its own write.
#[tokio::test]
async fn spend_windows_keep_subsecond_durations_apart() {
    let store = InMemoryRateLimitStore::new();
    store
        .observe(COST_KEY, 0.5, Duration::from_secs(60))
        .await
        .expect("the in-memory store cannot fail");
    let other = store
        .observe(COST_KEY, 0.0, Duration::from_millis(60_500))
        .await
        .expect("the in-memory store cannot fail");
    assert!(
        other < 1e-12,
        "a 60.5-second window must not read the 60-second window's spend, got ${other}"
    );

    let half_second = Duration::from_millis(500);
    store
        .observe("subsecond", 0.25, half_second)
        .await
        .expect("the in-memory store cannot fail");
    let accumulated = store
        .observe("subsecond", 0.25, half_second)
        .await
        .expect("the in-memory store cannot fail");
    assert!(
        (accumulated - 0.5).abs() < 1e-12,
        "a sub-second window must keep the spend it recorded, got ${accumulated}"
    );
}

/// A network-backed store's `record` suspends, so the response future owns the
/// only token write until it commits.
///
/// `gate` keeps the write pending until the test opens it, which makes the
/// ordering between the write and the response observable instead of a race.
#[derive(Debug)]
struct SuspendingRecordStore {
    inner: InMemoryRateLimitStore,
    records: AtomicU64,
    gate: Arc<AtomicBool>,
    writes: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl Default for SuspendingRecordStore {
    fn default() -> Self {
        Self::open()
    }
}

impl SuspendingRecordStore {
    /// A store whose writes start pending.
    fn gated() -> Self {
        Self {
            inner: InMemoryRateLimitStore::new(),
            records: AtomicU64::new(0),
            gate: Arc::new(AtomicBool::new(false)),
            writes: None,
        }
    }

    /// A store whose writes complete on their first poll.
    fn open() -> Self {
        Self {
            gate: Arc::new(AtomicBool::new(true)),
            ..Self::gated()
        }
    }

    fn open_gate(&self) {
        self.gate.store(true, Ordering::Release);
    }

    /// Signal every completed spend write on `writes`.
    fn reporting(mut self, writes: tokio::sync::mpsc::UnboundedSender<()>) -> Self {
        self.writes = Some(writes);
        self
    }
}

impl RateLimitStore for SuspendingRecordStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        self.inner.acquire(key, limits, window)
    }

    fn record<'a>(
        &'a self,
        key: &'a str,
        tokens: u64,
        window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        self.records.fetch_add(1, Ordering::Relaxed);
        let gate = Arc::clone(&self.gate);
        let writes = self.writes.clone();
        Box::pin(async move {
            while !gate.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            let recorded = self.inner.record(key, tokens, window).await;
            if let Some(writes) = &writes {
                let _ = writes.send(());
            }
            recorded
        })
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

/// A non-streaming caller must not receive the response before its tokens reach
/// the store: a sequential next request would read the old total and be admitted
/// even though this response already exhausted the cap.
#[tokio::test]
async fn unary_token_write_commits_before_the_response_resolves() {
    let store = Arc::new(SuspendingRecordStore::gated());
    let config = RateLimitConfig {
        rpm: None,
        tpm: Some(10),
        window: Duration::from_secs(60),
    };
    let mut svc = ModelRateLimitLayer::new(config)
        .with_store(store.clone())
        .layer(LlmService::new(MockClient::ok()));

    let mut response = Box::pin(svc.call(LlmRequest::Chat(chat_req("gpt-4"))));
    let mut polls = 0;
    loop {
        match futures_util::poll!(response.as_mut()) {
            std::task::Poll::Pending => {
                if store.records.load(Ordering::Relaxed) >= 1 {
                    break;
                }
            }
            std::task::Poll::Ready(result) => {
                panic!("the response resolved before its token write committed: {result:?}")
            }
        }
        tokio::task::yield_now().await;
        polls += 1;
        assert!(polls < 64, "the token write never started");
    }

    store.open_gate();
    response.await.expect("the call succeeds once its tokens are committed");
    assert_eq!(
        store.records.load(Ordering::Relaxed),
        1,
        "the admitted call must record its tokens"
    );

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("the first call's tokens must be counted before its response resolves");
    assert!(
        matches!(err, LiterLlmError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );
}

/// Dropping the response future must not drop the token write: the provider
/// already billed those tokens, and the next admission check must see them.
#[tokio::test]
async fn unary_token_write_survives_a_cancelled_caller() {
    let (writes, mut completed) = tokio::sync::mpsc::unbounded_channel();
    let store = Arc::new(SuspendingRecordStore::default().reporting(writes));
    let config = RateLimitConfig {
        rpm: None,
        tpm: Some(1_000_000),
        window: Duration::from_secs(60),
    };
    let mut svc = ModelRateLimitLayer::new(config)
        .with_store(store.clone())
        .layer(LlmService::new(MockClient::ok()));

    let mut response = Box::pin(svc.call(LlmRequest::Chat(chat_req("gpt-4"))));
    let mut polls = 0;
    loop {
        let polled = futures_util::poll!(response.as_mut());
        if store.records.load(Ordering::Relaxed) >= 1 {
            break;
        }
        assert!(
            matches!(polled, std::task::Poll::Pending),
            "the response resolved before the token write started"
        );
        tokio::task::yield_now().await;
        polls += 1;
        assert!(polls < 16, "the token write never started");
    }
    drop(response);

    await_accounting(completed.recv(), "the cancelled caller's token write never committed")
        .await
        .expect("the store must report the token write");

    let decision = store
        .inner
        .acquire(
            "model:gpt-4",
            RateLimitLimits {
                requests: None,
                tokens: Some(1),
            },
            Duration::from_secs(60),
        )
        .await
        .expect("the in-memory store cannot fail");
    assert!(
        matches!(decision, RateLimitDecision::Reject { .. }),
        "the cancelled caller's tokens must still count against the token cap"
    );
}

/// The end of a stream is only reported once its spend is committed, so a
/// consumer that starts its next request right away sees the total.
#[tokio::test]
async fn streamed_spend_commits_before_the_stream_reports_its_end() {
    use futures_util::StreamExt as _;

    let store = Arc::new(SuspendingStore::default());
    let config = CostRateLimitConfig {
        max_usd_per_minute: Some(1_000.0),
        ..Default::default()
    };
    let mut svc = CostRateLimitLayer::new(config)
        .with_store(store.clone())
        .layer(StreamingUsageService);

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req("gpt-4")))
        .await
        .expect("streamed call should succeed");
    let LlmResponse::ChatStream(mut stream) = resp else {
        panic!("expected a ChatStream response");
    };
    while stream.next().await.is_some() {}

    for (window, label) in COST_WINDOWS {
        let spend = store
            .inner
            .observe(COST_KEY, 0.0, window)
            .await
            .expect("the in-memory store cannot fail");
        assert!(
            spend > 0.0,
            "the {label} window must hold the streamed spend before the stream ends, got ${spend}"
        );
    }
}

/// A store that cannot answer fails admission closed instead of dispatching an
/// unguarded request.
#[tokio::test]
async fn model_layer_fails_closed_when_the_store_is_unreachable() {
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::new(FailingStore));
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    let err = svc
        .call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect_err("a store failure must fail the request");
    assert!(
        matches!(err, LiterLlmError::InternalError { .. }),
        "expected InternalError, got {err:?}"
    );
}

/// Admission works but the accounting write fails: the caller already has the
/// response, so the call stands and the failure is only logged.
#[derive(Debug, Default)]
struct FailedRecordStore(InMemoryRateLimitStore);

impl RateLimitStore for FailedRecordStore {
    fn acquire<'a>(
        &'a self,
        key: &'a str,
        limits: RateLimitLimits,
        window: Duration,
    ) -> BoxFuture<'a, Result<RateLimitDecision, RateLimitStoreError>> {
        self.0.acquire(key, limits, window)
    }

    fn record<'a>(
        &'a self,
        _key: &'a str,
        _tokens: u64,
        _window: Duration,
    ) -> BoxFuture<'a, Result<(), RateLimitStoreError>> {
        Box::pin(async { Err(RateLimitStoreError::Backend("write timed out".into())) })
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

#[tokio::test]
async fn failed_token_write_leaves_the_response_intact() {
    let layer = ModelRateLimitLayer::new(RateLimitConfig::default()).with_store(Arc::new(FailedRecordStore::default()));
    let mut svc = layer.layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req("gpt-4")))
        .await
        .expect("a failed accounting write must not fail the call");
}

use super::super::accounting::StoreWrite;

/// A store that resolves immediately must still record when the layer ran
/// without a Tokio runtime: the write is the caller's only chance to count
/// usage the provider already billed.
#[test]
fn a_ready_store_write_completes_without_a_runtime() {
    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let write: BoxFuture<'static, ()> = Box::pin(async move {
        flag.store(true, Ordering::Release);
    });

    let state = StoreWrite::start(write, None);

    assert!(
        matches!(state, StoreWrite::Done),
        "an immediately ready write must complete inline without a runtime"
    );
    assert!(ran.load(Ordering::Acquire), "the write must have run");
}

/// A write that completes while its stream polls it must be cleared: handing a
/// finished future to the runtime polls it again, and dropping it outside Tokio
/// reports it as uncounted after it committed.
#[tokio::test]
async fn a_committed_detached_write_is_not_polled_again() {
    /// Reports `Pending` once, then completes, counting every poll and
    /// signalling any poll that arrives after completion.
    struct DelayedWrite {
        polls: Arc<std::sync::atomic::AtomicU64>,
        repolled: Arc<tokio::sync::Notify>,
    }

    impl std::future::Future for DelayedWrite {
        type Output = ();

        fn poll(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
            let poll = self.polls.fetch_add(1, Ordering::AcqRel);
            if poll == 0 {
                return std::task::Poll::Pending;
            }
            if poll > 1 {
                self.repolled.notify_one();
            }
            std::task::Poll::Ready(())
        }
    }

    let polls = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let repolled = Arc::new(tokio::sync::Notify::new());
    let write: BoxFuture<'static, ()> = Box::pin(DelayedWrite {
        polls: Arc::clone(&polls),
        repolled: Arc::clone(&repolled),
    });

    let mut state = StoreWrite::start(write, None);
    assert!(
        matches!(state, StoreWrite::Pending(_)),
        "the first poll must leave the write pending"
    );

    let waker = futures_util::task::noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    assert_eq!(state.poll_commit(&mut cx), std::task::Poll::Ready(()));
    drop(state);

    // Absence cannot be signalled: wait for the poll that must never arrive.
    let repolled = tokio::time::timeout(Duration::from_millis(100), repolled.notified()).await;
    assert!(repolled.is_err(), "a committed write must not be polled again");
    assert_eq!(
        polls.load(Ordering::Acquire),
        2,
        "a committed write must be polled exactly twice"
    );
}

/// Dropping a caller that waits on a detached write must hand the rest of it to
/// the runtime: the windows it has not reached yet are otherwise lost.
#[tokio::test]
async fn a_cancelled_detached_commit_finishes_the_rest_of_the_write() {
    let completed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (finished, finished_rx) = tokio::sync::oneshot::channel();
    let progress = Arc::clone(&completed);
    let write: BoxFuture<'static, ()> = Box::pin(async move {
        for step in 1..=3 {
            tokio::task::yield_now().await;
            progress.store(step, Ordering::Release);
        }
        let _ = finished.send(());
    });

    // No captured runtime, so the write starts detached; cancelling the commit
    // must leave it for the runtime that is current at drop.
    let mut commit = Box::pin(commit_write(write, None));
    assert!(
        matches!(futures_util::poll!(commit.as_mut()), std::task::Poll::Pending),
        "the write must not finish before the caller is cancelled"
    );
    drop(commit);

    await_accounting(finished_rx, "the cancelled caller's unfinished write never finished")
        .await
        .expect("the write must reach its end after the handoff");
    assert_eq!(
        completed.load(Ordering::Acquire),
        3,
        "the cancelled caller's unfinished write must reach every window"
    );
}
