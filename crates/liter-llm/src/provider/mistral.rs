use std::borrow::Cow;

use serde_json::{Value, json};

use crate::error::Result;
use crate::provider::Provider;
use crate::types::ChatCompletionChunk;

/// Parameters that Mistral does not support and should be stripped from requests.
const UNSUPPORTED_PARAMS: &[&str] = &["logit_bias"];

/// Mistral AI provider.
///
/// Mistral's API is largely OpenAI-compatible with a few differences:
/// - `tool_choice: "required"` must be mapped to `"any"`.
/// - Token bias maps are not supported and must be stripped.
/// - Reasoning models return `content` as a list of `thinking` and `text` chunks, which is
///   split into `reasoning_content` and a plain `content` string.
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

            // `reasoning_content` is how replies expose Mistral's thinking chunks. Mistral asks for
            // those chunks to be replayed with the assistant turn, so they are rebuilt here.
            if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
                for message in messages {
                    join_reasoning_content(message);
                }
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

    fn transform_response(&self, body: &mut Value) -> Result<()> {
        if let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) {
            for message in choices.iter_mut().filter_map(|c| c.get_mut("message")) {
                split_content_chunks(message);
            }
        }
        Ok(())
    }

    /// Stream deltas carry the same chunk lists as whole replies, so each is flattened
    /// before the usual OpenAI parse.
    fn parse_stream_event(&self, event_data: &str) -> Result<Option<ChatCompletionChunk>> {
        if let Ok(mut event) = serde_json::from_str::<Value>(event_data)
            && let Some(choices) = event.get_mut("choices").and_then(Value::as_array_mut)
        {
            let mut changed = false;
            for delta in choices.iter_mut().filter_map(|c| c.get_mut("delta")) {
                changed |= split_content_chunks(delta);
            }
            if changed {
                return super::parse_openai_stream_event(&event.to_string(), false);
            }
        }
        super::parse_openai_stream_event(event_data, false)
    }
}

/// The inverse of [`split_content_chunks`] for a message sent back as history: take
/// `reasoning_content` off the message and, on an assistant turn, put it back in front of
/// `content` as a `thinking` chunk.
fn join_reasoning_content(message: &mut Value) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let Some(Value::String(reasoning)) = obj.remove("reasoning_content") else {
        return;
    };
    if reasoning.is_empty() || obj.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }

    let mut chunks = vec![json!({"type": "thinking", "thinking": [{"type": "text", "text": reasoning}]})];
    match obj.remove("content") {
        Some(Value::String(text)) if !text.is_empty() => chunks.push(json!({"type": "text", "text": text})),
        Some(Value::Array(parts)) => chunks.extend(parts),
        _ => {}
    }
    obj.insert("content".to_owned(), Value::Array(chunks));
}

/// Replace a chunk-list `content` on a message or delta with the joined `text` chunks, moving
/// the text of `thinking` chunks to `reasoning_content`. Returns whether anything changed.
fn split_content_chunks(message: &mut Value) -> bool {
    let Some(chunks) = message.get("content").and_then(Value::as_array) else {
        return false;
    };

    let text = join_text_chunks(chunks);
    let reasoning: String = chunks
        .iter()
        .filter(|c| c.get("type").and_then(Value::as_str) == Some("thinking"))
        .filter_map(|c| c.get("thinking").and_then(Value::as_array))
        .map(|inner| join_text_chunks(inner))
        .collect();

    message["content"] = if text.is_empty() {
        Value::Null
    } else {
        Value::String(text)
    };
    if !reasoning.is_empty() {
        message["reasoning_content"] = Value::String(reasoning);
    }
    true
}

fn join_text_chunks(chunks: &[Value]) -> String {
    chunks
        .iter()
        .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect()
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

    #[test]
    fn test_mistral_transform_response_splits_thinking_chunks() {
        let mut body = json!({
            "id": "1", "object": "chat.completion", "created": 0, "model": "mistral-small-latest",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": [{"type": "text", "text": "step "}, {"type": "text", "text": "one"}]},
                {"type": "text", "text": "answer"}
            ]}}]
        });
        MistralProvider.transform_response(&mut body).unwrap();

        let response: crate::types::ChatCompletionResponse = serde_json::from_value(body).unwrap();
        let message = &response.choices[0].message;
        assert_eq!(
            message.content.as_ref().and_then(|c| c.as_text()).as_deref(),
            Some("answer")
        );
        assert_eq!(message.reasoning_content.as_deref(), Some("step one"));
    }

    #[test]
    fn test_mistral_parse_stream_event_splits_thinking_chunks() {
        let cases = [
            (
                json!([{"type": "thinking", "thinking": [{"type": "text", "text": "step"}]}]),
                None,
                Some("step"),
            ),
            (json!([{"type": "text", "text": "answer"}]), Some("answer"), None),
            (json!("plain"), Some("plain"), None),
        ];
        for (content, text, reasoning) in cases {
            let event = json!({
                "id": "1", "object": "chat.completion.chunk", "created": 0, "model": "mistral-small-latest",
                "choices": [{"index": 0, "delta": {"content": content}}]
            });
            let chunk = MistralProvider.parse_stream_event(&event.to_string()).unwrap().unwrap();
            let delta = &chunk.choices[0].delta;
            assert_eq!(delta.content.as_deref(), text);
            assert_eq!(delta.reasoning_content.as_deref(), reasoning);
        }
    }

    #[test]
    fn test_mistral_replayed_reply_sends_thinking_chunks_back() {
        let content = json!([
            {"type": "thinking", "thinking": [{"type": "text", "text": "step"}]},
            {"type": "text", "text": "answer"}
        ]);
        let mut reply = json!({
            "id": "1", "object": "chat.completion", "created": 0, "model": "mistral-small-latest",
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": content}}]
        });
        MistralProvider.transform_response(&mut reply).unwrap();
        let response: crate::types::ChatCompletionResponse = serde_json::from_value(reply).unwrap();

        let message = crate::types::Message::Assistant(response.choices[0].message.clone());
        let mut body = json!({"messages": [message]});
        MistralProvider.transform_request(&mut body).unwrap();

        assert_eq!(body["messages"], json!([{"role": "assistant", "content": content}]));
    }

    #[test]
    fn test_mistral_transform_request_replays_thinking_on_tool_call_turn() {
        let tool_calls = json!([{"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}}]);
        let mut body = json!({
            "messages": [{"role": "assistant", "content": null, "reasoning_content": "step", "tool_calls": tool_calls}]
        });
        MistralProvider.transform_request(&mut body).unwrap();

        assert_eq!(
            body["messages"],
            json!([{
                "role": "assistant",
                "content": [{"type": "thinking", "thinking": [{"type": "text", "text": "step"}]}],
                "tool_calls": tool_calls
            }])
        );
    }

    #[test]
    fn test_mistral_transform_request_keeps_content_without_reasoning() {
        let messages = json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "answer"}]);
        let mut body = json!({"messages": messages});
        MistralProvider.transform_request(&mut body).unwrap();
        assert_eq!(body["messages"], messages);
    }
}
