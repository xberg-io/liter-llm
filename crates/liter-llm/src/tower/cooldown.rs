//! Deployment cooldown middleware.
//!
//! [`CooldownLayer`] wraps a service and implements a cooldown period after
//! transient errors.  When the inner service returns a transient error (as
//! determined by [`LiterLlmError::is_transient`]), the service is marked as
//! cooling down for a configurable duration.  During the cooldown period,
//! incoming requests are immediately rejected with
//! [`LiterLlmError::ServiceUnavailable`] without calling the inner service.
//!
//! # Upstream `Retry-After`
//!
//! A transient error can carry the delay the provider asked for (for example
//! the `Retry-After` header of a 429 or 503, parsed into
//! [`LiterLlmError::retry_after`]).  The cooldown then ends after that delay,
//! clamped to the layer's bounds, instead of after the fixed duration: a
//! provider that asks for 120 s is honoured, and one that reports a buggy or
//! hostile value cannot block the deployment past the maximum.  An error with
//! no delay falls back to the configured duration.
//!
//! The configured duration is also the default minimum, so accepting a shorter
//! provider delay is opt-in through [`CooldownLayer::with_retry_after_bounds`].

use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tower::{Layer, Service};

use super::types::{LlmRequest, LlmResponse};
use crate::client::BoxFuture;
use crate::error::{LiterLlmError, Result};

/// The longest cooldown a provider's `Retry-After` can impose when the layer is
/// built with [`CooldownLayer::new`].
pub const DEFAULT_MAX_COOLDOWN: Duration = Duration::from_secs(300);

struct CooldownState {
    /// `None` when not cooling down, `Some(end)` while a cooldown is active.
    cooldown_until: Option<Instant>,
}

impl CooldownState {
    /// How much of an active cooldown is left, if any.
    fn remaining(&self, now: Instant) -> Option<Duration> {
        let remaining = self.cooldown_until?.saturating_duration_since(now);
        (!remaining.is_zero()).then_some(remaining)
    }

    /// Extend the cooldown to `until`, keeping a later existing end.
    ///
    /// Several calls can be in flight when the first failure arrives, so a
    /// later failure with a shorter delay must not cut a provider's wait short.
    fn extend(&mut self, until: Instant) {
        self.cooldown_until = Some(self.cooldown_until.map_or(until, |current| current.max(until)));
    }
}

/// Tower [`Layer`] that applies a cooldown period after transient errors.
#[cfg_attr(alef, alef(skip))]
pub struct CooldownLayer {
    duration: Duration,
    min: Duration,
    max: Duration,
}

impl CooldownLayer {
    /// Create a new cooldown layer.
    ///
    /// After a transient error, the wrapped service will reject all requests
    /// for `duration` before allowing traffic through again.  When the error
    /// carries an upstream `Retry-After`, the cooldown follows that delay
    /// instead, clamped to `duration` as the minimum and
    /// [`DEFAULT_MAX_COOLDOWN`] as the maximum.
    #[must_use]
    pub fn new(duration: Duration) -> Self {
        Self {
            duration,
            min: duration,
            max: duration.max(DEFAULT_MAX_COOLDOWN),
        }
    }

    /// Accept an upstream `Retry-After` outside the configured duration.
    ///
    /// `min` and `max` bound the delay a provider can impose.  A provider
    /// value below `min` or above `max` is clamped, so a missing or malformed
    /// header keeps the configured duration and a hostile one cannot block the
    /// deployment indefinitely.  `max` is raised to `min` when it is smaller.
    #[must_use]
    pub fn with_retry_after_bounds(mut self, min: Duration, max: Duration) -> Self {
        self.min = min;
        self.max = max.max(min);
        self
    }
}

impl<S> Layer<S> for CooldownLayer {
    type Service = CooldownService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CooldownService {
            inner,
            duration: self.duration,
            min: self.min,
            max: self.max,
            state: Arc::new(RwLock::new(CooldownState { cooldown_until: None })),
        }
    }
}

/// Tower service produced by [`CooldownLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct CooldownService<S> {
    inner: S,
    duration: Duration,
    min: Duration,
    max: Duration,
    state: Arc<RwLock<CooldownState>>,
}

impl<S: Clone> Clone for CooldownService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            duration: self.duration,
            min: self.min,
            max: self.max,
            state: Arc::clone(&self.state),
        }
    }
}

impl<S> Service<LlmRequest> for CooldownService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Send + Clone + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let state = Arc::clone(&self.state);
        let duration = self.duration;
        let min = self.min;
        let max = self.max;
        let mut inner = self.inner.clone();

        Box::pin(async move {
            {
                let now = Instant::now();
                let read = state.read().await;
                if let Some(remaining) = read.remaining(now) {
                    return Err(LiterLlmError::ServiceUnavailable {
                        message: format!(
                            "service is cooling down for {:.1}s after a transient error",
                            remaining.as_secs_f64()
                        ),
                        status: 503,
                        retry_after: Some(remaining),
                        upstream: None,
                    });
                }
                let expired = read.cooldown_until.is_some();
                drop(read);
                if expired {
                    let mut write = state.write().await;
                    if write.cooldown_until.is_some_and(|until| now >= until) {
                        write.cooldown_until = None;
                    }
                }
            }

            match inner.call(req).await {
                Ok(resp) => Ok(resp),
                Err(e) if e.is_transient() => {
                    // ~keep The configured duration is the fallback, unclamped: bounds
                    // ~keep apply only to a delay the provider supplied.
                    let cooldown = e.retry_after().map_or(duration, |delay| delay.clamp(min, max));
                    // ~keep A configured duration near `Duration::MAX` cannot be added to
                    // ~keep an instant; fall back to the default maximum instead of panicking.
                    let until = Instant::now()
                        .checked_add(cooldown)
                        .unwrap_or_else(|| Instant::now() + DEFAULT_MAX_COOLDOWN);
                    let mut write = state.write().await;
                    write.extend(until);
                    Err(e)
                }
                Err(e) => Err(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::tower::service::LlmService;
    use crate::tower::tests_common::{MockClient, chat_req};
    use crate::tower::types::LlmRequest;

    /// The delay a rejected call reports, in seconds.
    fn rejected_after(error: &LiterLlmError) -> f64 {
        let LiterLlmError::ServiceUnavailable { retry_after, .. } = error else {
            panic!("expected ServiceUnavailable, got {error:?}");
        };
        retry_after
            .expect("a cooldown rejection reports its remaining time")
            .as_secs_f64()
    }

    #[tokio::test]
    async fn passes_through_on_success() {
        let layer = CooldownLayer::new(Duration::from_secs(10));
        let inner = LlmService::new(MockClient::ok());
        let mut svc = layer.layer(inner);

        let resp = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
        assert!(resp.is_ok());
    }

    #[tokio::test]
    async fn enters_cooldown_after_transient_error() {
        let layer = CooldownLayer::new(Duration::from_secs(60));
        let inner = LlmService::new(MockClient::failing_timeout());
        let mut svc = layer.layer(inner);

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail");
        assert!(matches!(err, LiterLlmError::Timeout));

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should be in cooldown");
        assert!(
            matches!(err, LiterLlmError::ServiceUnavailable { .. }),
            "expected ServiceUnavailable during cooldown, got {err:?}"
        );
    }

    #[tokio::test]
    async fn cooldown_expires_after_duration() {
        let layer = CooldownLayer::new(Duration::from_millis(0));
        let inner = LlmService::new(MockClient::failing_timeout());
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail");
        assert!(
            matches!(err, LiterLlmError::Timeout),
            "expected Timeout (cooldown expired), got {err:?}"
        );
    }

    #[tokio::test]
    async fn non_transient_error_does_not_trigger_cooldown() {
        let layer = CooldownLayer::new(Duration::from_secs(60));
        let inner = LlmService::new(MockClient::failing_auth());
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail with auth, not cooldown");
        assert!(
            matches!(err, LiterLlmError::BadRequest { .. }),
            "expected BadRequest (auth), not ServiceUnavailable, got {err:?}"
        );
    }

    /// A provider that asks for longer than the configured cooldown is honoured.
    #[tokio::test]
    async fn retry_after_longer_than_the_duration_extends_the_cooldown() {
        let layer = CooldownLayer::new(Duration::from_secs(1));
        let inner = LlmService::new(MockClient::failing_rate_limited_for(Duration::from_secs(120)));
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the first call fails with the provider's 429");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the provider's delay must keep the service cooling down");
        let remaining = rejected_after(&err);
        assert!(
            (119.0..=120.0).contains(&remaining),
            "expected about 120 s of cooldown from the upstream Retry-After, got {remaining}"
        );
    }

    /// The configured duration is the default minimum: a shorter provider delay
    /// does not shorten the cooldown unless the caller opts in.
    #[tokio::test]
    async fn retry_after_shorter_than_the_duration_keeps_the_minimum() {
        let layer = CooldownLayer::new(Duration::from_secs(60));
        let inner = LlmService::new(MockClient::failing_rate_limited_for(Duration::from_secs(2)));
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the first call fails with the provider's 429");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the configured minimum must keep the service cooling down");
        let remaining = rejected_after(&err);
        assert!(
            remaining > 55.0,
            "the 2 s provider delay must not shorten the 60 s cooldown, got {remaining}"
        );
    }

    /// Lowering the minimum is what turns a shorter provider delay into the
    /// cooldown.
    #[tokio::test]
    async fn retry_after_below_the_duration_is_honoured_when_the_minimum_allows_it() {
        let layer = CooldownLayer::new(Duration::from_secs(60))
            .with_retry_after_bounds(Duration::from_millis(1), Duration::from_secs(300));
        let inner = LlmService::new(MockClient::failing_rate_limited_for(Duration::from_millis(20)));
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the first call fails with the provider's 429");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the provider's short delay still starts a cooldown");
        let remaining = rejected_after(&err);
        assert!(
            remaining <= 0.05,
            "expected the 20 ms provider delay, not the 60 s configured duration, got {remaining}"
        );

        tokio::time::sleep(Duration::from_millis(40)).await;
        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the expired cooldown lets the call reach the failing client");
        assert!(
            matches!(err, LiterLlmError::RateLimited { .. }),
            "expected the inner 429 after the short cooldown expired, got {err:?}"
        );
    }

    /// A hostile or buggy header is bounded by the maximum.
    #[tokio::test]
    async fn retry_after_is_clamped_to_the_maximum() {
        let layer = CooldownLayer::new(Duration::from_secs(1));
        let inner = LlmService::new(MockClient::failing_rate_limited_for(Duration::from_secs(86_400)));
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the first call fails with the provider's 429");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the clamped cooldown must keep the service cooling down");
        let remaining = rejected_after(&err);
        assert!(
            remaining <= DEFAULT_MAX_COOLDOWN.as_secs_f64(),
            "a provider value above the maximum must be clamped to {}, got {remaining}",
            DEFAULT_MAX_COOLDOWN.as_secs_f64()
        );
        assert!(
            remaining > DEFAULT_MAX_COOLDOWN.as_secs_f64() - 1.0,
            "expected the full clamped maximum, got {remaining}"
        );
    }

    /// The rejection counts down from the chosen end, not from the start.
    #[tokio::test]
    async fn rejection_reports_the_time_left_from_the_chosen_end() {
        let layer = CooldownLayer::new(Duration::from_millis(200));
        let inner = LlmService::new(MockClient::failing_timeout());
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail");

        tokio::time::sleep(Duration::from_millis(80)).await;
        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should be in cooldown");
        let remaining = rejected_after(&err);
        assert!(
            remaining > 0.05 && remaining <= 0.2,
            "expected the time left from the cooldown end, got {remaining}"
        );
    }

    /// The configured duration is not subject to the provider bounds.
    #[tokio::test]
    async fn absent_retry_after_keeps_a_duration_outside_the_bounds() {
        let layer = CooldownLayer::new(Duration::from_secs(60))
            .with_retry_after_bounds(Duration::from_secs(1), Duration::from_secs(30));
        let inner = LlmService::new(MockClient::failing_timeout());
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should be in cooldown");
        let remaining = rejected_after(&err);
        assert!(
            remaining > 55.0,
            "the configured 60 s must not be clamped to the 30 s provider maximum, got {remaining}"
        );
    }

    /// A later failure with a shorter delay keeps the later end.
    #[test]
    fn extending_a_cooldown_never_shortens_it() {
        let now = Instant::now();
        let mut state = CooldownState { cooldown_until: None };
        state.extend(now + Duration::from_secs(120));
        state.extend(now + Duration::from_secs(60));
        assert_eq!(
            state.cooldown_until,
            Some(now + Duration::from_secs(120)),
            "a concurrent shorter failure must not cut the provider's wait short"
        );
    }

    /// A configured duration that cannot be added to an instant does not panic.
    #[tokio::test]
    async fn an_overflowing_duration_does_not_panic() {
        let layer = CooldownLayer::new(Duration::MAX);
        let inner = LlmService::new(MockClient::failing_timeout());
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("should fail without panicking");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the bounded fallback still cools the service down");
        assert!(
            matches!(err, LiterLlmError::ServiceUnavailable { .. }),
            "expected a bounded cooldown rather than a panic, got {err:?}"
        );
    }

    /// An error with no upstream delay keeps the configured cooldown.
    #[tokio::test]
    async fn absent_retry_after_falls_back_to_the_duration() {
        let layer = CooldownLayer::new(Duration::from_millis(30));
        let inner = LlmService::new(MockClient::failing_rate_limited());
        let mut svc = layer.layer(inner);

        svc.call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the first call fails with a 429 that carries no delay");

        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the configured duration still starts a cooldown");
        let remaining = rejected_after(&err);
        assert!(
            remaining <= 0.03,
            "expected the configured 30 ms cooldown, got {remaining}"
        );

        tokio::time::sleep(Duration::from_millis(50)).await;
        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the expired cooldown lets the call reach the failing client");
        assert!(
            matches!(err, LiterLlmError::RateLimited { .. }),
            "expected the inner 429 after the configured cooldown expired, got {err:?}"
        );
    }
}
