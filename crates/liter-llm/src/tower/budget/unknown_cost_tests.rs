//! Scenarios for [`UnknownCostPolicy`] on [`BudgetLedgerLayer`].

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::StreamExt as _;
use tower::Service;

use super::*;
use crate::tower::service::LlmService;
use crate::tower::tests_common::{MockClient, chat_req, make_chat_response};
use crate::tower::types::{LlmRequest, LlmResponse};

/// The catalog does not price this model; the mock still reports usage.
const UNPRICED_MODEL: &str = "internal-model";
/// A model the embedded test catalog prices.
const PRICED_MODEL: &str = "gpt-4";

fn ledger() -> Arc<InMemoryBudgetLedger> {
    Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits::default(),
        Duration::from_secs(3600),
    ))
}

fn layer(
    ledger: Arc<InMemoryBudgetLedger>,
    enforcement: Enforcement,
    policy: UnknownCostPolicy,
) -> BudgetLedgerLayer<InMemoryBudgetLedger> {
    BudgetLedgerLayer::new(ledger, enforcement).with_unknown_cost_policy(policy)
}

/// Drain `stream` to completion, then wait until its spawned settlement has
/// recorded `expected_usd` and discharged every hold.
async fn drain_and_settle(
    stream: crate::client::BoxStream<'static, Result<crate::types::ChatCompletionChunk>>,
    ledger: &InMemoryBudgetLedger,
    expected_usd: f64,
) {
    let mut stream = stream;
    while stream.next().await.is_some() {}
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let spend = ledger.snapshot().global_spend_usd;
            if (spend - expected_usd).abs() < 1e-9 && ledger.held_reservations() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the stream settlement must record the expected spend");
}

/// The default policy is `Allow`, which keeps the pre-existing behaviour: an
/// unpriced model is dispatched and charges nothing.
#[tokio::test]
async fn default_allow_does_not_charge_an_unpriced_model() {
    assert_eq!(UnknownCostPolicy::default(), UnknownCostPolicy::Allow);

    let ledger = ledger();
    let mut svc = layer(Arc::clone(&ledger), Enforcement::Hard, UnknownCostPolicy::Allow)
        .layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req(UNPRICED_MODEL)))
        .await
        .expect("the default policy must dispatch an unpriced model");

    assert_eq!(ledger.snapshot().global_spend_usd, 0.0, "Allow must charge nothing");
    assert_eq!(ledger.held_reservations(), 0, "the hold must be released");
}

/// A hard budget with `Reject` refuses an unpriced model before the inner
/// service runs, so no provider call is billed.
#[tokio::test]
async fn reject_refuses_an_unpriced_model_before_dispatch() {
    let mock = MockClient::ok();
    let calls = Arc::clone(&mock.call_count);
    let mut svc = layer(ledger(), Enforcement::Hard, UnknownCostPolicy::Reject).layer(LlmService::new(mock));

    let err = svc
        .call(LlmRequest::Chat(chat_req(UNPRICED_MODEL)))
        .await
        .expect_err("Reject must refuse a model with no pricing entry");

    match err {
        LiterLlmError::BudgetExceeded { model, .. } => {
            assert_eq!(model.as_deref(), Some(UNPRICED_MODEL));
        }
        other => panic!("expected BudgetExceeded, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a refused call must not reach the provider"
    );
}

/// `Reject` only refuses unpriced models: a priced model still dispatches and
/// records its spend.
#[tokio::test]
async fn reject_allows_a_priced_model() {
    let ledger = ledger();
    let mut svc = layer(Arc::clone(&ledger), Enforcement::Hard, UnknownCostPolicy::Reject)
        .layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req(PRICED_MODEL)))
        .await
        .expect("a priced model must not be refused");

    assert!(
        ledger.snapshot().global_spend_usd > 0.0,
        "the priced call must record its spend"
    );
}

/// Soft enforcement never rejects, so `Reject` behaves as `Allow` there.
#[tokio::test]
async fn reject_is_inert_under_soft_enforcement() {
    let ledger = ledger();
    let mut svc = layer(Arc::clone(&ledger), Enforcement::Soft, UnknownCostPolicy::Reject)
        .layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req(UNPRICED_MODEL)))
        .await
        .expect("soft enforcement must not reject");

    assert_eq!(
        ledger.snapshot().global_spend_usd,
        0.0,
        "an unpriced call still charges nothing"
    );
}

/// `ChargeEstimate` records the configured amount for an unpriced model that
/// reported usage, instead of silently charging zero.
#[tokio::test]
async fn charge_estimate_records_the_configured_amount_for_an_unpriced_model() {
    const ESTIMATE_USD: f64 = 0.07;

    let ledger = ledger();
    let mut svc = layer(
        Arc::clone(&ledger),
        Enforcement::Hard,
        UnknownCostPolicy::ChargeEstimate(ESTIMATE_USD),
    )
    .layer(LlmService::new(MockClient::ok()));

    svc.call(LlmRequest::Chat(chat_req(UNPRICED_MODEL)))
        .await
        .expect("ChargeEstimate must dispatch the call");

    let snapshot = ledger.snapshot();
    assert!(
        (snapshot.global_spend_usd - ESTIMATE_USD).abs() < 1e-9,
        "expected ${ESTIMATE_USD}, got ${}",
        snapshot.global_spend_usd
    );
    assert!(
        (snapshot.per_model[UNPRICED_MODEL] - ESTIMATE_USD).abs() < 1e-9,
        "the estimate must be attributed to the unpriced model"
    );
    assert_eq!(ledger.held_reservations(), 0, "settlement must discharge the hold");
}

/// A stream that ends without a usage chunk is charged the configured estimate
/// under `ChargeEstimate`, rather than released.
#[tokio::test]
async fn charge_estimate_charges_a_stream_without_usage() {
    const ESTIMATE_USD: f64 = 0.05;

    let ledger = ledger();
    let mut svc = layer(
        Arc::clone(&ledger),
        Enforcement::Hard,
        UnknownCostPolicy::ChargeEstimate(ESTIMATE_USD),
    )
    .layer(LlmService::new(MockClient::ok()));

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req(PRICED_MODEL)))
        .await
        .expect("the stream must be returned");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };
    drain_and_settle(stream, ledger.as_ref(), ESTIMATE_USD).await;

    assert!(
        (ledger.snapshot().global_spend_usd - ESTIMATE_USD).abs() < 1e-9,
        "a usage-less stream must be charged the estimate, got ${}",
        ledger.snapshot().global_spend_usd
    );
    assert_eq!(ledger.held_reservations(), 0, "settlement must discharge the hold");
}

/// Soft mode has no reservation guard; a usage-less stream still records the
/// configured estimate.
#[tokio::test]
async fn charge_estimate_charges_a_soft_mode_stream_without_usage() {
    const ESTIMATE_USD: f64 = 0.04;

    let ledger = ledger();
    let mut svc = layer(
        Arc::clone(&ledger),
        Enforcement::Soft,
        UnknownCostPolicy::ChargeEstimate(ESTIMATE_USD),
    )
    .layer(LlmService::new(MockClient::ok()));

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req(PRICED_MODEL)))
        .await
        .expect("the stream must be returned");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };
    drain_and_settle(stream, ledger.as_ref(), ESTIMATE_USD).await;

    assert!(
        (ledger.snapshot().global_spend_usd - ESTIMATE_USD).abs() < 1e-9,
        "soft mode must record the estimate, got ${}",
        ledger.snapshot().global_spend_usd
    );
}

/// The default policy is unchanged for streams: a usage-less stream is released
/// and records nothing.
#[tokio::test]
async fn allow_releases_a_stream_without_usage() {
    let ledger = ledger();
    let mut svc = layer(Arc::clone(&ledger), Enforcement::Hard, UnknownCostPolicy::Allow)
        .layer(LlmService::new(MockClient::ok()));

    let resp = svc
        .call(LlmRequest::ChatStream(chat_req(PRICED_MODEL)))
        .await
        .expect("the stream must be returned");
    let LlmResponse::ChatStream(stream) = resp else {
        panic!("expected a ChatStream response");
    };
    drain_and_settle(stream, ledger.as_ref(), 0.0).await;

    assert_eq!(ledger.snapshot().global_spend_usd, 0.0, "Allow must charge nothing");
}

/// A provider call that returns unpriced usage once the test releases it.
#[derive(Clone)]
struct GateService {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl Service<LlmRequest> for GateService {
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = crate::client::BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: LlmRequest) -> Self::Future {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(LlmResponse::Chat(make_chat_response(UNPRICED_MODEL)))
        })
    }
}

/// An unpriced model estimates to zero, so `ChargeEstimate` must hold the
/// configured charge before dispatch: otherwise concurrent calls all pass a hard
/// limit sized to one charge.
#[tokio::test]
async fn charge_estimate_holds_the_charge_against_a_hard_limit() {
    const ESTIMATE_USD: f64 = 0.05;

    let ledger = Arc::new(InMemoryBudgetLedger::new(
        DimensionLimits {
            global: Some(ESTIMATE_USD),
            ..Default::default()
        },
        Duration::from_secs(3600),
    ));
    let gate = GateService {
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };

    let mut first = layer(
        Arc::clone(&ledger),
        Enforcement::Hard,
        UnknownCostPolicy::ChargeEstimate(ESTIMATE_USD),
    )
    .layer(gate.clone());
    let first_call = tokio::spawn(async move { first.call(LlmRequest::Chat(chat_req(UNPRICED_MODEL))).await });

    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .expect("the first call must reach the provider with its hold in place");
    assert_eq!(
        ledger.held_reservations(),
        1,
        "the configured charge must be held before dispatch"
    );

    let mut second = layer(
        Arc::clone(&ledger),
        Enforcement::Hard,
        UnknownCostPolicy::ChargeEstimate(ESTIMATE_USD),
    )
    .layer(gate.clone());
    let second = tokio::time::timeout(
        Duration::from_secs(2),
        second.call(LlmRequest::Chat(chat_req(UNPRICED_MODEL))),
    )
    .await
    .expect("a second unpriced call must be refused while the first holds the limit");
    assert!(matches!(second, Err(LiterLlmError::BudgetExceeded { .. })));

    gate.release.notify_waiters();
    first_call
        .await
        .expect("the first task must not panic")
        .expect("the admitted call must complete");
    assert!(
        (ledger.snapshot().global_spend_usd - ESTIMATE_USD).abs() < 1e-9,
        "the admitted call must settle the configured charge, got ${}",
        ledger.snapshot().global_spend_usd
    );
}
