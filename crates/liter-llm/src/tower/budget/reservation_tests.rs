//! In-memory scenarios for [`BudgetLedger::reserve`], [`BudgetLedger::settle`]
//! and [`BudgetLedger::release`], including the hedge settlement path.
//!
//! These exercise [`InMemoryBudgetLedger`] internals such as its hold count. A
//! third-party ledger runs the reusable public suite in [`super::contract`]
//! instead; that module uses only the `BudgetLedger` surface.

use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::tower::hedge::{BudgetAwareHedge, FixedDelayHedge, HedgeLayer};
use crate::tower::tests_common::{chat_req, make_chat_response};
use crate::tower::types::{LlmRequest, LlmResponse};

fn global_limit(limit: f64) -> DimensionLimits {
    DimensionLimits {
        global: Some(limit),
        ..Default::default()
    }
}

fn check_ctx(model: &str) -> CostCheckContext<'_> {
    CostCheckContext {
        model,
        provider: "openai",
        tenant_id: None,
        user_id: None,
        api_key_id: None,
        budget_limit_usd: None,
        timestamp: SystemTime::now(),
    }
}

/// The documented suite a third-party ledger can run also passes for the
/// in-memory implementation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn public_contract_suite_passes_for_the_in_memory_ledger() {
    super::contract::run_all(|limit| {
        InMemoryBudgetLedger::new(
            DimensionLimits {
                global: limit,
                ..Default::default()
            },
            Duration::from_secs(3600),
        )
    })
    .await;
}

/// With reservations, callers competing for a limit of exactly one call's cost
/// admit exactly one: the winner holds the estimate, and every later reservation
/// sees recorded spend plus the hold. Without a hold all callers pass `check`,
/// because none has recorded spend yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_reservations_admit_one_call_at_the_limit() {
    const CALLERS: usize = 16;
    const CALL_COST_USD: f64 = 0.02;

    let ledger = Arc::new(InMemoryBudgetLedger::new(
        global_limit(CALL_COST_USD),
        Duration::from_secs(3600),
    ));

    let mut handles = Vec::with_capacity(CALLERS);
    for _ in 0..CALLERS {
        let ledger = Arc::clone(&ledger);
        handles.push(tokio::spawn(async move {
            ledger.reserve(&check_ctx("gpt-4"), CALL_COST_USD).await
        }));
    }

    let mut admitted = Vec::new();
    for handle in handles {
        let reservation = handle.await.expect("reservation task must not panic");
        if !reservation.is_rejected() {
            admitted.push(reservation);
        }
    }

    assert_eq!(
        admitted.len(),
        1,
        "a limit of one call's cost must admit exactly one concurrent reservation, admitted {}",
        admitted.len()
    );
    assert_eq!(
        ledger.held_reservations(),
        1,
        "the admitted call must hold its estimate"
    );

    for reservation in admitted {
        ledger.release(reservation).await;
    }
    assert!(ledger.held_reservations() == 0, "release must discharge the hold");
}

/// Settlement replaces the hold with the observed cost: the actual spend is
/// what the next reservation's headroom check sees.
#[tokio::test]
async fn settling_records_the_actual_cost_and_frees_the_hold() {
    let ledger = InMemoryBudgetLedger::new(global_limit(0.02), Duration::from_secs(3600));

    let reservation = ledger.reserve(&check_ctx("gpt-4"), 0.02).await;
    assert!(!reservation.is_rejected(), "the first reservation fits the limit");
    assert_eq!(ledger.held_reservations(), 1);

    ledger.settle(reservation, Some(0.01), None).await;
    assert!(ledger.held_reservations() == 0, "settlement must discharge the hold");
    assert!(
        (ledger.snapshot().global_spend_usd - 0.01).abs() < 1e-9,
        "settlement must record the actual cost, got ${}",
        ledger.snapshot().global_spend_usd
    );

    let next = ledger.reserve(&check_ctx("gpt-4"), 0.02).await;
    assert!(
        next.is_rejected(),
        "the recorded actual plus the next estimate exceeds the limit, so the reservation must reject"
    );
}

/// Settling without an observed cost charges the held estimate: a call whose
/// usage never arrived still consumed budget.
#[tokio::test]
async fn settling_without_an_actual_charges_the_estimate() {
    let ledger = InMemoryBudgetLedger::new(DimensionLimits::default(), Duration::from_secs(3600));

    let reservation = ledger.reserve(&check_ctx("gpt-4"), 0.03).await;
    ledger.settle(reservation, None, None).await;

    assert!(
        (ledger.snapshot().global_spend_usd - 0.03).abs() < 1e-9,
        "settle(None) must charge the estimate, got ${}",
        ledger.snapshot().global_spend_usd
    );
    assert!(ledger.held_reservations() == 0);
}

/// A released reservation returns its headroom: the same call fits again.
#[tokio::test]
async fn releasing_a_reservation_frees_its_headroom() {
    let ledger = InMemoryBudgetLedger::new(global_limit(0.02), Duration::from_secs(3600));

    let reservation = ledger.reserve(&check_ctx("gpt-4"), 0.02).await;
    assert!(!reservation.is_rejected());
    let blocked = ledger.reserve(&check_ctx("gpt-4"), 0.02).await;
    assert!(blocked.is_rejected(), "the held estimate must block a second call");

    ledger.release(reservation).await;
    assert_eq!(ledger.snapshot().global_spend_usd, 0.0, "release records no spend");
    let admitted = ledger.reserve(&check_ctx("gpt-4"), 0.02).await;
    assert!(!admitted.is_rejected(), "released headroom must be usable again");
}

/// Resetting recorded spend must not drop an in-flight call's hold: its
/// completion still records, and its cancellation still releases.
#[tokio::test]
async fn reset_preserves_outstanding_holds() {
    let ledger = InMemoryBudgetLedger::new(DimensionLimits::default(), Duration::from_secs(3600));
    let reservation = ledger.reserve(&check_ctx("gpt-4"), 0.02).await;
    assert_eq!(ledger.held_reservations(), 1);

    ledger.reset();
    assert_eq!(
        ledger.held_reservations(),
        1,
        "reset must keep the in-flight reservation"
    );

    ledger.settle(reservation, Some(0.02), None).await;
    assert_eq!(ledger.held_reservations(), 0);
    assert!(
        (ledger.snapshot().global_spend_usd - 0.02).abs() < 1e-9,
        "a call admitted before the reset must still record its cost, got ${}",
        ledger.snapshot().global_spend_usd
    );

    let cancelled = ledger.reserve(&check_ctx("gpt-4"), 0.03).await;
    ledger.reset();
    ledger.release(cancelled).await;
    assert_eq!(
        ledger.held_reservations(),
        0,
        "a reservation cancelled after a reset must still release"
    );
}

/// A call with no usable estimate must not pass once spend is already at the
/// limit, while a positive estimate that lands exactly on the limit may.
#[tokio::test]
async fn zero_estimate_still_rejects_an_exhausted_budget() {
    let ledger = InMemoryBudgetLedger::new(global_limit(0.02), Duration::from_secs(3600));
    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            cost_usd: 0.01,
            tokens_in: 0,
            tokens_out: 0,
            timestamp: SystemTime::now(),
        })
        .await;

    let fills_limit = ledger.reserve(&check_ctx("gpt-4"), 0.01).await;
    assert!(
        !fills_limit.is_rejected(),
        "a positive estimate that brings spend exactly to the limit must be admitted"
    );
    ledger.settle(fills_limit, Some(0.01), None).await;

    let unestimated = ledger.reserve(&check_ctx("gpt-4"), 0.0).await;
    assert!(
        unestimated.is_rejected(),
        "a zero estimate must be rejected once spend is at the limit"
    );
}

/// An inner service that keeps its first attempt waiting until a second
/// attempt has been dispatched, then lets the first win and lets the second
/// hang until it is aborted. This pins the losing attempt as one whose
/// provider call actually started.
#[derive(Clone)]
struct RacedService {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    second_started: Arc<std::sync::atomic::AtomicBool>,
}

impl tower::Service<LlmRequest> for RacedService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = crate::client::BoxFuture<'static, crate::error::Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<crate::error::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let calls = Arc::clone(&self.calls);
        let second_started = Arc::clone(&self.second_started);
        Box::pin(async move {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                while !second_started.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            } else {
                second_started.store(true, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            Ok(LlmResponse::Chat(make_chat_response("gpt-4")))
        })
    }
}

/// A losing hedged attempt reached the provider before it was aborted, so its
/// reservation is settled at its estimate. The budget layer sits inside the
/// hedge, as it must for per-attempt admission, and the guard settles while the
/// hold is still counted so admission never sees the gap.
#[tokio::test]
async fn losing_hedged_attempt_is_settled_at_its_reserved_estimate() {
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        Duration::from_secs(3600),
    ));
    let inner = RacedService {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        second_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let budget = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(inner);
    let policy = Arc::new(BudgetAwareHedge::new(
        FixedDelayHedge::new(Duration::ZERO, 2),
        Arc::clone(&ledger),
        0.0,
        0.0,
    ));
    let mut svc = HedgeLayer::new(policy).layer(budget);

    let req = LlmRequest::Chat(chat_req("openai/gpt-4"));
    let loser_estimate = super::ledger_service::estimate_request_cost_usd(&req, None);
    assert!(loser_estimate > 0.0, "the fixture request must estimate a cost");
    let winner_usage = make_chat_response("gpt-4")
        .usage
        .expect("fixture response carries usage");
    let winner_cost =
        crate::cost::usage_cost_with_source(None, "openai/gpt-4", &winner_usage).expect("gpt-4 must have pricing");
    let expected = winner_cost + loser_estimate;

    tokio::time::timeout(Duration::from_secs(2), svc.call(req))
        .await
        .expect("the hedge must start its second attempt")
        .expect("the first attempt should win");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let spend = ledger.snapshot().global_spend_usd;
            if spend > winner_cost && ledger.held_reservations() == 0 {
                assert!(
                    (spend - expected).abs() < 1e-9,
                    "the loser must settle at its reservation estimate, expected ${expected}, got ${spend}"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the losing attempt must be settled");
}

/// Soft enforcement creates no reservation guard, but a dispatched loser still
/// reached the provider: the policy records its estimated cost so soft
/// accounting does not silently lose it.
#[tokio::test]
async fn soft_mode_charges_a_dispatched_hedge_loser() {
    const POLICY_ESTIMATE_USD: f64 = 0.05;

    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        Duration::from_secs(3600),
    ));
    let inner = RacedService {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        second_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let budget = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Soft).layer(inner);
    let policy = Arc::new(BudgetAwareHedge::new(
        FixedDelayHedge::new(Duration::ZERO, 2),
        Arc::clone(&ledger),
        POLICY_ESTIMATE_USD,
        0.0,
    ));
    let mut svc = HedgeLayer::new(policy).layer(budget);

    let req = LlmRequest::Chat(chat_req("openai/gpt-4"));
    let winner_usage = make_chat_response("gpt-4")
        .usage
        .expect("fixture response carries usage");
    let winner_cost =
        crate::cost::usage_cost_with_source(None, "openai/gpt-4", &winner_usage).expect("gpt-4 must have pricing");
    let expected = winner_cost + POLICY_ESTIMATE_USD;

    tokio::time::timeout(Duration::from_secs(2), svc.call(req))
        .await
        .expect("the hedge must start its second attempt")
        .expect("the first attempt should win");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let spend = ledger.snapshot().global_spend_usd;
            if spend >= expected - 1e-9 {
                assert!(
                    (spend - expected).abs() < 1e-9,
                    "the soft-mode loser must be recorded at the policy estimate, expected ${expected}, got ${spend}"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the soft-mode losing attempt must be recorded");
}

/// Settlement records the estimate even when recorded spend has already
/// reached the cap: the attempt was admitted before the winner consumed the
/// headroom, so no second admission check may reject its charge.
#[tokio::test]
async fn settlement_charges_after_the_cap_is_reached() {
    const LIMIT_USD: f64 = 0.02;

    let ledger = InMemoryBudgetLedger::new(global_limit(LIMIT_USD), Duration::from_secs(3600));
    let reservation = ledger.reserve(&check_ctx("gpt-4"), LIMIT_USD).await;
    assert!(!reservation.is_rejected(), "the reservation fits the empty ledger");

    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            cost_usd: LIMIT_USD,
            tokens_in: 0,
            tokens_out: 0,
            timestamp: SystemTime::now(),
        })
        .await;
    assert!(
        ledger.reserve(&check_ctx("gpt-4"), LIMIT_USD).await.is_rejected(),
        "the fixture must leave no headroom for a fresh admission"
    );

    ledger.settle(reservation, None, None).await;

    let spend = ledger.snapshot().global_spend_usd;
    assert!(
        (spend - 2.0 * LIMIT_USD).abs() < 1e-9,
        "settlement must charge the held estimate even with no headroom, got ${spend}"
    );
    assert!(ledger.held_reservations() == 0, "settlement must discharge the hold");
}

/// An inner service that returns an empty, usage-less stream. The first call
/// waits until the second attempt dispatches, so both streams exist before the
/// hedge selects a winner.
#[derive(Clone)]
struct NoUsageStreamService {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    second_started: Arc<std::sync::atomic::AtomicBool>,
}

impl NoUsageStreamService {
    fn new() -> Self {
        Self {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            second_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl tower::Service<LlmRequest> for NoUsageStreamService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = crate::client::BoxFuture<'static, crate::error::Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> std::task::Poll<crate::error::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let second_started = Arc::clone(&self.second_started);
        Box::pin(async move {
            if index == 0 {
                while !second_started.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            } else {
                second_started.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            let stream: crate::client::BoxStream<'static, crate::error::Result<crate::types::ChatCompletionChunk>> =
                Box::pin(futures_util::stream::empty());
            Ok(LlmResponse::ChatStream(stream))
        })
    }
}

/// A discarded losing stream that reports no usage still reached the provider:
/// it settles at its reserved estimate, while the selected stream releases.
#[tokio::test]
async fn losing_stream_without_usage_settles_at_the_estimate() {
    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        Duration::from_secs(3600),
    ));
    let budget = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(NoUsageStreamService::new());
    let policy = Arc::new(BudgetAwareHedge::new(
        FixedDelayHedge::new(Duration::ZERO, 2),
        Arc::clone(&ledger),
        0.0,
        0.0,
    ));
    let mut svc = HedgeLayer::new(policy).layer(budget);

    let req = LlmRequest::Chat(chat_req("openai/gpt-4"));
    let estimate = super::ledger_service::estimate_request_cost_usd(&req, None);
    assert!(estimate > 0.0);

    let resp = tokio::time::timeout(Duration::from_secs(2), svc.call(req))
        .await
        .expect("the hedge must return a stream")
        .expect("a stream attempt must succeed");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };
    // Dropping the selected stream releases its hold without recording usage.
    drop(stream);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let spend = ledger.snapshot().global_spend_usd;
            if spend > 0.0 && ledger.held_reservations() == 0 {
                assert!(
                    (spend - estimate).abs() < 1e-9,
                    "only the losing stream's estimate must be charged, expected ${estimate}, got ${spend}"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the losing stream must settle at its estimate");
}

/// Soft mode has no guard; a discarded losing stream records the hedge policy's
/// estimate when its usage never arrives.
#[tokio::test]
async fn soft_mode_charges_a_discarded_loser_stream_at_the_policy_estimate() {
    const POLICY_ESTIMATE_USD: f64 = 0.05;

    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        Duration::from_secs(3600),
    ));
    let budget = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Soft).layer(NoUsageStreamService::new());
    let policy = Arc::new(BudgetAwareHedge::new(
        FixedDelayHedge::new(Duration::ZERO, 2),
        Arc::clone(&ledger),
        POLICY_ESTIMATE_USD,
        0.0,
    ));
    let mut svc = HedgeLayer::new(policy).layer(budget);

    let resp = tokio::time::timeout(
        Duration::from_secs(2),
        svc.call(LlmRequest::Chat(chat_req("openai/gpt-4"))),
    )
    .await
    .expect("the hedge must return a stream")
    .expect("a stream attempt must succeed");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };
    drop(stream);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let spend = ledger.snapshot().global_spend_usd;
            if spend > 0.0 && ledger.held_reservations() == 0 {
                assert!(
                    (spend - POLICY_ESTIMATE_USD).abs() < 1e-9,
                    "the soft-mode loser must record the policy estimate, expected \
                     ${POLICY_ESTIMATE_USD}, got ${spend}"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the soft-mode losing stream must be recorded");
}

/// The hedge gate counts outstanding reservations, so a speculative copy
/// cannot use headroom an admitted call already holds.
#[tokio::test]
async fn hedge_gate_counts_outstanding_reservations() {
    const ESTIMATE_USD: f64 = 0.01;

    let ledger = InMemoryBudgetLedger::new(global_limit(3.0 * ESTIMATE_USD), Duration::from_secs(3600));
    let ctx = check_ctx("gpt-4");
    assert!(
        should_hedge(&ledger, &ctx, ESTIMATE_USD, 0.0),
        "an empty ledger has room for two copies"
    );

    let reservation = ledger.reserve(&ctx, ESTIMATE_USD).await;
    assert!(!reservation.is_rejected());
    assert!(
        !should_hedge(&ledger, &ctx, ESTIMATE_USD, 0.0),
        "an outstanding reservation must count against the hedge headroom"
    );

    ledger.release(reservation).await;
    assert!(
        should_hedge(&ledger, &ctx, ESTIMATE_USD, 0.0),
        "released headroom must be usable again"
    );
}
