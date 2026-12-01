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
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    use futures_util::StreamExt;
    use serde_json::json;
    use serial_test::serial;

    use super::*;
    use crate::client::{ClientConfigBuilder, DefaultClient, LlmClient};
    use crate::provider::{OutboundPolicy, set_outbound_policy};
    use crate::types::{ChatCompletionRequest, FinishReason};

    /// One request the local server took.
    struct Recorded {
        line: String,
        headers: Vec<(String, String)>,
        body: serde_json::Value,
    }

    impl Recorded {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    /// A local server that answers `count` requests with `reply`.
    ///
    /// `base_url` ends in `/v1`, the path the tests' adapters build on.
    fn serve(reply: Vec<u8>, content_type: &'static str, count: usize) -> (String, JoinHandle<Vec<Recorded>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the local server");
        let base_url = format!("http://{}/v1", listener.local_addr().expect("local address"));
        let handle = std::thread::spawn(move || {
            (0..count)
                .map(|_| {
                    let (stream, _) = listener.accept().expect("accept a request");
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).expect("read the request line");
                    let mut headers = Vec::new();
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).expect("read a header line");
                        if header.trim_end().is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':') {
                            let value = value.trim().to_owned();
                            if name.eq_ignore_ascii_case("content-length") {
                                length = value.parse().expect("a numeric content length");
                            }
                            headers.push((name.to_owned(), value));
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).expect("read the request body");
                    let mut response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        reply.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(&reply);
                    reader.get_mut().write_all(&response).expect("write the reply");
                    Recorded {
                        line: line.trim_end().to_owned(),
                        headers,
                        body: serde_json::from_slice(&body).expect("a JSON request body"),
                    }
                })
                .collect()
        });
        (base_url, handle)
    }

    /// One chunk of a test stream.
    fn chunk(content: &str, finish: Option<FinishReason>) -> ChatCompletionChunk {
        serde_json::from_value(json!({
            "id": "acme-1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "fast-1",
            "choices": [{
                "index": 0,
                "delta": {"content": content},
                "finish_reason": finish,
            }],
        }))
        .expect("a test chunk")
    }

    fn chat_request(model: &str) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: model.into(),
            messages: vec![],
            ..Default::default()
        }
    }

    /// A gateway that takes the canonical chat body, adds its own flag and answers `{"reply": ...}`.
    struct Gateway {
        base_url: String,
    }

    impl ProviderAdapter for Gateway {
        fn name(&self) -> &str {
            "acme"
        }

        fn base_url(&self) -> &str {
            &self.base_url
        }

        fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
            format!("{}{endpoint_path}", self.base_url)
        }

        fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
            body["acme"] = json!(true);
            Ok(())
        }

        fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
            let reply = body["reply"].take();
            *body = json!({
                "id": "acme-1",
                "object": "chat.completion",
                "created": 0,
                "model": "fast-1",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": reply},
                    "finish_reason": "stop",
                }],
            });
            Ok(())
        }
    }

    /// The same [`Gateway`] at `base_url`, as the client holds it.
    fn gateway(base_url: String) -> Arc<dyn ProviderAdapter> {
        Arc::new(Gateway { base_url })
    }

    /// An adapter whose streams read `{"text": ..., "finish": ...}` events, as neither the
    /// default SSE parser nor the Bedrock event-stream parser would.
    struct TextEvents {
        base_url: String,
        format: StreamFormat,
        stream_path: &'static str,
    }

    impl ProviderAdapter for TextEvents {
        fn name(&self) -> &str {
            "acme"
        }

        fn base_url(&self) -> &str {
            &self.base_url
        }

        fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
            format!("{}{endpoint_path}", self.base_url)
        }

        fn build_stream_url(&self, _endpoint_path: &str, _model: &str) -> String {
            format!("{}{}", self.base_url, self.stream_path)
        }

        fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
            let event: serde_json::Value =
                serde_json::from_str(event_data).map_err(|error| LiterLlmError::Streaming {
                    message: format!("acme sent an unreadable event: {error}"),
                })?;
            let text = event["text"].as_str().unwrap_or_default();
            let finish = match event["finish"].as_str() {
                Some("stop") => Some(FinishReason::Stop),
                _ => None,
            };
            Ok(Some(chunk(text, finish)))
        }

        fn stream_format(&self) -> StreamFormat {
            self.format
        }
    }

    fn text_events(base_url: String, format: StreamFormat, stream_path: &'static str) -> Arc<dyn ProviderAdapter> {
        Arc::new(TextEvents {
            base_url,
            format,
            stream_path,
        })
    }

    fn client(config: ClientConfigBuilder, adapter: Arc<dyn ProviderAdapter>) -> DefaultClient {
        DefaultClient::with_provider(config.build(), adapter).expect("client construction should succeed")
    }

    /// Revert line: resolve the provider from the model instead of from the adapter, and this
    /// request goes to OpenAI (or fails on the missing key) rather than to the local server.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn chat_goes_to_the_adapter_and_passes_through_its_transforms() {
        set_outbound_policy(OutboundPolicy::Off);
        let (base_url, server) = serve(br#"{"reply":"hello from acme"}"#.to_vec(), "application/json", 1);

        let reply = client(ClientConfigBuilder::new("acme-key"), gateway(base_url))
            .chat(chat_request("acme/fast-1"))
            .await
            .expect("the chat call should succeed");
        let requests = server.join().expect("join the local server");

        assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
        assert_eq!(requests[0].header("authorization"), Some("Bearer acme-key"));
        assert_eq!(
            requests[0].body["model"],
            json!("fast-1"),
            "the adapter's prefix is stripped"
        );
        assert_eq!(requests[0].body["acme"], json!(true), "transform_request ran");
        assert_eq!(reply.choices[0].message.text().as_deref(), Some("hello from acme"));
    }

    /// Revert line: parse the events with the default OpenAI chunk parser instead of the
    /// adapter's, and this stream fails on the first event.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn sse_stream_events_go_through_the_adapter_parser() {
        set_outbound_policy(OutboundPolicy::Off);
        let reply = b"data: {\"text\":\"Hel\"}\n\ndata: {\"text\":\"lo\",\"finish\":\"stop\"}\n\n".to_vec();
        let (base_url, server) = serve(reply, "text/event-stream", 1);

        let chunks: Vec<ChatCompletionChunk> = client(
            ClientConfigBuilder::new("acme-key"),
            text_events(base_url, StreamFormat::Sse, "/stream"),
        )
        .chat_stream(chat_request("fast-1"))
        .await
        .expect("the stream should open")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()
        .expect("every event should parse");
        let requests = server.join().expect("join the local server");

        assert_eq!(requests[0].line, "POST /v1/stream HTTP/1.1");
        assert_eq!(requests[0].body["stream"], json!(true));
        let text: String = chunks
            .iter()
            .flat_map(|chunk| chunk.choices.iter())
            .filter_map(|choice| choice.delta.content.clone())
            .collect();
        assert_eq!(text, "Hello");
        assert_eq!(
            chunks.last().expect("a chunk").choices[0].finish_reason,
            Some(FinishReason::Stop)
        );
    }

    /// Build one AWS EventStream frame: prelude, headers, payload, message CRC.
    fn frame(event_type: &str, payload: &str) -> Vec<u8> {
        frame_with(&[(":message-type", "event"), (":event-type", event_type)], payload)
    }

    /// Build one AWS EventStream frame from its own headers.
    fn frame_with(headers: &[(&str, &str)], payload: &str) -> Vec<u8> {
        // Frame prelude: total length, headers length, prelude CRC.
        const PRELUDE: usize = 12;
        // Message CRC that closes the frame.
        const MESSAGE_CRC: usize = 4;
        // Header value type byte for a string value.
        const HEADER_TYPE_STRING: u8 = 7;
        let headers = {
            let mut encoded = Vec::new();
            for (name, value) in headers {
                encoded.push(u8::try_from(name.len()).expect("a short header name"));
                encoded.extend_from_slice(name.as_bytes());
                encoded.push(HEADER_TYPE_STRING);
                encoded.extend_from_slice(&u16::try_from(value.len()).expect("a short header value").to_be_bytes());
                encoded.extend_from_slice(value.as_bytes());
            }
            encoded
        };
        let total = PRELUDE + headers.len() + payload.len() + MESSAGE_CRC;
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&u32::try_from(total).expect("a short frame").to_be_bytes());
        frame.extend_from_slice(&u32::try_from(headers.len()).expect("short headers").to_be_bytes());
        frame.extend_from_slice(&crc32(&frame).to_be_bytes());
        frame.extend_from_slice(&headers);
        frame.extend_from_slice(payload.as_bytes());
        frame.extend_from_slice(&crc32(&frame).to_be_bytes());
        frame
    }

    /// CRC-32/ISO-HDLC, the checksum of an EventStream frame.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = u32::MAX;
        for byte in data {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// The adapter's own `base_url` is a name; a client `base_url` moves it to that host, which
    /// is how a test points an adapter at a mock server.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn a_client_base_url_moves_the_adapter_to_another_host() {
        set_outbound_policy(OutboundPolicy::Off);
        let (base_url, server) = serve(br#"{"reply":"rebased"}"#.to_vec(), "application/json", 1);

        let reply = client(
            ClientConfigBuilder::new("acme-key").base_url(base_url),
            gateway("https://api.acme.example/v1".into()),
        )
        .chat(chat_request("fast-1"))
        .await
        .expect("the chat call should succeed");
        let requests = server.join().expect("join the local server");

        assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
        assert_eq!(reply.choices[0].message.text().as_deref(), Some("rebased"));
    }

    /// Revert line: drop the adapter early return in `resolve_provider_for_model`, and
    /// `ollama/llama3` goes to the native Ollama provider instead of the adapter.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn a_model_naming_another_provider_still_goes_to_the_adapter() {
        set_outbound_policy(OutboundPolicy::Off);
        let (base_url, server) = serve(br#"{"reply":"pinned"}"#.to_vec(), "application/json", 2);
        let client = client(
            ClientConfigBuilder::new("acme-key").base_url(base_url),
            gateway("https://api.acme.example/v1".into()),
        );

        for model in ["openai/gpt-4o", "ollama/llama3"] {
            client
                .chat(chat_request(model))
                .await
                .expect("the chat call should succeed");
        }
        let requests = server.join().expect("join the local server");

        assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
        assert_eq!(
            requests[0].body["model"],
            json!("openai/gpt-4o"),
            "only the adapter's own prefix is stripped"
        );
        assert_eq!(requests[1].line, "POST /v1/chat/completions HTTP/1.1");
        assert_eq!(requests[1].body["model"], json!("ollama/llama3"));
    }

    /// A managed client routes its requests through the adapter from its config, so Tower
    /// middleware wraps the adapter rather than a detected provider.
    #[cfg(feature = "tower")]
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn a_managed_client_uses_the_adapter_from_its_config() {
        set_outbound_policy(OutboundPolicy::Off);
        let (base_url, server) = serve(br#"{"reply":"managed hello"}"#.to_vec(), "application/json", 1);
        let config = ClientConfigBuilder::new("acme-key")
            .provider_adapter(gateway(base_url))
            .build();

        let reply = crate::client::managed::ManagedClient::new(config, None)
            .expect("the managed client should build")
            .chat(chat_request("fast-1"))
            .await
            .expect("the chat call should succeed");
        let requests = server.join().expect("join the local server");

        assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
        assert_eq!(requests[0].body["acme"], json!(true), "transform_request ran");
        assert_eq!(reply.choices[0].message.text().as_deref(), Some("managed hello"));
    }

    /// Revert line: parse the stream with the Bedrock reader in the event-stream arm, and this
    /// stream fails on a payload Bedrock does not read.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn eventstream_events_go_through_the_adapter_parser() {
        set_outbound_policy(OutboundPolicy::Off);
        let mut reply = frame("acme", r#"{"text":"Hi"}"#);
        reply.extend(frame("acme", r#"{"text":"!","finish":"stop"}"#));
        let (base_url, server) = serve(reply, "application/vnd.amazon.eventstream", 1);

        let chunks: Vec<ChatCompletionChunk> = client(
            ClientConfigBuilder::new("acme-key"),
            text_events(base_url, StreamFormat::AwsEventStream, "/events"),
        )
        .chat_stream(chat_request("fast-1"))
        .await
        .expect("the stream should open")
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()
        .expect("every event should parse");
        let requests = server.join().expect("join the local server");

        assert_eq!(requests[0].line, "POST /v1/events HTTP/1.1");
        let text: String = chunks
            .iter()
            .flat_map(|chunk| chunk.choices.iter())
            .filter_map(|choice| choice.delta.content.clone())
            .collect();
        assert_eq!(text, "Hi!");
    }

    /// An adapter whose parser rejects every event and whose error mapping marks the rejection,
    /// so a mapped error is distinguishable from a raw one.
    struct RejectingEvents {
        base_url: String,
        format: StreamFormat,
    }

    impl ProviderAdapter for RejectingEvents {
        fn name(&self) -> &str {
            "acme"
        }

        fn base_url(&self) -> &str {
            &self.base_url
        }

        fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
            format!("{}{endpoint_path}", self.base_url)
        }

        fn parse_stream_event(&self, _event_data: &str) -> Result<Option<ChatCompletionChunk>> {
            Err(LiterLlmError::Streaming {
                message: "acme rejected the event".into(),
            })
        }

        fn map_error(&self, error: LiterLlmError) -> LiterLlmError {
            match error {
                LiterLlmError::Streaming { message } => LiterLlmError::BadRequest {
                    message: format!("acme: {message}"),
                    status: 400,
                    upstream: None,
                },
                other => other,
            }
        }

        fn stream_format(&self) -> StreamFormat {
            self.format
        }
    }

    /// Revert line: map only the error of a stream that fails to open, and the event parser's
    /// error reaches the caller unmapped.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn a_parser_error_mid_stream_goes_through_the_adapter_error_mapping() {
        set_outbound_policy(OutboundPolicy::Off);
        let (base_url, server) = serve(b"data: {\"text\":\"Hel\"}\n\n".to_vec(), "text/event-stream", 1);
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(RejectingEvents {
            base_url,
            format: StreamFormat::Sse,
        });

        let items: Vec<Result<ChatCompletionChunk>> = client(ClientConfigBuilder::new("acme-key"), adapter)
            .chat_stream(chat_request("fast-1"))
            .await
            .expect("the stream should open")
            .collect()
            .await;
        server.join().expect("join the local server");

        match items.first() {
            Some(Err(LiterLlmError::BadRequest { message, status, .. })) => {
                assert_eq!(*status, 400);
                assert!(message.starts_with("acme: "), "mapped message, got {message}");
            }
            other => panic!("expected the adapter's mapped error, got {other:?}"),
        }
    }

    /// Revert line: map the event parser's errors only, and the exception frame stays the
    /// EventStream decoder's own error, which never reaches the adapter's mapping.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn an_eventstream_exception_frame_goes_through_the_adapter_error_mapping() {
        set_outbound_policy(OutboundPolicy::Off);
        let frame = frame_with(
            &[(":message-type", "exception"), (":exception-type", "unknownException")],
            r#"{"message":"acme said no"}"#,
        );
        let (base_url, server) = serve(frame, "application/vnd.amazon.eventstream", 1);
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(RejectingEvents {
            base_url,
            format: StreamFormat::AwsEventStream,
        });

        let items: Vec<Result<ChatCompletionChunk>> = client(ClientConfigBuilder::new("acme-key"), adapter)
            .chat_stream(chat_request("fast-1"))
            .await
            .expect("the stream should open")
            .collect()
            .await;
        server.join().expect("join the local server");

        match items.first() {
            Some(Err(LiterLlmError::BadRequest { message, .. })) => {
                assert!(message.starts_with("acme: "), "mapped message, got {message}");
                assert!(
                    message.contains("acme said no"),
                    "the frame's message survives: {message}"
                );
            }
            other => panic!("expected the adapter's mapped error, got {other:?}"),
        }
    }

    /// An adapter that streams a chunk of its own shaping, tool-call indices included.
    struct PlainChunks {
        base_url: String,
    }

    impl ProviderAdapter for PlainChunks {
        fn name(&self) -> &str {
            "acme"
        }

        fn base_url(&self) -> &str {
            &self.base_url
        }

        fn build_url(&self, endpoint_path: &str, _model: &str) -> String {
            format!("{}{endpoint_path}", self.base_url)
        }

        fn stream_format(&self) -> StreamFormat {
            StreamFormat::AwsEventStream
        }

        fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
            // ~keep Parse the adapter's own event, not the default OpenAI chunk parser, so the
            // ~keep indices below reach the transport exactly as the adapter wrote them.
            serde_json::from_str(event_data)
                .map(Some)
                .map_err(|error| LiterLlmError::Streaming {
                    message: format!("acme sent an unreadable event: {error}"),
                })
        }
    }

    /// Revert line: renumber every event-stream provider's tool calls, and choice 1's call moves
    /// to index 1, which choice 0's argument delta then also takes.
    #[tokio::test]
    #[serial(outbound_policy)]
    async fn adapter_tool_call_indices_reach_the_caller_unchanged() {
        set_outbound_policy(OutboundPolicy::Off);
        let start = json!({
            "id": "acme-1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "fast-1",
            "choices": [
                {
                    "index": 0,
                    "delta": {"tool_calls": [
                        {"index": 0, "id": "call_a", "type": "function",
                         "function": {"name": "first", "arguments": ""}},
                    ]},
                    "finish_reason": null,
                },
                {
                    "index": 1,
                    "delta": {"tool_calls": [
                        {"index": 0, "id": "call_b", "type": "function",
                         "function": {"name": "second", "arguments": ""}},
                    ]},
                    "finish_reason": null,
                },
            ],
        });
        let delta = json!({
            "id": "acme-1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "fast-1",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [
                    {"index": 0, "function": {"arguments": "{\"city\":\"Paris\"}"}},
                ]},
                "finish_reason": "tool_calls",
            }],
        });
        let mut reply = frame("acme", &start.to_string());
        reply.extend(frame("acme", &delta.to_string()));
        let (base_url, server) = serve(reply, "application/vnd.amazon.eventstream", 1);
        let adapter: Arc<dyn ProviderAdapter> = Arc::new(PlainChunks { base_url });

        let chunks: Vec<ChatCompletionChunk> = client(ClientConfigBuilder::new("acme-key"), adapter)
            .chat_stream(chat_request("fast-1"))
            .await
            .expect("the stream should open")
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .expect("every event should parse");
        server.join().expect("join the local server");

        let indices = |chunk: &ChatCompletionChunk| -> Vec<u32> {
            chunk
                .choices
                .iter()
                .flat_map(|choice| choice.delta.tool_calls.iter().flatten())
                .map(|call| call.index)
                .collect()
        };
        assert_eq!(indices(&chunks[0]), vec![0, 0], "each choice starts its own call at 0");
        assert_eq!(
            indices(&chunks[1]),
            vec![0],
            "choice 0's argument delta keeps its index"
        );
    }
}
