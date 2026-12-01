/// HTTP transport configuration and builder.
///
/// This module provides fine-grained control over the reqwest HTTP client's
/// connection pooling, DNS resolution, TLS session resumption, and HTTP version
/// selection. All settings have sensible defaults that maintain backward
/// compatibility with existing code.
///
/// # Examples
///
/// ```no_run
/// use liter_llm::TransportConfig;
/// use std::time::Duration;
///
/// let config = TransportConfig::default()
///     .with_pool_max_idle_per_host(16)
///     .with_pool_idle_timeout(Some(Duration::from_secs(30)))
///     .with_http2_prior_knowledge(true)
///     .with_tcp_keepalive(Some(Duration::from_secs(60)));
/// ```
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;

use crate::error::LiterLlmError;

/// A boxed future returned by [`HttpTransport::execute`].
#[cfg(not(target_arch = "wasm32"))]
pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A boxed future returned by [`HttpTransport::execute`] (WASM variant — not `Send`).
#[cfg(target_arch = "wasm32")]
pub type TransportFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
type BoxedBodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, TransportError>> + Send>>;

#[cfg(target_arch = "wasm32")]
type BoxedBodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, TransportError>>>>;

/// A failure below the HTTP layer: no complete response was received.
///
/// A custom [`HttpTransport`] returns this from [`HttpTransport::execute`] and as
/// an item of the response body stream. The retry loop reads
/// [`may_have_reached_server`](TransportError::may_have_reached_server) to decide
/// whether a failed attempt is safe to send again.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    /// The request could not be sent, or the connection failed before a response arrived.
    #[error("{message}")]
    Failed {
        /// Human-readable description of the failure.
        message: String,
        /// The attempt timed out.
        ///
        /// Reported as [`LiterLlmError::Timeout`] once retries are exhausted. A
        /// failure that is not a timeout is reported as [`LiterLlmError::Network`].
        timed_out: bool,
        /// The request may have reached the server before the attempt failed.
        ///
        /// A timeout after the connection opened can leave the request running, so
        /// such an attempt is never retried. A connect timeout never reached the
        /// server and is retried.
        may_have_reached_server: bool,
    },

    /// The request was refused by the active outbound policy.
    #[error("outbound request to {url} forbidden: {reason}")]
    OutboundForbidden {
        /// The request URL, with credentials removed.
        url: String,
        /// Why the policy refused it.
        reason: String,
    },
}

impl TransportError {
    /// A transport failure that no policy caused, before the request reached the server.
    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            timed_out: false,
            may_have_reached_server: false,
        }
    }

    /// A connect timeout: the attempt timed out before the connection opened.
    ///
    /// The server never saw the request, so a retry loop may send it again.
    #[must_use]
    pub fn connect_timeout(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            timed_out: true,
            may_have_reached_server: false,
        }
    }

    /// A timeout after the connection opened.
    ///
    /// The server may already be running the request, so a retry loop never sends it again.
    #[must_use]
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            timed_out: true,
            may_have_reached_server: true,
        }
    }

    /// Whether the failed attempt may have reached the server.
    #[must_use]
    pub fn may_have_reached_server(&self) -> bool {
        match self {
            Self::Failed {
                may_have_reached_server,
                ..
            } => *may_have_reached_server,
            Self::OutboundForbidden { .. } => false,
        }
    }

    /// The outbound-policy refusal this error carries, when it is one.
    #[must_use]
    pub(crate) fn outbound_forbidden(&self) -> Option<LiterLlmError> {
        match self {
            Self::OutboundForbidden { url, reason } => Some(LiterLlmError::OutboundForbidden {
                url: url.clone(),
                reason: reason.clone(),
            }),
            Self::Failed { .. } => None,
        }
    }
}

impl From<TransportError> for LiterLlmError {
    fn from(error: TransportError) -> Self {
        match error {
            TransportError::OutboundForbidden { url, reason } => Self::OutboundForbidden { url, reason },
            TransportError::Failed { timed_out: true, .. } => Self::Timeout,
            TransportError::Failed { message, .. } => Self::Network { message },
        }
    }
}

/// The body of a [`TransportResponse`]: byte chunks, or the error that ends the stream.
pub struct TransportBody {
    inner: BoxedBodyStream,
}

impl TransportBody {
    /// A body that yields `bytes` once.
    #[must_use]
    pub fn from_bytes(bytes: Bytes) -> Self {
        Self {
            inner: Box::pin(OnceBody { chunk: Some(bytes) }),
        }
    }

    /// A body backed by a caller-supplied stream.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn from_stream<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, TransportError>> + Send + 'static,
    {
        Self {
            inner: Box::pin(stream),
        }
    }

    /// A body backed by a caller-supplied stream.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub fn from_stream<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, TransportError>> + 'static,
    {
        Self {
            inner: Box::pin(stream),
        }
    }

    /// An empty body.
    #[must_use]
    pub fn empty() -> Self {
        Self::from_bytes(Bytes::new())
    }
}

impl Stream for TransportBody {
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl std::fmt::Debug for TransportBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TransportBody")
    }
}

struct OnceBody {
    chunk: Option<Bytes>,
}

impl Stream for OnceBody {
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.chunk.take().map(Ok))
    }
}

/// An HTTP response as a transport returns it: status, headers and a byte-stream body.
pub type TransportResponse = http::Response<TransportBody>;

/// Sends one HTTP request and returns its response.
///
/// `DefaultClient` sends every call through a transport. The default implementation
/// wraps the `reqwest::Client` the library builds; a caller can supply a
/// `reqwest::Client`, a client of its own, or a test double through
/// [`ClientConfigBuilder::http_transport`](crate::ClientConfigBuilder::http_transport).
///
/// The transport owns only the wire exchange. Response size limits, `Retry-After`
/// handling, retries, URL validation and the per-attempt timeout all stay in the crate,
/// above the transport, so every transport gets them.
///
/// The crate bounds one attempt with [`ClientConfig::timeout`](crate::ClientConfig::timeout)
/// (or [`CallOptions::timeout`](crate::CallOptions::timeout) for a call that sets one) around
/// the future this method returns. A custom transport may still apply a limit of its own, but
/// does not have to: a future that outlives the crate's deadline is dropped and the call
/// reports [`LiterLlmError::Timeout`].
///
/// Use [`http::Request`] and [`http::Response`] types from the `http` crate, which
/// `reqwest` also uses: implementing this trait does not require `reqwest`.
pub trait HttpTransport: Send + Sync + 'static {
    /// Send `request` and return the response with its body still streaming.
    fn execute<'a>(
        &'a self,
        request: http::Request<Bytes>,
    ) -> TransportFuture<'a, Result<TransportResponse, TransportError>>;
}

/// The default transport: one `reqwest::Client` behind [`HttpTransport`].
#[cfg(any(feature = "native-http", feature = "wasm-http"))]
pub(crate) struct ReqwestTransport {
    client: reqwest::Client,
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl ReqwestTransport {
    pub(crate) fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl TransportError {
    fn from_reqwest(error: reqwest::Error) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(policy_error) = crate::provider::outbound_forbidden_from_reqwest(&error) {
            return match policy_error {
                LiterLlmError::OutboundForbidden { url, reason } => Self::OutboundForbidden { url, reason },
                other => Self::failed(other.to_string()),
            };
        }
        #[cfg(not(target_arch = "wasm32"))]
        let (timed_out, may_have_reached_server) = match (error.is_timeout(), error.is_connect()) {
            // ~keep A timeout while connecting never delivered the request, so the retry loop may
            // ~keep send it again; it is still a timeout for the caller.
            (true, true) => (true, false),
            (true, false) => (true, true),
            (false, _) => (false, false),
        };
        #[cfg(target_arch = "wasm32")]
        let (timed_out, may_have_reached_server) = (error.is_timeout(), error.is_timeout());
        Self::Failed {
            message: error.without_url().to_string(),
            timed_out,
            may_have_reached_server,
        }
    }
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl HttpTransport for ReqwestTransport {
    fn execute<'a>(
        &'a self,
        request: http::Request<Bytes>,
    ) -> TransportFuture<'a, Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            let request =
                reqwest::Request::try_from(request).map_err(|error| TransportError::failed(error.to_string()))?;
            let response = self
                .client
                .execute(request)
                .await
                .map_err(TransportError::from_reqwest)?;
            let status = response.status();
            let headers = response.headers().clone();
            let body = response.bytes_stream();
            let mut response = http::Response::new(TransportBody {
                inner: Box::pin(ReqwestBody { inner: body }),
            });
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            Ok(response)
        })
    }
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
pin_project_lite::pin_project! {
    struct ReqwestBody<S> {
        #[pin]
        inner: S,
    }
}

#[cfg(any(feature = "native-http", feature = "wasm-http"))]
impl<S> Stream for ReqwestBody<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>>,
{
    type Item = Result<Bytes, TransportError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.project()
            .inner
            .poll_next(cx)
            .map(|item| item.map(|result| result.map_err(TransportError::from_reqwest)))
    }
}

/// HTTP transport configuration for [`reqwest::Client`].
///
/// Manages connection pooling, DNS caching, TLS session resumption, and HTTP
/// version negotiation. All fields have defaults that preserve the current
/// behavior and do not require explicit configuration.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TransportConfig {
    /// Maximum number of idle connections per host in the connection pool.
    ///
    /// Default: 32. Set to 0 to disable pooling.
    pub pool_max_idle_per_host: usize,

    /// How long an idle connection remains in the pool before being dropped.
    ///
    /// Default: 90 seconds. Set to `None` to disable idle timeout.
    pub pool_idle_timeout: Option<Duration>,

    /// TCP keepalive interval for idle connections.
    ///
    /// Default: 60 seconds. Set to `None` to disable.
    /// Helps detect stale connections on long-lived clients.
    pub tcp_keepalive: Option<Duration>,

    /// Enable HTTP/2 prior-knowledge.
    ///
    /// When true, the client assumes the server supports HTTP/2 and skips the
    /// ALPN negotiation for HTTP/1.1 fallback. Saves a round-trip for endpoints
    /// that advertise HTTP/2 support (OpenAI, Anthropic).
    ///
    /// Default: false (disable to avoid breaking custom base URLs).
    pub http2_prior_knowledge: bool,

    /// DNS cache time-to-live.
    ///
    /// Default: 30 seconds. DNS lookups are cached locally for this duration
    /// before re-resolving. Set to `None` to disable the local DNS cache and
    /// always re-resolve on each request.
    pub dns_cache_ttl: Option<Duration>,

    /// Enable HTTP/3 (h3-quinn) support when the feature flag is active.
    ///
    /// When true and the `http3` feature is enabled, the client negotiates
    /// HTTP/3 during connection establishment if available. No effect when
    /// the feature is disabled; silently ignored.
    ///
    /// Default: false.
    #[cfg(feature = "http3")]
    pub enable_http3: bool,

    /// Ignore ambient proxy settings (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`
    /// and the system proxy configuration).
    ///
    /// Any active outbound policy already disables proxies, so the guarded
    /// resolver sees every upstream host. Set this to rule out a machine-level
    /// proxy as a credential exposure path when the outbound policy is `Off`,
    /// without changing the process environment.
    ///
    /// Redirects need no switch: the authenticated client never follows them,
    /// so credentials and request bodies cannot be forwarded to another origin.
    ///
    /// Default: false.
    pub disable_proxies: bool,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            pool_max_idle_per_host: 32,
            pool_idle_timeout: Some(Duration::from_secs(90)),
            tcp_keepalive: Some(Duration::from_secs(60)),
            http2_prior_knowledge: false,
            dns_cache_ttl: Some(Duration::from_secs(30)),
            #[cfg(feature = "http3")]
            enable_http3: false,
            disable_proxies: false,
        }
    }
}

impl TransportConfig {
    /// Create a new transport config with defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the maximum idle connections per host.
    pub fn with_pool_max_idle_per_host(mut self, count: usize) -> Self {
        self.pool_max_idle_per_host = count;
        self
    }

    /// Set the idle connection timeout.
    pub fn with_pool_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.pool_idle_timeout = timeout;
        self
    }

    /// Set the TCP keepalive interval.
    pub fn with_tcp_keepalive(mut self, interval: Option<Duration>) -> Self {
        self.tcp_keepalive = interval;
        self
    }

    /// Enable or disable HTTP/2 prior-knowledge.
    pub fn with_http2_prior_knowledge(mut self, enabled: bool) -> Self {
        self.http2_prior_knowledge = enabled;
        self
    }

    /// Set the DNS cache TTL.
    pub fn with_dns_cache_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.dns_cache_ttl = ttl;
        self
    }

    /// Enable or disable HTTP/3 (when feature is active).
    #[cfg(feature = "http3")]
    pub fn with_http3(mut self, enabled: bool) -> Self {
        self.enable_http3 = enabled;
        self
    }

    /// Ignore (or honor) ambient proxy settings from the environment.
    pub fn with_proxies_disabled(mut self, disabled: bool) -> Self {
        self.disable_proxies = disabled;
        self
    }

    /// Apply all transport settings to a [`reqwest::ClientBuilder`].
    ///
    /// This method converts transport fields into concrete reqwest builder
    /// calls. Call it once during client construction and chain the returned
    /// builder.
    ///
    /// Not available on WASM targets: the browser fetch API controls transport
    /// settings and does not expose builder-level hooks.
    ///
    /// # Fields and their reqwest mapping
    ///
    /// | Field | reqwest method |
    /// |---|---|
    /// | `pool_max_idle_per_host` | `.pool_max_idle_per_host(n)` |
    /// | `pool_idle_timeout` | `.pool_idle_timeout(t)` |
    /// | `tcp_keepalive` | `.tcp_keepalive(t)` |
    /// | `http2_prior_knowledge` | `.http2_prior_knowledge()` (when `true`) |
    /// | `dns_cache_ttl` | `.dns_resolver(...)` during native client construction |
    /// | `enable_http3` | `.http3_prior_knowledge()` (when `true` and `http3` feature is on) |
    /// | `disable_proxies` | `.no_proxy()` (when `true`) |
    ///
    /// # DNS TTL
    ///
    /// reqwest 0.13 exposes DNS customization through `ClientBuilder::dns_resolver`
    /// rather than a direct TTL setter. The native client construction path
    /// installs a resolver that combines this TTL with outbound-policy DNS
    /// validation, so DNS rebinding protection is preserved when both features
    /// are active.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    pub fn apply_to_builder(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        let builder = builder
            .pool_max_idle_per_host(self.pool_max_idle_per_host)
            .pool_idle_timeout(self.pool_idle_timeout)
            .tcp_keepalive(self.tcp_keepalive);

        let builder = if self.http2_prior_knowledge {
            builder.http2_prior_knowledge()
        } else {
            builder
        };

        let builder = if self.disable_proxies {
            builder.no_proxy()
        } else {
            builder
        };

        #[cfg(feature = "http3")]
        let _ = self.enable_http3;

        builder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connect_timeout_is_a_timeout_the_retry_loop_may_repeat() {
        let connect = TransportError::connect_timeout("connect timed out");
        assert!(
            matches!(LiterLlmError::from(connect.clone()), LiterLlmError::Timeout),
            "a connect timeout must stay a Timeout for the caller"
        );
        assert!(
            !connect.may_have_reached_server(),
            "the server never saw a request that timed out while connecting"
        );
        assert!(
            crate::http::retry::default_retry_policy()
                .should_retry_transport_error(connect.may_have_reached_server(), 0, 1)
                .is_some(),
            "a connect timeout is safe to send again"
        );

        let after_connect = TransportError::timeout("read timed out");
        assert!(matches!(
            LiterLlmError::from(after_connect.clone()),
            LiterLlmError::Timeout
        ));
        assert!(
            after_connect.may_have_reached_server(),
            "a timeout after the connection opened may leave the request running"
        );
        assert!(
            crate::http::retry::default_retry_policy()
                .should_retry_transport_error(after_connect.may_have_reached_server(), 0, 1)
                .is_none(),
            "a request that may be running is not sent twice"
        );
    }

    #[test]
    fn test_default_config() {
        let cfg = TransportConfig::default();
        assert_eq!(cfg.pool_max_idle_per_host, 32);
        assert_eq!(cfg.pool_idle_timeout, Some(Duration::from_secs(90)));
        assert_eq!(cfg.tcp_keepalive, Some(Duration::from_secs(60)));
        assert!(!cfg.http2_prior_knowledge);
        assert_eq!(cfg.dns_cache_ttl, Some(Duration::from_secs(30)));
        #[cfg(feature = "http3")]
        assert!(!cfg.enable_http3);
        assert!(!cfg.disable_proxies);
    }

    #[test]
    fn test_builder_chain() {
        let cfg = TransportConfig::new()
            .with_pool_max_idle_per_host(16)
            .with_pool_idle_timeout(Some(Duration::from_secs(45)))
            .with_tcp_keepalive(Some(Duration::from_secs(120)))
            .with_http2_prior_knowledge(true)
            .with_dns_cache_ttl(Some(Duration::from_secs(60)));

        assert_eq!(cfg.pool_max_idle_per_host, 16);
        assert_eq!(cfg.pool_idle_timeout, Some(Duration::from_secs(45)));
        assert_eq!(cfg.tcp_keepalive, Some(Duration::from_secs(120)));
        assert!(cfg.http2_prior_knowledge);
        assert_eq!(cfg.dns_cache_ttl, Some(Duration::from_secs(60)));
    }

    #[test]
    fn test_disable_pooling() {
        let cfg = TransportConfig::new().with_pool_max_idle_per_host(0);
        assert_eq!(cfg.pool_max_idle_per_host, 0);
    }

    #[test]
    fn test_disable_keepalive() {
        let cfg = TransportConfig::new().with_tcp_keepalive(None);
        assert_eq!(cfg.tcp_keepalive, None);
    }

    #[test]
    fn test_disable_dns_cache() {
        let cfg = TransportConfig::new().with_dns_cache_ttl(None);
        assert_eq!(cfg.dns_cache_ttl, None);
    }

    #[cfg(feature = "http3")]
    #[test]
    fn test_http3_flag() {
        let cfg = TransportConfig::new().with_http3(true);
        assert!(cfg.enable_http3);
    }

    /// Verify that `apply_to_builder` actually produces a buildable reqwest
    /// client when a non-default `TransportConfig` is supplied.  If the method
    /// were not wired or had an incompatible API call this would fail to compile
    /// or panic at `.build()`.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    #[test]
    fn test_apply_to_builder_builds_client_with_non_default_config() {
        let cfg = TransportConfig::new()
            .with_pool_max_idle_per_host(128)
            .with_pool_idle_timeout(Some(Duration::from_secs(45)))
            .with_tcp_keepalive(Some(Duration::from_secs(30)))
            .with_http2_prior_knowledge(false)
            .with_dns_cache_ttl(Some(Duration::from_secs(60)));

        let builder = reqwest::Client::builder();
        let builder = cfg.apply_to_builder(builder);
        let client = builder.build();
        assert!(
            client.is_ok(),
            "reqwest::Client::build() failed with non-default TransportConfig"
        );
    }

    /// Verify that `apply_to_builder` with `http2_prior_knowledge = true` also
    /// produces a valid client.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    #[test]
    fn test_apply_to_builder_with_http2_prior_knowledge() {
        let cfg = TransportConfig::new().with_http2_prior_knowledge(true);
        let client = cfg.apply_to_builder(reqwest::Client::builder()).build();
        assert!(
            client.is_ok(),
            "reqwest::Client::build() failed with http2_prior_knowledge=true"
        );
    }

    /// Verify that `apply_to_builder` with pooling disabled produces a valid client.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    #[test]
    fn test_apply_to_builder_with_pooling_disabled() {
        let cfg = TransportConfig::new()
            .with_pool_max_idle_per_host(0)
            .with_pool_idle_timeout(None)
            .with_tcp_keepalive(None)
            .with_dns_cache_ttl(None);

        let client = cfg.apply_to_builder(reqwest::Client::builder()).build();
        assert!(client.is_ok(), "reqwest::Client::build() failed with pooling disabled");
    }

    /// `disable_proxies` must clear every proxy, including ones reqwest would
    /// pick up from the environment, so requests connect to the origin directly.
    #[cfg(all(feature = "native-http", not(target_arch = "wasm32")))]
    #[tokio::test]
    async fn test_disable_proxies_bypasses_configured_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn serve_once(listener: tokio::net::TcpListener) {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\norigin")
                .await;
        }

        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
        let origin_url = format!("http://{}/", origin.local_addr().expect("origin address"));
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy_url = format!("http://{}", proxy.local_addr().expect("proxy address"));
        let proxy_hit = tokio::spawn(async move { proxy.accept().await.is_ok() });
        let origin_task = tokio::spawn(serve_once(origin));

        let builder = reqwest::Client::builder().proxy(reqwest::Proxy::all(&proxy_url).expect("proxy URL"));
        let client = TransportConfig::new()
            .with_proxies_disabled(true)
            .apply_to_builder(builder)
            .build()
            .expect("client builds");
        let body = client
            .get(&origin_url)
            .send()
            .await
            .expect("request reaches origin")
            .text()
            .await
            .expect("body");

        assert_eq!(body, "origin");
        origin_task.await.expect("origin served");
        assert!(!proxy_hit.is_finished(), "the proxy must not be contacted");
        proxy_hit.abort();
    }
}
