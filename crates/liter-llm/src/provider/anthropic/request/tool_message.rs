//! OpenAI `tool` and `function` messages -> Anthropic `tool_result` turns.

use serde_json::{Value, json};

use super::super::sanitize_tool_call_id;
use super::convert_user_content_to_anthropic;

/// A `tool` message: a `user` turn carrying one `tool_result` block.
pub(super) fn convert_tool_message(msg: &Value) -> Value {
    let raw_id = msg.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
    let tool_use_id = sanitize_tool_call_id(raw_id);

    let result_content = convert_tool_result_content_to_anthropic(msg.get("content"));

    let mut tool_result_block = tool_result_block(&tool_use_id, result_content);

    if let Some(cc) = msg.get("cache_control") {
        tool_result_block["cache_control"] = cc.clone();
    }

    if msg.get("is_error").and_then(Value::as_bool) == Some(true) {
        tool_result_block["is_error"] = json!(true);
    }

    json!({
        "role": "user",
        "content": [tool_result_block]
    })
}

/// A legacy `function` message: a `user` turn carrying one `tool_result` block
/// keyed by the sanitized function name.
pub(super) fn convert_function_message(msg: &Value) -> Value {
    let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let sanitized_name = sanitize_tool_call_id(name);
    let result_content = convert_tool_result_content_to_anthropic(msg.get("content"));
    json!({
        "role": "user",
        "content": [tool_result_block(&sanitized_name, result_content)]
    })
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
/// Reuses [`convert_user_content_to_anthropic`] for the text/image mapping —
/// Anthropic's `tool_result.content` accepts `TextBlockParam | ImageBlockParam`,
/// the same blocks a user turn emits for those two part types. Unlike a user
/// turn, Anthropic's API does not accept a `document` (or any other) block
/// inside `tool_result`, so any such part degrades to a text block instead of
/// being silently dropped. ~keep
fn convert_tool_result_content_to_anthropic(content: Option<&Value>) -> Vec<Value> {
    convert_user_content_to_anthropic(content)
        .into_iter()
        .map(|block| match block.get("type").and_then(|t| t.as_str()) {
            Some("text") | Some("image") => block,
            other => {
                tracing::warn!(
                    block_type = other.unwrap_or("unknown"),
                    "anthropic tool_result: unsupported content block degraded to text"
                );
                json!({"type": "text", "text": "[unsupported content in tool result]"})
            }
        })
        .collect()
}
