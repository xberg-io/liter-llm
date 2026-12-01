//! Reusable contract checks for a third-party [`BudgetLedger`].
//!
//! A ledger crate can enable the `test-support` feature and call these from its
//! own tests, passing a factory that builds a fresh ledger with the requested
//! global limit:
//!
//! ```rust,ignore
//! // dev-dependencies: liter-llm = { features = ["tower", "test-support"] }
//! #[tokio::test]
//! async fn budget_ledger_contract() {
//!     liter_llm::tower::budget::contract::run_all(|limit| {
//!         MyLedger::new(limit, Duration::from_secs(3600))
//!     })
//!     .await;
//! }
//! ```
//!
//! Each scenario uses only the public [`BudgetLedger`] surface — `reserve`,
//! `settle`, `release`, `snapshot` — and panics with a descriptive message when
//! the ledger violates it. A ledger that cannot represent a scenario may call
//! the individual functions it supports.

use std::sync::Arc;
use std::time::SystemTime;

use super::{BudgetLedger, CostCheckContext};

/// A fixed model/provider pair for the contract requests.
const MODEL: &str = "contract/model";
const PROVIDER: &str = "contract";

fn check_ctx<'a>(model: &'a str) -> CostCheckContext<'a> {
    CostCheckContext {
        model,
        provider: PROVIDER,
        tenant_id: None,
        user_id: None,
        api_key_id: None,
        budget_limit_usd: None,
        timestamp: SystemTime::now(),
    }
}

/// Run every contract scenario against ledgers built by `make`.
///
/// `make` receives the global limit a scenario needs (or `None` for no limit)
/// and must return a fresh ledger configured with it.
#[cfg_attr(alef, alef(skip))]
pub async fn run_all<L, F>(make: F)
where
    L: BudgetLedger,
    F: Fn(Option<f64>) -> L,
{
    concurrent_reservations_admit_one_call_at_the_limit(&make, 0.02).await;
    settling_charges_the_observed_cost(&make).await;
    settling_without_an_observation_charges_the_estimate(&make).await;
    releasing_returns_the_headroom(&make).await;
}

/// A limit of one call's cost admits exactly one concurrent reservation, and
/// releasing it returns the headroom.
#[cfg_attr(alef, alef(skip))]
pub async fn concurrent_reservations_admit_one_call_at_the_limit<L, F>(make: &F, estimate_usd: f64)
where
    L: BudgetLedger,
    F: Fn(Option<f64>) -> L,
{
    const CALLERS: usize = 16;

    let ledger = Arc::new(make(Some(estimate_usd)));
    let mut handles = Vec::with_capacity(CALLERS);
    for _ in 0..CALLERS {
        let ledger = Arc::clone(&ledger);
        handles.push(tokio::spawn(async move {
            let model = MODEL.to_owned();
            ledger.reserve(&check_ctx(&model), estimate_usd).await
        }));
    }

    let mut admitted = Vec::new();
    for handle in handles {
        let reservation = handle.await.expect("contract reservation task must not panic");
        if !reservation.is_rejected() {
            admitted.push(reservation);
        }
    }
    assert_eq!(
        admitted.len(),
        1,
        "a limit of one call's cost must admit exactly one concurrent reservation"
    );

    for reservation in admitted {
        ledger.release(reservation).await;
    }
    let model = MODEL.to_owned();
    let again = ledger.reserve(&check_ctx(&model), estimate_usd).await;
    assert!(!again.is_rejected(), "released headroom must be usable again");
}

/// Settlement records the observed cost and frees the hold, so admission sees
/// the spend.
#[cfg_attr(alef, alef(skip))]
pub async fn settling_charges_the_observed_cost<L, F>(make: &F)
where
    L: BudgetLedger,
    F: Fn(Option<f64>) -> L,
{
    let estimate = 0.02;
    let actual = 0.01;
    let ledger = make(Some(estimate));
    let model = MODEL.to_owned();

    let reservation = ledger.reserve(&check_ctx(&model), estimate).await;
    assert!(!reservation.is_rejected(), "the first reservation must fit");
    ledger.settle(reservation, Some(actual), None).await;

    let spend = ledger.snapshot().global_spend_usd;
    assert!(
        (spend - actual).abs() < 1e-9,
        "settlement must record the observed cost, expected ${actual}, got ${spend}"
    );
    let next = ledger.reserve(&check_ctx(&model), estimate).await;
    assert!(
        next.is_rejected(),
        "recorded spend plus a new estimate exceeds the limit, so admission must reject"
    );
}

/// Settling without an observed cost charges the held estimate.
#[cfg_attr(alef, alef(skip))]
pub async fn settling_without_an_observation_charges_the_estimate<L, F>(make: &F)
where
    L: BudgetLedger,
    F: Fn(Option<f64>) -> L,
{
    let estimate = 0.03;
    let ledger = make(None);
    let model = MODEL.to_owned();

    let reservation = ledger.reserve(&check_ctx(&model), estimate).await;
    assert!(!reservation.is_rejected(), "an unlimited ledger must admit");
    ledger.settle(reservation, None, None).await;

    let spend = ledger.snapshot().global_spend_usd;
    assert!(
        (spend - estimate).abs() < 1e-9,
        "settle without an observation must charge the estimate, expected ${estimate}, got ${spend}"
    );
}

/// Releasing a reservation records nothing and returns its headroom.
#[cfg_attr(alef, alef(skip))]
pub async fn releasing_returns_the_headroom<L, F>(make: &F)
where
    L: BudgetLedger,
    F: Fn(Option<f64>) -> L,
{
    let estimate = 0.02;
    let ledger = make(Some(estimate));
    let model = MODEL.to_owned();

    let reservation = ledger.reserve(&check_ctx(&model), estimate).await;
    assert!(!reservation.is_rejected(), "the first reservation must fit");
    let blocked = ledger.reserve(&check_ctx(&model), estimate).await;
    assert!(blocked.is_rejected(), "the held estimate must block a second call");

    ledger.release(reservation).await;
    let spend = ledger.snapshot().global_spend_usd;
    assert_eq!(spend, 0.0, "release must record no spend");
    let admitted = ledger.reserve(&check_ctx(&model), estimate).await;
    assert!(!admitted.is_rejected(), "released headroom must be usable again");
}
