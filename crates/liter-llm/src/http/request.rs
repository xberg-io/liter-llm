use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures_core::Stream;

use crate::error::{LiterLlmError, Result};
use crate::http::deadline::Deadline;
use crate::http::retry;
use crate::http::transport::{HttpTransport, ReqwestTransport, TransportError, TransportResponse};

fn sensitive_header_values<'a>(
    auth_header: Option<(&'a str, &'a str)>,
    extra_headers: &'a [(&'a str, &'a str)],
    default_headers: &'a [(String, String)],
) -> Vec<&'a str> {
    let mut values = Vec::new();
    // ~keep The auth header is the provider's credential whatever its name, which a
    // ~keep custom provider chooses; only the other header sources need a name match.
    if let Some((_, value)) = auth_header {
        push_credential(value, &mut values);
    }
    for (name, value) in extra_headers.iter().copied().chain(
        default_headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    ) {
        if is_sensitive_header_name(name) {
            push_credential(value, &mut values);
        }
    }
    values
}

/// True for a header name that conventionally carries a credential.
fn is_sensitive_header_name(name: &str) -> bool {
    [
        "authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "x-amz-security-token",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// Record a credential value and, for a bearer or basic scheme, its bare token.
fn push_credential<'a>(value: &'a str, values: &mut Vec<&'a str>) {
    if value.is_empty() {
        return;
    }
    values.push(value);
    for scheme in ["Bearer ", "Basic "] {
        if let Some(token) = value.strip_prefix(scheme).filter(|token| !token.is_empty()) {
            values.push(token);
        }
    }
}

/// The `Authorization` value the built request carries.
///
/// [`build_request`] derives a Basic header from credentials in the URL, which no
/// header argument names, so the redaction list reads it from the request it sent.
fn request_authorization(request: &http::Request<Bytes>) -> Option<String> {
    request
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn redact_sensitive_values(message: &str, sensitive_values: &[&str]) -> String {
    crate::error::redact_sensitive_text(message, sensitive_values)
}

/// Copy reply headers for [`crate::error::UpstreamError`], redacting request credentials.
///
/// `Set-Cookie` is dropped: it carries credentials of its own that the request's
/// sensitive values cannot identify.
fn upstream_headers(headers: &http::HeaderMap, sensitive_values: &[&str]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| !name.as_str().eq_ignore_ascii_case("set-cookie"))
        .filter_map(|(name, value)| {
            let value = value.to_str().ok()?;
            Some((
                name.as_str().to_owned(),
                redact_sensitive_values(value, sensitive_values),
            ))
        })
        .collect()
}

/// Build the detail of a failed reply read outside the retry pipeline.
///
/// The auth modules call their own token endpoints, so they build the same
/// bounded, redacted detail here instead of copying the redaction rules.
#[cfg(any(
    feature = "azure-auth",
    feature = "bedrock-auth",
    feature = "copilot-auth",
    feature = "vertex-auth"
))]
pub(crate) fn reply_detail(
    provider: Option<&str>,
    status: u16,
    body: &str,
    headers: &http::HeaderMap,
    sensitive_values: &[&str],
) -> crate::error::UpstreamError {
    let body = redact_sensitive_values(body, sensitive_values);
    let headers = upstream_headers(headers, sensitive_values);
    crate::error::UpstreamError::from_reply(provider, status, &body, headers, sensitive_values)
}

/// Build the `Authentication` error for a failed token-endpoint reply.
///
/// Every token exchange keeps the same shape here: the provider, the reply status
/// and a bounded, redacted body behind [`crate::error::LiterLlmError::upstream`].
#[cfg(any(
    feature = "azure-auth",
    feature = "bedrock-auth",
    feature = "copilot-auth",
    feature = "vertex-auth"
))]
pub(crate) fn auth_reply_error(
    provider: &str,
    status: http::StatusCode,
    body: &str,
    headers: &http::HeaderMap,
    sensitive_values: &[&str],
    message: String,
) -> crate::error::LiterLlmError {
    let detail = reply_detail(Some(provider), status.as_u16(), body, headers, sensitive_values);
    crate::error::LiterLlmError::Authentication {
        message,
        status: 401,
        upstream: Some(Box::new(detail)),
    }
}

/// Extract an optional `Retry-After` delay from response headers.
pub(crate) fn retry_after_from_headers(headers: &http::HeaderMap) -> Option<std::time::Duration> {
    if let Some(value) = headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(retry::parse_retry_after)
    {
        return Some(value);
    }
    headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
}

/// Sleep for a retry back-off delay, on native or WASM targets.
async fn sleep_for_retry(delay: std::time::Duration) {
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep(delay).await;
    #[cfg(target_arch = "wasm32")]
    gloo_timers::future::sleep(std::time::Duration::from_millis(delay.as_millis() as u64)).await;
}

/// Send `request` under the retry loop with no provider-specific options.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub(crate) async fn with_retry(
    transport: &dyn HttpTransport,
    request: http::Request<Bytes>,
    max_retries: u32,
) -> Result<TransportResponse> {
    let url = request.uri().to_string();
    with_retry_bounded(
        &url,
        ResponseReadOptions {
            max_retries,
            max_response_bytes: None,
            timeout: None,
            invalid_key_as_400: false,
            network_rule: None,
            outbound_policy: None,
            retry_policy: retry::default_retry_policy(),
            default_headers: &[],
            request_headers: &[],
            provider: None,
        },
        &[],
        || transport.execute(request.clone()),
    )
    .await
    .map(|(response, _deadline)| response)
}

/// The headers a call adds to the request it builds.
///
/// `auth` is the provider's authentication header, `extra` the provider-specific headers
/// of this call, `request_headers` the per-call headers of [`CallOptions`](crate::CallOptions),
/// and `defaults` the client's configured headers, which apply only where
/// the request sets no value of the same name.
pub(crate) struct RequestHeaders<'a> {
    pub auth: Option<(&'a str, &'a str)>,
    pub extra: &'a [(&'a str, &'a str)],
    pub request_headers: &'a [(String, String)],
    pub defaults: &'a [(String, String)],
}

/// Build the request a call sends, from the parts every endpoint supplies.
///
/// Shared by every call path so a caller-supplied transport sees exactly the request the
/// default reqwest transport would send: configured default headers and the credentials of
/// a base URL are applied here, under the same rules reqwest uses, rather than only in the
/// client the crate builds.
pub(crate) fn build_request(
    method: http::Method,
    url: &str,
    headers: RequestHeaders<'_>,
    content_type: Option<&str>,
    body: Bytes,
) -> Result<http::Request<Bytes>> {
    // ~keep Parse with the `url` parser `reqwest` uses, then convert: it percent-encodes a
    // ~keep caller-supplied file id or query value the way the reqwest call paths did before
    // ~keep every call went through `build_request`, where a bare `http::Uri` would reject it.
    let mut normalized = url::Url::parse(url).map_err(|error| LiterLlmError::BadRequest {
        message: format!("invalid request URL: {error}"),
        status: 400,
        upstream: None,
    })?;
    let credentials = take_url_credentials(&mut normalized)?;
    let uri = http::Uri::try_from(normalized.as_str()).map_err(|error| LiterLlmError::BadRequest {
        message: format!("invalid request URL: {error}"),
        status: 400,
        upstream: None,
    })?;
    let mut request = http::Request::new(body);
    *request.method_mut() = method;
    *request.uri_mut() = uri;
    if let Some(content_type) = content_type {
        request.headers_mut().insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_str(content_type).map_err(|error| LiterLlmError::InvalidHeader {
                name: "content-type".to_owned(),
                reason: error.to_string(),
            })?,
        );
    }
    if let Some((name, value)) = headers.auth {
        insert_header(request.headers_mut(), name, value)?;
    }
    for (name, value) in headers.extra {
        insert_header(request.headers_mut(), name, value)?;
    }
    insert_request_headers(request.headers_mut(), headers.request_headers)?;
    if let Some(credentials) = credentials
        && !request.headers().contains_key(http::header::AUTHORIZATION)
    {
        request.headers_mut().insert(http::header::AUTHORIZATION, credentials);
    }
    insert_default_headers(request.headers_mut(), headers.defaults)?;
    Ok(request)
}

/// Turn the credentials of `url`'s authority into a Basic `Authorization` value.
///
/// `reqwest` turned `http://user:pass@host` into `Authorization: Basic ...` and removed the
/// credentials from the URL. Requests now reach the transport already built, so the same
/// conversion happens here for every transport, and the user name and password are
/// percent-decoded first, as `reqwest` did. The caller decides precedence: the value is used
/// only when the request carries no `Authorization` header of its own.
fn take_url_credentials(url: &mut url::Url) -> Result<Option<http::HeaderValue>> {
    use base64::Engine;

    if !url.has_authority() {
        return Ok(None);
    }
    let Ok(username) = percent_encoding::percent_decode_str(url.username()).decode_utf8() else {
        return Ok(None);
    };
    let username = username.into_owned();
    let password = url.password().and_then(|password| {
        percent_encoding::percent_decode_str(password)
            .decode_utf8()
            .ok()
            .map(|password| password.into_owned())
    });
    if username.is_empty() && password.is_none() {
        return Ok(None);
    }
    let authority_error = |detail: &str| LiterLlmError::BadRequest {
        message: format!("the request URL authority cannot drop its credentials: {detail}"),
        status: 400,
        upstream: None,
    };
    url.set_username("").map_err(|()| authority_error("user name"))?;
    url.set_password(None).map_err(|()| authority_error("password"))?;
    let account = format!("{username}:{}", password.as_deref().unwrap_or(""));
    let encoded = base64::engine::general_purpose::STANDARD.encode(account);
    http::HeaderValue::from_str(&format!("Basic {encoded}"))
        .map(Some)
        .map_err(|error| LiterLlmError::InvalidHeader {
            name: "authorization".to_owned(),
            reason: error.to_string(),
        })
}

/// Add the client's configured default headers that the request does not set itself.
///
/// `reqwest` applies client default headers only where the request has no value for the
/// name; a caller-supplied transport has no such defaults, so the same rule is applied
/// here for every transport. A repeated configured name uses its last value, as
/// [`reqwest::ClientBuilder::default_headers`] does.
fn insert_default_headers(headers: &mut http::HeaderMap, defaults: &[(String, String)]) -> Result<()> {
    for (name, value) in defaults.iter().rev() {
        let header_name =
            http::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| LiterLlmError::InvalidHeader {
                name: name.clone(),
                reason: error.to_string(),
            })?;
        let header_value = http::HeaderValue::from_str(value).map_err(|error| LiterLlmError::InvalidHeader {
            name: name.clone(),
            reason: error.to_string(),
        })?;
        if let http::header::Entry::Vacant(entry) = headers.entry(header_name) {
            entry.insert(header_value);
        }
    }
    Ok(())
}

/// Add the per-call headers of [`CallOptions`](crate::CallOptions).
///
/// A per-call header is validated like a client header. It may not set an
/// authentication header: the provider's credential is decided before the call
/// and a caller cannot replace it per request.
fn insert_request_headers(headers: &mut http::HeaderMap, request_headers: &[(String, String)]) -> Result<()> {
    for (name, value) in request_headers {
        if is_auth_header(name) {
            return Err(LiterLlmError::InvalidHeader {
                name: name.clone(),
                reason: "a per-request header cannot set an authentication header".to_owned(),
            });
        }
        insert_header(headers, name, value)?;
    }
    Ok(())
}

/// Whether `name` is a header a provider authenticates with.
fn is_auth_header(name: &str) -> bool {
    [
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
    ]
    .iter()
    .any(|auth| name.eq_ignore_ascii_case(auth))
}

fn insert_header(headers: &mut http::HeaderMap, name: &str, value: &str) -> Result<()> {
    let header_name =
        http::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| LiterLlmError::InvalidHeader {
            name: name.to_owned(),
            reason: error.to_string(),
        })?;
    let header_value = http::HeaderValue::from_str(value).map_err(|error| LiterLlmError::InvalidHeader {
        name: name.to_owned(),
        reason: error.to_string(),
    })?;
    // ~keep Append, as reqwest's `RequestBuilder::header` did: a provider and an extra header can
    // ~keep legitimately carry the same name with different values.
    headers.append(header_name, header_value);
    Ok(())
}

/// How a call retries and how much of the reply it reads.
///
/// `timeout` is the limit of one attempt: send the request and read the reply. It bounds a
/// stream's gap between chunks rather than its total time. It is applied above the transport,
/// so it covers the client the crate builds and a caller-supplied one alike.
///
/// `invalid_key_as_400` is [`Provider::reports_invalid_key_as_400`] of the provider that
/// gets the request. It tells the error classifier whether a 400 with the reason
/// `API_KEY_INVALID` is an authentication error.
///
/// `network_rule` is the client's blocked networks, checked against an IP-literal host before
/// the request is sent. It borrows the rule so the options stay `Copy`.
///
/// `outbound_policy` is the client's own outbound policy, or `None` to read the process-wide
/// one. It borrows the policy so the options stay `Copy`.
///
/// `retry_policy` is the client's HTTP retry policy. It borrows the policy so the options
/// stay `Copy`; [`retry::default_retry_policy`] is the policy of a call that sets none.
///
/// `default_headers` is [`ClientConfig::headers`](crate::ClientConfig::headers): the headers
/// the client sends on every request unless the request sets the same name.
///
/// `request_headers` is the per-call headers of [`CallOptions`](crate::CallOptions),
/// plus its idempotency key. They override a default header of the same name and cannot set
/// an authentication header.
///
/// `provider` is the provider that sends the request, recorded on an upstream error reply.
#[derive(Clone, Copy)]
pub(crate) struct ResponseReadOptions<'a> {
    pub max_retries: u32,
    pub max_response_bytes: Option<usize>,
    pub timeout: Option<std::time::Duration>,
    pub invalid_key_as_400: bool,
    pub network_rule: Option<&'a crate::provider::NetworkRule>,
    pub outbound_policy: Option<&'a crate::provider::OutboundPolicy>,
    pub retry_policy: &'a retry::HttpRetryPolicy,
    pub default_headers: &'a [(String, String)],
    pub request_headers: &'a [(String, String)],
    pub provider: Option<&'a str>,
}

/// The request half of a streaming JSON `POST`: where it goes, which headers
/// it carries, and its body.
///
/// `auth_header` is `Some((name, value))` when the provider requires
/// authentication, or `None` when no auth header should be added.
/// `extra_headers` carries provider-specific mandatory headers (e.g.
/// `anthropic-version`) beyond the single auth header.
pub(crate) struct StreamingPost<'a> {
    pub url: &'a str,
    pub auth_header: Option<(&'a str, &'a str)>,
    pub extra_headers: &'a [(&'a str, &'a str)],
    pub body: Bytes,
}

impl StreamingPost<'_> {
    /// Send this request as a JSON `POST` under the retry policy in `options`.
    ///
    /// Once a response is obtained, its status and the retry count are recorded
    /// on the calling span (`post_stream*` / `post_eventstream*`), which declares
    /// those fields; a terminal error returns before anything is recorded.
    pub(crate) async fn send(
        &self,
        transport: &dyn HttpTransport,
        options: ResponseReadOptions<'_>,
    ) -> Result<TransportResponse> {
        let mut retry_count = 0u32;

        let request = build_request(
            http::Method::POST,
            self.url,
            RequestHeaders {
                auth: self.auth_header,
                extra: self.extra_headers,
                request_headers: options.request_headers,
                defaults: options.default_headers,
            },
            Some("application/json"),
            self.body.clone(),
        )?;
        let authorization = request_authorization(&request);
        let mut secrets = sensitive_header_values(self.auth_header, self.extra_headers, options.default_headers);
        if let Some(value) = authorization.as_deref() {
            push_credential(value, &mut secrets);
        }
        let (resp, _deadline) = with_retry_bounded(self.url, options, &secrets, || {
            retry_count += 1;
            transport.execute(request.clone())
        })
        .await?;

        {
            let span = tracing::Span::current();
            span.record("http.status_code", resp.status().as_u16());
            span.record("http.retry_count", retry_count.saturating_sub(1));
        }

        Ok(resp)
    }
}

fn response_limit_error(limit: usize) -> LiterLlmError {
    LiterLlmError::Streaming {
        message: format!("HTTP response body exceeds configured limit of {limit} bytes"),
    }
}

/// Read a response body, refusing one above `limit` bytes.
pub(crate) async fn read_response_body(response: TransportResponse, limit: Option<usize>) -> Result<Bytes> {
    // ~keep Content-Length counts encoded bytes; with a content encoding the decoded body can
    // ~keep exceed it, so only the bytes actually read bound the limit.
    let encoded = response
        .headers()
        .get(http::header::CONTENT_ENCODING)
        .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"));
    let content_length = if encoded {
        None
    } else {
        response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
    };
    if let Some(limit) = limit
        && content_length.is_some_and(|length| length > limit as u64)
    {
        return Err(response_limit_error(limit));
    }
    let mut body = response.into_body();
    let mut collected = Vec::new();
    while let Some(chunk) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
        let chunk = chunk.map_err(LiterLlmError::from)?;
        if let Some(limit) = limit {
            let length = collected
                .len()
                .checked_add(chunk.len())
                .ok_or_else(|| response_limit_error(limit))?;
            if length > limit {
                return Err(response_limit_error(limit));
            }
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(collected))
}

async fn read_response_json(response: TransportResponse, limit: Option<usize>) -> Result<serde_json::Value> {
    let body = read_response_body(response, limit).await?;
    serde_json::from_slice(&body).map_err(LiterLlmError::serialization)
}

async fn read_error_text(response: TransportResponse, limit: Option<usize>) -> Result<String> {
    let body = read_response_body(response, limit).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

#[cfg(test)]
mod retry_header_tests {
    use super::*;

    #[test]
    fn retry_after_ms_is_parsed() {
        let mut headers = http::HeaderMap::new();
        headers.insert("retry-after-ms", http::HeaderValue::from_static("1500"));
        assert_eq!(
            retry_after_from_headers(&headers),
            Some(std::time::Duration::from_millis(1500))
        );
    }

    #[test]
    fn configured_header_values_are_redacted_exactly() {
        let message = "Incorrect API key provided: sk-SECRETKEY123456";
        assert_eq!(
            redact_sensitive_values(message, &["sk-SECRETKEY123456"]),
            "Incorrect API key provided: [REDACTED]"
        );
    }

    #[test]
    fn bearer_token_is_redacted_without_its_header_prefix() {
        let secrets = sensitive_header_values(Some(("Authorization", "Bearer sk-SECRETKEY123456")), &[], &[]);
        assert_eq!(
            redact_sensitive_values("provider echoed sk-SECRETKEY123456", &secrets),
            "provider echoed [REDACTED]"
        );
    }

    #[test]
    fn bedrock_session_token_is_a_sensitive_header_value() {
        let secrets = sensitive_header_values(Some(("x-amz-security-token", "SESSIONTOKEN123456")), &[], &[]);
        assert_eq!(secrets, vec!["SESSIONTOKEN123456"]);
    }

    #[test]
    fn default_headers_credentials_are_sensitive_values() {
        let defaults = [
            ("x-api-key".to_owned(), "sk-DEFAULTKEY123456".to_owned()),
            ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
        ];
        let secrets = sensitive_header_values(None, &[], &defaults);
        assert_eq!(secrets, vec!["sk-DEFAULTKEY123456"]);
    }

    #[test]
    fn azure_api_key_header_is_a_sensitive_value() {
        let secrets = sensitive_header_values(Some(("api-key", "AZUREKEY123456")), &[], &[]);
        assert_eq!(secrets, vec!["AZUREKEY123456"]);
    }

    #[test]
    fn a_custom_auth_header_name_is_still_a_sensitive_value() {
        let secrets = sensitive_header_values(Some(("x-custom-credential", "CUSTOMSECRET123")), &[], &[]);
        assert_eq!(secrets, vec!["CUSTOMSECRET123"]);
    }

    #[test]
    fn url_credentials_are_collected_from_the_built_request() {
        let request = build_request(
            http::Method::GET,
            "https://user:pass@example.test/v1/models",
            RequestHeaders {
                auth: None,
                extra: &[],
                defaults: &[],
                request_headers: &[],
            },
            None,
            Bytes::new(),
        )
        .expect("the request builds");
        let authorization = request_authorization(&request).expect("URL credentials become a header");
        assert!(authorization.starts_with("Basic "), "{authorization}");
        let mut secrets = sensitive_header_values(None, &[], &[]);
        push_credential(&authorization, &mut secrets);
        assert!(secrets.contains(&authorization.as_str()));
        let token = authorization.strip_prefix("Basic ").expect("basic scheme");
        assert!(secrets.contains(&token), "{secrets:?}");
    }

    #[cfg(any(
        feature = "azure-auth",
        feature = "bedrock-auth",
        feature = "copilot-auth",
        feature = "vertex-auth"
    ))]
    #[test]
    fn echoed_auth_values_are_redacted_from_the_detail() {
        let azure = sensitive_header_values(Some(("api-key", "AZUREKEY123456")), &[], &[]);
        let request = build_request(
            http::Method::GET,
            "https://user:pass@example.test/v1/models",
            RequestHeaders {
                auth: None,
                extra: &[],
                defaults: &[],
                request_headers: &[],
            },
            None,
            Bytes::new(),
        )
        .expect("the request builds");
        let authorization = request_authorization(&request).expect("URL credentials become a header");
        let mut url = sensitive_header_values(None, &[], &[]);
        push_credential(&authorization, &mut url);

        for (secrets, echoed) in [(&azure, "AZUREKEY123456"), (&url, authorization.as_str())] {
            let mut headers = http::HeaderMap::new();
            headers.append("x-echo", echoed.parse().expect("header value"));
            let detail = reply_detail(None, 401, &format!("denied: {echoed}"), &headers, secrets);
            assert!(!detail.body.contains(echoed), "{}", detail.body);
            assert!(
                detail
                    .headers
                    .iter()
                    .any(|(name, value)| name == "x-echo" && value == "[REDACTED]"),
                "{:?}",
                detail.headers
            );
        }
    }

    #[cfg(any(
        feature = "azure-auth",
        feature = "bedrock-auth",
        feature = "copilot-auth",
        feature = "vertex-auth"
    ))]
    #[test]
    fn reply_detail_redacts_the_body_and_the_headers() {
        let mut headers = http::HeaderMap::new();
        headers.append("x-request-id", "req_abc123".parse().expect("header value"));
        headers.append("x-echo", "SESSIONTOKEN123456".parse().expect("header value"));
        let detail = reply_detail(
            None,
            429,
            r#"{"error":{"message":"token SESSIONTOKEN123456 rejected"}}"#,
            &headers,
            &["SESSIONTOKEN123456"],
        );
        assert_eq!(detail.status, 429);
        assert_eq!(detail.request_id.as_deref(), Some("req_abc123"));
        assert!(!detail.body.contains("SESSIONTOKEN123456"), "{}", detail.body);
        assert!(
            detail
                .headers
                .iter()
                .any(|(name, value)| name == "x-echo" && value == "[REDACTED]"),
            "{:?}",
            detail.headers
        );
    }
}

/// Drive a single-request closure through the retry / back-off loop.
///
/// `send` is called once per attempt and must return a future that resolves to
/// a raw `reqwest::Response` (or a transport-level error).  The helper handles:
///
/// - Attempt counting and the `max_retries` budget.
/// - Validating the effective request URL against the active outbound policy.
/// - Parsing the `Retry-After` header before consuming the response body.
/// - Exponential back-off via `retry::should_retry`, including for
///   transport-level failures (connection reset, DNS failure, connect timeout) that never
///   produce a response at all. A request that times out after the connection
///   opened is not sent again.
/// - Reading the error body and mapping it to `LiterLlmError` on final failure.
///
/// On success the **successful** `Response` is returned so the caller can
/// choose how to consume the body (JSON deserialisation, byte stream, …).
pub(crate) async fn with_retry_bounded<F, Fut>(
    url: &str,
    options: ResponseReadOptions<'_>,
    sensitive_values: &[&str],
    mut send: F,
) -> Result<(TransportResponse, Deadline)>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<TransportResponse, TransportError>>,
{
    let ResponseReadOptions {
        max_retries,
        max_response_bytes,
        timeout,
        invalid_key_as_400,
        network_rule,
        outbound_policy,
        retry_policy,
        provider,
        ..
    } = options;
    crate::provider::validate_outbound_url_for(url, outbound_policy).await?;
    crate::provider::validate_literal_host_for(url, network_rule)?;
    let mut attempt = 0u32;

    loop {
        // ~keep Each attempt gets its own deadline. A timeout ends the call and is not retried, as on native.
        let deadline = Deadline::after(timeout);
        let sent = deadline.race(send()).await.map_err(|_| LiterLlmError::Timeout)?;
        let resp = match sent {
            Ok(resp) => resp,
            Err(transport_error) => {
                if let Some(policy_error) = transport_error.outbound_forbidden() {
                    return Err(policy_error);
                }
                // ~keep A transport-level error means no response was ever received, so it
                // must go through the same retry budget as a 5xx — otherwise a single
                // connection reset fails the whole request even though `max_retries > 0`.
                // A timeout after the connection opened is not retried; `should_retry_transport_error`
                // refuses it. A connect timeout is retried: the server never saw the request.
                if let Some(delay) = retry_policy.should_retry_transport_error(
                    transport_error.may_have_reached_server(),
                    attempt,
                    max_retries,
                ) {
                    attempt += 1;
                    tracing::warn!(
                        error = %transport_error,
                        attempt,
                        max_retries,
                        "transport-level error sending request; retrying"
                    );
                    sleep_for_retry(delay).await;
                    continue;
                }
                return Err(LiterLlmError::from(transport_error));
            }
        };
        let status = resp.status().as_u16();

        if resp.status().is_success() {
            return Ok((resp, deadline));
        }

        let server_retry_after = retry_after_from_headers(resp.headers());

        if let Some(delay) = retry_policy.should_retry(status, attempt, max_retries, server_retry_after) {
            attempt += 1;
            sleep_for_retry(delay).await;
            continue;
        }

        let headers = upstream_headers(resp.headers(), sensitive_values);
        let text = redact_sensitive_values(
            &deadline.run(read_error_text(resp, max_response_bytes)).await?,
            sensitive_values,
        );
        let detail = crate::error::UpstreamError::from_reply(provider, status, &text, headers, sensitive_values);
        return Err(LiterLlmError::from_status_with_upstream(
            status,
            &text,
            server_retry_after,
            invalid_key_as_400,
            detail,
        ));
    }
}

/// Options for a raw request entry point: no provider, no response limit, no timeout.
fn default_options(max_retries: u32) -> ResponseReadOptions<'static> {
    ResponseReadOptions {
        max_retries,
        max_response_bytes: None,
        timeout: None,
        invalid_key_as_400: false,
        network_rule: None,
        outbound_policy: None,
        retry_policy: retry::default_retry_policy(),
        default_headers: &[],
        request_headers: &[],
        provider: None,
    }
}

/// Send a POST request with a JSON body and return the raw response JSON.
///
/// Like `post_json` but returns a `serde_json::Value` instead of deserializing
/// into a typed `T`.  This allows the caller to mutate the response (e.g. via a
/// provider `transform_response`) before deserializing into the canonical type.
///
/// Retries on 429 / 5xx according to `max_retries`.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub async fn post_json_raw(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    body: Bytes,
    max_retries: u32,
) -> Result<serde_json::Value> {
    let transport = ReqwestTransport::new(client.clone());
    post_json_raw_bounded(
        &transport,
        url,
        auth_header,
        extra_headers,
        body,
        default_options(max_retries),
    )
    .await
}

#[tracing::instrument(
    name = "post_json_raw",
    level = "debug",
    skip_all,
    fields(
        http.method = "POST",
        http.url = %url,
        http.status_code = tracing::field::Empty,
        http.retry_count = tracing::field::Empty,
    )
)]

pub(crate) async fn post_json_raw_bounded(
    transport: &dyn HttpTransport,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    body: Bytes,
    options: ResponseReadOptions<'_>,
) -> Result<serde_json::Value> {
    let max_response_bytes = options.max_response_bytes;
    let mut retry_count = 0u32;

    let request = build_request(
        http::Method::POST,
        url,
        RequestHeaders {
            auth: auth_header,
            extra: extra_headers,
            request_headers: options.request_headers,
            defaults: options.default_headers,
        },
        Some("application/json"),
        body,
    )?;
    let authorization = request_authorization(&request);
    let mut secrets = sensitive_header_values(auth_header, extra_headers, options.default_headers);
    if let Some(value) = authorization.as_deref() {
        push_credential(value, &mut secrets);
    }
    let (resp, deadline) = with_retry_bounded(url, options, &secrets, || {
        retry_count += 1;
        transport.execute(request.clone())
    })
    .await?;

    {
        let span = tracing::Span::current();
        span.record("http.status_code", resp.status().as_u16());
        span.record("http.retry_count", retry_count.saturating_sub(1));
    }

    deadline.run(read_response_json(resp, max_response_bytes)).await
}

/// Send a POST request with a JSON body and return the raw response bytes.
///
/// Identical to `post_json_raw` except it returns `bytes::Bytes` instead of
/// deserializing JSON.  Useful for endpoints that return binary data (e.g.
/// text-to-speech audio).
///
/// Retries on 429 / 5xx according to `max_retries`.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub async fn post_binary(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    body: Bytes,
    max_retries: u32,
) -> Result<Bytes> {
    let transport = ReqwestTransport::new(client.clone());
    post_binary_bounded(
        &transport,
        url,
        auth_header,
        extra_headers,
        body,
        default_options(max_retries),
    )
    .await
}

#[tracing::instrument(
    name = "post_binary",
    level = "debug",
    skip_all,
    fields(
        http.method = "POST",
        http.url = %url,
        http.status_code = tracing::field::Empty,
        http.retry_count = tracing::field::Empty,
    )
)]

pub(crate) async fn post_binary_bounded(
    transport: &dyn HttpTransport,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    body: Bytes,
    options: ResponseReadOptions<'_>,
) -> Result<Bytes> {
    let max_response_bytes = options.max_response_bytes;
    let mut retry_count = 0u32;

    let request = build_request(
        http::Method::POST,
        url,
        RequestHeaders {
            auth: auth_header,
            extra: extra_headers,
            request_headers: options.request_headers,
            defaults: options.default_headers,
        },
        Some("application/json"),
        body,
    )?;
    let authorization = request_authorization(&request);
    let mut secrets = sensitive_header_values(auth_header, extra_headers, options.default_headers);
    if let Some(value) = authorization.as_deref() {
        push_credential(value, &mut secrets);
    }
    let (resp, deadline) = with_retry_bounded(url, options, &secrets, || {
        retry_count += 1;
        transport.execute(request.clone())
    })
    .await?;

    {
        let span = tracing::Span::current();
        span.record("http.status_code", resp.status().as_u16());
        span.record("http.retry_count", retry_count.saturating_sub(1));
    }

    deadline.run(read_response_body(resp, max_response_bytes)).await
}

/// One part of a `multipart/form-data` body.
pub(crate) struct MultipartPart<'a> {
    pub field: &'a str,
    pub filename: Option<&'a str>,
    pub bytes: Bytes,
}

/// A boundary that does not occur in the parts.
fn multipart_boundary() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("liter-llm-{nanos:x}-{sequence:x}")
}

/// Encode `value` for a quoted `multipart/form-data` parameter.
///
/// A raw CR or LF ends the part headers and lets `value` inject headers of its own, and
/// a raw quote or backslash ends the quoted string early. Line breaks are percent-encoded
/// as RFC 7578 recommends; the quoted-string metacharacters are backslash-escaped.
fn escape_multipart_parameter(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\r' => escaped.push_str("%0D"),
            '\n' => escaped.push_str("%0A"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Encode `parts` as a `multipart/form-data` body and its content type.
fn multipart_body(parts: &[MultipartPart<'_>]) -> (String, Bytes) {
    let boundary = multipart_boundary();
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(format!("Content-Disposition: form-data; name=\"{}\"", part.field).as_bytes());
        if let Some(filename) = part.filename {
            let filename = escape_multipart_parameter(filename);
            body.extend_from_slice(format!("; filename=\"{filename}\"").as_bytes());
        }
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(&part.bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), Bytes::from(body))
}

/// Send a POST request with a multipart form body and return the raw response JSON.
///
/// Used for file uploads (Files API, audio transcription).  Multipart forms are
/// sent once and cannot be cheaply cloned, so this function does **not** retry on
/// failure — file uploads are not idempotent anyway.
///
/// `auth_header` is `Some((name, value))` when the provider requires
/// authentication, or `None` when no auth header should be added.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub async fn post_multipart(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    parts: Vec<MultipartPart<'_>>,
) -> Result<serde_json::Value> {
    let transport = ReqwestTransport::new(client.clone());
    post_multipart_bounded(&transport, url, auth_header, extra_headers, &parts, default_options(0)).await
}

#[tracing::instrument(
    name = "post_multipart",
    level = "debug",
    skip_all,
    fields(
        http.method = "POST",
        http.url = %url,
        http.status_code = tracing::field::Empty,
    )
)]

pub(crate) async fn post_multipart_bounded(
    transport: &dyn HttpTransport,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    parts: &[MultipartPart<'_>],
    options: ResponseReadOptions<'_>,
) -> Result<serde_json::Value> {
    // ~keep A multipart body is sent once, so `max_retries` is not used.
    let ResponseReadOptions {
        max_response_bytes,
        timeout,
        invalid_key_as_400,
        network_rule,
        outbound_policy,
        provider,
        ..
    } = options;
    crate::provider::validate_outbound_url_for(url, outbound_policy).await?;
    crate::provider::validate_literal_host_for(url, network_rule)?;
    let deadline = Deadline::after(timeout);
    let (content_type, body) = multipart_body(parts);
    let request = build_request(
        http::Method::POST,
        url,
        RequestHeaders {
            auth: auth_header,
            extra: extra_headers,
            request_headers: options.request_headers,
            defaults: options.default_headers,
        },
        Some(&content_type),
        body,
    )?;

    let authorization = request_authorization(&request);
    let mut secrets = sensitive_header_values(auth_header, extra_headers, options.default_headers);
    if let Some(value) = authorization.as_deref() {
        push_credential(value, &mut secrets);
    }
    let resp = deadline
        .run(async { transport.execute(request).await.map_err(LiterLlmError::from) })
        .await?;

    {
        let span = tracing::Span::current();
        span.record("http.status_code", resp.status().as_u16());
    }

    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        let server_retry_after = retry_after_from_headers(resp.headers());
        let headers = upstream_headers(resp.headers(), &secrets);
        let text = redact_sensitive_values(
            &deadline.run(read_error_text(resp, max_response_bytes)).await?,
            &secrets,
        );
        let detail = crate::error::UpstreamError::from_reply(provider, status, &text, headers, &secrets);
        return Err(LiterLlmError::from_status_with_upstream(
            status,
            &text,
            server_retry_after,
            invalid_key_as_400,
            detail,
        ));
    }

    deadline.run(read_response_json(resp, max_response_bytes)).await
}

/// Send a GET request and return the raw response JSON as `serde_json::Value`.
///
/// Returns a raw `serde_json::Value` without deserializing into a typed `T`.
/// Useful for endpoints where the caller needs to inspect or transform the
/// response before deserialization (e.g. GET /files/{id}, GET /batches/{id}).
///
/// Retries on 429 / 5xx according to `max_retries`.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub async fn get_json_raw(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    max_retries: u32,
) -> Result<serde_json::Value> {
    let transport = ReqwestTransport::new(client.clone());
    get_json_raw_bounded(
        &transport,
        url,
        auth_header,
        extra_headers,
        default_options(max_retries),
    )
    .await
}

#[tracing::instrument(
    name = "get_json_raw",
    level = "debug",
    skip_all,
    fields(
        http.method = "GET",
        http.url = %url,
        http.status_code = tracing::field::Empty,
        http.retry_count = tracing::field::Empty,
    )
)]

pub(crate) async fn get_json_raw_bounded(
    transport: &dyn HttpTransport,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    options: ResponseReadOptions<'_>,
) -> Result<serde_json::Value> {
    let max_response_bytes = options.max_response_bytes;
    let mut retry_count = 0u32;

    let request = build_request(
        http::Method::GET,
        url,
        RequestHeaders {
            auth: auth_header,
            extra: extra_headers,
            request_headers: options.request_headers,
            defaults: options.default_headers,
        },
        None,
        Bytes::new(),
    )?;
    let authorization = request_authorization(&request);
    let mut secrets = sensitive_header_values(auth_header, extra_headers, options.default_headers);
    if let Some(value) = authorization.as_deref() {
        push_credential(value, &mut secrets);
    }
    let (resp, deadline) = with_retry_bounded(url, options, &secrets, || {
        retry_count += 1;
        transport.execute(request.clone())
    })
    .await?;

    {
        let span = tracing::Span::current();
        span.record("http.status_code", resp.status().as_u16());
        span.record("http.retry_count", retry_count.saturating_sub(1));
    }

    deadline.run(read_response_json(resp, max_response_bytes)).await
}

/// Send a DELETE request and return the raw response JSON.
///
/// Same retry/auth/header pattern as `get_json_raw` but uses the HTTP DELETE method.
/// Used for resource deletion endpoints (e.g. DELETE /files/{id}).
///
/// Retries on 429 / 5xx according to `max_retries`.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub async fn delete_json(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    max_retries: u32,
) -> Result<serde_json::Value> {
    let transport = ReqwestTransport::new(client.clone());
    delete_json_bounded(
        &transport,
        url,
        auth_header,
        extra_headers,
        default_options(max_retries),
    )
    .await
}

#[tracing::instrument(
    name = "delete_json",
    level = "debug",
    skip_all,
    fields(
        http.method = "DELETE",
        http.url = %url,
        http.status_code = tracing::field::Empty,
        http.retry_count = tracing::field::Empty,
    )
)]

pub(crate) async fn delete_json_bounded(
    transport: &dyn HttpTransport,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    options: ResponseReadOptions<'_>,
) -> Result<serde_json::Value> {
    let max_response_bytes = options.max_response_bytes;
    let mut retry_count = 0u32;

    let request = build_request(
        http::Method::DELETE,
        url,
        RequestHeaders {
            auth: auth_header,
            extra: extra_headers,
            request_headers: options.request_headers,
            defaults: options.default_headers,
        },
        None,
        Bytes::new(),
    )?;
    let authorization = request_authorization(&request);
    let mut secrets = sensitive_header_values(auth_header, extra_headers, options.default_headers);
    if let Some(value) = authorization.as_deref() {
        push_credential(value, &mut secrets);
    }
    let (resp, deadline) = with_retry_bounded(url, options, &secrets, || {
        retry_count += 1;
        transport.execute(request.clone())
    })
    .await?;

    {
        let span = tracing::Span::current();
        span.record("http.status_code", resp.status().as_u16());
        span.record("http.retry_count", retry_count.saturating_sub(1));
    }

    deadline.run(read_response_json(resp, max_response_bytes)).await
}

/// Send a GET request and return the raw response bytes.
///
/// Used for endpoints that return binary data (e.g. GET /files/{id}/content
/// for downloading file contents).
///
/// Retries on 429 / 5xx according to `max_retries`.
#[allow(dead_code, reason = "retain the unconfigured raw request entry point")]
pub async fn get_binary(
    client: &reqwest::Client,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    max_retries: u32,
) -> Result<Bytes> {
    let transport = ReqwestTransport::new(client.clone());
    get_binary_bounded(
        &transport,
        url,
        auth_header,
        extra_headers,
        default_options(max_retries),
    )
    .await
}

#[tracing::instrument(
    name = "get_binary",
    level = "debug",
    skip_all,
    fields(
        http.method = "GET",
        http.url = %url,
        http.status_code = tracing::field::Empty,
        http.retry_count = tracing::field::Empty,
    )
)]

pub(crate) async fn get_binary_bounded(
    transport: &dyn HttpTransport,
    url: &str,
    auth_header: Option<(&str, &str)>,
    extra_headers: &[(&str, &str)],
    options: ResponseReadOptions<'_>,
) -> Result<Bytes> {
    let max_response_bytes = options.max_response_bytes;
    let mut retry_count = 0u32;

    let request = build_request(
        http::Method::GET,
        url,
        RequestHeaders {
            auth: auth_header,
            extra: extra_headers,
            request_headers: options.request_headers,
            defaults: options.default_headers,
        },
        None,
        Bytes::new(),
    )?;
    let authorization = request_authorization(&request);
    let mut secrets = sensitive_header_values(auth_header, extra_headers, options.default_headers);
    if let Some(value) = authorization.as_deref() {
        push_credential(value, &mut secrets);
    }
    let (resp, deadline) = with_retry_bounded(url, options, &secrets, || {
        retry_count += 1;
        transport.execute(request.clone())
    })
    .await?;

    {
        let span = tracing::Span::current();
        span.record("http.status_code", resp.status().as_u16());
        span.record("http.retry_count", retry_count.saturating_sub(1));
    }

    deadline.run(read_response_body(resp, max_response_bytes)).await
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};

    use serial_test::serial;

    use super::*;
    use crate::provider::{OutboundPolicy, set_outbound_policy};
    use crate::tests::ClosingPort;

    fn one_shot_json_server() -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind JSON server");
        let address = listener.local_addr().expect("JSON server address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept JSON request");
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).expect("read JSON request");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}")
                .expect("write JSON response");
        });
        (format!("http://{address}/v1/chat/completions"), handle)
    }

    pub(super) fn one_shot_server(response: String) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind HTTP server");
        let address = listener.local_addr().expect("HTTP server address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept HTTP request");
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).expect("read HTTP request");
            stream.write_all(response.as_bytes()).expect("write HTTP response");
        });
        (address, handle)
    }

    /// The reqwest transport with a count of the attempts it made.
    struct CountingTransport {
        inner: ReqwestTransport,
        calls: std::sync::atomic::AtomicU32,
    }

    impl CountingTransport {
        fn new() -> Self {
            Self {
                inner: ReqwestTransport::new(reqwest::Client::new()),
                calls: std::sync::atomic::AtomicU32::new(0),
            }
        }

        fn calls(&self) -> u32 {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl HttpTransport for CountingTransport {
        fn execute<'a>(
            &'a self,
            request: http::Request<Bytes>,
        ) -> crate::http::transport::TransportFuture<'a, std::result::Result<TransportResponse, TransportError>>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.execute(request)
        }
    }

    fn get_request(url: &str) -> http::Request<Bytes> {
        build_request(
            http::Method::GET,
            url,
            RequestHeaders {
                auth: None,
                extra: &[],
                request_headers: &[],
                defaults: &[],
            },
            None,
            Bytes::new(),
        )
        .expect("build the request")
    }

    #[derive(Clone, Default)]
    struct RetryWarnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for RetryWarnings {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
        }

        fn new_span(&self, _attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().target() != module_path!().trim_end_matches("::tests") {
                return;
            }
            let mut fields = WarningFields::default();
            event.record(&mut fields);
            self.0.lock().expect("warning capture lock").push(fields.0);
        }
    }

    #[derive(Default)]
    struct WarningFields(String);

    impl tracing::field::Visit for WarningFields {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            write!(&mut self.0, "{}={value:?} ", field.name()).expect("write warning fields");
        }
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn with_retry_warning_omits_endpoint_credentials() {
        use tracing::instrument::WithSubscriber as _;

        let transport = CountingTransport::new();
        let port = ClosingPort::new();
        let url = format!("{}path-secret-marker?key=query-secret-marker", port.url());
        let warnings = RetryWarnings::default();
        let result = with_retry(&transport, get_request(&url), 1)
            .with_subscriber(warnings.clone())
            .await;

        assert!(result.is_err(), "closed port must fail after exhausting retries");
        assert_eq!(transport.calls(), 2, "one retry must perform two actual requests");
        let events = warnings.0.lock().expect("warning capture lock");
        assert_eq!(events.len(), 1, "must capture the real transport retry warning");
        let warning = &events[0];
        assert!(warning.contains("transport-level error sending request; retrying"));
        assert!(
            warning.contains("error=error sending request"),
            "retain transport error category"
        );
        assert!(warning.contains("attempt=1"));
        assert!(warning.contains("max_retries=1"));
        assert!(
            !warning.contains("path-secret-marker"),
            "must not log endpoint path credentials"
        );
        assert!(
            !warning.contains("query-secret-marker"),
            "must not log endpoint query credentials"
        );
        assert!(!warning.contains("127.0.0.1"), "must remove the complete URL");
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn with_retry_retries_transport_errors_before_giving_up() {
        // ~keep Regression test for #44: before the fix, `send().await?` propagated a
        // transport-level error (e.g. connection refused) immediately via `?`,
        // bypassing the retry loop entirely regardless of `max_retries`.
        let transport = CountingTransport::new();
        let port = ClosingPort::new();
        let url = port.url().to_owned();

        let result = with_retry(&transport, get_request(&url), 2).await;

        assert!(
            result.is_err(),
            "every attempt fails at the transport layer, so the final result must be Err"
        );
        assert_eq!(
            transport.calls(),
            3,
            "must attempt once plus 2 retries (matching max_retries) before giving up"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn with_retry_does_not_retry_transport_errors_when_max_retries_is_zero() {
        let transport = CountingTransport::new();
        let port = ClosingPort::new();
        let url = port.url().to_owned();

        let result = with_retry(&transport, get_request(&url), 0).await;

        assert!(result.is_err());
        assert_eq!(
            transport.calls(),
            1,
            "max_retries = 0 must still make exactly one attempt and no retries"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn post_json_raw_rejects_direct_private_url_under_deny_private() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = post_json_raw(
            &reqwest::Client::new(),
            ClosingPort::new().url(),
            None,
            &[],
            Bytes::from_static(b"{}"),
            0,
        )
        .await;
        set_outbound_policy(OutboundPolicy::Off);

        assert!(
            matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
            "private request URL must be rejected by the policy before reqwest connects: {result:?}"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn post_json_raw_allows_local_mock_when_policy_is_off() {
        set_outbound_policy(OutboundPolicy::Off);
        let (url, server) = one_shot_json_server();

        let result = post_json_raw(&reqwest::Client::new(), &url, None, &[], Bytes::from_static(b"{}"), 0).await;

        server.join().expect("JSON server thread");
        assert_eq!(
            result.expect("Off policy must preserve local mock access"),
            serde_json::json!({})
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn post_multipart_rejects_direct_private_url_under_deny_private() {
        set_outbound_policy(OutboundPolicy::DenyPrivate);
        let result = post_multipart(&reqwest::Client::new(), ClosingPort::new().url(), None, &[], Vec::new()).await;
        set_outbound_policy(OutboundPolicy::Off);

        assert!(
            matches!(result, Err(LiterLlmError::OutboundForbidden { .. })),
            "private multipart URL must be rejected before reqwest connects: {result:?}"
        );
    }

    #[tokio::test]
    #[serial(outbound_policy)]
    async fn post_multipart_returns_redirect_response_without_following() {
        set_outbound_policy(OutboundPolicy::Off);
        let (source_address, source) = one_shot_server(
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/token\r\nContent-Length: 0\r\n\r\n".to_owned(),
        );
        let source_url = format!("http://multipart.test:{}/upload", source_address.port());
        let client = crate::provider::configure_outbound_client_builder(
            reqwest::Client::builder().resolve("multipart.test", source_address),
            None,
        )
        .build()
        .expect("multipart redirect client");
        set_outbound_policy(OutboundPolicy::Allowlist(vec![
            url::Url::parse(&source_url).expect("source allowlist URL"),
        ]));

        let result = post_multipart(&client, &source_url, None, &[], Vec::new()).await;
        set_outbound_policy(OutboundPolicy::Off);

        source.join().expect("multipart source server");
        assert!(
            matches!(result, Err(LiterLlmError::ServerError { status: 302, .. })),
            "authenticated multipart clients must surface redirects without following them: {result:?}"
        );
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "request_body_tests.rs"]
mod body_tests;
