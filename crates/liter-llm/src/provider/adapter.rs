//! The public extension point for a provider the application adds itself.
//!
//! [`ProviderAdapter`] is the object-safe, public half of the crate's internal provider
//! contract: an adapter says where its endpoint is and how to word a request and read the
//! reply, and the client keeps the transport, the retries, the credentials and the outbound
//! policy.

use std::borrow::Cow;
use std::sync::Arc;

use crate::error::{LiterLlmError, Result};
use crate::provider::{Provider, StreamFormat, parse_openai_stream_event};
use crate::types::ChatCompletionChunk;

/// A provider that the application adds itself, over its own wire format.
///
/// The built-in providers implement the crate's internal provider trait directly. This trait is
/// the stable public extension point for everything else: a gateway whose request shape,
/// signing or error format is not OpenAI-compatible needs no fork of the crate and no
/// translating proxy in front of it.
///
/// An adapter serves every request of a client built with `DefaultClient::with_provider`, or
/// through `ClientConfigBuilder::provider_adapter` when the client passes through Tower (a
/// `ManagedClient`). The adapter is pinned: a model name with another provider's `provider/`
/// prefix still goes to it, and only the adapter's own `name/` prefix is stripped.
///
/// # What the client does around an adapter
///
/// - The client runs the checks it runs for every provider (a non-empty `model`), resolves the
///   credential, applies the outbound policy, retries and enforces its budgets. The adapter never
///   sees the HTTP client.
/// - [`transform_request`](Self::transform_request) runs after the model prefix is stripped and
///   the `stream` flag is set. No provider-specific field has been range-checked: a range the
///   endpoint enforces, such as `presence_penalty` in `[-2.0, 2.0]`, is the adapter's to check.
/// - Typed `cache_control` and `is_error` markers are removed before the transform runs unless
///   [`accepts_cache_control`](Self::accepts_cache_control) or
///   [`accepts_cache_control_for`](Self::accepts_cache_control_for) and
///   [`accepts_tool_result_error`](Self::accepts_tool_result_error) say the endpoint reads them.
/// - [`transform_response`](Self::transform_response) runs on the raw reply, before
///   deserialization into the canonical types.
/// - [`build_url`](Self::build_url) and [`build_stream_url`](Self::build_stream_url) are the
///   only places the request URL is built, and the outbound policy checks its host.
/// - [`map_error`](Self::map_error) rewrites the error the client classified from an HTTP status
///   or a stream event, so the caller reads the gateway's error format.
///
/// Authentication is [`ClientConfig::credential_provider`](crate::client::ClientConfig::credential_provider),
/// not a method here: a resolved [`Credential::BearerToken`](crate::auth::Credential::BearerToken)
/// is sent as `Authorization: Bearer <token>`, and with no credential provider a non-empty
/// `api_key` is sent the same way. An endpoint that expects another auth header adds it in
/// [`signing_headers`](Self::signing_headers) from the adapter's own state.
///
/// # Stability
///
/// Every method but `name`, `base_url` and `build_url` has a default. A release may add a
/// method to this trait only with a default implementation, so an existing adapter keeps
/// compiling; a method that needs an implementation from every adapter is a new trait, not a
/// new method. Keep the defaults you do not need instead of reimplementing them, so a later
/// release can improve them.
///
/// # Example
///
/// A gateway that sends `{"prompt": "..."}` and answers `{"completion": "..."}`:
///
/// ```
/// use std::sync::Arc;
///
/// use liter_llm::error::Result;
/// use liter_llm::provider::ProviderAdapter;
/// use liter_llm::{ClientConfigBuilder, DefaultClient};
///
/// struct Gateway;
///
/// impl ProviderAdapter for Gateway {
///     fn name(&self) -> &str {
///         "gateway"
///     }
///
///     fn base_url(&self) -> &str {
///         "https://gateway.internal/v1"
///     }
///
///     fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
///         format!("{}{endpoint_path}", self.base_url())
///     }
///
///     fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
///         let messages = body["messages"].take();
///         body["prompt"] = messages.to_string().into();
///         Ok(())
///     }
///
///     fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
///         let completion = body["completion"].take();
///         let model = body["model"].clone();
///         *body = serde_json::json!({
///             "id": "gateway-1",
///             "object": "chat.completion",
///             "created": 0,
///             "model": model,
///             "choices": [{
///                 "index": 0,
///                 "message": { "role": "assistant", "content": completion },
///                 "finish_reason": "stop",
///             }],
///         });
///         Ok(())
///     }
/// }
///
/// let _client =
///     DefaultClient::with_provider(ClientConfigBuilder::new("gateway-key").build(), Arc::new(Gateway))?;
/// # Ok::<(), liter_llm::LiterLlmError>(())
/// ```
#[cfg_attr(alef, alef(skip))]
pub trait ProviderAdapter: Send + Sync {
    /// Provider name, such as `"gateway"`.
    ///
    /// The client strips a leading `{name}/` from a model before it builds the request, and
    /// names the provider in error messages.
    fn name(&self) -> &str;

    /// Base URL of the provider, such as `"https://gateway.internal/v1"`.
    ///
    /// A `ClientConfig::base_url` moves the adapter to that host without changing any other
    /// part of a request, as it does for a built-in provider.
    fn base_url(&self) -> &str;

    /// The full URL of `endpoint_path` for `model`.
    ///
    /// `endpoint_path` is one of the client's endpoint paths (`"/chat/completions"` for a chat
    /// call), and `model` already has the adapter's prefix stripped. An endpoint that puts the
    /// model in the path, such as `"/model/{model}/invoke"`, overrides this.
    fn build_url(&self, endpoint_path: &str, model: &str) -> String;

    /// Whether [`transform_request`](Self::transform_request) consumes `cache_control` on
    /// system messages, content parts and tool definitions.
    ///
    /// Default: `false`. The client then removes the typed markers before the transform runs,
    /// because a server that does not define them rejects unknown keys. Return `true` when the
    /// endpoint reads them, and keep the markers in the body the adapter builds.
    fn accepts_cache_control(&self) -> bool {
        false
    }

    /// Whether [`transform_request`](Self::transform_request) consumes `cache_control` for
    /// `model`.
    ///
    /// Default: [`accepts_cache_control`](Self::accepts_cache_control). Override when one
    /// adapter serves both a cache-capable and a non-capable model family, the same way a
    /// built-in provider answers for the request model.
    fn accepts_cache_control_for(&self, _model: &str) -> bool {
        self.accepts_cache_control()
    }

    /// Whether [`transform_request`](Self::transform_request) consumes `is_error` on tool
    /// messages.
    ///
    /// Default: `false`; the client then removes the field before the transform runs, for the
    /// same reason as [`accepts_cache_control`](Self::accepts_cache_control).
    fn accepts_tool_result_error(&self) -> bool {
        false
    }

    /// Rewrite the request body before the client sends it.
    ///
    /// The body starts as the canonical OpenAI chat request with `model` and `stream` set. The
    /// client has checked only what it checks for every provider (that `model` is non-empty), so
    /// a range the endpoint enforces, such as `presence_penalty` in `[-2.0, 2.0]`, is still
    /// yours to check. Rebuilding the body into the gateway's own shape is expected; a key the
    /// caller put in `extra_body` is merged back after this step, so it survives a rebuild.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::BadRequest`] for a request the adapter cannot express. The
    /// error reaches the caller unchanged and no request is sent.
    fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
        let _ = body;
        Ok(())
    }

    /// Rewrite the raw reply before the client deserializes it into the canonical types.
    ///
    /// The canonical shape is an OpenAI chat completion (a top-level `choices` array). Reshape a
    /// native reply into it here; a reply that already has that shape passes through.
    ///
    /// # Errors
    ///
    /// Returns an error when the reply cannot be reshaped. The error reaches the caller
    /// unchanged. The default never fails.
    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        let _ = body;
        Ok(())
    }

    /// Parse one event of a chat stream into a [`ChatCompletionChunk`].
    ///
    /// `event_data` is the event payload: the text after `data:` for
    /// [`StreamFormat::Sse`], one line for [`StreamFormat::Ndjson`], and the frame body for
    /// [`StreamFormat::AwsEventStream`]. The `[DONE]` sentinel is consumed by the transport
    /// before this method runs.
    ///
    /// The default parses the OpenAI chat chunk shape, including the error object an
    /// OpenAI-compatible server may send mid-stream.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Streaming`] when the event cannot be parsed. The error reaches
    /// the caller as an item of the stream, and the transport keeps reading the events that
    /// follow, so a later well-formed event can still parse.
    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        parse_openai_stream_event(event_data, false)
    }

    /// Rewrite an error before the caller sees it.
    ///
    /// The client classifies an HTTP status and a mid-stream error object into a
    /// [`LiterLlmError`]. This is where a gateway's own code or message is mapped onto that
    /// vocabulary. It runs on the error of a request that failed to open, and on each error item
    /// of an open chat stream, whether the event parser rejected a payload or the transport
    /// failed; a successful chunk passes through untouched. The default returns the error
    /// unchanged.
    fn map_error(&self, error: LiterLlmError) -> LiterLlmError {
        error
    }

    /// The framing of a chat stream.
    ///
    /// The default is [`StreamFormat::Sse`]. [`StreamFormat::AwsEventStream`] sends each frame's
    /// payload to [`parse_stream_event`](Self::parse_stream_event); the `:event-type` header is
    /// not passed.
    fn stream_format(&self) -> StreamFormat {
        StreamFormat::Sse
    }

    /// The full URL of a streaming request.
    ///
    /// The default delegates to [`build_url`](Self::build_url). Override it when the streaming
    /// endpoint differs, such as `"/converse-stream"` beside `"/converse"`.
    fn build_stream_url(&self, endpoint_path: &str, model: &str) -> String {
        self.build_url(endpoint_path, model)
    }

    /// Headers that sign or otherwise depend on the request.
    ///
    /// Called once per request, after the URL and the body bytes are final, so a signature
    /// covers what the client sends. The returned headers are merged with the client's.
    ///
    /// The [`Credential`](crate::auth::Credential) a credential provider resolved is not passed
    /// here: an adapter that signs with a credential keeps it in its own state. A
    /// [`Credential::BearerToken`](crate::auth::Credential::BearerToken) still reaches the
    /// request as the `Authorization` header, added by the client.
    ///
    /// # Errors
    ///
    /// Returns an error when the headers cannot be computed, such as an internal signing
    /// failure. The request is not sent. The default never fails.
    fn signing_headers(&self, method: &str, url: &str, body: &[u8]) -> Result<Vec<(String, String)>> {
        let _ = (method, url, body);
        Ok(vec![])
    }
}

/// The internal [`Provider`] an adapter is served through.
///
/// Every request of a client with an adapter resolves to this wrapper: it forwards the
/// adapter's methods and fills in the rest of the internal contract with the values a
/// non-OpenAI-compatible provider needs.
pub(crate) struct AdapterProvider {
    adapter: Arc<dyn ProviderAdapter>,
}

impl AdapterProvider {
    pub(crate) fn new(adapter: Arc<dyn ProviderAdapter>) -> Self {
        Self { adapter }
    }
}

impl Provider for AdapterProvider {
    fn name(&self) -> &str {
        self.adapter.name()
    }

    fn base_url(&self) -> &str {
        self.adapter.base_url()
    }

    /// Every model goes to the adapter: it is the provider of its client.
    fn matches_model(&self, _model: &str) -> bool {
        true
    }

    /// The adapter's endpoint is the caller's own, so the key goes there as a bearer token,
    /// like a custom provider. A credential provider still overrides it.
    fn auth_header<'a>(&'a self, api_key: &'a str) -> Option<(Cow<'static, str>, Cow<'a, str>)> {
        if api_key.is_empty() {
            return None;
        }
        Some((Cow::Borrowed("Authorization"), Cow::Owned(format!("Bearer {api_key}"))))
    }

    fn build_url(&self, endpoint_path: &str, model: &str) -> String {
        self.adapter.build_url(endpoint_path, model)
    }

    fn build_stream_url(&self, endpoint_path: &str, model: &str) -> String {
        self.adapter.build_stream_url(endpoint_path, model)
    }

    fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
        self.adapter.transform_request(body)
    }

    /// An adapter owns the tool schemas it sends: they are never adapted.
    fn tool_schema_policy(&self, _model: &str) -> Option<crate::provider::tool_schema::Policy> {
        None
    }

    fn accepts_cache_control(&self) -> bool {
        self.adapter.accepts_cache_control()
    }

    fn accepts_cache_control_for(&self, model: &str) -> bool {
        self.adapter.accepts_cache_control_for(model)
    }

    fn accepts_tool_result_error(&self) -> bool {
        self.adapter.accepts_tool_result_error()
    }

    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        self.adapter.transform_response(body)
    }

    fn transform_error(&self, error: LiterLlmError) -> LiterLlmError {
        self.adapter.map_error(error)
    }

    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        self.adapter.parse_stream_event(event_data)
    }

    fn stream_format(&self) -> StreamFormat {
        self.adapter.stream_format()
    }

    fn signing_headers(&self, method: &str, url: &str, body: &[u8]) -> Result<Vec<(String, String)>> {
        self.adapter.signing_headers(method, url, body)
    }
}

#[cfg(all(test, feature = "native-http", not(target_arch = "wasm32")))]
mod tests;
