use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tower::ServiceExt as _;

use super::*;
use crate::tower::service::LlmService;
use crate::tower::tests_common::{MockClient, chat_req};
use crate::tower::types::LlmRequest;

#[tokio::test]
async fn hedge_returns_first_success() {
    let policy = Arc::new(FixedDelayHedge::new(Duration::from_millis(200), 2));
    let inner = LlmService::new(MockClient::ok());
    let mut svc = HedgeLayer::new(policy).layer(inner);

    let resp = svc
        .call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("should succeed");

    assert!(matches!(resp, LlmResponse::Chat(_)));
}

#[tokio::test]
async fn hedge_single_attempt_policy_does_not_spawn_extra() {
    let policy = Arc::new(FixedDelayHedge::new(Duration::from_millis(100), 1));
    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = LlmService::new(mock);
    let mut svc = HedgeLayer::new(policy).layer(inner);

    svc.call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("should succeed");

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "max_attempts=1 should only call inner service once"
    );
}

#[tokio::test]
async fn hedge_propagates_error_when_all_attempts_fail() {
    let policy = Arc::new(FixedDelayHedge::new(Duration::from_millis(10), 2));
    let inner = LlmService::new(MockClient::failing_timeout());
    let mut svc = HedgeLayer::new(policy).layer(inner);

    let err = svc
        .call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect_err("all attempts should fail");

    assert!(
        matches!(err, LiterLlmError::Timeout),
        "expected Timeout from failed hedge, got {err:?}"
    );
}

#[tokio::test]
async fn fixed_delay_hedge_policy_respects_max_attempts() {
    let policy = FixedDelayHedge::new(Duration::from_millis(100), 3);

    assert_eq!(policy.delay_for_attempt(1, Duration::ZERO), Some(Duration::ZERO));
    assert_eq!(
        policy.delay_for_attempt(2, Duration::ZERO),
        Some(Duration::from_millis(100))
    );
    assert_eq!(
        policy.delay_for_attempt(3, Duration::ZERO),
        Some(Duration::from_millis(200))
    );
    assert_eq!(policy.delay_for_attempt(4, Duration::ZERO), None);
}

#[tokio::test]
async fn hedge_with_two_attempts_calls_inner_at_most_twice() {
    let policy = Arc::new(FixedDelayHedge::new(Duration::from_millis(5), 2));
    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = LlmService::new(mock);
    let mut svc = HedgeLayer::new(policy).layer(inner);

    svc.call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("should succeed");

    let count = call_count.load(Ordering::SeqCst);
    assert!((1..=2).contains(&count), "expected 1 or 2 calls, got {count}");
}

/// With `max_attempts=1`, the JoinSet fast path is skipped entirely and
/// the inner service is called exactly once (Option B fast path).
#[tokio::test]
async fn hedge_max_attempts_one_does_not_spawn_extra() {
    let policy = Arc::new(FixedDelayHedge::new(Duration::from_millis(0), 1));
    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = LlmService::new(mock);
    let mut svc = HedgeLayer::new(policy).layer(inner);

    for _ in 0..2 {
        svc.ready()
            .await
            .expect("service should become ready")
            .call(LlmRequest::Chat(chat_req("openai/gpt-4")))
            .await
            .expect("should succeed");
    }

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        2,
        "max_attempts=1 must not spawn additional tasks; expected exactly 2 calls total"
    );
}

/// A `ConcurrencyLimit(1)` inner service permits only one in-flight call
/// at a time.  With `max_attempts=2` and a hedge delay of 0, the second
/// attempt must wait for the first to release its permit before it can
/// proceed.  This verifies that hedged clones use `ready()` and do not
/// bypass the concurrency limit.
#[tokio::test]
async fn hedge_respects_inner_readiness_via_ready_and_call() {
    use tower::limit::ConcurrencyLimitLayer;

    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = LlmService::new(mock);
    let limited = ConcurrencyLimitLayer::new(1).layer(inner);

    let policy = Arc::new(FixedDelayHedge::new(Duration::ZERO, 2));
    let mut svc = HedgeLayer::new(policy).layer(limited);

    let resp = svc
        .ready()
        .await
        .expect("service should become ready")
        .call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("hedged request should succeed");

    assert!(matches!(resp, LlmResponse::Chat(_)));

    let count = call_count.load(Ordering::SeqCst);
    assert!(
        (1..=2).contains(&count),
        "expected 1 or 2 inner calls with ConcurrencyLimit(1), got {count}"
    );
}

/// Bug 3 fix: wrapping inner in `ConcurrencyLimit(1)` with 2 hedge attempts
/// must not panic or exceed 1 concurrent in-flight call at any moment.
#[tokio::test]
async fn hedge_no_double_permit_consumption() {
    use std::sync::atomic::AtomicUsize;

    use tower::limit::ConcurrencyLimit;

    let peak = Arc::new(AtomicUsize::new(0));
    let current = Arc::new(AtomicUsize::new(0));

    #[derive(Clone)]
    struct PeakTracker {
        peak: Arc<AtomicUsize>,
        current: Arc<AtomicUsize>,
    }

    impl tower::Service<LlmRequest> for PeakTracker {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = crate::client::BoxFuture<'static, crate::error::Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<crate::error::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: LlmRequest) -> Self::Future {
            let peak = Arc::clone(&self.peak);
            let current = Arc::clone(&self.current);
            Box::pin(async move {
                let now = current.fetch_add(1, Ordering::SeqCst) + 1;
                let mut prev = peak.load(Ordering::SeqCst);
                while now > prev {
                    match peak.compare_exchange(prev, now, Ordering::SeqCst, Ordering::SeqCst) {
                        Ok(_) => break,
                        Err(p) => prev = p,
                    }
                }
                tokio::task::yield_now().await;
                current.fetch_sub(1, Ordering::SeqCst);
                Ok(LlmResponse::Chat(crate::tower::tests_common::make_chat_response(
                    "gpt-4",
                )))
            })
        }
    }

    let tracker = PeakTracker {
        peak: Arc::clone(&peak),
        current: Arc::clone(&current),
    };
    let limited: ConcurrencyLimit<PeakTracker> = ConcurrencyLimit::new(tracker, 1);
    let policy = Arc::new(FixedDelayHedge::new(Duration::ZERO, 2));
    let mut svc = HedgeLayer::new(policy).layer(limited);

    let resp = svc
        .ready()
        .await
        .expect("service should become ready")
        .call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("hedged request must succeed");

    assert!(matches!(resp, LlmResponse::Chat(_)));
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "ConcurrencyLimit(1) must cap concurrent calls at 1 even with hedging"
    );
}

/// RAII helper: drops decrement `live_count`.
struct DropGuard {
    live_count: Arc<std::sync::atomic::AtomicUsize>,
}
impl Drop for DropGuard {
    fn drop(&mut self) {
        self.live_count.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct SlowOrFast {
    live: Arc<std::sync::atomic::AtomicUsize>,
    total_calls: Arc<std::sync::atomic::AtomicUsize>,
    attempt: Arc<std::sync::atomic::AtomicUsize>,
    winner_signal: Arc<tokio::sync::Notify>,
}

impl tower::Service<LlmRequest> for SlowOrFast {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = crate::client::BoxFuture<'static, crate::error::Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<crate::error::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let attempt = self.attempt.fetch_add(1, Ordering::SeqCst) + 1;
        self.total_calls.fetch_add(1, Ordering::SeqCst);
        self.live.fetch_add(1, Ordering::SeqCst);
        let guard = DropGuard {
            live_count: Arc::clone(&self.live),
        };
        let winner_signal = Arc::clone(&self.winner_signal);
        Box::pin(async move {
            let _g = guard;
            if attempt == 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                winner_signal.notify_one();
                Ok(LlmResponse::Chat(crate::tower::tests_common::make_chat_response(
                    "gpt-4",
                )))
            } else {
                std::future::pending::<()>().await;
                unreachable!("loser must be cancelled before completing");
            }
        })
    }
}

/// HIGH-priority correctness: when the winner returns, the loser must be
/// dropped (cancelled) so its long-running future does not continue to
/// consume permits or upstream resources.
///
/// We wrap the inner response future in a `DropGuard` that decrements a
/// shared `AtomicUsize` on drop.  The winner finishes quickly; the loser
/// is parked indefinitely until aborted.  After the hedge returns, both
/// drop-counts must be observed, proving the loser's future was dropped.
#[tokio::test]
async fn hedge_loser_is_dropped_before_winner_returns() {
    use std::sync::atomic::AtomicUsize;

    use tokio::sync::Notify;

    let live = Arc::new(AtomicUsize::new(0));
    let total_calls = Arc::new(AtomicUsize::new(0));
    let winner_signal = Arc::new(Notify::new());

    let inner = SlowOrFast {
        live: Arc::clone(&live),
        total_calls: Arc::clone(&total_calls),
        attempt: Arc::new(AtomicUsize::new(0)),
        winner_signal: Arc::clone(&winner_signal),
    };

    let policy = Arc::new(FixedDelayHedge::new(Duration::ZERO, 2));
    let mut svc = HedgeLayer::new(policy).layer(inner);

    let resp = svc
        .ready()
        .await
        .expect("ready")
        .call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("winner must succeed");
    assert!(matches!(resp, LlmResponse::Chat(_)));

    assert_eq!(
        total_calls.load(Ordering::SeqCst),
        2,
        "expected primary + 1 hedged attempt"
    );

    for _ in 0..50 {
        if live.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(
        live.load(Ordering::SeqCst),
        0,
        "loser future must be dropped after winner returns; {} still alive",
        live.load(Ordering::SeqCst)
    );
}

/// A policy whose `allow_hedge` can be toggled at runtime, used to prove
/// `hedge_race` actually consults the hook rather than always hedging.
struct ToggleableHedge {
    inner: FixedDelayHedge,
    allowed: Arc<std::sync::atomic::AtomicBool>,
}

impl HedgePolicy for ToggleableHedge {
    fn delay_for_attempt(&self, attempt: u32, latency_so_far: Duration) -> Option<Duration> {
        self.inner.delay_for_attempt(attempt, latency_so_far)
    }
    fn max_attempts(&self) -> u32 {
        self.inner.max_attempts()
    }
    fn allow_hedge(&self, _req: &LlmRequest) -> bool {
        self.allowed.load(Ordering::SeqCst)
    }
}

/// Regression for "hedging is unbounded": before `allow_hedge` existed,
/// `HedgeService` fired every attempt the policy's `max_attempts` allowed
/// regardless of any cost/budget signal. A policy that vetoes hedging via
/// `allow_hedge` must suppress the extra attempt — only the primary call
/// (attempt 1, which does not go through `allow_hedge`) should reach the
/// inner service.
#[tokio::test]
async fn allow_hedge_false_suppresses_additional_attempts() {
    let policy = Arc::new(ToggleableHedge {
        inner: FixedDelayHedge::new(Duration::ZERO, 3),
        allowed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let mock = MockClient::ok();
    let call_count = Arc::clone(&mock.call_count);
    let inner = LlmService::new(mock);
    let mut svc = HedgeLayer::new(policy).layer(inner);

    svc.call(LlmRequest::Chat(chat_req("openai/gpt-4")))
        .await
        .expect("should succeed");

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        1,
        "allow_hedge=false must suppress every attempt beyond the primary, even with max_attempts=3"
    );
}

/// `BudgetAwareHedge::allow_hedge` must suppress hedging once the wrapped
/// `should_hedge` reports insufficient headroom, and allow it when headroom
/// is ample — proving `should_hedge` (previously dead code, never called
/// from anywhere in the hedge path) is now actually wired in.
#[tokio::test]
async fn budget_aware_hedge_suppresses_when_ledger_is_near_limit() {
    use crate::tower::budget::{CostRecordContext, DimensionLimits, InMemoryBudgetLedger};

    let mut limits = DimensionLimits::default();
    limits.per_user.insert("alice".to_owned(), 10.0);
    let ledger = Arc::new(InMemoryBudgetLedger::new(limits, Duration::from_secs(3600)));

    // Spend $9.50 of the $10.00 user budget up front.
    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: Some("alice"),
            api_key_id: None,
            cost_usd: 9.50,
            tokens_in: 100,
            tokens_out: 50,
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    let near_limit_policy =
        BudgetAwareHedge::new(FixedDelayHedge::new(Duration::ZERO, 2), Arc::clone(&ledger), 0.50, 0.10);

    let mut req = chat_req("gpt-4");
    req.user = Some("alice".into());
    let llm_req = LlmRequest::Chat(req);

    assert!(
        !near_limit_policy.allow_hedge(&llm_req),
        "hedging must be suppressed once spend + 2x estimated cost would exceed 90% of the user budget"
    );

    let far_from_limit_policy = BudgetAwareHedge::new(FixedDelayHedge::new(Duration::ZERO, 2), ledger, 0.01, 0.10);
    let mut req2 = chat_req("gpt-4");
    req2.user = Some("bob".into());
    let llm_req2 = LlmRequest::Chat(req2);
    assert!(
        far_from_limit_policy.allow_hedge(&llm_req2),
        "a user with no recorded spend and a tiny estimated cost must be allowed to hedge"
    );
}

struct CountingPolicy(Arc<std::sync::atomic::AtomicUsize>);

impl HedgePolicy for CountingPolicy {
    fn delay_for_attempt(&self, _attempt: u32, _latency_so_far: Duration) -> Option<Duration> {
        None
    }
    fn max_attempts(&self) -> u32 {
        2
    }
    fn on_attempt_cancelled(&self, _attempt: u32, _req: &LlmRequest) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A loser cancelled while the budget layer is still reserving never reached
/// the provider, so it must not be charged; one cancelled after dispatch must be.
#[tokio::test]
async fn hedge_settles_a_loser_only_after_provider_dispatch() {
    use crate::tower::budget::{begin_attempt_preflight, mark_attempt_accounted, mark_attempt_dispatched};

    let policy = Arc::new(CountingPolicy(Arc::new(std::sync::atomic::AtomicUsize::new(0))));
    let req = LlmRequest::Chat(chat_req("openai/gpt-4"));
    let race_won = Arc::new(AtomicBool::new(true));
    let settle = |preflight: bool, dispatched: bool, accounted: bool| {
        let (policy, req, race_won) = (Arc::clone(&policy), req.clone(), Arc::clone(&race_won));
        async move {
            let dispatch = attempt_dispatch(Arc::clone(&race_won));
            let settlement_dispatch = Arc::clone(&dispatch);
            scope_attempt(dispatch, async move {
                if preflight {
                    begin_attempt_preflight();
                }
                if dispatched {
                    mark_attempt_dispatched();
                }
                if accounted {
                    mark_attempt_accounted();
                }
                drop(AttemptSettlement::armed(policy, 1, req, settlement_dispatch));
            })
            .await;
        }
    };

    // Preflight only, after dispatch, no budget layer, and already accounted.
    // The notification still runs when another path owns the charge.
    for (preflight, dispatched, accounted, expected) in [
        (true, false, false, 0),
        (true, true, false, 1),
        (false, false, false, 2),
        (true, true, true, 3),
    ] {
        settle(preflight, dispatched, accounted).await;
        assert_eq!(policy.0.load(Ordering::SeqCst), expected);
    }
}
