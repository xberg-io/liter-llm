use std::sync::OnceLock;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

/// The longest server-requested delay a retry honours, whatever the policy's cap.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(60);

/// The HTTP-level retry and back-off policy.
///
/// Distinct from [`crate::tower::RetryPolicy`], which classifies a finished call for a
/// fallback chain. This policy decides how the HTTP layer retries one request: the delay
/// between attempts and the statuses worth retrying.
///
/// Pass a policy to [`ClientConfigBuilder::http_retry_policy`](crate::ClientConfigBuilder::http_retry_policy).
/// The default is the behavior the crate has always had: exponential from 1 s, capped at
/// 30 s, jittered, retrying 429, 500, 502, 503, 504 and 529.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(alef, alef(skip))]
#[non_exhaustive]
pub struct HttpRetryPolicy {
    /// The delay before the first retry; doubles per attempt.
    pub base_delay: Duration,
    /// The cap on the exponential delay, before jitter.
    pub max_delay: Duration,
    /// Whether to spread each delay over `[0.5 * delay, delay]`.
    ///
    /// A server-requested `Retry-After` delay is never jittered. Turn jitter off
    /// for deterministic timing in a test.
    pub jitter: bool,
    /// The HTTP statuses worth retrying.
    pub retryable_statuses: Vec<u16>,
}

impl Default for HttpRetryPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            jitter: true,
            // ~keep 529 is Anthropic's non-standard "Overloaded" status (not in the IANA HTTP
            // status registry), used the same way other providers use 429/503: back off and retry.
            retryable_statuses: vec![429, 500, 502, 503, 504, 529],
        }
    }
}

/// The default policy, shared by every caller that does not set one.
pub(crate) fn default_retry_policy() -> &'static HttpRetryPolicy {
    static POLICY: OnceLock<HttpRetryPolicy> = OnceLock::new();
    POLICY.get_or_init(HttpRetryPolicy::default)
}

impl HttpRetryPolicy {
    /// The default policy.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the delay before the first retry (default: 1 s).
    #[must_use]
    pub fn with_base_delay(mut self, base_delay: Duration) -> Self {
        self.base_delay = base_delay;
        self
    }

    /// Set the cap on the exponential delay, before jitter (default: 30 s).
    #[must_use]
    pub fn with_max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Enable or disable jitter (default: enabled).
    #[must_use]
    pub fn with_jitter(mut self, jitter: bool) -> Self {
        self.jitter = jitter;
        self
    }

    /// Replace the set of retryable statuses.
    #[must_use]
    pub fn with_retryable_statuses(mut self, statuses: impl IntoIterator<Item = u16>) -> Self {
        self.retryable_statuses = statuses.into_iter().collect();
        self
    }

    /// Determine whether to retry based on status code and attempt number.
    ///
    /// Returns `Some(delay)` if the request should be retried, `None` otherwise.
    ///
    /// When `retry_after` is provided (parsed from the `Retry-After` response
    /// header) it takes precedence over exponential backoff for 429 and 529
    /// and 503 responses.
    ///
    /// Exponential backoff includes jitter, when the policy enables it, to prevent
    /// thundering-herd effects when multiple clients retry simultaneously.
    pub fn should_retry(
        &self,
        status: u16,
        attempt: u32,
        max_retries: u32,
        retry_after: Option<Duration>,
    ) -> Option<Duration> {
        if attempt >= max_retries {
            return None;
        }

        if !self.retryable_statuses.contains(&status) {
            return None;
        }

        if matches!(status, 429 | 503 | 529)
            && let Some(server_delay) = retry_after
        {
            return Some(server_delay.min(RETRY_AFTER_CAP));
        }

        Some(self.backoff(attempt))
    }

    /// Determine whether to retry after a transport-level failure (connection
    /// reset, DNS failure, TLS handshake failure, connect timeout) rather than an HTTP
    /// status response.
    ///
    /// A request that timed out after the connection opened may have reached the server
    /// (`may_have_reached_server`), so it is never retried: the server may have the
    /// request and may still be working on it, and a second try would run it twice and
    /// stretch the caller's wait to `timeout * (max_retries + 1)`. A connect timeout
    /// never reached the server, so it is retried.
    ///
    /// No response was received, so there is no status code or `Retry-After`
    /// header to consult — this always falls back to the same jittered
    /// exponential backoff used for status retries.
    pub fn should_retry_transport_error(
        &self,
        may_have_reached_server: bool,
        attempt: u32,
        max_retries: u32,
    ) -> Option<Duration> {
        if may_have_reached_server || attempt >= max_retries {
            return None;
        }

        Some(self.backoff(attempt))
    }

    /// Jittered exponential backoff shared by status-based and transport-error retries.
    ///
    /// The delay starts at `base_delay`, doubles per attempt, is capped at `max_delay`,
    /// then jittered to `[0.5, 1.0]` of that value when `jitter` is on.
    fn backoff(&self, attempt: u32) -> Duration {
        let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let base_delay = self.base_delay.saturating_mul(factor);
        let capped = base_delay.min(self.max_delay);
        if self.jitter { jittered(capped) } else { capped }
    }
}

/// Determine whether to retry based on status code and attempt number, under the default policy.
///
/// Returns `Some(delay)` if the request should be retried, `None` otherwise.
#[cfg(test)]
pub fn should_retry(status: u16, attempt: u32, max_retries: u32, retry_after: Option<Duration>) -> Option<Duration> {
    default_retry_policy().should_retry(status, attempt, max_retries, retry_after)
}

/// Determine whether to retry after a transport-level failure, under the default policy.
#[cfg(test)]
pub fn should_retry_transport_error(may_have_reached_server: bool, attempt: u32, max_retries: u32) -> Option<Duration> {
    default_retry_policy().should_retry_transport_error(may_have_reached_server, attempt, max_retries)
}

/// Apply jitter to a retry delay.
///
/// Scales `delay` to a random value in `[0.5 * delay, 1.0 * delay]` using the
/// low-order bits of the system clock as a lightweight entropy source.
///
/// On `wasm32-unknown-unknown` `SystemTime::now()` panics with `unreachable`
/// (time is not implemented in the bare wasm target). On wasm we skip jitter
/// and return the delay unchanged — a deterministic exponential backoff is
/// acceptable for browser/SDK use.
#[cfg(not(target_arch = "wasm32"))]
fn jittered(delay: Duration) -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let jitter_factor = 0.5 + (f64::from(nanos % 1000) / 2000.0);
    delay.mul_f64(jitter_factor)
}

#[cfg(target_arch = "wasm32")]
fn jittered(delay: Duration) -> Duration {
    delay
}

/// Parse the value of a `Retry-After` header into a `Duration`.
///
/// The header may be:
/// - A non-negative integer (number of seconds to wait), or
/// - An HTTP-date (RFC 7231 format).
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let trimmed = value.trim();

    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }

    #[cfg(not(target_arch = "wasm32"))]
    if let Ok(deadline) = httpdate::parse_http_date(trimmed) {
        return deadline.duration_since(SystemTime::now()).ok();
    }

    tracing::warn!(
        retry_after = trimmed,
        "invalid Retry-After header; falling back to exponential backoff"
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_on_529_overloaded() {
        // ~keep Regression test for #50: Anthropic's 529 "Overloaded" was not in the
        // retryable status set at all, so it was never retried.
        assert!(should_retry(529, 0, 3, None).is_some());
        assert!(should_retry(529, 2, 3, None).is_some());
        assert!(
            should_retry(529, 3, 3, None).is_none(),
            "must still respect max_retries"
        );
    }

    #[test]
    fn retry_after_header_respected_on_529() {
        // ~keep Regression test for #50: Retry-After was only honored for 429, so a
        // 529 response with a server-provided delay fell through to blind exponential
        // backoff instead of the delay the server actually asked for.
        let server_delay = Duration::from_secs(17);
        let delay = should_retry(529, 0, 3, Some(server_delay)).expect("should retry on 529 with Retry-After");
        assert_eq!(delay, server_delay);
    }

    #[test]
    fn retry_after_header_respected_on_503() {
        let server_delay = Duration::from_secs(3);
        assert_eq!(should_retry(503, 0, 3, Some(server_delay)), Some(server_delay));
    }

    #[test]
    fn retry_after_still_capped_at_60s_on_529() {
        let server_delay = Duration::from_secs(999);
        let delay = should_retry(529, 0, 3, Some(server_delay)).expect("should retry on 529 with Retry-After");
        assert_eq!(delay, Duration::from_secs(60));
    }

    #[test]
    fn retry_after_still_ignored_on_500() {
        // ~keep Unchanged prior behavior: a generic 5xx does not honor Retry-After,
        // only the explicit throttling signals (429, 529) do.
        let server_delay = Duration::from_secs(42);
        let delay = should_retry(500, 0, 3, Some(server_delay)).expect("should retry on 500");
        assert!(
            delay < server_delay,
            "500 must fall back to exponential backoff, not the server delay"
        );
    }

    #[test]
    fn should_retry_transport_error_respects_max_retries() {
        assert!(should_retry_transport_error(false, 0, 3).is_some());
        assert!(should_retry_transport_error(false, 2, 3).is_some());
        assert!(should_retry_transport_error(false, 3, 3).is_none());
    }

    #[test]
    fn should_retry_transport_error_none_when_retries_disabled() {
        assert!(should_retry_transport_error(false, 0, 0).is_none());
    }

    #[test]
    fn should_retry_transport_error_refuses_an_attempt_that_may_have_reached_the_server() {
        assert!(
            should_retry_transport_error(true, 0, 3).is_none(),
            "an attempt that may have reached the server is not retried, even with retries left"
        );
        assert!(should_retry_transport_error(true, 0, 0).is_none());
        assert!(
            should_retry_transport_error(false, 0, 3).is_some(),
            "the same attempt that never reached the server is retried"
        );
    }

    #[test]
    fn a_custom_policy_uses_its_own_base_and_cap() {
        let policy = HttpRetryPolicy::new()
            .with_base_delay(Duration::from_millis(10))
            .with_max_delay(Duration::from_millis(15))
            .with_jitter(false);

        assert_eq!(policy.should_retry(500, 0, 3, None), Some(Duration::from_millis(10)));
        assert_eq!(
            policy.should_retry(500, 1, 3, None),
            Some(Duration::from_millis(15)),
            "the cap must bound the doubled delay"
        );
    }

    #[test]
    fn a_custom_policy_retries_only_its_own_statuses() {
        let policy = HttpRetryPolicy::new().with_retryable_statuses([599]);

        assert!(policy.should_retry(599, 0, 3, None).is_some());
        assert!(
            policy.should_retry(503, 0, 3, None).is_none(),
            "a status outside the set must not be retried"
        );
    }

    #[test]
    fn a_custom_policy_keeps_the_retry_after_cap() {
        let policy = HttpRetryPolicy::new();
        let delay = policy
            .should_retry(429, 0, 3, Some(Duration::from_secs(999)))
            .expect("retry on 429");
        assert_eq!(delay, RETRY_AFTER_CAP);
    }
}
