//! Options that apply to a single call rather than the whole client.

use std::time::Duration;

/// Options for one call: a timeout, extra headers, a retry budget and an
/// idempotency key.
///
/// Build one with the `with_` methods and pass it to
/// [`LlmClient::chat_with`](crate::LlmClient::chat_with),
/// [`chat_stream_with`](crate::LlmClient::chat_stream_with) or
/// [`embed_with`](crate::LlmClient::embed_with):
///
/// ```
/// use std::time::Duration;
///
/// use liter_llm::CallOptions;
///
/// let options = CallOptions::new()
///     .with_timeout(Duration::from_secs(120))
///     .with_header("x-trace-id", "abc-123")
///     .with_idempotency_key("req-abc-123");
/// assert_eq!(options.timeout(), Some(Duration::from_secs(120)));
/// ```
///
/// Every option overrides the client-level setting for that call only. A
/// header set here takes precedence over a header the client sets by default,
/// but cannot replace an authentication header: a call that tries to set one
/// fails with [`LiterLlmError::InvalidHeader`](crate::LiterLlmError::InvalidHeader).
///
/// The same options travel on
/// [`LlmRequest`](crate::tower::types::LlmRequest) through
/// [`with_options`](crate::tower::types::LlmRequest::with_options), so a Tower
/// layer and the HTTP layer read one carrier. The idempotency key keeps its
/// existing home in
/// [`LlmRequest::idempotency_key`](crate::tower::types::LlmRequest::idempotency_key),
/// where [`IdempotencyLayer`](crate::tower::IdempotencyLayer) reads it.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct CallOptions {
    timeout: Option<Duration>,
    headers: Vec<(String, String)>,
    max_retries: Option<u32>,
    idempotency_key: Option<String>,
}

impl CallOptions {
    /// No options: the call behaves exactly as the plain method does.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the timeout for this call.
    ///
    /// On a call that returns one reply it limits the whole attempt, sending
    /// the request and reading the reply. On a stream it limits the gap between
    /// chunks, so a stream may still last longer than the timeout. Overrides
    /// [`ClientConfig::timeout`](crate::ClientConfig::timeout) for this call.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Add a header that only this call sends.
    ///
    /// The header overrides a client header of the same name and is validated
    /// when the call is sent, like a client header. An authentication header
    /// cannot be set this way.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Add several headers that only this call sends.
    #[must_use]
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>) -> Self {
        self.headers
            .extend(headers.into_iter().map(|(name, value)| (name.into(), value.into())));
        self
    }

    /// Set the retry budget for this call.
    ///
    /// Overrides [`ClientConfig::max_retries`](crate::ClientConfig::max_retries)
    /// for this call.
    #[must_use]
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = Some(max_retries);
        self
    }

    /// Set the idempotency key for this call.
    ///
    /// A client that owns the HTTP layer sends it as the `Idempotency-Key`
    /// header. On an [`LlmRequest`](crate::tower::types::LlmRequest) the key is
    /// stored in the request's existing idempotency slot, which
    /// [`IdempotencyLayer`](crate::tower::IdempotencyLayer) reads.
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// The per-call timeout, when one is set.
    #[must_use]
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// The headers this call adds.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The per-call retry budget, when one is set.
    #[must_use]
    pub fn max_retries(&self) -> Option<u32> {
        self.max_retries
    }

    /// The idempotency key, when one is set.
    #[must_use]
    pub fn idempotency_key(&self) -> Option<&str> {
        self.idempotency_key.as_deref()
    }

    /// Whether no option is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.timeout.is_none()
            && self.headers.is_empty()
            && self.max_retries.is_none()
            && self.idempotency_key.is_none()
    }

    /// Whether the idempotency key is the only option set.
    ///
    /// A client that does not own the HTTP layer cannot send the key as a header, but
    /// [`IdempotencyLayer`](crate::tower::IdempotencyLayer) can still honour it, so the
    /// default `*_with` methods delegate for a key on its own.
    pub(crate) fn is_idempotency_key_only(&self) -> bool {
        self.timeout.is_none() && self.headers.is_empty() && self.max_retries.is_none()
    }

    /// Take the idempotency key, leaving everything else in place.
    #[cfg(feature = "tower")]
    pub(crate) fn take_idempotency_key(&mut self) -> Option<String> {
        self.idempotency_key.take()
    }

    /// The headers a call sends for these options: the caller's headers plus the
    /// idempotency key under its conventional name, when one is set.
    pub(crate) fn wire_headers(&self) -> Vec<(String, String)> {
        let mut headers = self.headers.clone();
        if let Some(key) = &self.idempotency_key {
            headers.push((IDEMPOTENCY_HEADER.to_owned(), key.clone()));
        }
        headers
    }
}

/// The header an idempotency key travels in, per the OpenAI convention.
pub(crate) const IDEMPOTENCY_HEADER: &str = "Idempotency-Key";

impl std::fmt::Debug for CallOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // ~keep Header values can carry caller secrets; names are enough to debug a call.
        let header_names: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("CallOptions")
            .field("timeout", &self.timeout)
            .field("headers", &header_names)
            .field("max_retries", &self.max_retries)
            .field("idempotency_key", &self.idempotency_key)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_option_set_is_empty_and_a_set_one_is_not() {
        assert!(CallOptions::new().is_empty());
        assert!(!CallOptions::new().with_timeout(Duration::from_secs(5)).is_empty());
        assert!(!CallOptions::new().with_max_retries(0).is_empty());
        assert!(!CallOptions::new().with_header("x-a", "b").is_empty());
        assert!(!CallOptions::new().with_idempotency_key("k").is_empty());
    }

    #[test]
    fn every_option_is_kept() {
        let options = CallOptions::new()
            .with_timeout(Duration::from_secs(30))
            .with_headers([("x-a", "1"), ("x-b", "2")])
            .with_header("x-c", "3")
            .with_max_retries(4)
            .with_idempotency_key("req-1");

        assert_eq!(options.timeout(), Some(Duration::from_secs(30)));
        assert_eq!(
            options.headers(),
            [
                ("x-a".to_owned(), "1".to_owned()),
                ("x-b".to_owned(), "2".to_owned()),
                ("x-c".to_owned(), "3".to_owned())
            ]
        );
        assert_eq!(options.max_retries(), Some(4));
        assert_eq!(options.idempotency_key(), Some("req-1"));
    }

    #[test]
    fn debug_prints_header_names_without_values() {
        let options = CallOptions::new().with_header("x-secret", "super-secret-value");
        let rendered = format!("{options:?}");
        assert!(rendered.contains("x-secret"));
        assert!(!rendered.contains("super-secret-value"));
    }
}
