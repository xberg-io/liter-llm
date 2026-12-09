use std::borrow::Cow;

use serde_json::Value;

use crate::error::Result;
use crate::provider::Provider;

/// Parameters that Mistral does not support and should be stripped from requests.
const UNSUPPORTED_PARAMS: &[&str] = &["logit_bias"];

/// Mistral AI provider.
///
/// Mistral's API is largely OpenAI-compatible with a few differences:
/// - `tool_choice: "required"` must be mapped to `"any"`.
/// - Token bias maps are not supported and must be stripped.
/// - Response format is OpenAI-compatible (no transform needed).
pub struct MistralProvider;

impl Provider for MistralProvider {
    fn name(&self) -> &str {
        "mistral"
    }

    fn base_url(&self) -> &str {
        "https://api.mistral.ai/v1"
    }

    fn env_var(&self) -> Option<&str> {
        Some("MISTRAL_API_KEY")
    }

    fn auth_header<'a>(&'a self, api_key: &'a str) -> Option<(Cow<'static, str>, Cow<'a, str>)> {
        Some((Cow::Borrowed("Authorization"), Cow::Owned(format!("Bearer {api_key}"))))
    }

    fn matches_model(&self, model: &str) -> bool {
        model.starts_with("mistral-")
            || model.starts_with("codestral-")
            || model.starts_with("pixtral-")
            || model.starts_with("ministral-")
            || model.starts_with("open-mistral-")
            || model.starts_with("mistral/")
    }

    fn strip_model_prefix<'m>(&self, model: &'m str) -> &'m str {
        model.strip_prefix("mistral/").unwrap_or(model)
    }

    /// Transform the request body for Mistral compatibility.
    ///
    /// - Maps `tool_choice: "required"` to `"any"` (Mistral's equivalent).
    /// - Strips the unsupported `logit_bias` parameter.
    /// - A `tool` result may carry text parts; an image, document or audio part is a
    ///   `BadRequest` naming it, because Mistral's tool message has no block for it.
    fn transform_request(&self, body: &mut Value) -> Result<()> {
        crate::provider::tool_result::ensure_text_only_tool_results("Mistral", body)?;
        if let Some(obj) = body.as_object_mut() {
            if let Some(tc) = obj.get_mut("tool_choice")
                && tc.as_str() == Some("required")
            {
                *tc = Value::String("any".to_owned());
            }

            for param in UNSUPPORTED_PARAMS {
                obj.remove(*param);
            }

            // Mistral names these `max_tokens` and `random_seed`. An explicit `max_tokens`
            // is kept over `max_completion_tokens`.
            if let Some(v) = super::take_renamed_field(obj, "max_completion_tokens") {
                obj.entry("max_tokens").or_insert(v);
            }
            if let Some(v) = super::take_renamed_field(obj, "seed") {
                obj.entry("random_seed").or_insert(v);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_mistral_name_and_base_url() {
        let provider = MistralProvider;
        assert_eq!(provider.name(), "mistral");
        assert_eq!(provider.base_url(), "https://api.mistral.ai/v1");
    }

    #[test]
    fn test_mistral_auth_header() {
        let provider = MistralProvider;
        let (name, value) = provider.auth_header("test-key").expect("should return auth header");
        assert_eq!(name, "Authorization");
        assert_eq!(value, "Bearer test-key");
    }

    #[test]
    fn test_mistral_matches_model() {
        let provider = MistralProvider;
        assert!(provider.matches_model("mistral-large-latest"));
        assert!(provider.matches_model("mistral-small-latest"));
        assert!(provider.matches_model("codestral-latest"));
        assert!(provider.matches_model("pixtral-large-latest"));
        assert!(provider.matches_model("mistral/mistral-large-latest"));
        assert!(!provider.matches_model("gpt-4"));
        assert!(!provider.matches_model("claude-3"));
        assert!(!provider.matches_model("command-r"));
    }

    #[test]
    fn test_mistral_strip_prefix() {
        let provider = MistralProvider;
        assert_eq!(
            provider.strip_model_prefix("mistral/mistral-large-latest"),
            "mistral-large-latest"
        );
        assert_eq!(
            provider.strip_model_prefix("mistral-large-latest"),
            "mistral-large-latest"
        );
    }

    #[test]
    fn test_mistral_endpoints_are_openai_compatible() {
        let provider = MistralProvider;
        assert_eq!(provider.chat_completions_path(), "/chat/completions");
        assert_eq!(provider.embeddings_path(), "/embeddings");
        assert_eq!(provider.models_path(), "/models");
    }

    #[test]
    fn test_mistral_transform_request_maps_tool_choice() {
        let provider = MistralProvider;
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{"role": "user", "content": "hello"}],
            "tool_choice": "required"
        });
        provider.transform_request(&mut body).expect("transform should succeed");
        assert_eq!(body["tool_choice"], "any");
    }

    #[test]
    fn transform_request_renames_max_completion_tokens_and_seed() {
        let provider = MistralProvider;
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{"role": "user", "content": "hi"}],
            "max_completion_tokens": 64,
            "seed": 7
        });
        provider.transform_request(&mut body).expect("transform should succeed");
        assert_eq!(body["max_tokens"], 64);
        assert_eq!(body["random_seed"], 7);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("seed").is_none());
    }

    #[test]
    fn transform_request_keeps_explicit_max_tokens() {
        let provider = MistralProvider;
        let mut body = json!({"model": "m", "messages": [], "max_tokens": 5, "max_completion_tokens": 9});
        provider.transform_request(&mut body).expect("transform should succeed");
        assert_eq!(body["max_tokens"], 5);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn transform_request_lets_extra_body_override_renamed_fields() {
        let provider = MistralProvider;
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{"role": "user", "content": "hi"}],
            "max_completion_tokens": 64,
            "seed": 7,
            "extra_body": {"max_completion_tokens": 9, "seed": 42}
        });
        provider.transform_request(&mut body).expect("transform should succeed");
        assert_eq!(body["max_tokens"], 9);
        assert_eq!(body["random_seed"], 42);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("seed").is_none());
        assert!(body["extra_body"].get("max_completion_tokens").is_none());
        assert!(body["extra_body"].get("seed").is_none());
    }

    /// Revert line: drop the `ensure_text_only_tool_results` call from
    /// `MistralProvider::transform_request` to forward the image part.
    #[test]
    fn test_mistral_transform_request_rejects_non_text_tool_result() {
        let provider = MistralProvider;
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{
                "role": "tool",
                "tool_call_id": "call_1",
                "content": [{"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]
            }]
        });
        let err = provider
            .transform_request(&mut body)
            .expect_err("Mistral tool messages take text only");
        assert!(err.to_string().contains("Mistral"), "got: {err}");
        assert!(err.to_string().contains("image_url"), "got: {err}");
    }

    #[test]
    fn test_mistral_transform_request_preserves_other_tool_choices() {
        let provider = MistralProvider;

        let mut body = json!({"tool_choice": "auto"});
        provider.transform_request(&mut body).expect("transform should succeed");
        assert_eq!(body["tool_choice"], "auto");

        let mut body = json!({"tool_choice": "none"});
        provider.transform_request(&mut body).expect("transform should succeed");
        assert_eq!(body["tool_choice"], "none");
    }

    #[test]
    fn test_mistral_transform_request_preserves_supported_params_and_strips_logit_bias() {
        let provider = MistralProvider;
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{"role": "user", "content": "hello"}],
            "parallel_tool_calls": true,
            "logit_bias": {"123": 1.0},
            "presence_penalty": 0.5,
            "frequency_penalty": 0.5,
            "temperature": 0.7
        });
        provider.transform_request(&mut body).expect("transform should succeed");

        assert_eq!(body["parallel_tool_calls"], true);
        assert!(body.get("logit_bias").is_none());
        assert_eq!(body["presence_penalty"], 0.5);
        assert_eq!(body["frequency_penalty"], 0.5);
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["model"], "mistral-large-latest");
    }

    #[test]
    fn test_mistral_transform_request_preserves_false_and_zero_settings() {
        let mut body = json!({
            "parallel_tool_calls": false,
            "presence_penalty": 0.0,
            "frequency_penalty": 0.0
        });
        let expected = body.clone();
        MistralProvider
            .transform_request(&mut body)
            .expect("transform should succeed");
        assert_eq!(body, expected);
    }

    #[test]
    fn test_mistral_transform_request_does_not_add_optional_settings() {
        let mut body = json!({"model": "mistral-small-latest"});
        let expected = body.clone();
        MistralProvider
            .transform_request(&mut body)
            .expect("transform should succeed");
        assert_eq!(body, expected);
    }

    #[test]
    fn test_mistral_transform_request_no_tool_choice() {
        let provider = MistralProvider;
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{"role": "user", "content": "hello"}]
        });
        provider.transform_request(&mut body).expect("transform should succeed");
        assert!(body.get("tool_choice").is_none());
    }

    /// Mistral takes JSON Schema in `tools[].function.parameters`, so the adapter leaves it alone.
    #[test]
    fn test_mistral_keeps_json_schema_tool_parameters() {
        let provider = MistralProvider;
        let schema = crate::provider::tool_schema::representative_schema();
        let mut body = json!({
            "model": "mistral-large-latest",
            "messages": [{"role": "user", "content": "hello"}],
            "tools": [{
                "type": "function",
                "function": {"name": "lookup", "strict": true, "parameters": schema}
            }]
        });

        crate::provider::tool_schema::adapt_for_provider(&provider, &mut body, "mistral-large-latest")
            .expect("Mistral takes JSON Schema");
        provider.transform_request(&mut body).expect("transform should succeed");

        assert_eq!(body["tools"][0]["function"]["parameters"], schema);
    }
}
