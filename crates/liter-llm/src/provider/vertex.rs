use std::borrow::Cow;
use std::sync::atomic::AtomicU64;

use serde_json::Value;

use crate::error::{LiterLlmError, Result};
use crate::provider::anthropic::AnthropicProvider;
use crate::provider::{Endpoint, NO_OPENAI_COMPAT_ROUTE, Provider};
use crate::types::ChatCompletionChunk;

mod gemini_request;
mod gemini_response;
mod gemini_stream;
mod imagen;
mod maas;

pub(crate) use gemini_request::transform_gemini_request;
pub(crate) use gemini_response::transform_gemini_response;
pub(crate) use gemini_stream::parse_gemini_stream_event;
pub(crate) use maas::is_maas_model;

/// Default Vertex AI location when none is specified.
const DEFAULT_LOCATION: &str = "us-central1";

/// The Vertex AI global location. Its host carries no region prefix.
const GLOBAL_LOCATION: &str = "global";

/// The Anthropic API version Vertex AI expects in the body of a Claude request.
const VERTEX_ANTHROPIC_VERSION: &str = "vertex-2023-10-16";

/// Global counter for generating unique tool call IDs.
static TOOL_CALL_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Map reasoning effort levels to a Gemini `thinkingConfig.thinkingBudget` token count.
///
/// Mirrors the tiers used by [`super::bedrock::reasoning_effort_to_budget_tokens`] for
/// Claude-on-Bedrock extended thinking, adapted to Gemini's budget semantics (`0`
/// disables thinking on models that allow it).
fn reasoning_effort_to_thinking_budget(effort: &str) -> i64 {
    match effort {
        "none" | "minimal" => 0,
        "low" => 1024,
        "medium" => 4096,
        "high" => 16384,
        "max" => 24576,
        _ => 4096,
    }
}

/// Google Vertex AI / Gemini provider.
///
/// Differences from the OpenAI-compatible baseline:
/// - Auth uses `Authorization: Bearer <token>` where the token is a Google
///   Cloud OAuth2 access token (obtained via ADC, service account, or
///   `gcloud auth print-access-token`).
/// - The base URL is constructed from `VERTEXAI_PROJECT` and `VERTEXAI_LOCATION`
///   environment variables, or can be overridden via `base_url` in [`ClientConfig`].
///   The resulting URL follows the pattern:
///   `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}`,
///   `https://aiplatform.googleapis.com/...` for the `global` location, whose host
///   has no region prefix, or `https://aiplatform.{location}.rep.googleapis.com/...`
///   for the `us` and `eu` multi-region locations.
/// - Model names are routed via the `vertex_ai/` prefix which is stripped
///   before being sent in the request body.
/// - Claude models (`claude-*`) use the Anthropic publisher path
///   (`publishers/anthropic/models/{model}:rawPredict`) and the Anthropic Messages
///   body, with `anthropic_version: "vertex-2023-10-16"` and no `model` field; their
///   request, response and stream transforms are the Anthropic provider's.
/// - Publisher-qualified models (`{publisher}/{model}`, such as `meta/llama-...-maas`) use
///   `{base}/endpoints/openapi/chat/completions` with the OpenAI body, reply and stream; the
///   publisher stays in `model`. A model that is served only globally needs the `global`
///   location.
/// - Gemini and Imagen models use the native `generateContent` / `predict` formats,
///   not the OpenAI `/chat/completions` path. Request and response are translated
///   accordingly.
/// - Streaming Gemini uses SSE with `?alt=sse`; each chunk is a full
///   `generateContent` response JSON wrapped in a standard SSE `data:` line. Claude
///   streams from `:streamRawPredict`, which is already SSE.
///
/// # Token management
///
/// Three options, listed by preference:
///
/// 1. **Automatic ADC** (recommended for GKE / Cloud Run / Compute Engine).
///    Construct the client with no `api_key` and no `credential_provider`;
///    `DefaultClient::new` will auto-install [`VertexAdcCredentialProvider`]
///    which obtains short-lived OAuth2 tokens from the metadata server, with
///    a `gcp_auth` ADC discovery fallback for local development.
///
/// 2. **Explicit credential provider.** Supply your own
///    [`CredentialProvider`] (e.g. [`VertexOAuthCredentialProvider`] for the
///    service-account JWT flow) via
///    `ClientConfigBuilder::credential_provider`. The client calls
///    `resolve()` before each request and uses the returned bearer token.
///
/// 3. **Pre-obtained access token.** Supply a token as the `api_key`
///    parameter. The caller is responsible for refresh before expiry.
///
/// [`VertexAdcCredentialProvider`]: crate::auth::vertex_adc::VertexAdcCredentialProvider
/// [`VertexOAuthCredentialProvider`]: crate::auth::vertex_oauth::VertexOAuthCredentialProvider
/// [`CredentialProvider`]: crate::auth::CredentialProvider
///
/// # Environment variables
///
/// - `VERTEXAI_PROJECT` (required): Google Cloud project ID.
/// - `VERTEXAI_LOCATION` (optional): GCP region, defaults to `us-central1`.
///
/// # Configuration
///
/// ```rust,ignore
/// // Option 1: GKE Workload Identity / ADC — empty api_key, no credential_provider.
/// // export VERTEXAI_PROJECT=my-project
/// // export VERTEXAI_LOCATION=us-central1
/// let config = ClientConfigBuilder::new("").build();
/// let client = DefaultClient::new(config, Some("vertex_ai/gemini-2.5-flash-lite"))?;
///
/// // Option 2: Pre-obtained token.
/// let config = ClientConfigBuilder::new("ya29.your-access-token").build();
/// let client = DefaultClient::new(config, Some("vertex_ai/gemini-2.0-flash"))?;
///
/// // Option 3: Explicit base_url override (bypasses env var resolution).
/// let config = ClientConfigBuilder::new("ya29.your-access-token")
///     .base_url(
///         "https://us-central1-aiplatform.googleapis.com/v1/\
///          projects/my-project/locations/us-central1",
///     )
///     .build();
/// let client = DefaultClient::new(config, Some("vertex_ai/gemini-2.0-flash"))?;
/// ```
pub struct VertexAiProvider {
    /// Cached base URL: `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}`,
    /// `https://aiplatform.googleapis.com/...` for the `global` location, or
    /// `https://aiplatform.{location}.rep.googleapis.com/...` for `us` and `eu`.
    base_url: String,
}

impl VertexAiProvider {
    /// Construct with an explicit project and location.
    ///
    /// The `global` location has no region prefix on its host, and the `us` and `eu`
    /// multi-region locations are served from `aiplatform.{location}.rep.googleapis.com`.
    #[must_use]
    pub fn new(project: impl Into<String>, location: impl Into<String>) -> Self {
        let project = project.into();
        let location = location.into();
        let host = match location.as_str() {
            GLOBAL_LOCATION => "https://aiplatform.googleapis.com".to_owned(),
            "us" | "eu" => format!("https://aiplatform.{location}.rep.googleapis.com"),
            _ => format!("https://{location}-aiplatform.googleapis.com"),
        };
        let base_url = format!("{host}/v1/projects/{project}/locations/{location}");
        Self { base_url }
    }

    #[must_use]
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// Construct from environment variables.
    ///
    /// Reads `VERTEXAI_PROJECT` and `VERTEXAI_LOCATION` (defaults to `us-central1`).
    /// If `VERTEXAI_PROJECT` is not set, the base URL will be empty and
    /// [`validate`] will return an error.
    #[must_use]
    pub fn from_env() -> Self {
        let project = super::non_blank_env("VERTEXAI_PROJECT").unwrap_or_default();
        let location = super::non_blank_env("VERTEXAI_LOCATION").unwrap_or_else(|| DEFAULT_LOCATION.to_owned());
        if project.is_empty() {
            return Self {
                base_url: String::new(),
            };
        }
        Self::new(project, location)
    }
}

impl Provider for VertexAiProvider {
    fn at_base_url(&self, base_url: &str) -> Option<Box<dyn Provider>> {
        Some(Box::new(Self::with_base_url(base_url)))
    }

    fn uses_google_default_credentials(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "vertex_ai"
    }

    /// Vertex AI's native API has no OpenAI batch, files or responses route.
    fn unrouted_endpoints(&self) -> &[Endpoint] {
        NO_OPENAI_COMPAT_ROUTE
    }

    fn reports_invalid_key_as_400(&self) -> bool {
        true
    }

    /// Gemini replays the `thoughtSignature` of each function-call part.
    fn accepts_thought_signatures(&self) -> bool {
        true
    }

    /// Claude models run the Anthropic transform, which reads `cache_control`; Gemini's
    /// `generateContent` body has no such field, so it is stripped for those requests.
    fn accepts_cache_control_for(&self, model: &str) -> bool {
        is_claude_model(model)
    }

    /// Only the Claude transform reads `is_error`; Gemini rebuilds its body without the
    /// key, so keeping it for every model is safe.
    fn accepts_tool_result_error(&self) -> bool {
        true
    }

    /// Vertex AI base URL constructed from project and location.
    ///
    /// Returns an empty string when the provider was constructed without a
    /// valid project (e.g. `VERTEXAI_PROJECT` not set). The [`validate`]
    /// method catches this at client construction time.
    fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Validate that required configuration is present.
    ///
    /// Checks that the base URL was successfully constructed from environment
    /// variables (`VERTEXAI_PROJECT` is required, `VERTEXAI_LOCATION` defaults
    /// to `us-central1`).
    fn validate(&self) -> Result<()> {
        if self.base_url.is_empty() {
            return Err(LiterLlmError::BadRequest {
                message: "Vertex AI requires a project ID. \
                          Set VERTEXAI_PROJECT (and optionally VERTEXAI_LOCATION) \
                          in the environment, or provide an explicit base_url in \
                          ClientConfig."
                    .into(),
                status: 400,
                upstream: None,
            });
        }
        Ok(())
    }

    fn auth_header<'a>(&'a self, api_key: &'a str) -> Option<(Cow<'static, str>, Cow<'a, str>)> {
        Some((Cow::Borrowed("Authorization"), Cow::Owned(format!("Bearer {api_key}"))))
    }

    fn matches_model(&self, model: &str) -> bool {
        model.starts_with("vertex_ai/")
    }

    fn strip_model_prefix<'m>(&self, model: &'m str) -> &'m str {
        model.strip_prefix("vertex_ai/").unwrap_or(model)
    }

    /// Build the full URL for a Vertex AI request.
    ///
    /// MaaS chat        → `{base}/endpoints/openapi/chat/completions`
    /// Claude chat      → `{base}/publishers/anthropic/models/{model}:rawPredict`
    /// Gemini chat      → `{base}/publishers/google/models/{model}:generateContent`
    /// Embeddings       → `{base}/publishers/google/models/{model}:predict`
    /// Image generation → `{base}/publishers/google/models/{model}:predict` (Imagen)
    /// List models      → `{host}/v1beta1/publishers/google/models`
    /// Other paths      → `{base}{endpoint_path}`
    fn build_url(&self, endpoint_path: &str, model: &str) -> String {
        let base = self.base_url();
        if base.is_empty() {
            return String::new();
        }
        let base = base.trim_end_matches('/');
        if endpoint_path.contains("chat/completions") {
            if is_maas_model(model) {
                format!("{base}/endpoints/openapi/chat/completions")
            } else if is_claude_model(model) {
                format!("{base}/publishers/anthropic/models/{model}:rawPredict")
            } else {
                format!("{base}/publishers/google/models/{model}:generateContent")
            }
        } else if endpoint_path.contains("embeddings") || endpoint_path.contains("images/generations") {
            format!("{base}/publishers/google/models/{model}:predict")
        } else if endpoint_path == self.models_path() {
            // ~keep Publisher models are listed per publisher, not per project and location, and
            // ~keep only the `v1beta1` API has the call. Cut the project scope off the base.
            let origin = base.split_once("/v1/projects/").map_or(base, |(origin, _)| origin);
            format!("{origin}/v1beta1/publishers/google/models")
        } else {
            format!("{base}{endpoint_path}")
        }
    }

    /// Vertex pages the publisher model listing with `nextPageToken`; the last page has none.
    fn next_models_page_url(&self, url: &str, page: &serde_json::Value) -> Option<String> {
        let token = page
            .get("nextPageToken")
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())?;
        let without_query = url.split_once('?').map_or(url, |(before, _)| before);
        let token: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
        Some(format!("{without_query}?pageToken={token}"))
    }

    fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
        if body.get("input").is_some() && body.get("messages").is_none() {
            return transform_vertex_embed_request(body);
        }
        if imagen::is_image_request(body) {
            return imagen::transform_imagen_request(body);
        }
        if body.get("model").and_then(Value::as_str).is_some_and(is_claude_model) {
            return transform_claude_request(body);
        }
        if body.get("model").and_then(Value::as_str).is_some_and(is_maas_model) {
            return maas::transform_maas_request(body);
        }
        transform_gemini_request(body)
    }

    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        if maas::is_openai_payload(body) {
            return Ok(());
        }
        if is_anthropic_message(body) {
            return AnthropicProvider::default().transform_response(body);
        }
        transform_gemini_response(body)
    }

    /// Forward the Anthropic beta headers a Claude request needs.
    ///
    /// The body carries `anthropic_version` only on the Claude route, after
    /// [`transform_claude_request`] has run; the values themselves are the Anthropic
    /// provider's, so hosted tools and other beta features stay in one place.
    fn dynamic_headers(&self, body: &serde_json::Value) -> Vec<(String, String)> {
        if body.get("anthropic_version").is_some() {
            return AnthropicProvider::default().dynamic_headers(body);
        }
        Vec::new()
    }

    /// Claude replayed on Vertex needs its thinking blocks, as on Anthropic itself; the
    /// Gemini transform ignores them on the way to `contents`.
    fn accepts_thinking_blocks(&self) -> bool {
        true
    }

    /// Build the streaming URL.
    ///
    /// Gemini: `:streamGenerateContent` plus `?alt=sse`. Claude: `:streamRawPredict`,
    /// which is already SSE. MaaS: the chat URL, with `stream` in the body.
    ///
    /// ~keep Streaming is a DISTINCT method, not `generateContent` with a flag.
    /// ~keep `:generateContent` ignores `alt=sse` and returns one ordinary JSON
    /// ~keep body, which the SSE parser cannot frame — the caller sees a single
    /// ~keep `Streaming { "SSE stream truncated" }` error whose message gives no
    /// ~keep hint that the endpoint was wrong.
    fn build_stream_url(&self, endpoint_path: &str, model: &str) -> String {
        let url = self.build_url(endpoint_path, model);
        if url.is_empty() || is_maas_model(model) {
            return url;
        }
        if is_claude_model(model) {
            return url.replace(":rawPredict", ":streamRawPredict");
        }
        let url = url.replace(":generateContent", ":streamGenerateContent");
        format!("{url}?alt=sse")
    }

    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        if serde_json::from_str::<Value>(event_data).is_ok_and(|event| maas::is_openai_payload(&event)) {
            return super::parse_openai_stream_event(event_data, true);
        }
        if is_anthropic_stream_event(event_data) {
            return AnthropicProvider::default().parse_stream_event(event_data);
        }
        parse_gemini_stream_event(event_data)
    }

    fn stream_is_anthropic(&self, model: &str) -> bool {
        is_claude_model(self.strip_model_prefix(model))
    }

    fn serves_openai_format(&self, model: &str) -> bool {
        is_maas_model(self.strip_model_prefix(model))
    }
}

/// Whether a bare Vertex model id names a Claude model.
fn is_claude_model(model: &str) -> bool {
    model.starts_with("claude-")
}

/// Transform an OpenAI chat request into the Anthropic Messages body Vertex AI expects.
///
/// The Anthropic provider owns the translation, including thinking, tool and cache
/// handling. Vertex names the model in the URL, so `model` is removed; `stream` stays,
/// because the Vertex Messages API still reads it (`streamRawPredict` requires it to be
/// true), and only the endpoint specifier picks streaming. The body carries the Vertex
/// `anthropic_version` instead of the model.
fn transform_claude_request(body: &mut serde_json::Value) -> Result<()> {
    AnthropicProvider::default().transform_request(body)?;
    if let Some(object) = body.as_object_mut() {
        object.remove("model");
        // The client merges `extra_body` into the root after this transform. A `stream`
        // left there would desync a non-streaming request, and `model` would override the
        // URL selection, so both reserved keys are stripped there but kept in the root.
        if let Some(extra) = object.get_mut("extra_body").and_then(Value::as_object_mut) {
            extra.remove("model");
            extra.remove("stream");
        }
        object.insert(
            "anthropic_version".to_owned(),
            Value::String(VERTEX_ANTHROPIC_VERSION.to_owned()),
        );
    }
    Ok(())
}

/// Whether a response body is an Anthropic Messages reply.
fn is_anthropic_message(body: &serde_json::Value) -> bool {
    body.get("type").and_then(Value::as_str) == Some("message") || body.get("stop_reason").is_some()
}

/// Whether an SSE event is one of the Anthropic Messages stream events.
fn is_anthropic_stream_event(event_data: &str) -> bool {
    serde_json::from_str::<Value>(event_data)
        .ok()
        .and_then(|event| {
            event.get("type").and_then(Value::as_str).map(|event_type| {
                matches!(
                    event_type,
                    "message_start"
                        | "content_block_start"
                        | "content_block_delta"
                        | "content_block_stop"
                        | "message_delta"
                        | "message_stop"
                        | "ping"
                        | "error"
                )
            })
        })
        .unwrap_or(false)
}

/// Transform an OpenAI embedding request to Gemini `embedContent` format.
///
/// OpenAI: `{"model": "...", "input": "text"}`
/// Gemini: `{"content": {"parts": [{"text": "text"}]}}`
///
/// The keys of the caller's `extra_body` merge into every embed request.
fn transform_gemini_embed_request(body: &mut serde_json::Value) -> Result<()> {
    use crate::error::LiterLlmError;
    use serde_json::json;

    let input = body.get("input").cloned().unwrap_or_default();

    let texts = match &input {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(arr) if arr.iter().all(serde_json::Value::is_string) => arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => {
            return Err(LiterLlmError::BadRequest {
                message: "Google AI embedding adapters support text input only; use a multimodal-compatible custom provider for image embeddings".into(),
                status: 400,
            upstream: None,});
        }
    };

    let model = body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let dimensions = body.get("dimensions").and_then(serde_json::Value::as_u64);
    let mut requests: Vec<_> = texts
        .into_iter()
        .map(|text| {
            let mut request = json!({
                "model": format!("models/{model}"),
                "content": {"parts": [{"text": text}]}
            });
            if let Some(dimensions) = dimensions {
                request["outputDimensionality"] = json!(dimensions);
            }
            request
        })
        .collect();

    match body.get_mut("extra_body").map(serde_json::Value::take) {
        Some(serde_json::Value::Object(fields)) => {
            // `taskType`, `title` and `outputDimensionality` belong to each embed
            // request; the batch body holds only `requests`.
            for request in &mut requests {
                if let Some(request) = request.as_object_mut() {
                    request.extend(fields.clone());
                }
            }
        }
        Some(serde_json::Value::Null) | None => {}
        Some(_) => tracing::warn!("ignoring non-object extra_body; it cannot be merged into the request body"),
    }

    *body = json!({"requests": requests});
    Ok(())
}

/// Transform an OpenAI embedding request to Vertex AI `:predict` format.
///
/// OpenAI: `{"model": "...", "input": "text"}`
/// Vertex: `{"instances": [{"content": "text"}], "parameters": {"outputDimensionality": N}}`
///
/// `parameters` is present only when the caller sets `dimensions`. The caller's
/// `extra_body` stays on the rebuilt body so the client can merge it. Keys of
/// `extra_body.parameters` join `outputDimensionality` instead of replacing it.
fn transform_vertex_embed_request(body: &mut serde_json::Value) -> Result<()> {
    use crate::error::LiterLlmError;
    use serde_json::json;

    let input = body.get("input").cloned().unwrap_or_default();

    let texts = match &input {
        serde_json::Value::String(s) => vec![s.clone()],
        serde_json::Value::Array(arr) if arr.iter().all(serde_json::Value::is_string) => arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => {
            return Err(LiterLlmError::BadRequest {
                message: "Vertex AI embedding adapters support text input only; use a multimodal-compatible custom provider for image embeddings".into(),
                status: 400,
            upstream: None,});
        }
    };

    let instances: Vec<_> = texts.into_iter().map(|text| json!({"content": text})).collect();
    let dimensions = body.get("dimensions").and_then(serde_json::Value::as_u64);
    let mut new_body = json!({"instances": instances});
    crate::provider::carry_extra_body(body, &mut new_body);
    if let Some(dimensions) = dimensions {
        let mut parameters = serde_json::Map::new();
        parameters.insert("outputDimensionality".into(), json!(dimensions));
        // The client merge replaces `parameters` as a whole. Fold the caller's
        // `parameters` keys over `outputDimensionality` here so `dimensions` survives.
        if let Some(serde_json::Value::Object(extra)) = new_body.pointer_mut("/extra_body/parameters") {
            parameters.extend(std::mem::take(extra));
            *extra = parameters.clone();
        }
        new_body["parameters"] = serde_json::Value::Object(parameters);
    }
    *body = new_body;
    Ok(())
}

/// Convert OpenAI user content (string or content-part array) to Gemini parts.
///
/// Handles four cases:
/// 1. Plain string -> single text part.
/// 2. Array of content parts -> each part converted to Gemini format.
/// 3. `ContentPart::Document` -> Gemini `inlineData` with the document's MIME type.
/// 4. None/null -> single empty text part.
pub(crate) fn convert_user_content_to_gemini(content: Option<&serde_json::Value>) -> Vec<serde_json::Value> {
    use serde_json::json;

    match content {
        Some(serde_json::Value::String(s)) => vec![json!({"text": s})],
        Some(serde_json::Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                let part_type = part.get("type").and_then(|t| t.as_str())?;
                match part_type {
                    "text" => {
                        let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        Some(json!({"text": text}))
                    }
                    "image_url" => {
                        let url = part.pointer("/image_url/url").and_then(|u| u.as_str())?;
                        if url.starts_with("data:")
                            && let Some((header, data)) = url.split_once(',')
                        {
                            let mime_type = header.trim_start_matches("data:").trim_end_matches(";base64");
                            return Some(json!({
                                "inlineData": {
                                    "mimeType": mime_type,
                                    "data": data
                                }
                            }));
                        }
                        Some(json!({
                            "fileData": {
                                "mimeType": "image/jpeg",
                                "fileUri": url
                            }
                        }))
                    }
                    "document" => {
                        let doc = part.get("document")?;
                        let data = doc.get("data").and_then(|d| d.as_str())?;
                        let media_type = doc
                            .get("media_type")
                            .and_then(|m| m.as_str())
                            .unwrap_or("application/pdf");
                        Some(json!({
                            "inlineData": {
                                "mimeType": media_type,
                                "data": data
                            }
                        }))
                    }
                    _ => {
                        let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        if text.is_empty() {
                            None
                        } else {
                            Some(json!({"text": text}))
                        }
                    }
                }
            })
            .collect(),
        _ => vec![json!({"text": ""})],
    }
}

/// Translate OpenAI `tool_choice` to Gemini `toolConfig.functionCallingConfig`.
///
/// OpenAI `tool_choice` values:
/// - `"none"` -> `NONE`
/// - `"auto"` -> `AUTO`
/// - `"required"` -> `ANY`
/// - `{"type": "function", "function": {"name": "..."}}` -> `ANY` with `allowedFunctionNames`
fn translate_tool_choice(tool_choice: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    use serde_json::json;

    let tc = tool_choice?;

    if let Some(s) = tc.as_str() {
        let mode = match s {
            "none" => "NONE",
            "auto" => "AUTO",
            "required" => "ANY",
            _ => return None,
        };
        return Some(json!({
            "functionCallingConfig": {
                "mode": mode
            }
        }));
    }

    if let Some(name) = tc.pointer("/function/name").and_then(|n| n.as_str()) {
        return Some(json!({
            "functionCallingConfig": {
                "mode": "ANY",
                "allowedFunctionNames": [name]
            }
        }));
    }

    None
}

#[cfg(test)]
mod claude_tests;
#[cfg(test)]
mod maas_tests;
#[cfg(test)]
mod response_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod thought_signature_tests;
