//! Tests for the embedder extension points added in #558: `with_layer`,
//! `with_layer_for`, `with_service_factory` and `into_router`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::{Layer, Service, ServiceExt};

use liter_llm::client::{ClientConfigBuilder, DefaultClient};
use liter_llm::error::LiterLlmError;
use liter_llm::tower::types::{LlmRequest, LlmRequestKind, LlmResponse};
use liter_llm::types::EmbeddingInput;
use liter_llm_proxy::ProxyServer;
use liter_llm_proxy::config::{ModelEntry, ProxyConfig};
use liter_llm_proxy::secrets::EnvVarSecretManager;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const EMBEDDING_RESPONSE: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1,0.2,0.3],"index":0}],"model":"provider-model","usage":{"prompt_tokens":5,"total_tokens":5}}"#;

/// Build a config whose `test-model` points at `upstream`. Outbound SSRF
/// policy is off because the mock listens on loopback.
fn config_for(upstream: &str) -> ProxyConfig {
    config_with_api_key(upstream, "sk-upstream")
}

/// Like [`config_for`], with an explicit `api_key` (a secret reference in the
/// resolution test).
fn config_with_api_key(upstream: &str, api_key: &str) -> ProxyConfig {
    ProxyConfig::from_toml_str(&format!(
        r#"
[general]
master_key = "sk-master"

[security]
outbound_policy = "off"

[[models]]
name = "test-model"
provider_model = "openai/gpt-4o"
api_key = "{api_key}"
base_url = "{upstream}"
"#
    ))
    .expect("valid config")
}

fn embedding_request(model: &str, input: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/embeddings")
        .header("authorization", "Bearer sk-master")
        .header("content-type", "application/json")
        .body(Body::from(format!(r#"{{"model":"{model}","input":"{input}"}}"#)))
        .expect("valid request")
}

async fn mount_embeddings(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(EMBEDDING_RESPONSE, "application/json"))
        .mount(upstream)
        .await;
}

/// A layer that counts every embedding call, records the input it was shown,
/// and optionally rewrites the request input and the response model.
#[derive(Clone)]
struct EmbeddingHook {
    calls: Arc<AtomicUsize>,
    seen_inputs: Arc<Mutex<Vec<String>>>,
    rewrite: bool,
}

impl EmbeddingHook {
    fn new(rewrite: bool) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            seen_inputs: Arc::new(Mutex::new(Vec::new())),
            rewrite,
        }
    }
}

impl<S> Layer<S> for EmbeddingHook {
    type Service = EmbeddingHookService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        EmbeddingHookService {
            inner,
            calls: Arc::clone(&self.calls),
            seen_inputs: Arc::clone(&self.seen_inputs),
            rewrite: self.rewrite,
        }
    }
}

#[derive(Clone)]
struct EmbeddingHookService<S> {
    inner: S,
    calls: Arc<AtomicUsize>,
    seen_inputs: Arc<Mutex<Vec<String>>>,
    rewrite: bool,
}

impl<S> Service<LlmRequest> for EmbeddingHookService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = Pin<Box<dyn Future<Output = Result<LlmResponse, LiterLlmError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: LlmRequest) -> Self::Future {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let LlmRequestKind::Embed(embed) = &mut request.kind {
            if let EmbeddingInput::Single(input) = &embed.input {
                self.seen_inputs.lock().expect("lock poisoned").push(input.clone());
            }
            if self.rewrite {
                embed.input = EmbeddingInput::Single("rewritten input".to_owned());
            }
        }

        let rewrite = self.rewrite;
        let mut inner = self.inner.clone();
        Box::pin(async move {
            let mut response = inner.call(request).await?;
            if rewrite && let LlmResponse::Embed(embed) = &mut response {
                embed.model = "rewritten-model".to_owned();
            }
            Ok(response)
        })
    }
}

/// Records the order in which nested layers see a request.
#[derive(Clone)]
struct OrderHook {
    label: &'static str,
    order: Arc<Mutex<Vec<&'static str>>>,
}

impl OrderHook {
    fn new(label: &'static str, order: Arc<Mutex<Vec<&'static str>>>) -> Self {
        Self { label, order }
    }
}

impl<S> Layer<S> for OrderHook {
    type Service = OrderService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OrderService {
            inner,
            label: self.label,
            order: Arc::clone(&self.order),
        }
    }
}

#[derive(Clone)]
struct OrderService<S> {
    inner: S,
    label: &'static str,
    order: Arc<Mutex<Vec<&'static str>>>,
}

impl<S> Service<LlmRequest> for OrderService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = Pin<Box<dyn Future<Output = Result<LlmResponse, LiterLlmError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: LlmRequest) -> Self::Future {
        self.order.lock().expect("lock poisoned").push(self.label);
        let mut inner = self.inner.clone();
        Box::pin(async move { inner.call(request).await })
    }
}

#[tokio::test]
async fn with_layer_sees_every_embedding_call() {
    let upstream = MockServer::start().await;
    mount_embeddings(&upstream).await;

    let hook = EmbeddingHook::new(false);
    let calls = Arc::clone(&hook.calls);
    let (router, _tasks) = ProxyServer::new(config_for(&upstream.uri()))
        .with_layer(hook)
        .into_router()
        .await
        .expect("router must build");

    for _ in 0..2 {
        let response = router
            .clone()
            .oneshot(embedding_request("test-model", "original input"))
            .await
            .expect("router must answer");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = Body::new(response.into_body()).collect().await.expect("body");
    }

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the injected layer must run once per proxied embedding call"
    );
}

#[tokio::test]
async fn with_layer_can_rewrite_the_request_and_response() {
    let upstream = MockServer::start().await;
    mount_embeddings(&upstream).await;

    let hook = EmbeddingHook::new(true);
    let seen_inputs = Arc::clone(&hook.seen_inputs);
    let (router, _tasks) = ProxyServer::new(config_for(&upstream.uri()))
        .with_layer(hook)
        .into_router()
        .await
        .expect("router must build");

    let response = router
        .oneshot(embedding_request("test-model", "original input"))
        .await
        .expect("router must answer");
    assert_eq!(response.status(), StatusCode::OK);

    let body = Body::new(response.into_body())
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON body");
    assert_eq!(
        body["model"], "rewritten-model",
        "the layer's response rewrite must reach the client"
    );

    let received = upstream.received_requests().await.expect("wiremock records requests");
    assert_eq!(received.len(), 1, "exactly one upstream call");
    let sent: serde_json::Value = serde_json::from_slice(&received[0].body).expect("upstream request JSON");
    assert_eq!(
        sent["input"], "rewritten input",
        "the layer's request rewrite must reach the upstream"
    );

    assert_eq!(
        seen_inputs.lock().expect("lock poisoned").as_slice(),
        ["original input"],
        "the layer must observe the request before rewriting it"
    );
}

#[tokio::test]
async fn with_layer_for_only_wraps_the_named_model() {
    let upstream = MockServer::start().await;
    mount_embeddings(&upstream).await;

    let config = ProxyConfig::from_toml_str(&format!(
        r#"
[general]
master_key = "sk-master"

[security]
outbound_policy = "off"

[[models]]
name = "model-a"
provider_model = "openai/gpt-4o"
api_key = "sk-upstream"
base_url = "{url}"

[[models]]
name = "model-b"
provider_model = "openai/gpt-4o"
api_key = "sk-upstream"
base_url = "{url}"
"#,
        url = upstream.uri()
    ))
    .expect("valid config");

    let hook = EmbeddingHook::new(false);
    let calls = Arc::clone(&hook.calls);
    let (router, _tasks) = ProxyServer::new(config)
        .with_layer_for("model-a", hook)
        .into_router()
        .await
        .expect("router must build");

    for model in ["model-a", "model-b"] {
        let response = router
            .clone()
            .oneshot(embedding_request(model, "original input"))
            .await
            .expect("router must answer");
        assert_eq!(response.status(), StatusCode::OK);
        let _ = Body::new(response.into_body()).collect().await.expect("body");
    }

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "with_layer_for must wrap only model-a, not its sibling"
    );
}

#[tokio::test]
async fn mixed_layer_registration_order_is_preserved() {
    let upstream = MockServer::start().await;
    mount_embeddings(&upstream).await;

    let order = Arc::new(Mutex::new(Vec::new()));
    let (router, _tasks) = ProxyServer::new(config_for(&upstream.uri()))
        .with_layer_for("test-model", OrderHook::new("per-model", Arc::clone(&order)))
        .with_layer(OrderHook::new("global", Arc::clone(&order)))
        .into_router()
        .await
        .expect("router must build");

    let response = router
        .oneshot(embedding_request("test-model", "original input"))
        .await
        .expect("router must answer");
    assert_eq!(response.status(), StatusCode::OK);

    assert_eq!(
        order.lock().expect("lock poisoned").as_slice(),
        ["global", "per-model"],
        "the layer registered last must be outermost even across with_layer/with_layer_for"
    );
}

#[tokio::test]
async fn with_service_factory_builds_every_model_client() {
    let upstream = MockServer::start().await;
    mount_embeddings(&upstream).await;

    let builds = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&builds);
    let factory = move |entry: &ModelEntry, _config: &ProxyConfig| {
        counter.fetch_add(1, Ordering::SeqCst);
        let mut builder = ClientConfigBuilder::new(entry.api_key.clone().unwrap_or_default());
        if let Some(url) = &entry.base_url {
            builder = builder.base_url(url);
        }
        DefaultClient::new(builder.build(), Some(&entry.provider_model)).map_err(|e| e.to_string())
    };

    let (router, _tasks) = ProxyServer::new(config_for(&upstream.uri()))
        .with_service_factory(factory)
        .into_router()
        .await
        .expect("router must build");

    let response = router
        .oneshot(embedding_request("test-model", "original input"))
        .await
        .expect("router must answer");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        builds.load(Ordering::SeqCst),
        1,
        "the factory must replace the default client builder for the configured model"
    );
}

#[tokio::test]
async fn with_secret_manager_resolves_the_model_api_key() {
    const VAR: &str = "LITER_TEST_MODEL_KEY_558";
    const VALUE: &str = "resolved-upstream-key";
    // ~keep SAFETY: the variable name is unique to this test, so parallel tests cannot collide.
    unsafe {
        std::env::set_var(VAR, VALUE);
    }

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/embeddings"))
        .and(header("authorization", format!("Bearer {VALUE}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(EMBEDDING_RESPONSE, "application/json"))
        .mount(&upstream)
        .await;

    let (router, _tasks) = ProxyServer::new(config_with_api_key(&upstream.uri(), &format!("custom://{VAR}")))
        .with_secret_manager("custom", Arc::new(EnvVarSecretManager::new()))
        .into_router()
        .await
        .expect("router must build");

    let response = router
        .oneshot(embedding_request("test-model", "original input"))
        .await
        .expect("router must answer");
    let status = response.status();
    let _ = Body::new(response.into_body()).collect().await.expect("body");
    // ~keep SAFETY: clean up the test-only env var before any assertion can panic.
    unsafe {
        std::env::remove_var(VAR);
    }

    assert_eq!(
        status,
        StatusCode::OK,
        "the model client must authenticate with the resolved key, not the custom:// reference"
    );
    let received = upstream.received_requests().await.expect("wiremock records requests");
    assert_eq!(received.len(), 1, "exactly one upstream request");
    let authorization = received[0]
        .headers
        .get("authorization")
        .and_then(|value| value.to_str().ok());
    assert_eq!(
        authorization,
        Some(format!("Bearer {VALUE}").as_str()),
        "the upstream must receive the resolved secret, never the custom:// reference"
    );
}

#[tokio::test]
async fn into_router_default_composition_is_unchanged() {
    let upstream = MockServer::start().await;
    mount_embeddings(&upstream).await;

    let (router, tasks) = ProxyServer::new(config_for(&upstream.uri()))
        .into_router()
        .await
        .expect("router must build");
    assert!(tasks.is_empty(), "a static config starts no background tasks");

    let response = router
        .oneshot(embedding_request("test-model", "original input"))
        .await
        .expect("router must answer");
    assert_eq!(response.status(), StatusCode::OK);

    let body = Body::new(response.into_body())
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).expect("JSON body");
    assert_eq!(body["object"], "list");
    assert_eq!(
        body["model"], "provider-model",
        "with no hooks the upstream response must pass through untouched"
    );
}
