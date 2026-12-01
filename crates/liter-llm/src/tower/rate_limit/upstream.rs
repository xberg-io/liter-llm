//! What a provider reports about its own limits, read from response headers.
//!
//! Provider replies carry the state of their per-key quota: how much of the
//! request and token allowance is left and when it resets.  [`ProviderQuota`]
//! reads the common `x-ratelimit-*` and `anthropic-ratelimit-*` families, and
//! [`observe_provider_headers`] records the report in a
//! [`RateLimitStore`](super::RateLimitStore) so later admissions respect it
//! instead of waiting for the provider's first 429.
//!
//! Response headers reach a tower layer once
//! [`LlmResponse`](crate::tower::types::LlmResponse) carries them (#519).  Until
//! then a caller that already holds them — a custom
//! [`HttpTransport`](crate::http::transport::HttpTransport) wrapper, for
//! example — records them through [`observe_provider_headers`].  The store
//! honours them on the next [`acquire`](super::RateLimitStore::acquire).

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use tokio::time::Instant;

use super::RateLimitExceeded;
use super::RateLimitStore;
use super::accounting::StoreWrite;
use crate::client::BoxStream;
use crate::error::{LiterLlmError, Result as LiterResult};
use crate::types::ChatCompletionChunk;

/// A limit the provider reported for itself, with what is left of it.
///
/// Every field is optional: a provider that omits a header leaves the
/// corresponding limit unknown, and a reply with no usable header produces no
/// report at all.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProviderQuota {
    /// Requests the provider allows in its window, when it reports one.
    pub limit_requests: Option<u32>,
    /// Requests the provider has left in its window.
    pub remaining_requests: Option<u32>,
    /// Tokens the provider allows in its window, when it reports one.
    pub limit_tokens: Option<u64>,
    /// Tokens the provider has left in its window.
    pub remaining_tokens: Option<u64>,
    /// How long until the provider's request window resets.
    ///
    /// Read from the reset headers when they carry a duration (`1s`, `6m0s`).
    /// An RFC 3339 timestamp, which Anthropic sends, is not read here.
    pub reset_requests: Option<Duration>,
    /// How long until the provider's token window resets, which can differ
    /// from the request window's reset.
    pub reset_tokens: Option<Duration>,
    /// How long the provider asked the caller to wait, from `Retry-After`.
    pub retry_after: Option<Duration>,
}

/// Longest delay a provider report can impose on admission.
///
/// Bounds a hostile or buggy header the same way
/// [`CooldownLayer::with_retry_after_bounds`](crate::tower::CooldownLayer::with_retry_after_bounds)
/// bounds the cooldown, so a provider cannot block a deployment indefinitely.
const MAX_UPSTREAM_WAIT: Duration = Duration::from_secs(3600);

impl ProviderQuota {
    /// Read a provider's limit headers.
    ///
    /// Recognises `Retry-After` and `retry-after-ms`, the OpenAI-style
    /// `x-ratelimit-limit-remaining-reset-requests/tokens` family and the
    /// Anthropic `anthropic-ratelimit-requests/tokens-*` family.  Returns
    /// `None` when no header yields a value, so a reply without limits leaves
    /// admission unchanged.
    #[must_use]
    pub fn from_headers(headers: &http::HeaderMap) -> Option<Self> {
        let quota = Self {
            limit_requests: first_u32(
                headers,
                &["x-ratelimit-limit-requests", "anthropic-ratelimit-requests-limit"],
            ),
            remaining_requests: first_u32(
                headers,
                &[
                    "x-ratelimit-remaining-requests",
                    "anthropic-ratelimit-requests-remaining",
                ],
            ),
            limit_tokens: first_u64(
                headers,
                &[
                    "x-ratelimit-limit-tokens",
                    "anthropic-ratelimit-tokens-limit",
                    "anthropic-ratelimit-input-tokens-limit",
                ],
            ),
            remaining_tokens: first_u64(
                headers,
                &[
                    "x-ratelimit-remaining-tokens",
                    "anthropic-ratelimit-tokens-remaining",
                    "anthropic-ratelimit-input-tokens-remaining",
                ],
            ),
            reset_requests: first_duration(
                headers,
                &["x-ratelimit-reset-requests", "anthropic-ratelimit-requests-reset"],
            ),
            reset_tokens: first_duration(
                headers,
                &[
                    "x-ratelimit-reset-tokens",
                    "anthropic-ratelimit-tokens-reset",
                    "anthropic-ratelimit-input-tokens-reset",
                ],
            ),
            retry_after: retry_after(headers),
        };
        (!quota.is_empty()).then_some(quota)
    }

    /// Whether the report carries nothing a store can act on.
    pub(crate) fn is_empty(&self) -> bool {
        self.limit_requests.is_none()
            && self.remaining_requests.is_none()
            && self.limit_tokens.is_none()
            && self.remaining_tokens.is_none()
            && self.reset_requests.is_none()
            && self.reset_tokens.is_none()
            && self.retry_after.is_none()
    }
}

/// Record the limits `headers` report for `model` in `store`.
///
/// Later admissions for the model respect the report when the store implements
/// upstream state ([`InMemoryRateLimitStore`](super::InMemoryRateLimitStore)
/// does): a provider with no requests or tokens left rejects until its window
/// resets, and each admitted request or recorded token uses what is left.  A
/// store that keeps the default no-op `observe_upstream` accepts the call
/// without changing admission.
///
/// Successful-response headers reach this function once
/// [`LlmResponse`](crate::tower::types::LlmResponse) carries them (#519); until
/// then a caller holding a reply's headers passes them here.
///
/// # Errors
///
/// Returns the store's failure.  A reply with no usable header is a no-op.
#[cfg_attr(alef, alef(skip))]
pub async fn observe_provider_headers(
    store: &dyn RateLimitStore,
    model: &str,
    headers: &http::HeaderMap,
    window: Duration,
) -> Result<(), super::RateLimitStoreError> {
    let Some(quota) = ProviderQuota::from_headers(headers) else {
        return Ok(());
    };
    store.observe_upstream(&format!("model:{model}"), quota, window).await
}

/// Record `retry_after` for `key`, logging a store failure.
///
/// Called after the caller already holds the error, so a failed write has
/// nowhere to be returned; the error stands and the shortfall is logged.
pub(super) async fn observe_retry_after(
    store: Arc<dyn RateLimitStore>,
    key: String,
    retry_after: Duration,
    window: Duration,
) {
    let quota = ProviderQuota {
        retry_after: Some(retry_after),
        ..ProviderQuota::default()
    };
    if let Err(error) = store.observe_upstream(&key, quota, window).await {
        tracing::warn!(%error, "rate limit store: upstream retry-after not recorded");
    }
}

/// The first header in `names` whose value parses as `u32`.
fn first_u32(headers: &http::HeaderMap, names: &[&str]) -> Option<u32> {
    first(headers, names).and_then(|value| value.trim().parse().ok())
}

/// The first header in `names` whose value parses as `u64`.
fn first_u64(headers: &http::HeaderMap, names: &[&str]) -> Option<u64> {
    first(headers, names).and_then(|value| value.trim().parse().ok())
}

/// The first header in `names` that is present and printable.
fn first<'a>(headers: &'a http::HeaderMap, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|name| headers.get(*name).and_then(|value| value.to_str().ok()))
}

/// The first header in `names` whose value parses as a quota duration.
fn first_duration(headers: &http::HeaderMap, names: &[&str]) -> Option<Duration> {
    names.iter().find_map(|name| {
        headers
            .get(*name)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_quota_duration)
    })
}

/// Read a provider's `Retry-After`, preferring whole seconds over milliseconds.
fn retry_after(headers: &http::HeaderMap) -> Option<Duration> {
    headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::http::retry::parse_retry_after)
        .or_else(|| first_u64(headers, &["retry-after-ms"]).map(Duration::from_millis))
        .map(|delay| delay.min(MAX_UPSTREAM_WAIT))
}

/// Parse a quota reset duration such as `1s`, `600ms` or `6m0s`.
///
/// Returns `None` for a timestamp or any other format, leaving the reset
/// unknown rather than guessing.
fn parse_quota_duration(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut chars = value.chars().peekable();
    let mut total = 0.0;
    let mut saw_unit = false;
    while chars.peek().is_some() {
        let mut number = String::new();
        while let Some(character) = chars
            .peek()
            .copied()
            .filter(|character| character.is_ascii_digit() || *character == '.')
        {
            number.push(character);
            chars.next();
        }
        if number.is_empty() {
            return None;
        }
        let amount: f64 = number.parse().ok()?;
        let Some(unit) = chars.next() else {
            // ~keep A bare number is seconds, as the reset headers report it when
            // ~keep the provider omits a unit.
            total += amount;
            saw_unit = true;
            break;
        };
        let seconds = match unit {
            'n' if chars.peek() == Some(&'s') => {
                chars.next();
                1e-9
            }
            'u' if chars.peek() == Some(&'s') => {
                chars.next();
                1e-6
            }
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                1e-3
            }
            'm' => 60.0,
            's' => 1.0,
            'h' => 3600.0,
            _ => return None,
        };
        total += amount * seconds;
        saw_unit = true;
    }
    if !saw_unit || !total.is_finite() || total < 0.0 {
        return None;
    }
    // ~keep Cap before converting: `from_secs_f64` panics on a value that overflows
    // ~keep `Duration`, and a header may carry an arbitrarily large finite number.
    Some(Duration::from_secs_f64(total.min(MAX_UPSTREAM_WAIT.as_secs_f64())))
}

/// What a provider last reported about one key, and what is left of it.
///
/// The report is keyed by the store key alone, not by window: a provider speaks
/// about one key's quota, and every layer admitting that key must see it.
#[derive(Debug, Default)]
pub(super) struct UpstreamWindow {
    limit_requests: Option<u32>,
    remaining_requests: Option<u32>,
    limit_tokens: Option<u64>,
    remaining_tokens: Option<u64>,
    /// When the reported request window resets.
    requests_reset_at: Option<Instant>,
    /// When the reported token window resets, which can differ from the
    /// request window's reset.
    tokens_reset_at: Option<Instant>,
    /// When the reported request allowance is used up.
    requests_blocked_until: Option<Instant>,
    /// When the reported token allowance is used up.
    tokens_blocked_until: Option<Instant>,
    /// When an explicit `Retry-After` ends.
    retry_after_until: Option<Instant>,
}

impl UpstreamWindow {
    /// Apply a provider report.
    pub(super) fn apply(&mut self, quota: ProviderQuota, window: Duration, now: Instant) {
        if let Some(limit) = quota.limit_requests {
            self.limit_requests = Some(limit);
        }
        if let Some(limit) = quota.limit_tokens {
            self.limit_tokens = Some(limit);
        }
        if let Some(remaining) = quota.remaining_requests {
            let reset_at = now + quota.reset_requests.unwrap_or(window).min(MAX_UPSTREAM_WAIT);
            self.remaining_requests = Some(remaining);
            self.requests_reset_at = Some(reset_at);
            self.requests_blocked_until = (remaining == 0).then_some(reset_at);
        }
        if let Some(remaining) = quota.remaining_tokens {
            let reset_at = now + quota.reset_tokens.unwrap_or(window).min(MAX_UPSTREAM_WAIT);
            self.remaining_tokens = Some(remaining);
            self.tokens_reset_at = Some(reset_at);
            self.tokens_blocked_until = (remaining == 0).then_some(reset_at);
        }
        if let Some(retry_after) = quota.retry_after {
            let until = now + retry_after.min(MAX_UPSTREAM_WAIT);
            self.retry_after_until = Some(self.retry_after_until.map_or(until, |current| current.max(until)));
        }
    }

    /// When the request window resets, falling back to the layer's window.
    fn requests_reset_or(&self, window: Duration, now: Instant) -> Instant {
        self.requests_reset_at.unwrap_or(now + window.min(MAX_UPSTREAM_WAIT))
    }

    /// When the token window resets, falling back to the layer's window.
    fn tokens_reset_or(&self, window: Duration, now: Instant) -> Instant {
        self.tokens_reset_at.unwrap_or(now + window.min(MAX_UPSTREAM_WAIT))
    }

    /// The cap a request rejection names.
    fn request_cap(&self) -> RateLimitExceeded {
        self.limit_requests
            .map_or(RateLimitExceeded::Upstream, |limit| RateLimitExceeded::Requests {
                limit,
            })
    }

    /// The cap a token rejection names.
    fn token_cap(&self) -> RateLimitExceeded {
        self.limit_tokens
            .map_or(RateLimitExceeded::Upstream, |limit| RateLimitExceeded::Tokens { limit })
    }

    /// Forget an elapsed reset and an expired block.
    pub(super) fn refresh(&mut self, now: Instant) {
        if self.retry_after_until.is_some_and(|until| now >= until) {
            self.retry_after_until = None;
        }
        if self.requests_reset_at.is_some_and(|reset| now >= reset) {
            self.requests_reset_at = None;
            self.remaining_requests = None;
            self.requests_blocked_until = None;
        }
        if self.tokens_reset_at.is_some_and(|reset| now >= reset) {
            self.tokens_reset_at = None;
            self.remaining_tokens = None;
            self.tokens_blocked_until = None;
        }
    }

    /// The rejection this report imposes, with the cap it names.
    ///
    /// With several blocks active the latest end wins, naming the dimension it
    /// belongs to; an explicit wait names [`RateLimitExceeded::Upstream`].
    pub(super) fn rejection(&self, now: Instant) -> Option<(RateLimitExceeded, Duration)> {
        let candidates = [
            self.retry_after_until.map(|until| (until, RateLimitExceeded::Upstream)),
            self.requests_blocked_until.map(|until| (until, self.request_cap())),
            self.tokens_blocked_until.map(|until| (until, self.token_cap())),
        ];
        let (until, exceeded) = candidates.into_iter().flatten().max_by_key(|(until, _)| *until)?;
        let remaining = until.saturating_duration_since(now);
        (!remaining.is_zero()).then_some((exceeded, remaining))
    }

    /// Use one request of what the provider reported.
    pub(super) fn consume_request(&mut self, window: Duration, now: Instant) {
        let Some(remaining) = self.remaining_requests.as_mut() else {
            return;
        };
        *remaining = remaining.saturating_sub(1);
        if *remaining != 0 {
            return;
        }
        self.requests_blocked_until = Some(self.requests_reset_or(window, now));
    }

    /// Use `tokens` of what the provider reported.
    pub(super) fn consume_tokens(&mut self, tokens: u64, window: Duration, now: Instant) {
        let Some(remaining) = self.remaining_tokens.as_mut() else {
            return;
        };
        *remaining = remaining.saturating_sub(tokens);
        if *remaining != 0 {
            return;
        }
        self.tokens_blocked_until = Some(self.tokens_reset_or(window, now));
    }
}

/// Stream adapter that records a mid-stream error's `Retry-After`.
///
/// A rate-limit event inside a chat stream arrives as an `Err` item after the
/// call already returned, so the layer records it here to keep the next
/// admission honest.
pub(super) struct QuotaObservingStream {
    inner: BoxStream<'static, LiterResult<ChatCompletionChunk>>,
    store: Arc<dyn RateLimitStore>,
    key: String,
    window: Duration,
    runtime: Option<tokio::runtime::Handle>,
    settling: Option<StoreWrite>,
    done: bool,
}

impl QuotaObservingStream {
    pub(super) fn new(
        inner: BoxStream<'static, LiterResult<ChatCompletionChunk>>,
        store: Arc<dyn RateLimitStore>,
        key: String,
        window: Duration,
        runtime: Option<tokio::runtime::Handle>,
    ) -> Self {
        Self {
            inner,
            store,
            key,
            window,
            runtime,
            settling: None,
            done: false,
        }
    }

    /// Start recording the delay an error item carries.
    fn observe(&mut self, error: &LiterLlmError) {
        let Some(retry_after) = error.retry_after() else {
            return;
        };
        let write = Box::pin(observe_retry_after(
            Arc::clone(&self.store),
            self.key.clone(),
            retry_after,
            self.window,
        ));
        self.settling = Some(StoreWrite::start(write, self.runtime.as_ref()));
    }
}

impl Stream for QuotaObservingStream {
    type Item = LiterResult<ChatCompletionChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(write) = this.settling.as_mut() {
                match write.poll_commit(cx) {
                    Poll::Ready(()) => this.settling = None,
                    Poll::Pending => return Poll::Pending,
                }
            }
            if this.done {
                return Poll::Ready(None);
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(None) => {
                    this.done = true;
                    if this.settling.is_some() {
                        continue;
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Err(error))) => {
                    this.observe(&error);
                    return Poll::Ready(Some(Err(error)));
                }
                item => return item,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> http::HeaderMap {
        let mut headers = http::HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, http::HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn reads_the_openai_request_and_token_families() {
        let quota = ProviderQuota::from_headers(&headers(&[
            ("x-ratelimit-limit-requests", "500"),
            ("x-ratelimit-remaining-requests", "12"),
            ("x-ratelimit-limit-tokens", "200000"),
            ("x-ratelimit-remaining-tokens", "1500"),
            ("x-ratelimit-reset-requests", "6m0s"),
        ]))
        .expect("the headers carry a quota");
        assert_eq!(quota.limit_requests, Some(500));
        assert_eq!(quota.remaining_requests, Some(12));
        assert_eq!(quota.limit_tokens, Some(200_000));
        assert_eq!(quota.remaining_tokens, Some(1_500));
        assert_eq!(quota.reset_requests, Some(Duration::from_secs(360)));
        assert_eq!(quota.reset_tokens, None);
        assert_eq!(quota.retry_after, None);
    }

    #[test]
    fn reads_the_anthropic_families() {
        let quota = ProviderQuota::from_headers(&headers(&[
            ("anthropic-ratelimit-requests-limit", "4000"),
            ("anthropic-ratelimit-requests-remaining", "0"),
            ("anthropic-ratelimit-input-tokens-limit", "400000"),
            ("anthropic-ratelimit-input-tokens-remaining", "2500"),
            ("anthropic-ratelimit-requests-reset", "30s"),
        ]))
        .expect("the headers carry a quota");
        assert_eq!(quota.limit_requests, Some(4000));
        assert_eq!(quota.remaining_requests, Some(0));
        assert_eq!(quota.limit_tokens, Some(400_000));
        assert_eq!(quota.remaining_tokens, Some(2_500));
        assert_eq!(quota.reset_requests, Some(Duration::from_secs(30)));
        assert_eq!(quota.reset_tokens, None);
    }

    #[test]
    fn an_invalid_value_is_ignored_rather_than_guessed() {
        let quota = ProviderQuota::from_headers(&headers(&[
            ("x-ratelimit-remaining-requests", "not-a-number"),
            ("x-ratelimit-reset-requests", "tomorrow"),
        ]));
        assert_eq!(quota, None, "an unusable header must not produce a report");
    }

    #[test]
    fn an_absent_header_produces_no_report() {
        assert_eq!(ProviderQuota::from_headers(&http::HeaderMap::new()), None);
    }

    #[test]
    fn retry_after_prefers_seconds_and_falls_back_to_milliseconds() {
        assert_eq!(
            ProviderQuota::from_headers(&headers(&[("retry-after", "12")])).and_then(|quota| quota.retry_after),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            ProviderQuota::from_headers(&headers(&[("retry-after-ms", "1500")])).and_then(|quota| quota.retry_after),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn a_hostile_reset_is_clamped() {
        let quota = ProviderQuota::from_headers(&headers(&[("x-ratelimit-reset-requests", "1000h")]))
            .expect("the header is a duration");
        assert_eq!(quota.reset_requests, Some(MAX_UPSTREAM_WAIT));
    }

    #[test]
    fn an_astronomically_large_reset_is_clamped_without_panicking() {
        let quota =
            ProviderQuota::from_headers(&headers(&[("x-ratelimit-reset-requests", "99999999999999999999999s")]))
                .expect("the header is a duration");
        assert_eq!(quota.reset_requests, Some(MAX_UPSTREAM_WAIT));
    }

    #[test]
    fn request_and_token_resets_are_kept_apart() {
        let quota = ProviderQuota::from_headers(&headers(&[
            ("x-ratelimit-reset-requests", "1s"),
            ("x-ratelimit-reset-tokens", "6m0s"),
        ]))
        .expect("the headers carry resets");
        assert_eq!(quota.reset_requests, Some(Duration::from_secs(1)));
        assert_eq!(quota.reset_tokens, Some(Duration::from_secs(360)));
    }
}
