use std::borrow::Cow;
use std::sync::atomic::AtomicU64;

use crate::error::{LiterLlmError, Result};
use crate::provider::{Endpoint, NO_OPENAI_COMPAT_ROUTE, Provider};
use crate::types::ChatCompletionChunk;

mod gemini_request;
mod gemini_response;
mod gemini_stream;
mod imagen;

pub(crate) use gemini_request::transform_gemini_request;
pub(crate) use gemini_response::transform_gemini_response;
pub(crate) use gemini_stream::parse_gemini_stream_event;

/// Default Vertex AI location when none is specified.
const DEFAULT_LOCATION: &str = "us-central1";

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
///   `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}`
/// - Model names are routed via the `vertex_ai/` prefix which is stripped
///   before being sent in the request body.
/// - The native Gemini `generateContent` format is used, not the OpenAI
///   `/chat/completions` path. Request and response are translated accordingly.
/// - Streaming uses SSE with `?alt=sse`; each chunk is a full `generateContent`
///   response JSON wrapped in a standard SSE `data:` line.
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
    /// Cached base URL: `https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}`.
    base_url: String,
}

impl VertexAiProvider {
    /// Construct with an explicit project and location.
    #[must_use]
    pub fn new(project: impl Into<String>, location: impl Into<String>) -> Self {
        let project = project.into();
        let location = location.into();
        let base_url =
            format!("https://{location}-aiplatform.googleapis.com/v1/projects/{project}/locations/{location}");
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
        let project = std::env::var("VERTEXAI_PROJECT").unwrap_or_default();
        let location = std::env::var("VERTEXAI_LOCATION").unwrap_or_else(|_| DEFAULT_LOCATION.to_owned());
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

    /// Build the full URL for a Gemini API request.
    ///
    /// Chat completions → `{base}/publishers/google/models/{model}:generateContent`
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
            format!("{base}/publishers/google/models/{model}:generateContent")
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
        transform_gemini_request(body)
    }

    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        transform_gemini_response(body)
    }

    /// Build the streaming URL: `:streamGenerateContent` plus `?alt=sse`.
    ///
    /// ~keep Streaming is a DISTINCT method, not `generateContent` with a flag.
    /// ~keep `:generateContent` ignores `alt=sse` and returns one ordinary JSON
    /// ~keep body, which the SSE parser cannot frame — the caller sees a single
    /// ~keep `Streaming { "SSE stream truncated" }` error whose message gives no
    /// ~keep hint that the endpoint was wrong.
    fn build_stream_url(&self, endpoint_path: &str, model: &str) -> String {
        let url = self.build_url(endpoint_path, model);
        if url.is_empty() {
            return url;
        }
        let url = url.replace(":generateContent", ":streamGenerateContent");
        format!("{url}?alt=sse")
    }

    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        parse_gemini_stream_event(event_data)
    }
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
            });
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
            });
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
mod response_tests;
#[cfg(test)]
mod tests;
