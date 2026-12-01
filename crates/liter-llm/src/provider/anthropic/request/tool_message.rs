//! OpenAI `tool` and `function` messages -> Anthropic `tool_result` turns.

use serde_json::{Value, json};

use super::super::sanitize_tool_call_id;
use super::convert_user_content_to_anthropic;
use crate::error::Result;
use crate::provider::tool_result::unsupported_part;

/// A `tool` message: a `user` turn carrying one `tool_result` block.
pub(super) fn convert_tool_message(msg: &Value) -> Result<Value> {
    let raw_id = msg.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
    let tool_use_id = sanitize_tool_call_id(raw_id);

    let result_content = convert_tool_result_content_to_anthropic(msg.get("content"))?;

    let mut tool_result_block = tool_result_block(&tool_use_id, result_content);

    if let Some(cc) = msg.get("cache_control") {
        tool_result_block["cache_control"] = cc.clone();
    }

    if msg.get("is_error").and_then(Value::as_bool) == Some(true) {
        tool_result_block["is_error"] = json!(true);
    }

    Ok(json!({
        "role": "user",
        "content": [tool_result_block]
    }))
}

/// A legacy `function` message: a `user` turn carrying one `tool_result` block
/// keyed by the sanitized function name.
pub(super) fn convert_function_message(msg: &Value) -> Result<Value> {
    let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let sanitized_name = sanitize_tool_call_id(name);
    let result_content = convert_tool_result_content_to_anthropic(msg.get("content"))?;
    Ok(json!({
        "role": "user",
        "content": [tool_result_block(&sanitized_name, result_content)]
    }))
}

/// A `tool_result` block. Anthropic documents `content` as optional and a text block
/// as non-empty, so a result with no content blocks omits the field.
fn tool_result_block(tool_use_id: &str, content: Vec<Value>) -> Value {
    let mut block = json!({"type": "tool_result", "tool_use_id": tool_use_id});
    if !content.is_empty() {
        block["content"] = json!(content);
    }
    block
}

/// Convert a `ToolMessage::content` value (plain string or content-part array) to
/// Anthropic `tool_result` content blocks.
///
/// Anthropic's `tool_result.content` accepts `text`, `image` and `document` blocks,
/// so those are forwarded by [`convert_user_content_to_anthropic`]. Audio has no
/// native tool-result form, so an `input_audio` (or unrecognized) part is a
/// `BadRequest` naming it instead of being degraded or dropped. ~keep
fn convert_tool_result_content_to_anthropic(content: Option<&Value>) -> Result<Vec<Value>> {
    if let Some(parts) = content.and_then(Value::as_array) {
        for part in parts {
            match part.get("type").and_then(|t| t.as_str()) {
                Some("text" | "image_url" | "document") => {}
                other => return Err(unsupported_part("Anthropic", other)),
            }
        }
    }
    Ok(convert_user_content_to_anthropic(content))
}
