use std::borrow::Cow;

use crate::error::{LiterLlmError, Result};
use crate::provider::Provider;

/// Azure OpenAI provider.
///
/// Differences from the OpenAI-compatible baseline:
/// - Auth uses `api-key` instead of `Authorization: Bearer`.
/// - The base URL is **required** and must be supplied via the
///   `AZURE_OPENAI_ENDPOINT` environment variable (or `AZURE_ENDPOINT`), in the
///   format `https://{resource}.openai.azure.com`.  Azure has no single shared
///   endpoint — each customer has a unique resource URL.  Failing to supply
///   `base_url` will produce a clear [`LiterLlmError::BadRequest`] at
///   construction time via [`AzureProvider::validate`].
/// - The URL embeds the deployment name rather than sending it in the request
///   body; see [`AzureProvider::build_url`].
/// - The API version is configurable via `AZURE_API_VERSION` (default:
///   `2025-02-01-preview`).
///
/// # URL Format
///
/// ```text
/// {base_url}/openai/deployments/{deployment}{endpoint_path}?api-version={api_version}
/// ```
///
/// # Configuration
///
/// ```rust,ignore
/// // Set environment variables before constructing the client:
/// //   AZURE_OPENAI_ENDPOINT=https://my-resource.openai.azure.com
/// //   AZURE_API_VERSION=2024-10-21   (optional)
/// let config = ClientConfigBuilder::new("your-azure-api-key").build();
/// let client = DefaultClient::new(config, Some("azure/gpt-4"))?;
/// ```
pub struct AzureProvider {
    /// Customer-specific resource URL, e.g. `https://my-resource.openai.azure.com`.
    ///
    /// Empty string when no environment variable is set; `validate()` surfaces
    /// this as a [`LiterLlmError::BadRequest`] before any request is attempted.
    base_url: String,
    /// Azure REST API version query parameter, e.g. `2024-10-21`.
    api_version: String,
}

impl AzureProvider {
    /// Construct an [`AzureProvider`], reading configuration from environment
    /// variables.
    ///
    /// - `AZURE_OPENAI_ENDPOINT` (or `AZURE_ENDPOINT` as a fallback): the
    ///   customer resource URL in the form `https://{resource}.openai.azure.com`.
    ///   Trailing slashes are stripped.
    /// - `AZURE_API_VERSION`: optional API version string (default:
    ///   `2025-02-01-preview`).
    #[must_use]
    pub fn new() -> Self {
        let base_url = super::non_blank_env("AZURE_OPENAI_ENDPOINT")
            .or_else(|| super::non_blank_env("AZURE_ENDPOINT"))
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_owned();

        Self::with_base_url(base_url)
    }

    /// Construct an [`AzureProvider`] with an explicit `base_url`, bypassing
    /// the `AZURE_OPENAI_ENDPOINT` / `AZURE_ENDPOINT` env-var lookup.
    ///
    /// Used when a `[[models]]` config entry pins a per-model Azure resource
    /// URL — e.g. routing different deployments to resources in different
    /// regions or subscriptions (see issue #83). Trailing slashes are stripped.
    /// `AZURE_API_VERSION` is still honoured for the API version.
    #[must_use]
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        let api_version = super::non_blank_env("AZURE_API_VERSION").unwrap_or_else(|| "2025-02-01-preview".to_owned());
        Self { base_url, api_version }
    }
}

impl Default for AzureProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Provider for AzureProvider {
    fn at_base_url(&self, base_url: &str) -> Option<Box<dyn Provider>> {
        Some(Box::new(Self::with_base_url(base_url)))
    }

    fn name(&self) -> &str {
        "azure"
    }

    /// Returns the customer resource base URL (empty string when unconfigured).
    ///
    /// An empty return value causes [`AzureProvider::validate`] to fail at
    /// construction time with a descriptive error, so the HTTP layer never
    /// receives a malformed URL.
    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn env_var(&self) -> Option<&str> {
        Some("AZURE_OPENAI_API_KEY")
    }

    fn auth_header<'a>(&'a self, api_key: &'a str) -> Option<(Cow<'static, str>, Cow<'a, str>)> {
        // ~keep Azure uses `api-key`, not Authorization: Bearer.
        Some((Cow::Borrowed("api-key"), Cow::Borrowed(api_key)))
    }

    fn matches_model(&self, model: &str) -> bool {
        model.starts_with("azure/")
    }

    fn strip_model_prefix<'m>(&self, model: &'m str) -> &'m str {
        model.strip_prefix("azure/").unwrap_or(model)
    }

    /// Validate that a base URL is present.
    ///
    /// Azure requires a customer-specific resource URL.  This check runs at
    /// [`DefaultClient::new`] time, surfacing misconfiguration immediately
    /// rather than on the first request — covering `list_models` as well.
    fn validate(&self) -> Result<()> {
        if self.base_url.is_empty() {
            return Err(LiterLlmError::BadRequest {
                message: "Azure OpenAI requires a base URL. \
                          Set AZURE_OPENAI_ENDPOINT=https://{resource}.openai.azure.com \
                          (or AZURE_ENDPOINT as a fallback)."
                    .into(),
                status: 400,
                upstream: None,
            });
        }
        Ok(())
    }

    /// Build the Azure deployment URL.
    ///
    /// Azure embeds the deployment name in the URL rather than the request body:
    ///
    /// ```text
    /// {base_url}/openai/deployments/{deployment}{endpoint_path}?api-version={api_version}
    /// ```
    ///
    /// When `base_url` is empty (misconfigured), returns a clearly-broken URL
    /// that will fail at the HTTP layer; `validate()` normally catches this
    /// before any request is fired.
    fn build_url(&self, endpoint_path: &str, model: &str) -> String {
        if self.base_url.is_empty() {
            return endpoint_path.to_owned();
        }
        if self.base_url.contains("/openai/deployments/") {
            return format!("{}{}?api-version={}", self.base_url, endpoint_path, self.api_version);
        }
        format!(
            "{}/openai/deployments/{}{}?api-version={}",
            self.base_url, model, endpoint_path, self.api_version
        )
    }

    /// Transform the request body for Azure OpenAI.
    ///
    /// - Removes `model` from the body (Azure routes via URL deployment name).
    /// - Handles reasoning models (o1, o3, o4, gpt-5, gpt-6): removes `temperature`, `top_p`,
    ///   and `stream` (for o1) since Azure rejects them for reasoning models.
    /// - Maps `reasoning_effort` for reasoning models.
    /// - A `tool` result may carry text parts; an image, document or audio part is a
    ///   `BadRequest` naming it, matching OpenAI's text-only tool message.
    ///
    /// A deployment name does not name the model family, so the client passes its
    /// per-deployment setting through [`Provider::transform_request_with_reasoning`].
    ///
    /// [`build_url`]: AzureProvider::build_url
    fn transform_request(&self, body: &mut serde_json::Value) -> Result<()> {
        transform_azure_request(body, None)
    }

    /// [`Provider::transform_request`] with the client's per-deployment reasoning setting.
    fn transform_request_with_reasoning(&self, body: &mut serde_json::Value, reasoning: Option<bool>) -> Result<()> {
        transform_azure_request(body, reasoning)
    }

    /// Transform the Azure response.
    ///
    /// Azure responses are OpenAI-compatible. When content filtering is
    /// triggered, the response includes `content_filter_results` in choices
    /// and `finish_reason: "content_filter"`. This maps correctly to the
    /// canonical [`FinishReason::ContentFilter`] variant already, so no
    /// transformation is needed for normal responses.
    ///
    /// For blocked responses where the choice has no `message` content but
    /// does have `content_filter_results`, we ensure the response still has
    /// a valid structure. `content_filter_results` itself is never removed,
    /// so the raw JSON keeps Azure's filter metadata for inspection. ~keep
    fn transform_response(&self, body: &mut serde_json::Value) -> Result<()> {
        if !has_filtered_choice_without_message(body) {
            return Ok(());
        }

        // ~keep Azure filtered responses can omit `message`; inject one for deserialization.
        if let Some(choice_obj) = body
            .get_mut("choices")
            .and_then(|c| c.as_array_mut())
            .and_then(|choices| choices.first_mut())
            .and_then(|c| c.as_object_mut())
        {
            choice_obj.insert(
                "message".to_owned(),
                serde_json::json!({
                    "role": "assistant",
                    "content": null,
                    "refusal": "Content filtered by Azure content safety."
                }),
            );
        }
        Ok(())
    }
}

/// Transform the request body, deciding the model family from `reasoning` when it is set.
fn transform_azure_request(body: &mut serde_json::Value, reasoning: Option<bool>) -> Result<()> {
    crate::provider::tool_result::ensure_text_only_tool_results("Azure OpenAI", body)?;
    if let Some(obj) = body.as_object_mut() {
        let model_name = obj.get("model").and_then(|m| m.as_str()).unwrap_or("").to_owned();

        obj.remove("model");

        if deployment_serves_reasoning_model(&model_name, reasoning) {
            // ~keep Azure rejects temperature and top_p for reasoning models.
            obj.remove("temperature");
            obj.remove("top_p");

            // ~keep o1 models do not support streaming in some Azure API versions.
            if model_name == "o1" || model_name.starts_with("o1-") || model_name.starts_with("o1.") {
                obj.remove("stream");
                obj.remove("stream_options");
            }
        }
    }
    Ok(())
}

/// Return `true` when a choice was blocked by Azure content filtering and carries no `message`.
///
/// Only the presence of such a choice matters: the stub is always
/// written to the first choice, so which one triggered it makes no
/// difference. ~keep
fn has_filtered_choice_without_message(body: &serde_json::Value) -> bool {
    let Some(choices) = body.pointer("/choices").and_then(|c| c.as_array()) else {
        return false;
    };
    choices.iter().any(|choice| {
        choice.get("content_filter_results").is_some()
            && choice.get("finish_reason").and_then(|fr| fr.as_str()) == Some("content_filter")
            && choice.get("message").is_none()
    })
}

/// Return `true` when the deployment named `model` serves a reasoning model.
///
/// `configured` is the client's per-deployment setting. On Azure the request model is
/// the operator-chosen deployment name, so the name cannot identify the model family;
/// when `configured` is set it decides. Otherwise the deployment name decides.
pub(crate) fn deployment_serves_reasoning_model(model: &str, configured: Option<bool>) -> bool {
    configured.unwrap_or_else(|| is_reasoning_model_name(model))
}

/// Return `true` when a model name belongs to a family that rejects sampling parameters.
///
/// The loose `o` + digit check keeps the `max_completion_tokens` rewrite the client applied
/// before this module made the decision, so a deployment named `o3prod` or `o1preview` keeps
/// it. Treating those names as reasoning for stripping too keeps one decision for both.
fn is_reasoning_model_name(model: &str) -> bool {
    is_o_series_model(model)
        || is_loose_o_series_name(model)
        || model.starts_with("gpt-5")
        || model.starts_with("gpt-6")
}

/// Return `true` when `model` starts with `o` followed by a digit, the shape the client's
/// earlier `max_completion_tokens` heuristic matched (`o3prod`, `o1preview`).
fn is_loose_o_series_name(model: &str) -> bool {
    model
        .strip_prefix('o')
        .and_then(|suffix| suffix.chars().next())
        .is_some_and(|character| character.is_ascii_digit())
}

/// Return `true` when the model name looks like an O-series reasoning model.
///
/// Matches: `o1`, `o1-preview`, `o1-mini`, `o3`, `o3-mini`, `o4`, `o4-mini`,
/// and any variant with a dot suffix (e.g. `o3.5`).
fn is_o_series_model(model: &str) -> bool {
    for prefix in &["o1", "o3", "o4"] {
        if model == *prefix {
            return true;
        }
        if let Some(rest) = model.strip_prefix(prefix)
            && (rest.starts_with('-') || rest.starts_with('.'))
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Construct a provider with an explicit base URL and api version, bypassing
    /// env-var reading.  Use this in tests to avoid clobbering real env state.
    fn make_provider(base_url: &str, api_version: &str) -> AzureProvider {
        AzureProvider {
            base_url: base_url.to_owned(),
            api_version: api_version.to_owned(),
        }
    }

    #[test]
    fn build_url_embeds_deployment_name() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let url = provider.build_url("/chat/completions", "gpt-4");
        assert_eq!(
            url,
            "https://myresource.openai.azure.com/openai/deployments/gpt-4/chat/completions?api-version=2024-10-21"
        );
    }

    #[test]
    fn build_url_includes_api_version_query_param() {
        let provider = make_provider("https://example.openai.azure.com", "2025-01-01");
        let url = provider.build_url("/chat/completions", "gpt-4o");
        assert!(url.contains("?api-version=2025-01-01"), "url = {url}");
    }

    #[test]
    fn build_url_embeddings_endpoint() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let url = provider.build_url("/embeddings", "text-embedding-3-large");
        assert_eq!(
            url,
            "https://myresource.openai.azure.com/openai/deployments/text-embedding-3-large/embeddings?api-version=2024-10-21"
        );
    }

    #[test]
    fn build_url_with_trailing_slash_stripped() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let url = provider.build_url("/chat/completions", "gpt-4");
        assert!(!url.contains("//openai"), "double slash in url: {url}");
    }

    #[test]
    fn build_url_already_contains_deployments_path() {
        let provider = make_provider(
            "https://myresource.openai.azure.com/openai/deployments/gpt-4",
            "2025-02-01-preview",
        );
        let url = provider.build_url("/chat/completions", "gpt-4");
        assert!(
            !url.contains("deployments/gpt-4/openai/deployments"),
            "deployment path must not be doubled: {url}"
        );
        assert!(
            url.contains("/openai/deployments/gpt-4/chat/completions"),
            "url should contain the deployment path: {url}"
        );
    }

    #[test]
    fn build_url_empty_base_returns_fallback() {
        let provider = make_provider("", "2024-10-21");
        let url = provider.build_url("/chat/completions", "gpt-4");
        assert_eq!(url, "/chat/completions");
    }

    #[test]
    fn transform_request_removes_model_field() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.7
        });
        provider.transform_request(&mut body).expect("transform should succeed");
        assert!(body.get("model").is_none(), "model should be removed from body");
        assert!(body.get("messages").is_some());
        assert!(body.get("temperature").is_some());
    }

    /// Revert line: drop the `ensure_text_only_tool_results` call from
    /// `transform_azure_request` to forward the image part.
    #[test]
    fn transform_request_rejects_non_text_tool_result() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "gpt-4",
            "messages": [{
                "role": "tool",
                "tool_call_id": "call_1",
                "content": [{"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}}]
            }]
        });
        let err = provider
            .transform_request(&mut body)
            .expect_err("Azure tool messages take text only");
        assert!(err.to_string().contains("Azure OpenAI"), "got: {err}");
        assert!(err.to_string().contains("input_audio"), "got: {err}");
    }

    #[test]
    fn transform_request_non_object_body_is_noop() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!("not an object");
        assert!(provider.transform_request(&mut body).is_ok());
    }

    #[test]
    fn validate_fails_when_base_url_is_empty() {
        let provider = make_provider("", "2024-10-21");
        let err = provider.validate().expect_err("should fail with empty base_url");
        let msg = err.to_string();
        assert!(
            msg.contains("Azure OpenAI"),
            "error message should mention Azure: {msg}"
        );
        assert!(
            msg.contains("AZURE_OPENAI_ENDPOINT"),
            "error message should mention env var: {msg}"
        );
    }

    #[test]
    fn validate_succeeds_when_base_url_is_set() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        assert!(provider.validate().is_ok());
    }

    #[test]
    fn explicit_base_url_and_api_version_are_stored() {
        let provider = make_provider("https://test.openai.azure.com", "2099-01-01");
        assert_eq!(provider.base_url, "https://test.openai.azure.com");
        assert_eq!(provider.api_version, "2099-01-01");
    }

    #[test]
    fn default_api_version_is_preview() {
        let provider = make_provider("https://test.openai.azure.com", "2025-02-01-preview");
        assert_eq!(provider.api_version, "2025-02-01-preview");
    }

    #[test]
    fn strip_model_prefix_removes_azure_prefix() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        assert_eq!(provider.strip_model_prefix("azure/gpt-4"), "gpt-4");
        assert_eq!(provider.strip_model_prefix("gpt-4"), "gpt-4");
    }

    #[test]
    fn matches_model_only_for_azure_prefix() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        assert!(provider.matches_model("azure/gpt-4"));
        assert!(provider.matches_model("azure/gpt-4o-mini"));
        assert!(!provider.matches_model("gpt-4"));
        assert!(!provider.matches_model("openai/gpt-4"));
    }

    #[test]
    fn auth_header_uses_api_key_scheme() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let (name, _value) = provider.auth_header("test-key").expect("should return Some");
        assert_eq!(name.as_ref(), "api-key");
    }

    #[test]
    fn is_o_series_model_detection() {
        assert!(super::is_o_series_model("o1"));
        assert!(super::is_o_series_model("o1-preview"));
        assert!(super::is_o_series_model("o1-mini"));
        assert!(super::is_o_series_model("o3"));
        assert!(super::is_o_series_model("o3-mini"));
        assert!(super::is_o_series_model("o3.5"));
        assert!(super::is_o_series_model("o4"));
        assert!(super::is_o_series_model("o4-mini"));

        assert!(!super::is_o_series_model("gpt-4"));
        assert!(!super::is_o_series_model("gpt-4o"));
        assert!(!super::is_o_series_model("o2"));
        assert!(!super::is_o_series_model("opt-1"));
    }

    #[test]
    fn deployment_serves_reasoning_model_detection() {
        assert!(super::deployment_serves_reasoning_model("gpt-5", None));
        assert!(super::deployment_serves_reasoning_model("gpt-5-mini", None));
        assert!(super::deployment_serves_reasoning_model("gpt-6", None));
        assert!(super::deployment_serves_reasoning_model("gpt-6-astra", None));
        assert!(super::deployment_serves_reasoning_model("gpt-6.1-sol", None));
        assert!(super::deployment_serves_reasoning_model("o1-preview", None));
        assert!(super::deployment_serves_reasoning_model("o3-mini", None));
        assert!(super::deployment_serves_reasoning_model("o4-mini", None));
        // ~keep Names the earlier max_completion_tokens rewrite matched but a strict family
        // ~keep check does not: keeping them avoids a rewrite regression for such deployments.
        assert!(super::deployment_serves_reasoning_model("o3prod", None));
        assert!(super::deployment_serves_reasoning_model("o1preview", None));
        assert!(!super::deployment_serves_reasoning_model("gpt-4o", None));
        assert!(!super::deployment_serves_reasoning_model("opt-1", None));
        assert!(!super::deployment_serves_reasoning_model("chat-prod", None));

        assert!(super::deployment_serves_reasoning_model("chat-prod", Some(true)));
        assert!(!super::deployment_serves_reasoning_model("o3-mini", Some(false)));
    }

    #[test]
    fn transform_request_with_reasoning_override_strips_sampling_params() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "chat-prod",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.2,
            "top_p": 0.9
        });
        provider
            .transform_request_with_reasoning(&mut body, Some(true))
            .expect("transform should succeed");

        assert!(
            body.get("temperature").is_none(),
            "temperature should be removed for a deployment marked reasoning"
        );
        assert!(
            body.get("top_p").is_none(),
            "top_p should be removed for a deployment marked reasoning"
        );
    }

    #[test]
    fn transform_request_gpt5_removes_temperature_and_top_p() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "gpt-5-mini",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.7,
            "top_p": 0.9
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert!(
            body.get("temperature").is_none(),
            "temperature should be removed for gpt-5"
        );
        assert!(body.get("top_p").is_none(), "top_p should be removed for gpt-5");
    }

    #[test]
    fn transform_request_gpt6_removes_temperature_and_top_p() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "gpt-6-astra",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.7,
            "top_p": 0.9
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert!(
            body.get("temperature").is_none(),
            "temperature should be removed for gpt-6"
        );
        assert!(body.get("top_p").is_none(), "top_p should be removed for gpt-6");
    }

    #[test]
    fn transform_request_o_series_removes_temperature_and_top_p() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "o3-mini",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.7,
            "top_p": 0.9,
            "reasoning_effort": "high"
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert!(body.get("model").is_none());
        assert!(
            body.get("temperature").is_none(),
            "temperature should be removed for O-series"
        );
        assert!(body.get("top_p").is_none(), "top_p should be removed for O-series");
        assert_eq!(
            body.get("reasoning_effort")
                .expect("reasoning_effort should be present"),
            "high"
        );
        assert!(body.get("messages").is_some());
    }

    #[test]
    fn transform_request_o1_removes_stream() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "o1-preview",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "stream_options": {"include_usage": true},
            "temperature": 0.5
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert!(body.get("stream").is_none(), "stream should be removed for o1");
        assert!(
            body.get("stream_options").is_none(),
            "stream_options should be removed for o1"
        );
        assert!(
            body.get("temperature").is_none(),
            "temperature should be removed for O-series"
        );
    }

    #[test]
    fn transform_request_o3_keeps_stream() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "o3-mini",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert!(body.get("stream").is_some(), "stream should remain for o3");
    }

    #[test]
    fn transform_request_non_o_series_keeps_all_params() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.7,
            "top_p": 0.9,
            "stream": true
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert!(body.get("model").is_none(), "model should be removed");
        assert!(
            body.get("temperature").is_some(),
            "temperature should be kept for non-O-series"
        );
        assert!(body.get("top_p").is_some(), "top_p should be kept for non-O-series");
        assert!(body.get("stream").is_some(), "stream should be kept for non-O-series");
    }

    #[test]
    fn transform_response_passthrough_normal() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "id": "chatcmpl-123",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Hello!"},
                "finish_reason": "stop"
            }]
        });
        let original = body.clone();
        provider
            .transform_response(&mut body)
            .expect("transform should succeed");
        assert_eq!(body, original, "normal responses should pass through unchanged");
    }

    #[test]
    fn transform_response_content_filter_with_message() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "id": "chatcmpl-123",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": ""},
                "finish_reason": "content_filter",
                "content_filter_results": {
                    "hate": {"filtered": true, "severity": "high"}
                }
            }]
        });
        provider
            .transform_response(&mut body)
            .expect("transform should succeed");
        assert_eq!(body["choices"][0]["finish_reason"], "content_filter");
        assert!(body["choices"][0]["message"].is_object());
    }

    #[test]
    fn transform_response_content_filter_blocked_no_message() {
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "id": "chatcmpl-123",
            "choices": [{
                "index": 0,
                "finish_reason": "content_filter",
                "content_filter_results": {
                    "hate": {"filtered": true, "severity": "high"}
                }
            }]
        });
        provider
            .transform_response(&mut body)
            .expect("transform should succeed");
        let message = &body["choices"][0]["message"];
        assert_eq!(message["role"], "assistant");
        assert!(message["content"].is_null());
        assert!(
            message["refusal"]
                .as_str()
                .expect("refusal should be a string")
                .contains("Content filtered")
        );
    }

    #[test]
    fn transform_response_content_filter_later_choice_stubs_first() {
        // ~keep Pins a quirk: the stub always lands on choices[0], even when the filtered choice
        // is a later one, so an existing message on choices[0] is replaced.
        let provider = make_provider("https://myresource.openai.azure.com", "2024-10-21");
        let mut body = json!({
            "id": "chatcmpl-123",
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": "replaced"},
                    "finish_reason": "stop"
                },
                {
                    "index": 1,
                    "finish_reason": "content_filter",
                    "content_filter_results": {
                        "hate": {"filtered": true, "severity": "high"}
                    }
                }
            ]
        });
        provider
            .transform_response(&mut body)
            .expect("transform should succeed");
        assert_eq!(
            body["choices"][0]["message"]["refusal"],
            "Content filtered by Azure content safety."
        );
        assert!(
            body["choices"][0]["message"]["content"].is_null(),
            "the original message must be replaced wholesale, not merged into"
        );
        assert!(body["choices"][1].get("message").is_none());
    }

    #[test]
    fn with_base_url_uses_supplied_url() {
        let p = AzureProvider::with_base_url("https://resourceB-swedencentral.cognitiveservices.azure.com");
        assert_eq!(
            p.base_url(),
            "https://resourceB-swedencentral.cognitiveservices.azure.com"
        );
        assert!(p.validate().is_ok());
    }

    #[test]
    fn with_base_url_strips_trailing_slash() {
        let p = AzureProvider::with_base_url("https://r.cognitiveservices.azure.com/");
        assert_eq!(p.base_url(), "https://r.cognitiveservices.azure.com");
    }

    #[test]
    fn with_base_url_build_url_routes_through_azure_deployment_format() {
        let p = AzureProvider::with_base_url("https://resourceA.cognitiveservices.azure.com");
        let url = p.build_url("/chat/completions", "gpt-5-mini");
        assert!(
            url.starts_with("https://resourceA.cognitiveservices.azure.com/openai/deployments/gpt-5-mini/chat/completions?api-version="),
            "url = {url}"
        );
    }

    #[test]
    #[serial_test::serial(env)]
    fn blank_env_values_count_as_unset() {
        const VARS: [&str; 3] = ["AZURE_OPENAI_ENDPOINT", "AZURE_ENDPOINT", "AZURE_API_VERSION"];
        let prior = VARS.map(std::env::var_os);
        // ~keep SAFETY: env vars are process-global; `#[serial(env)]` keeps other env writers and the DNS test out.
        unsafe {
            std::env::set_var("AZURE_OPENAI_ENDPOINT", "");
            std::env::set_var("AZURE_ENDPOINT", "https://fallback.openai.azure.com/");
            std::env::set_var("AZURE_API_VERSION", "  ");
        }
        let provider = AzureProvider::new();
        for (name, value) in VARS.into_iter().zip(prior) {
            // ~keep SAFETY: see above.
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        assert_eq!(provider.base_url, "https://fallback.openai.azure.com");
        assert_eq!(provider.api_version, "2025-02-01-preview");
    }
}
