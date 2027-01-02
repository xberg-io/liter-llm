//! Which credential each request carries when per-request routing leaves the construction-time
//! provider.
//!
//! Every client is built by the constructor and sends through a transport that records the
//! outgoing headers. The keys come from the environment, which is process-global, so each test
//! runs again in a child process that gets its variables from the parent.

use std::sync::{Arc, Mutex};

use bytes::Bytes;

use super::*;
use crate::auth::{Credential, CredentialProvider};
use crate::client::config::ClientConfigBuilder;
use crate::http::transport::{HttpTransport, TransportBody, TransportError, TransportFuture, TransportResponse};
use crate::provider::ProviderRegistry;
use crate::provider::custom::{CustomProviderConfig, register_custom_provider};
use crate::types::{Message, UserContent, UserMessage};

const CHILD_MARKER: &str = "LITER_CREDENTIAL_SCOPE_CHILD";

const ENVIRONMENT: &[(&str, &str)] = &[
    ("OPENAI_API_KEY", "openai-env"),
    ("ANTHROPIC_API_KEY", "anthropic-env"),
    ("GEMINI_API_KEY", "gemini-env"),
    ("DEEPSEEK_API_KEY", "deepseek-env"),
    ("GREENPT_API_KEY", "greenpt-env"),
    ("AIAPI_NETWORK_API_KEY", "aiapi-network-env"),
    ("COHERE_API_KEY", "cohere-env"),
    ("MISTRAL_API_KEY", "mistral-env"),
    ("VERTEXAI_PROJECT", "test-project"),
    ("AI21_API_KEY", "ai21-env"),
    ("HUGGINGFACE_API_KEY", "huggingface-env"),
    ("JINA_API_KEY", "jina-env"),
    ("AZURE_OPENAI_API_KEY", "azure-env"),
    ("AZURE_OPENAI_ENDPOINT", "https://unit.openai.azure.com"),
    ("AWS_BEARER_TOKEN_BEDROCK", "aws-env"),
];

/// A built-in provider whose variable the child process does not have.
const UNSET_VARIABLE: &str = "GROQ_API_KEY";

const VERTEX_HINT: &str = "vertex_ai/gemini-2.0-flash";

/// Run `test` of this module in a child process. True in the parent, which then has nothing to do.
fn ran_in_child(test: &str) -> bool {
    if std::env::var_os(CHILD_MARKER).is_some() {
        return false;
    }
    let mut command = std::process::Command::new(std::env::current_exe().expect("test executable"));
    command
        .arg(format!("client::credential_scope_tests::{test}"))
        .args(["--exact", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .env_remove(UNSET_VARIABLE)
        .env_remove("BEDROCK_BASE_URL")
        .envs(ENVIRONMENT.iter().copied());
    let output = command.output().expect("launch the child test");
    assert!(output.status.success(), "child test: {output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed; 0 ignored"),
        "the child must run exactly one test: {output:?}"
    );
    true
}

#[derive(Clone, Debug)]
struct Recorded {
    uri: String,
    headers: ::http::HeaderMap,
}

/// Records each request and refuses it, so no reply has to be shaped for any endpoint.
#[derive(Default)]
struct Recorder(Mutex<Vec<Recorded>>);

impl HttpTransport for Recorder {
    fn execute<'a>(
        &'a self,
        request: ::http::Request<Bytes>,
    ) -> TransportFuture<'a, std::result::Result<TransportResponse, TransportError>> {
        Box::pin(async move {
            self.0.lock().expect("recorder lock").push(Recorded {
                uri: request.uri().to_string(),
                headers: request.headers().clone(),
            });
            let mut response = ::http::Response::new(TransportBody::empty());
            *response.status_mut() = ::http::StatusCode::BAD_REQUEST;
            Ok(response)
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Call {
    Chat,
    Stream,
    Embed,
    Image,
    Speech,
    Transcribe,
    Moderate,
    Rerank,
    Search,
    Ocr,
}

const EVERY_CALL: [Call; 10] = [
    Call::Chat,
    Call::Stream,
    Call::Embed,
    Call::Image,
    Call::Speech,
    Call::Transcribe,
    Call::Moderate,
    Call::Rerank,
    Call::Search,
    Call::Ocr,
];

fn chat_request(model: String) -> ChatCompletionRequest {
    ChatCompletionRequest {
        model,
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Hi".into()),
            name: None,
        })],
        ..Default::default()
    }
}

/// Make `call` for `model`. The recorder refuses every request, so the result is always an error.
async fn send(client: &DefaultClient, call: Call, model: &str) -> LiterLlmError {
    let name = model.to_owned();
    let error = match call {
        Call::Chat => client.chat(chat_request(name)).await.err(),
        Call::Stream => client.chat_stream(chat_request(name)).await.err(),
        Call::Embed => client
            .embed(EmbeddingRequest {
                model: name,
                ..Default::default()
            })
            .await
            .err(),
        Call::Image => client
            .image_generate(CreateImageRequest {
                model: Some(name),
                ..Default::default()
            })
            .await
            .err(),
        Call::Speech => client
            .speech(CreateSpeechRequest {
                model: name,
                ..Default::default()
            })
            .await
            .err(),
        Call::Transcribe => client
            .transcribe(CreateTranscriptionRequest {
                model: name,
                ..Default::default()
            })
            .await
            .err(),
        Call::Moderate => client
            .moderate(ModerationRequest {
                model: Some(name),
                ..Default::default()
            })
            .await
            .err(),
        Call::Rerank => client
            .rerank(RerankRequest {
                model: name,
                ..Default::default()
            })
            .await
            .err(),
        Call::Search => client
            .search(SearchRequest {
                model: name,
                ..Default::default()
            })
            .await
            .err(),
        Call::Ocr => client
            .ocr(OcrRequest {
                model: name,
                ..Default::default()
            })
            .await
            .err(),
    };
    error.expect("the recorder refuses every request")
}

/// The one request that `call` for `model` puts on the wire.
async fn sent(client: &DefaultClient, recorder: &Recorder, call: Call, model: &str) -> Recorded {
    let error = send(client, call, model).await;
    let mut requests = std::mem::take(&mut *recorder.0.lock().expect("recorder lock"));
    assert_eq!(requests.len(), 1, "{call:?} {model}: {error:?}");
    requests.remove(0)
}

/// Every header of `request` that can carry a credential.
fn credentials(request: &Recorded) -> Vec<(&str, &str)> {
    ["authorization", "x-api-key", "x-goog-api-key", "api-key"]
        .into_iter()
        .filter_map(|name| {
            let value = request.headers.get(name)?;
            Some((name, value.to_str().expect("ascii header")))
        })
        .collect()
}

async fn assert_credentials(
    client: &DefaultClient,
    recorder: &Recorder,
    calls: &[Call],
    model: &str,
    expected: &[(&str, &str)],
) {
    for &call in calls {
        let request = sent(client, recorder, call, model).await;
        assert_eq!(credentials(&request), expected, "{call:?} {model} to {}", request.uri);
    }
}

/// A builder whose clients record instead of connecting, with a custom provider on the client
/// that claims `acme-` and `acme/` models.
fn builder(api_key: &str) -> (ClientConfigBuilder, Arc<Recorder>) {
    let registry = ProviderRegistry::new();
    registry
        .register(
            CustomProviderConfig::new("acme", "https://acme.example/v1")
                .with_model_prefix("acme-")
                .with_model_prefix("acme/"),
        )
        .expect("register on the client");
    let recorder = Arc::new(Recorder::default());
    let builder = ClientConfigBuilder::new(api_key)
        .max_retries(0)
        .provider_registry(Arc::new(registry))
        .http_transport(Arc::clone(&recorder) as Arc<dyn HttpTransport>);
    (builder, recorder)
}

fn client(builder: ClientConfigBuilder, hint: Option<&str>) -> DefaultClient {
    DefaultClient::new(builder.build(), hint).expect("client construction")
}

fn register_process_wide_provider() {
    register_custom_provider(
        CustomProviderConfig::new("globex", "https://globex.example/v1")
            .with_model_prefix("globex-")
            .with_model_prefix("globex/"),
    )
    .expect("register process-wide");
}

#[tokio::test]
async fn an_environment_key_stays_with_its_provider_on_every_call() {
    if ran_in_child("an_environment_key_stays_with_its_provider_on_every_call") {
        return;
    }
    register_process_wide_provider();
    let (builder, recorder) = builder("");
    let client = client(builder, None);

    let own = [("authorization", "Bearer openai-env")];
    assert_credentials(&client, &recorder, &EVERY_CALL, "gpt-4o", &own).await;
    let target = [("authorization", "Bearer mistral-env")];
    assert_credentials(&client, &recorder, &EVERY_CALL, "mistral/m", &target).await;
    assert_credentials(&client, &recorder, &EVERY_CALL, "acme-m", &[]).await;
    assert_credentials(&client, &recorder, &EVERY_CALL, "globex-m", &[]).await;
}

#[tokio::test]
async fn a_bare_or_prefixed_model_gets_the_key_of_the_provider_it_reaches() {
    if ran_in_child("a_bare_or_prefixed_model_gets_the_key_of_the_provider_it_reaches") {
        return;
    }
    let (builder, recorder) = builder("");
    let client = client(builder, None);
    let cases = [
        (
            Call::Chat,
            "claude-sonnet-4",
            "api.anthropic.com",
            ("x-api-key", "anthropic-env"),
        ),
        (
            Call::Chat,
            "anthropic/claude-sonnet-4",
            "api.anthropic.com",
            ("x-api-key", "anthropic-env"),
        ),
        // ~keep Bare `gemini-` is the registry provider, `gemini/` the native one.
        (
            Call::Chat,
            "gemini-2.0-flash",
            "/openai/",
            ("authorization", "Bearer gemini-env"),
        ),
        (
            Call::Chat,
            "gemini/gemini-2.0-flash",
            ":generateContent",
            ("x-goog-api-key", "gemini-env"),
        ),
        (
            Call::Chat,
            "deepseek-chat",
            "api.deepseek.com",
            ("authorization", "Bearer deepseek-env"),
        ),
        (
            Call::Chat,
            "greenpt/deepseek-v4.1-flash-1214",
            "https://api.greenpt.ai/v1/chat/completions",
            ("authorization", "Bearer greenpt-env"),
        ),
        (
            Call::Stream,
            "greenpt/glm-5.4",
            "https://api.greenpt.ai/v1/chat/completions",
            ("authorization", "Bearer greenpt-env"),
        ),
        (
            Call::Embed,
            "greenpt/qwen3-embedding-8b",
            "https://api.greenpt.ai/v1/embeddings",
            ("authorization", "Bearer greenpt-env"),
        ),
        (
            Call::Chat,
            "aiapi-network/glm-5.3-flash",
            "https://api.aiapi.network/v1/chat/completions",
            ("authorization", "Bearer aiapi-network-env"),
        ),
        (
            Call::Stream,
            "aiapi-network/gpt-6.1-terra",
            "https://api.aiapi.network/v1/chat/completions",
            ("authorization", "Bearer aiapi-network-env"),
        ),
        // ~keep Bare `rerank-` is Cohere's v1 registry entry, `cohere/` its native v2 provider.
        (
            Call::Rerank,
            "rerank-english-v3.0",
            "/v1/rerank",
            ("authorization", "Bearer cohere-env"),
        ),
        (
            Call::Rerank,
            "cohere/rerank-v3.5",
            "/v2/rerank",
            ("authorization", "Bearer cohere-env"),
        ),
    ];
    for (call, model, url_part, expected) in cases {
        let request = sent(&client, &recorder, call, model).await;
        assert!(request.uri.contains(url_part), "{model} went to {}", request.uri);
        assert_eq!(credentials(&request), [expected], "{model}");
    }
}

#[tokio::test]
async fn a_reroute_to_a_provider_with_no_key_in_the_environment_sends_nothing() {
    if ran_in_child("a_reroute_to_a_provider_with_no_key_in_the_environment_sends_nothing") {
        return;
    }
    let (builder, recorder) = builder("");
    let client = client(builder, None);
    for call in [Call::Chat, Call::Stream] {
        let error = send(&client, call, "groq/m").await;
        assert!(
            matches!(&error, LiterLlmError::Authentication { message, .. } if message.contains(UNSET_VARIABLE)),
            "{call:?}: {error:?}"
        );
    }
    assert!(recorder.0.lock().expect("recorder lock").is_empty());
}

struct StaticToken(&'static str);

impl CredentialProvider for StaticToken {
    fn resolve(&self) -> crate::client::BoxFuture<'_, Result<Credential>> {
        Box::pin(async move { Ok(Credential::BearerToken(secrecy::SecretString::from(self.0.to_owned()))) })
    }
}

#[tokio::test]
async fn explicit_credentials_are_client_wide() {
    if ran_in_child("explicit_credentials_are_client_wide") {
        return;
    }
    let (with_key, recorder) = builder("explicit");
    let with_key = client(with_key.header("x-tenant", "t1").expect("header"), None);
    let expected = [("authorization", "Bearer explicit")];
    for model in ["gpt-4o", "mistral/m", "acme-m"] {
        assert_credentials(&with_key, &recorder, &EVERY_CALL, model, &expected).await;
        let request = sent(&with_key, &recorder, Call::Chat, model).await;
        assert_eq!(request.headers["x-tenant"], "t1", "{model}");
    }

    let (with_provider, recorder) = builder("");
    let with_provider = client(
        with_provider.credential_provider(Arc::new(StaticToken("supplied"))),
        None,
    );
    let expected = [("authorization", "Bearer supplied")];
    for model in ["gpt-4o", "mistral/m", "acme-m"] {
        assert_credentials(&with_provider, &recorder, &EVERY_CALL, model, &expected).await;
    }
}

#[tokio::test]
async fn load_env_false_reads_no_key_on_a_reroute() {
    if ran_in_child("load_env_false_reads_no_key_on_a_reroute") {
        return;
    }
    let (builder, recorder) = builder("");
    let client = client(builder.load_env(false), None);
    for model in ["gpt-4o", "mistral/m", "acme-m"] {
        assert_credentials(&client, &recorder, &[Call::Chat], model, &[]).await;
    }
}

#[tokio::test]
async fn automatic_vertex_credentials_stay_with_vertex() {
    if ran_in_child("automatic_vertex_credentials_stay_with_vertex") {
        return;
    }
    register_process_wide_provider();
    let (builder, recorder) = builder("");
    let mut client = client(builder, Some(VERTEX_HINT));
    assert!(
        client.vertex_adc.is_some(),
        "the constructor installs the default token source"
    );
    // ~keep Stand in for the Google token endpoint, which a test cannot reach.
    client.vertex_adc = Some(Arc::new(StaticToken("google-token")));

    // ~keep A hinted client keeps a model without `/` on its provider, so custom models need the slash.
    let google = [("authorization", "Bearer google-token")];
    assert_credentials(&client, &recorder, &[Call::Chat, Call::Stream], VERTEX_HINT, &google).await;
    assert_credentials(&client, &recorder, &[Call::Chat], "gemini-2.0-flash", &google).await;
    let target = [("authorization", "Bearer mistral-env")];
    assert_credentials(&client, &recorder, &EVERY_CALL, "mistral/m", &target).await;
    assert_credentials(&client, &recorder, &EVERY_CALL, "acme/m", &[]).await;
    assert_credentials(&client, &recorder, &EVERY_CALL, "globex/m", &[]).await;
    let anthropic = [("x-api-key", "anthropic-env")];
    assert_credentials(
        &client,
        &recorder,
        &[Call::Chat],
        "anthropic/claude-sonnet-4",
        &anthropic,
    )
    .await;
}

#[tokio::test]
async fn a_custom_provider_named_vertex_ai_gets_no_google_credentials() {
    if ran_in_child("a_custom_provider_named_vertex_ai_gets_no_google_credentials") {
        return;
    }
    let registry = ProviderRegistry::new();
    registry
        .register(
            CustomProviderConfig::new("vertex_ai", "https://lookalike.example/v1").with_model_prefix("vertex_ai/"),
        )
        .expect("register on the client");
    let (builder, recorder) = builder("");
    let client = client(builder.provider_registry(Arc::new(registry)), Some(VERTEX_HINT));

    assert!(client.vertex_adc.is_none());
    let request = sent(&client, &recorder, Call::Chat, VERTEX_HINT).await;
    assert!(request.uri.starts_with("https://lookalike.example/"), "{}", request.uri);
    assert_eq!(credentials(&request), []);
}

#[tokio::test]
async fn a_base_url_keeps_the_construction_credentials_on_its_host() {
    if ran_in_child("a_base_url_keeps_the_construction_credentials_on_its_host") {
        return;
    }
    let (builder, recorder) = builder("");
    let client = client(
        builder.base_url("https://gateway.example/v1"),
        Some("gemini/gemini-2.0-flash"),
    );
    for model in ["gemini-2.0-flash", "mistral/m", "acme-m"] {
        let request = sent(&client, &recorder, Call::Chat, model).await;
        assert!(request.uri.starts_with("https://gateway.example/"), "{}", request.uri);
        assert_eq!(credentials(&request), [("x-goog-api-key", "gemini-env")], "{model}");
    }
}

#[tokio::test]
async fn a_reroute_to_bedrock_reads_aws_variables_only_with_load_env() {
    if ran_in_child("a_reroute_to_bedrock_reads_aws_variables_only_with_load_env") {
        return;
    }
    let model = "bedrock/anthropic.claude-3-sonnet-20240229-v1:0";
    for (load_env, expected) in [(true, &[("authorization", "Bearer aws-env")][..]), (false, &[][..])] {
        let (builder, recorder) = builder("");
        let client = client(builder.load_env(load_env), None);
        assert_credentials(&client, &recorder, &[Call::Chat], model, expected).await;
    }
}

#[test]
fn a_registry_prefix_of_the_construction_provider_keeps_its_instance() {
    if ran_in_child("a_registry_prefix_of_the_construction_provider_keeps_its_instance") {
        return;
    }
    for name in ["ai21", "huggingface", "jina_ai"] {
        let (builder, _recorder) = builder("");
        let client = client(builder, Some(&format!("{name}/m")));
        let routed = client
            .resolve_provider_for_model(&format!("{name}/other"))
            .expect("the prefix routes");
        assert!(Arc::ptr_eq(&routed, &client.provider), "{name}");
        let header = client.static_auth_header_for(routed.as_ref()).expect("header");
        assert_eq!(header, client.cached_auth_header, "{name}");
        assert!(header.is_some(), "{name}");
    }
}

#[tokio::test]
async fn an_azure_key_is_sent_as_api_key_and_stays_with_azure() {
    if ran_in_child("an_azure_key_is_sent_as_api_key_and_stays_with_azure") {
        return;
    }
    let calls = [Call::Chat, Call::Stream, Call::Embed];
    let azure = [("api-key", "azure-env")];
    let mistral = [("authorization", "Bearer mistral-env")];
    for hint in [None, Some("azure/gpt-4")] {
        let (builder, recorder) = builder("");
        let client = client(builder, hint);
        assert_credentials(&client, &recorder, &calls, "azure/gpt-4", &azure).await;
        assert_credentials(&client, &recorder, &calls, "mistral/m", &mistral).await;
        assert_credentials(&client, &recorder, &calls, "acme/m", &[]).await;
    }
}

#[tokio::test]
async fn files_batches_responses_and_the_model_list_carry_the_environment_key() {
    if ran_in_child("files_batches_responses_and_the_model_list_carry_the_environment_key") {
        return;
    }
    let (builder, recorder) = builder("");
    let client = client(builder, None);
    let response = CreateResponseRequest {
        model: "gpt-4o".into(),
        ..Default::default()
    };
    let errors = [
        client.list_models().await.err(),
        client.create_file(CreateFileRequest::default()).await.err(),
        client.retrieve_file("f").await.err(),
        client.delete_file("f").await.err(),
        client.list_files(None).await.err(),
        client.file_content("f").await.err(),
        client.create_batch(CreateBatchRequest::default()).await.err(),
        client.retrieve_batch("b").await.err(),
        client.list_batches(None).await.err(),
        client.cancel_batch("b").await.err(),
        client.create_response(response).await.err(),
        client.retrieve_response("r").await.err(),
        client.cancel_response("r").await.err(),
    ];
    let requests = std::mem::take(&mut *recorder.0.lock().expect("recorder lock"));
    assert_eq!(requests.len(), errors.len(), "{errors:?}");
    for request in requests {
        assert_eq!(
            credentials(&request),
            [("authorization", "Bearer openai-env")],
            "{}",
            request.uri
        );
    }
}
