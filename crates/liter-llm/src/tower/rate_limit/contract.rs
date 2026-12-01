//! Conformance checks every [`RateLimitStore`] implementation must satisfy.

use std::time::Duration;

use super::{RateLimitDecision, RateLimitExceeded, RateLimitLimits, RateLimitStore};

/// Window the request and token checks use.
const CONTRACT_WINDOW: Duration = Duration::from_secs(3600);

/// Run the sequential conformance checks every [`RateLimitStore`]
/// implementation must satisfy.
///
/// Pass a fresh, empty store, or one whose `contract/*` keys hold nothing yet:
/// the checks leave counted requests, tokens, and spend behind, so a second run
/// against the same untouched store fails its first assertions.
///
/// The checks run one call at a time.  They pin the counter semantics — window
/// keys, rejection not consuming capacity, token and spend accounting — and say
/// nothing about concurrency: a store whose read-check-write is not atomic can
/// pass them and still admit two simultaneous requests under a cap of one.
/// Test atomic admission and window rollover with concurrent callers yourself.
///
/// # Panics
///
/// Panics with the violated rule when `store` does not conform, or when it
/// reports a backend error — the checks require a reachable backend.  Suitable
/// for a test that pins a custom store's behavior.
///
/// # Example
///
/// ```rust
/// use liter_llm::tower::{InMemoryRateLimitStore, assert_rate_limit_store_contract};
///
/// #[tokio::test]
/// async fn my_store_conforms() {
///     let store = InMemoryRateLimitStore::new();
///     assert_rate_limit_store_contract(&store).await;
/// }
/// ```
#[cfg_attr(alef, alef(skip))]
pub async fn assert_rate_limit_store_contract(store: &dyn RateLimitStore) {
    assert_request_windows(store).await;
    assert_token_window(store).await;
    assert_spend_windows(store).await;
}

/// Requests count against `(key, window)`, a rejection consumes no capacity, and
/// distinct keys and windows keep independent counters.
async fn assert_request_windows(store: &dyn RateLimitStore) {
    let limits = RateLimitLimits {
        requests: Some(2),
        tokens: None,
    };

    for attempt in 1..=2 {
        let decision = expect_decision(store, "contract/requests", limits).await;
        assert_eq!(
            decision,
            RateLimitDecision::Admit,
            "acquire #{attempt} under a 2-request cap must be admitted"
        );
    }
    let rejected = expect_decision(store, "contract/requests", limits).await;
    assert_rejected(
        rejected,
        RateLimitExceeded::Requests { limit: 2 },
        "a third acquire against a 2-request window must reject with the request cap",
    );

    // ~keep A store that counts a rejected attempt would pass the checks above
    // ~keep and then reject a request it still has room for.
    let after_rejection = expect_decision(
        store,
        "contract/requests",
        RateLimitLimits {
            requests: Some(3),
            tokens: None,
        },
    )
    .await;
    assert_eq!(
        after_rejection,
        RateLimitDecision::Admit,
        "a rejected acquire must not consume capacity: two admitted requests leave room under a 3-request cap"
    );

    let other_key = expect_decision(store, "contract/other-key", limits).await;
    assert_eq!(other_key, RateLimitDecision::Admit, "keys must not share a window");

    let other_window = expect_decision_with_window(store, "contract/requests", limits, Duration::from_secs(60)).await;
    assert_eq!(
        other_window,
        RateLimitDecision::Admit,
        "one key used with two windows must be two independent counters"
    );
}

/// Recorded tokens count against the token cap, only for the window they were
/// recorded into, and `record` never creates the window it would add to.
async fn assert_token_window(store: &dyn RateLimitStore) {
    let limits = RateLimitLimits {
        requests: None,
        tokens: Some(10),
    };
    let short_window = Duration::from_secs(60);

    let first = expect_decision(store, "contract/tokens", limits).await;
    assert_eq!(
        first,
        RateLimitDecision::Admit,
        "the first acquire against a token cap must be admitted"
    );
    // ~keep A second duration for the same key gives the token write somewhere
    // ~keep else to leak; without it, a store that charges every window passes.
    let other_window = expect_decision_with_window(store, "contract/tokens", limits, short_window).await;
    assert_eq!(
        other_window,
        RateLimitDecision::Admit,
        "one key used with two windows must keep two token counters"
    );

    store
        .record("contract/tokens", 10, CONTRACT_WINDOW)
        .await
        .expect("the contract check requires a reachable backend");
    let token_rejection = expect_decision(store, "contract/tokens", limits).await;
    assert_rejected(
        token_rejection,
        RateLimitExceeded::Tokens { limit: 10 },
        "record must add tokens that count against the token cap",
    );
    let uncharged_window = expect_decision_with_window(store, "contract/tokens", limits, short_window).await;
    assert_eq!(
        uncharged_window,
        RateLimitDecision::Admit,
        "record must charge only the window it was given, not every window of the key"
    );

    let orphans = RateLimitLimits {
        requests: None,
        tokens: Some(5),
    };
    store
        .record("contract/orphan", 1_000, CONTRACT_WINDOW)
        .await
        .expect("the contract check requires a reachable backend");
    let orphan = expect_decision(store, "contract/orphan", orphans).await;
    assert_eq!(
        orphan,
        RateLimitDecision::Admit,
        "record must not create a window: it is a no-op for an unknown key"
    );
}

/// `observe` adds spend, `0.0` only reads it, and `(key, window)` keeps durations
/// apart — including two that differ by less than a second.
async fn assert_spend_windows(store: &dyn RateLimitStore) {
    let thresholds = |spend: f64, expected: f64, rule: &str| {
        assert!((spend - expected).abs() < 1e-12, "{rule}, got ${spend}");
    };

    let first = expect_spend(store, "contract/spend", 0.5, CONTRACT_WINDOW).await;
    thresholds(first, 0.5, "observe must return the accumulated spend");
    let grown = expect_spend(store, "contract/spend", 0.25, CONTRACT_WINDOW).await;
    thresholds(grown, 0.75, "observe must add to the accumulated spend");
    let read = expect_spend(store, "contract/spend", 0.0, CONTRACT_WINDOW).await;
    thresholds(read, 0.75, "observe with zero usd must read without adding");

    let other_window = expect_spend(store, "contract/spend", 0.0, Duration::from_secs(60)).await;
    thresholds(
        other_window,
        0.0,
        "spend windows of different lengths must not share a counter",
    );
    let subsecond_window = expect_spend(
        store,
        "contract/spend",
        0.0,
        CONTRACT_WINDOW + Duration::from_millis(500),
    )
    .await;
    thresholds(
        subsecond_window,
        0.0,
        "spend windows differing by less than a second must not share a counter",
    );
}

/// Acquire against `key`'s [`CONTRACT_WINDOW`], panicking on a backend error.
async fn expect_decision(store: &dyn RateLimitStore, key: &str, limits: RateLimitLimits) -> RateLimitDecision {
    expect_decision_with_window(store, key, limits, CONTRACT_WINDOW).await
}

/// Acquire against `key`'s `window`, panicking on a backend error.
async fn expect_decision_with_window(
    store: &dyn RateLimitStore,
    key: &str,
    limits: RateLimitLimits,
    window: Duration,
) -> RateLimitDecision {
    store
        .acquire(key, limits, window)
        .await
        .expect("the contract check requires a reachable backend")
}

/// Add `usd` to `key`'s `window` and return the total, panicking on a backend
/// error.
async fn expect_spend(store: &dyn RateLimitStore, key: &str, usd: f64, window: Duration) -> f64 {
    store
        .observe(key, usd, window)
        .await
        .expect("the contract check requires a reachable backend")
}

/// Assert that `decision` rejects for `exceeded`, naming the cap that was reached.
fn assert_rejected(decision: RateLimitDecision, exceeded: RateLimitExceeded, context: &str) {
    let RateLimitDecision::Reject {
        exceeded: actual,
        retry_after,
    } = decision
    else {
        panic!("{context}: expected a rejection, got {decision:?}");
    };
    assert_eq!(
        actual, exceeded,
        "{context}: the rejection must name the cap that was reached"
    );
    // ~keep The delay is a wait, not a property of the window: a store may report
    // ~keep the full window or only what is left of it, so only the bounds are checked.
    assert!(
        !retry_after.is_zero() && retry_after <= CONTRACT_WINDOW,
        "{context}: retry_after {retry_after:?} must be a positive wait within the {CONTRACT_WINDOW:?} window"
    );
}
