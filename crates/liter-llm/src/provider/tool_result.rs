//! Shared tool-result content policy for the request transforms.
//!
//! A [`ToolMessage`](crate::types::ToolMessage) carries [`UserContent`], the same
//! string-or-parts shape a user turn does, so a tool can return text, an image, a
//! document or audio ([#566]). Each provider maps the parts its wire format can
//! carry and rejects the rest with a `BadRequest` naming the part: a part is never
//! dropped, never rewritten into JSON text and never replaced by a placeholder.
//!
//! Per-provider behaviour:
//!
//! | Provider | Text | Image | Document | Audio |
//! | --- | --- | --- | --- | --- |
//! | Anthropic | text block | image block | document block | rejected |
//! | Bedrock | text block | image block (data URL bytes only) | document block | rejected |
//! | Gemini / Vertex / Google AI | text | `inlineData`/`fileData` part | `inlineData` part | `inlineData` part |
//! | OpenAI, Azure, Cohere, Mistral | text | rejected | rejected | rejected |
//! | Ollama | text | `images` (data URL bytes only) | rejected | rejected |
//!
//! Cohere's `document` tool block holds a retrieval text document, not a base64
//! file, so a file document part is rejected rather than sent as one.
//!
//! [`UserContent`]: crate::types::UserContent
//! [#566]: https://github.com/xberg-io/liter-llm/issues/566

use serde_json::Value;

use crate::error::{LiterLlmError, Result};

/// A `BadRequest` for a tool-result part the provider's wire format cannot carry.
pub(crate) fn unsupported_part(provider: &str, part_type: Option<&str>) -> LiterLlmError {
    LiterLlmError::BadRequest {
        message: format!(
            "{provider} cannot carry a `{}` content part in a tool result; see the provider's \
             request-transform docs for the parts it accepts",
            part_type.unwrap_or("(missing type)")
        ),
        status: 400,
        upstream: None,
    }
}

/// Reject every non-text part in the `tool` and `function` messages of `body`.
///
/// The chat-completions `tool` message takes a string or an array of text parts
/// only, and the OpenAI-shaped providers that follow it (OpenAI, Azure, Cohere,
/// Mistral) share that restriction. A plain string — the common result — and a
/// text-only parts array pass through unchanged.
pub(crate) fn ensure_text_only_tool_results(provider: &str, body: &Value) -> Result<()> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Ok(());
    };
    for msg in messages {
        let is_tool_result = matches!(msg.get("role").and_then(Value::as_str), Some("tool" | "function"));
        if !is_tool_result {
            continue;
        }
        let Some(parts) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {}
                other => return Err(unsupported_part(provider, other)),
            }
        }
    }
    Ok(())
}

/// The media type and base64 payload of `url` when it is a `data:` URL.
pub(crate) fn base64_data_url(url: &str) -> Option<(&str, &str)> {
    let (header, data) = url.split_once(',')?;
    let media_type = header.strip_prefix("data:")?;
    Some((media_type.trim_end_matches(";base64"), data))
}
