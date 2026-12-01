//! OpenAI-compatible error normalization.

#![allow(missing_docs)]

use std::time::Duration;

/// The largest upstream error body kept on [`UpstreamError`].
///
/// A provider can answer a failed call with an arbitrarily large body; keeping a
/// bounded copy means a log line cannot grow without limit.
pub const UPSTREAM_ERROR_BODY_MAX_BYTES: usize = 8 * 1024;

/// Structured detail from an upstream provider's HTTP error reply.
///
/// [`LiterLlmError::upstream`] exposes this on the variants an HTTP reply maps to,
/// except the message-only [`LiterLlmError::Timeout`] a 408 becomes. The body is
/// truncated to [`UPSTREAM_ERROR_BODY_MAX_BYTES`] and has the request's credentials
/// redacted before it is stored.
#[derive(Clone, Default, PartialEq, Eq)]
#[cfg_attr(alef, alef(skip))]
#[non_exhaustive]
pub struct UpstreamError {
    /// Provider that answered the request, e.g. `openai`.
    pub provider: Option<String>,
    /// HTTP status code of the reply.
    pub status: u16,
    /// Provider error code (`error.code`) when the reply carried one.
    pub code: Option<String>,
    /// Provider error type (`error.type`) when the reply carried one.
    pub error_type: Option<String>,
    /// Provider request id (for example `x-request-id`) when the reply carried one.
    pub request_id: Option<String>,
    /// Reply body, truncated and with request credentials redacted.
    pub body: String,
    /// Reply headers, with request credentials redacted.
    pub headers: Vec<(String, String)>,
}

/// Headers a provider uses to return the id its support team asks for.
const REQUEST_ID_HEADERS: [&str; 5] = [
    "x-request-id",
    "request-id",
    "x-goog-request-id",
    "x-amzn-requestid",
    "openai-request-id",
];

/// Print only the metadata and the size of the reply, never its content.
///
/// `LiterLlmError` is public API, so downstream code formats it with `{:?}`.
/// The body can echo prompt content and the headers can echo credentials, so
/// neither belongs in a log line.
impl std::fmt::Debug for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamError")
            .field("provider", &self.provider)
            .field("status", &self.status)
            .field("code", &self.code)
            .field("error_type", &self.error_type)
            .field("request_id", &self.request_id)
            .field("body_len", &self.body.len())
            .field("header_count", &self.headers.len())
            .finish()
    }
}

impl UpstreamError {
    /// Build the detail from a reply whose body has already been literally redacted.
    ///
    /// A JSON body can encode a credential with escapes (`\u0073k-live-123`) that the
    /// literal replacement never matches, so every decoded string is redacted again
    /// before a field is read from it or the body is stored.
    #[must_use]
    pub(crate) fn from_reply(
        provider: Option<&str>,
        status: u16,
        body: &str,
        headers: Vec<(String, String)>,
        sensitive_values: &[&str],
    ) -> Self {
        let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
        let (parsed, redacted) = match parsed {
            Some(value) => {
                let (value, changed) = redact_json_strings(value, sensitive_values);
                (Some(value), changed)
            }
            None => (None, false),
        };
        let error = parsed.as_ref().and_then(|response| response.get("error"));
        let code = error.and_then(provider_code);
        let error_type = error
            .and_then(|error| error.get("type"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let request_id = headers.iter().find_map(|(name, value)| {
            REQUEST_ID_HEADERS
                .iter()
                .any(|candidate| name.eq_ignore_ascii_case(candidate))
                .then(|| value.clone())
        });
        let body = match (parsed.as_ref(), redacted) {
            (Some(value), true) => serde_json::to_string(value).unwrap_or_else(|_| body.to_owned()),
            _ => body.to_owned(),
        };
        Self {
            provider: provider.map(str::to_owned),
            status,
            code,
            error_type,
            request_id,
            body: bounded_body(&body),
            headers,
        }
    }
}

/// Redact a credential from free text, keeping ordinary content untouched.
pub(crate) fn redact_sensitive_text(text: &str, sensitive_values: &[&str]) -> String {
    sensitive_values
        .iter()
        .filter(|value| !value.is_empty())
        .fold(text.to_owned(), |redacted, value| redacted.replace(value, "[REDACTED]"))
}

/// Redact every string in a decoded reply, so an escape cannot smuggle a credential through.
fn redact_json_strings(value: serde_json::Value, sensitive_values: &[&str]) -> (serde_json::Value, bool) {
    match value {
        serde_json::Value::String(text) => {
            let redacted = redact_sensitive_text(&text, sensitive_values);
            let changed = redacted != text;
            (serde_json::Value::String(redacted), changed)
        }
        serde_json::Value::Array(items) => {
            let mut changed = false;
            let items = items
                .into_iter()
                .map(|item| {
                    let (item, item_changed) = redact_json_strings(item, sensitive_values);
                    changed |= item_changed;
                    item
                })
                .collect();
            (serde_json::Value::Array(items), changed)
        }
        serde_json::Value::Object(map) => {
            let mut changed = false;
            let map = map
                .into_iter()
                .map(|(key, item)| {
                    let (item, item_changed) = redact_json_strings(item, sensitive_values);
                    changed |= item_changed;
                    (key, item)
                })
                .collect();
            (serde_json::Value::Object(map), changed)
        }
        other => (other, false),
    }
}

/// Read the provider's code from `error`.
///
/// A reply carries it either as a scalar `error` identifier (OAuth failures such as
/// `{"error":"access_denied"}`) or as `error.code`, which Google sends as a number.
fn provider_code(error: &serde_json::Value) -> Option<String> {
    match error {
        serde_json::Value::String(identifier) => Some(identifier.clone()),
        error => error.get("code").and_then(|code| match code {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Number(number) => Some(number.to_string()),
            _ => None,
        }),
    }
}

/// Truncate `body` at a character boundary, keeping the stored copy bounded.
fn bounded_body(body: &str) -> String {
    if body.len() <= UPSTREAM_ERROR_BODY_MAX_BYTES {
        return body.to_owned();
    }
    let mut end = UPSTREAM_ERROR_BODY_MAX_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = String::with_capacity(end + 3);
    bounded.push_str(&body[..end]);
    bounded.push('…');
    bounded
}

/// All errors that can occur when using `liter-llm`.
///
/// Each variant carries a stable numeric `error_code` (>= 100) that bindings expose
/// across the FFI boundary. Codes are append-only: never renumber or reuse a code.
/// An HTTP-derived variant also carries the provider's reply detail in the Rust API;
/// the normalised variant, its [`Display`] output and the other accessors do not change.
/// A 408 is the exception: it stays the message-only `Timeout` and carries no detail.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LiterLlmError {
    /// `status` preserves the exact HTTP status code received (usually 401 or 403;
    /// Google reports an invalid API key as 400).
    #[cfg_attr(alef, alef(error_code = 100))]
    #[error("authentication failed: {message}")]
    Authentication {
        message: String,
        status: u16,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    #[cfg_attr(alef, alef(error_code = 101))]
    #[error("rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after: Option<Duration>,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    /// `status` preserves the exact HTTP status code received (400, 405, 413, 422, …).
    #[cfg_attr(alef, alef(error_code = 102))]
    #[error("bad request: {message}")]
    BadRequest {
        message: String,
        status: u16,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    #[cfg_attr(alef, alef(error_code = 103))]
    #[error("context window exceeded: {message}")]
    ContextWindowExceeded {
        message: String,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    #[cfg_attr(alef, alef(error_code = 104))]
    #[error("content policy violation: {message}")]
    ContentPolicy {
        message: String,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    #[cfg_attr(alef, alef(error_code = 105))]
    #[error("not found: {message}")]
    NotFound {
        message: String,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    /// `status` preserves the exact HTTP status code received (500, or other 5xx not covered
    /// by `ServiceUnavailable`).
    #[cfg_attr(alef, alef(error_code = 106))]
    #[error("server error: {message}")]
    ServerError {
        message: String,
        status: u16,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    /// `status` preserves the exact HTTP status code received (502, 503, or 504).
    #[cfg_attr(alef, alef(error_code = 107))]
    #[error("service unavailable: {message}")]
    ServiceUnavailable {
        message: String,
        status: u16,
        retry_after: Option<Duration>,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },

    #[cfg_attr(alef, alef(error_code = 108))]
    #[error("request timeout")]
    Timeout,

    #[cfg_attr(alef, alef(error_code = 109))]
    #[error("network error: {message}")]
    Network { message: String },

    /// A catch-all for errors that occur during streaming response processing.
    ///
    /// This variant covers multiple sub-conditions including UTF-8 decoding
    /// failures, CRC/checksum mismatches (AWS EventStream), JSON parse errors
    /// in individual SSE chunks, and buffer overflow conditions.  The `message`
    /// field contains a human-readable description of the specific failure.
    #[cfg_attr(alef, alef(error_code = 110))]
    #[error("streaming error: {message}")]
    Streaming { message: String },

    #[cfg_attr(alef, alef(error_code = 111))]
    #[error("provider {provider} does not support {endpoint}")]
    EndpointNotSupported { endpoint: String, provider: String },

    #[cfg_attr(alef, alef(error_code = 112))]
    #[error("invalid header {name:?}: {reason}")]
    InvalidHeader { name: String, reason: String },

    #[cfg_attr(alef, alef(error_code = 113))]
    #[error("serialization error: {0}")]
    Serialization(
        #[from]
        #[cfg_attr(alef, alef(skip))]
        serde_json::Error,
    ),

    #[cfg_attr(alef, alef(error_code = 114))]
    #[error("budget exceeded: {message}")]
    BudgetExceeded { message: String, model: Option<String> },

    #[cfg_attr(alef, alef(error_code = 115))]
    #[error("hook rejected: {message}")]
    HookRejected { message: String },

    /// An internal logic error (e.g. unexpected Tower response variant).
    ///
    /// This should never surface in normal operation — if it does, it
    /// indicates a bug in the library.
    #[cfg_attr(alef, alef(error_code = 116))]
    #[error("internal error: {message}")]
    InternalError { message: String },

    /// An outbound request was blocked by the active [`crate::provider::OutboundPolicy`].
    ///
    /// Returned when `register_custom_provider` is called with a `base_url` that
    /// violates the policy (e.g. a private-range IP under `DenyPrivate`), or when
    /// the per-connection DNS resolver detects a forbidden address at connect time.
    #[cfg_attr(alef, alef(error_code = 117))]
    #[error("outbound request to {url} forbidden: {reason}")]
    OutboundForbidden { url: String, reason: String },

    /// A different request body was submitted for an existing `Idempotency-Key`.
    ///
    /// Per the OpenAI `Idempotency-Key` convention, once a key is used with a
    /// particular request body, subsequent requests using the same key must carry
    /// an identical body.  A body mismatch is a hard error (not retryable).
    ///
    /// HTTP equivalent: 409 Conflict.
    #[cfg_attr(alef, alef(error_code = 118))]
    #[error("idempotency conflict: key '{key}' was already used with a different request body")]
    IdempotencyConflict { key: String },

    /// The same `Idempotency-Key` is already in-flight (another request with the
    /// same key is currently being processed).
    ///
    /// The caller should wait briefly and retry.  The response is not yet
    /// available, and this request has been short-circuited to avoid running
    /// the operation twice.
    ///
    /// HTTP equivalent: 409 Conflict (retryable after a brief delay).
    #[cfg_attr(alef, alef(error_code = 119))]
    #[error("idempotency key '{key}' is currently in-flight; retry after the first request completes")]
    IdempotencyInFlight { key: String },

    /// The upstream provider rejected the request because the account quota is exhausted.
    #[cfg_attr(alef, alef(error_code = 120))]
    #[error("provider quota exceeded: {message}")]
    ProviderQuotaExceeded {
        message: String,
        status: u16,
        #[cfg_attr(alef, alef(skip))]
        upstream: Option<Box<UpstreamError>>,
    },
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl From<reqwest::Error> for LiterLlmError {
    fn from(error: reqwest::Error) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(policy_error) = crate::provider::outbound_forbidden_from_reqwest(&error) {
            return policy_error;
        }
        if error.is_timeout() {
            return Self::Timeout;
        }
        Self::Network {
            message: error.without_url().to_string(),
        }
    }
}

impl LiterLlmError {
    /// Returns the canonical HTTP status code associated with this error.
    ///
    /// Maps error variants to their originating HTTP status code as set by
    /// the private `from_status` constructor. Used by e2e assertions that check
    /// `error.status_code` against the expected HTTP status.
    #[must_use]
    pub fn status_code(&self) -> u16 {
        match self {
            Self::Authentication { status, .. } => *status,
            Self::RateLimited { .. } => 429,
            Self::BadRequest { status, .. } => *status,
            Self::ContextWindowExceeded { .. } => 400,
            Self::ContentPolicy { .. } => 400,
            Self::NotFound { .. } => 404,
            Self::ServerError { status, .. } => *status,
            Self::ServiceUnavailable { status, .. } => *status,
            Self::Timeout => 408,
            Self::Network { .. } => 0,
            Self::Streaming { .. } => 0,
            Self::EndpointNotSupported { .. } => 400,
            Self::InvalidHeader { .. } => 400,
            Self::Serialization(_) => 0,
            Self::BudgetExceeded { .. } => 0,
            Self::HookRejected { .. } => 0,
            Self::InternalError { .. } => 0,
            Self::OutboundForbidden { .. } => 0,
            Self::IdempotencyConflict { .. } => 409,
            Self::IdempotencyInFlight { .. } => 409,
            Self::ProviderQuotaExceeded { status, .. } => *status,
        }
    }

    /// Returns the structured detail of an HTTP error reply, when this error came from one.
    ///
    /// A 408 reply maps to the message-only [`Self::Timeout`] and carries no detail;
    /// its status remains available from [`Self::status_code`]. The detail holds the
    /// provider name, HTTP status, the provider's `code` and
    /// `type`, its request id, and a bounded, redacted copy of the raw body. The
    /// normalised variant, its [`Display`] output and the accessors above are
    /// unchanged; this is the only way to see what the provider itself said.
    #[must_use]
    pub fn upstream(&self) -> Option<&UpstreamError> {
        match self {
            Self::Authentication { upstream, .. }
            | Self::RateLimited { upstream, .. }
            | Self::BadRequest { upstream, .. }
            | Self::ContextWindowExceeded { upstream, .. }
            | Self::ContentPolicy { upstream, .. }
            | Self::NotFound { upstream, .. }
            | Self::ServerError { upstream, .. }
            | Self::ServiceUnavailable { upstream, .. }
            | Self::ProviderQuotaExceeded { upstream, .. } => upstream.as_deref(),
            _ => None,
        }
    }

    /// Returns the server-advertised retry delay, when the error carries one.
    ///
    /// Parsed from the upstream `Retry-After` header on a 429.  Exposed as an
    /// accessor alongside [`Self::status_code`] and [`Self::error_type`] so the
    /// generated bindings can surface it: the value reached the Rust core but
    /// stopped there, leaving every binding consumer to re-derive its own
    /// backoff from nothing more than the status code. ~keep
    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } | Self::ServiceUnavailable { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Returns `true` for errors that are worth retrying on a different service
    /// or deployment (transient failures).
    ///
    /// Used by [`crate::tower::fallback::FallbackService`] and
    /// [`crate::tower::router::Router`] to decide whether to route to an
    /// alternative endpoint.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::ServiceUnavailable { .. }
                | Self::Timeout
                | Self::ServerError { .. }
                | Self::Network { .. }
        )
    }

    /// Return the OpenTelemetry `error.type` string for this error variant.
    ///
    /// Used by the tracing middleware to record the `error.type` span attribute
    /// on failed requests per the GenAI semantic conventions.
    #[must_use]
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::Authentication { .. } => "Authentication",
            Self::RateLimited { .. } => "RateLimited",
            Self::BadRequest { .. } => "BadRequest",
            Self::ContextWindowExceeded { .. } => "ContextWindowExceeded",
            Self::ContentPolicy { .. } => "ContentPolicy",
            Self::NotFound { .. } => "NotFound",
            Self::ServerError { .. } => "ServerError",
            Self::ServiceUnavailable { .. } => "ServiceUnavailable",
            Self::Timeout => "Timeout",
            Self::Network { .. } => "Network",
            Self::Streaming { .. } => "Streaming",
            Self::EndpointNotSupported { .. } => "EndpointNotSupported",
            Self::InvalidHeader { .. } => "InvalidHeader",
            Self::Serialization(_) => "Serialization",
            Self::BudgetExceeded { .. } => "BudgetExceeded",
            Self::HookRejected { .. } => "HookRejected",
            Self::InternalError { .. } => "InternalError",
            Self::OutboundForbidden { .. } => "OutboundForbidden",
            Self::IdempotencyConflict { .. } => "IdempotencyConflict",
            Self::IdempotencyInFlight { .. } => "IdempotencyInFlight",
            Self::ProviderQuotaExceeded { .. } => "ProviderQuotaExceeded",
        }
    }

    /// Create a version of this error suitable for broadcasting via singleflight.
    ///
    /// `LiterLlmError` is not `Clone` because some variants hold non-Clone types
    /// (e.g. `reqwest::Error`).  This method produces a semantically equivalent
    /// error that *is* owned and can be placed behind an `Arc` for broadcast.
    /// Variants that cannot be cloned exactly are converted to their nearest
    /// owned equivalent while preserving the error class (variant discriminant).
    #[cfg(feature = "tower")]
    pub(crate) fn to_singleflight_error(&self) -> Self {
        match self {
            Self::Authentication {
                message,
                status,
                upstream,
            } => Self::Authentication {
                message: message.clone(),
                status: *status,
                upstream: upstream.clone(),
            },
            Self::RateLimited {
                message,
                retry_after,
                upstream,
            } => Self::RateLimited {
                message: message.clone(),
                retry_after: *retry_after,
                upstream: upstream.clone(),
            },
            Self::BadRequest {
                message,
                status,
                upstream,
            } => Self::BadRequest {
                message: message.clone(),
                status: *status,
                upstream: upstream.clone(),
            },
            Self::ContextWindowExceeded { message, upstream } => Self::ContextWindowExceeded {
                message: message.clone(),
                upstream: upstream.clone(),
            },
            Self::ContentPolicy { message, upstream } => Self::ContentPolicy {
                message: message.clone(),
                upstream: upstream.clone(),
            },
            Self::NotFound { message, upstream } => Self::NotFound {
                message: message.clone(),
                upstream: upstream.clone(),
            },
            Self::ServerError {
                message,
                status,
                upstream,
            } => Self::ServerError {
                message: message.clone(),
                status: *status,
                upstream: upstream.clone(),
            },
            Self::ServiceUnavailable {
                message,
                status,
                retry_after,
                upstream,
            } => Self::ServiceUnavailable {
                message: message.clone(),
                status: *status,
                retry_after: *retry_after,
                upstream: upstream.clone(),
            },
            Self::Timeout => Self::Timeout,
            Self::Network { message } => Self::Network {
                message: message.clone(),
            },
            Self::Streaming { message } => Self::Streaming {
                message: message.clone(),
            },
            Self::EndpointNotSupported { endpoint, provider } => Self::EndpointNotSupported {
                endpoint: endpoint.clone(),
                provider: provider.clone(),
            },
            Self::InvalidHeader { name, reason } => Self::InvalidHeader {
                name: name.clone(),
                reason: reason.clone(),
            },
            Self::Serialization(e) => Self::InternalError { message: e.to_string() },
            Self::BudgetExceeded { message, model } => Self::BudgetExceeded {
                message: message.clone(),
                model: model.clone(),
            },
            Self::HookRejected { message } => Self::HookRejected {
                message: message.clone(),
            },
            Self::InternalError { message } => Self::InternalError {
                message: message.clone(),
            },
            Self::OutboundForbidden { url, reason } => Self::OutboundForbidden {
                url: url.clone(),
                reason: reason.clone(),
            },
            Self::IdempotencyConflict { key } => Self::IdempotencyConflict { key: key.clone() },
            Self::IdempotencyInFlight { key } => Self::IdempotencyInFlight { key: key.clone() },
            Self::ProviderQuotaExceeded {
                message,
                status,
                upstream,
            } => Self::ProviderQuotaExceeded {
                message: message.clone(),
                status: *status,
                upstream: upstream.clone(),
            },
        }
    }

    /// Create from an HTTP status code, an API error response body, and an
    /// optional `Retry-After` duration already parsed from the response header.
    ///
    /// The `retry_after` value is forwarded into [`LiterLlmError::RateLimited`]
    /// so callers can honour the server-requested delay without re-parsing the
    /// header.
    ///
    /// `invalid_key_as_400` is true for a provider that answers an invalid API key with a 400
    /// whose error `details` hold the reason `API_KEY_INVALID` (Google AI and Vertex). Only
    /// then is that 400 an [`LiterLlmError::Authentication`]. See
    /// `Provider::reports_invalid_key_as_400`.
    pub(crate) fn from_status(
        status: u16,
        body: &str,
        retry_after: Option<Duration>,
        invalid_key_as_400: bool,
    ) -> Self {
        let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
        let error = parsed.as_ref().and_then(|response| response.get("error"));
        let code = error
            .and_then(|error| error.get("code"))
            .and_then(serde_json::Value::as_str);
        let error_type = error
            .and_then(|error| error.get("type"))
            .and_then(serde_json::Value::as_str);
        let google_api_key_invalid = error
            .and_then(|error| error.get("details"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|details| {
                details
                    .iter()
                    .any(|detail| detail.get("reason").and_then(serde_json::Value::as_str) == Some("API_KEY_INVALID"))
            });
        let message = error
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| body.to_string(), str::to_owned);
        let message_lower = message.to_ascii_lowercase();

        match status {
            401 | 403 => Self::Authentication {
                message,
                status,
                upstream: None,
            },
            400 if invalid_key_as_400 && google_api_key_invalid => Self::Authentication {
                message,
                status,
                upstream: None,
            },
            429 if code == Some("insufficient_quota") => Self::ProviderQuotaExceeded {
                message,
                status,
                upstream: None,
            },
            429 => Self::RateLimited {
                message,
                retry_after,
                upstream: None,
            },
            529 => Self::ServiceUnavailable {
                message,
                status,
                retry_after,
                upstream: None,
            },
            400 | 422 => {
                if code == Some("context_length_exceeded") || error_type == Some("exceed_context_size_error") {
                    Self::ContextWindowExceeded {
                        message,
                        upstream: None,
                    }
                } else if code == Some("content_policy_violation") || code == Some("content_filter") {
                    Self::ContentPolicy {
                        message,
                        upstream: None,
                    }
                }
                // ~keep Some providers omit `code`, so classify retryable errors from stable message fragments.
                else if message_lower.contains("context_length_exceeded")
                    || message_lower.contains("context window")
                    || message_lower.contains("maximum context length")
                    || message_lower.contains("prompt is too long")
                    || message_lower.contains("input token count exceeds the maximum")
                    || message_lower.contains("exceeds the available context size")
                    || message_lower.contains("exceed_context_size_error")
                {
                    Self::ContextWindowExceeded {
                        message,
                        upstream: None,
                    }
                } else if message_lower.contains("content_policy") || message_lower.contains("content_filter") {
                    Self::ContentPolicy {
                        message,
                        upstream: None,
                    }
                } else {
                    Self::BadRequest {
                        message,
                        status,
                        upstream: None,
                    }
                }
            }
            404 => Self::NotFound {
                message,
                upstream: None,
            },
            405 | 413 => Self::BadRequest {
                message,
                status,
                upstream: None,
            },
            408 => Self::Timeout,
            500 => Self::ServerError {
                message,
                status,
                upstream: None,
            },
            502..=504 => Self::ServiceUnavailable {
                message,
                status,
                retry_after,
                upstream: None,
            },
            400..=499 => Self::BadRequest {
                message,
                status,
                upstream: None,
            },
            _ => Self::ServerError {
                message,
                status,
                upstream: None,
            },
        }
    }

    /// Rewrite the message of an error that came from an HTTP status reply.
    ///
    /// Errors that carry no reply text are returned unchanged.
    pub(crate) fn map_message(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Authentication {
                message,
                status,
                upstream,
            } => Self::Authentication {
                message: f(message),
                status,
                upstream,
            },
            Self::RateLimited {
                message,
                retry_after,
                upstream,
            } => Self::RateLimited {
                message: f(message),
                retry_after,
                upstream,
            },
            Self::BadRequest {
                message,
                status,
                upstream,
            } => Self::BadRequest {
                message: f(message),
                status,
                upstream,
            },
            Self::ContextWindowExceeded { message, upstream } => Self::ContextWindowExceeded {
                message: f(message),
                upstream,
            },
            Self::ContentPolicy { message, upstream } => Self::ContentPolicy {
                message: f(message),
                upstream,
            },
            Self::NotFound { message, upstream } => Self::NotFound {
                message: f(message),
                upstream,
            },
            Self::ServerError {
                message,
                status,
                upstream,
            } => Self::ServerError {
                message: f(message),
                status,
                upstream,
            },
            Self::ServiceUnavailable {
                message,
                status,
                retry_after,
                upstream,
            } => Self::ServiceUnavailable {
                message: f(message),
                status,
                retry_after,
                upstream,
            },
            Self::ProviderQuotaExceeded {
                message,
                status,
                upstream,
            } => Self::ProviderQuotaExceeded {
                message: f(message),
                status,
                upstream,
            },
            other => other,
        }
    }

    /// Create from an HTTP reply, keeping the provider's structured detail.
    ///
    /// The normalised variant is built exactly as [`Self::from_status`] builds it,
    /// so its [`Display`] output and accessors are unchanged; the reply detail is
    /// then attached for [`Self::upstream`].
    pub(crate) fn from_status_with_upstream(
        status: u16,
        body: &str,
        retry_after: Option<Duration>,
        invalid_key_as_400: bool,
        detail: UpstreamError,
    ) -> Self {
        Self::from_status(status, body, retry_after, invalid_key_as_400).with_upstream(detail)
    }

    /// Attach the provider's reply detail to an error built from an HTTP reply.
    fn with_upstream(self, detail: UpstreamError) -> Self {
        let upstream = Some(Box::new(detail));
        match self {
            Self::Authentication { message, status, .. } => Self::Authentication {
                message,
                status,
                upstream,
            },
            Self::RateLimited {
                message, retry_after, ..
            } => Self::RateLimited {
                message,
                retry_after,
                upstream,
            },
            Self::BadRequest { message, status, .. } => Self::BadRequest {
                message,
                status,
                upstream,
            },
            Self::ContextWindowExceeded { message, .. } => Self::ContextWindowExceeded { message, upstream },
            Self::ContentPolicy { message, .. } => Self::ContentPolicy { message, upstream },
            Self::NotFound { message, .. } => Self::NotFound { message, upstream },
            Self::ServerError { message, status, .. } => Self::ServerError {
                message,
                status,
                upstream,
            },
            Self::ServiceUnavailable {
                message,
                status,
                retry_after,
                ..
            } => Self::ServiceUnavailable {
                message,
                status,
                retry_after,
                upstream,
            },
            Self::ProviderQuotaExceeded { message, status, .. } => Self::ProviderQuotaExceeded {
                message,
                status,
                upstream,
            },
            other => other,
        }
    }
}

#[cfg_attr(alef, alef(skip))]
pub type Result<T> = std::result::Result<T, LiterLlmError>;
