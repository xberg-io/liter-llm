//! Tests for a client's own `outbound_policy`.
//!
//! The two clients of a test set their policies explicitly, so most tests observe no process-wide
//! state. The tests that compare against the process-wide policy serialize on it.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serial_test::serial;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::auth::vertex_adc::VertexAdcCredentialProvider;
use crate::http::transport::{HttpTransport, TransportBody, TransportError, TransportFuture, TransportResponse};
use crate::provider::{OutboundPolicy, set_outbound_policy};
use crate::types::ChatCompletionRequest;

const MODELS: &str = r#"{"object":"list","data":[]}"#;
const CHAT_REPLY: &str = r#"{"id":"chatcmpl-policy","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hello from the mock"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
const METADATA_TOKEN: &str = r#"{"access_token":"vertex-token","expires_in":3600}"#;

/// A loopback listener that counts connections and answers each one with `body`.
struct Listener {
    port: u16,
    accepts: Arc<AtomicUsize>,
}

impl Listener {
    async fn start(body: &'static str) -> Self {
        let socket = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind loopback listener");
        let port = socket.local_addr().expect("listener address").port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepts);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = socket.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 16 * 1024];
                let _ = stream.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Self { port, accepts }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }
}

/// A transport that answers without a socket and records every request.
#[derive(Default)]
struct MockTransport {
    calls: AtomicUsize,
}

impl HttpTransport for MockTransport {
    fn execute<'a>(
        &'a self,
        _request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut response =
                ::http::Response::new(TransportBody::from_bytes(Bytes::from_static(CHAT_REPLY.as_bytes())));
            *response.status_mut() = ::http::StatusCode::OK;
            Ok(response)
        })
    }
}

impl MockTransport {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

/// A DNS lookup that answers every name with `answer`.
struct FixedLookup(IpAddr);

impl Resolve for FixedLookup {
    fn resolve(&self, _name: Name) -> Resolving {
        let answer = self.0;
        Box::pin(async move {
            let addrs: Addrs = Box::new([SocketAddr::new(answer, 0)].into_iter());
            Ok(addrs)
        })
    }
}

fn config(base_url: &str, policy: OutboundPolicy) -> ClientConfig {
    ClientConfigBuilder::new("test-key")
        .base_url(base_url)
        .load_env(false)
        .max_retries(0)
        .outbound_policy(Arc::new(policy))
        .build()
}

fn chat_request() -> ChatCompletionRequest {
    ChatCompletionRequest {
        model: "gpt-4o-mini".into(),
        ..Default::default()
    }
}

fn assert_forbidden<T: std::fmt::Debug>(result: Result<T>, what: &str) {
    match result {
        Err(LiterLlmError::OutboundForbidden { .. }) => {}
        other => panic!("{what}: expected OutboundForbidden, got {other:?}"),
    }
}

#[tokio::test]
async fn clients_with_different_policies_disagree_on_a_loopback_url() {
    let listener = Listener::start(MODELS).await;
    let strict = DefaultClient::new(config(&listener.url(), OutboundPolicy::DenyPrivate), None).expect("strict client");
    let permissive = DefaultClient::new(config(&listener.url(), OutboundPolicy::Off), None).expect("permissive client");

    assert_forbidden(strict.list_models().await, "DenyPrivate client on a loopback URL");
    assert_eq!(listener.accepts(), 0, "a refused client must not reach the host");

    permissive
        .list_models()
        .await
        .expect("an Off client reaches the same loopback URL");
    assert_eq!(listener.accepts(), 1);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_client_without_a_policy_follows_the_process_wide_policy() {
    set_outbound_policy(OutboundPolicy::DenyPrivate);
    let listener = Listener::start(MODELS).await;
    let mut builder_config = ClientConfigBuilder::new("test-key")
        .base_url(listener.url())
        .load_env(false)
        .max_retries(0)
        .build();
    assert!(
        builder_config.outbound_policy().is_none(),
        "the builder must leave the process-wide policy in charge"
    );
    let inherited = DefaultClient::new(builder_config.clone(), None).expect("client");
    assert_forbidden(inherited.list_models().await, "inherited DenyPrivate");

    set_outbound_policy(OutboundPolicy::Off);
    builder_config = ClientConfigBuilder::new("test-key")
        .base_url(listener.url())
        .load_env(false)
        .max_retries(0)
        .build();
    let inherited = DefaultClient::new(builder_config, None).expect("client");
    inherited.list_models().await.expect("inherited Off reaches loopback");
    set_outbound_policy(OutboundPolicy::Off);
    assert_eq!(listener.accepts(), 1);
}

#[tokio::test]
#[serial(outbound_policy)]
async fn a_per_client_policy_displaces_the_process_wide_resolver() {
    set_outbound_policy(OutboundPolicy::DenyPrivate);
    let listener = Listener::start(MODELS).await;
    let lookup: Arc<dyn Resolve> = Arc::new(FixedLookup(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    let config = config(&format!("http://rebind.test:{}/v1", listener.port), OutboundPolicy::Off);
    let client = DefaultClient::new_with_lookup(config, None, Some(lookup)).expect("client");

    client
        .list_models()
        .await
        .expect("the client's Off policy must not read the process-wide DenyPrivate resolver");
    set_outbound_policy(OutboundPolicy::Off);
    assert_eq!(listener.accepts(), 1);
}

#[tokio::test]
async fn a_supplied_transport_still_validates_against_the_client_policy() {
    let listener = Listener::start(MODELS).await;
    let strict_transport = Arc::new(MockTransport::default());
    let strict = DefaultClient::new(
        ClientConfigBuilder::new("test-key")
            .base_url(listener.url())
            .load_env(false)
            .max_retries(0)
            .outbound_policy(Arc::new(OutboundPolicy::DenyPrivate))
            .http_transport(strict_transport.clone())
            .build(),
        None,
    )
    .expect("strict client");
    assert_forbidden(
        strict.chat(chat_request()).await.map(|_| ()),
        "a supplied transport must not bypass the client policy",
    );
    assert_eq!(strict_transport.calls(), 0, "validation must run before the transport");

    let permissive_transport = Arc::new(MockTransport::default());
    let permissive = DefaultClient::new(
        ClientConfigBuilder::new("test-key")
            .base_url(listener.url())
            .load_env(false)
            .max_retries(0)
            .outbound_policy(Arc::new(OutboundPolicy::Off))
            .http_transport(permissive_transport.clone())
            .build(),
        None,
    )
    .expect("permissive client");
    permissive
        .chat(chat_request())
        .await
        .expect("an Off client sends through its supplied transport");
    assert_eq!(permissive_transport.calls(), 1);
}

#[tokio::test]
async fn a_credential_fetch_uses_the_calling_clients_policy() {
    let metadata = Listener::start(METADATA_TOKEN).await;
    let metadata_url = format!("http://127.0.0.1:{}", metadata.port);
    let provider =
        || Arc::new(VertexAdcCredentialProvider::with_metadata_url(metadata_url.clone()).without_gcp_auth_fallback());

    let strict_transport = Arc::new(MockTransport::default());
    let strict = DefaultClient::new(
        ClientConfigBuilder::new("")
            .base_url("http://transport.invalid/v1")
            .load_env(false)
            .max_retries(0)
            .outbound_policy(Arc::new(OutboundPolicy::DenyPrivate))
            .credential_provider(provider())
            .http_transport(strict_transport.clone())
            .build(),
        None,
    )
    .expect("strict client");
    assert_forbidden(
        strict.chat(chat_request()).await.map(|_| ()),
        "a DenyPrivate client must not fetch a token over loopback",
    );
    assert_eq!(strict_transport.calls(), 0);
    assert_eq!(metadata.accepts(), 0, "the credential endpoint got no request");

    let permissive_transport = Arc::new(MockTransport::default());
    let permissive = DefaultClient::new(
        ClientConfigBuilder::new("")
            .base_url("http://transport.invalid/v1")
            .load_env(false)
            .max_retries(0)
            .outbound_policy(Arc::new(OutboundPolicy::Off))
            .credential_provider(provider())
            .http_transport(permissive_transport.clone())
            .build(),
        None,
    )
    .expect("permissive client");
    permissive
        .chat(chat_request())
        .await
        .expect("an Off client fetches its token over loopback");
    assert_eq!(permissive_transport.calls(), 1);
    assert_eq!(metadata.accepts(), 1);
}
