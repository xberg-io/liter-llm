//! OpenAI content parts -> Bedrock Converse content blocks.

use serde_json::Value;

use super::cache::CachePoints;
use crate::error::{LiterLlmError, Result};
use crate::provider::tool_result::{base64_data_url, unsupported_part};

/// Extract a document format from a MIME type string.
///
/// E.g. `"application/pdf"` → `"pdf"`, `"text/csv"` → `"csv"`.
pub(super) fn format_from_media_type(media_type: &str) -> &str {
    media_type.split('/').nth(1).unwrap_or("pdf")
}

/// Convert OpenAI-format message content (plain string or content-part array) to
/// Bedrock Converse content blocks (`text` / `image` / `document`).
///
/// Used for user messages, where an image given as a remote URL is kept as a text
/// block. A tool result takes [`convert_tool_result_content_to_bedrock_blocks`]
/// instead, which cannot degrade a part that way. A part's `cache_control` marker
/// becomes a `cachePoint` block after it, where the model accepts one. ~keep
pub(super) fn convert_content_to_bedrock_blocks(content: Option<&Value>, cache_points: CachePoints) -> Vec<Value> {
    use serde_json::json;

    if let Some(text) = content.and_then(|c| c.as_str()) {
        vec![json!({"text": text})]
    } else if let Some(array) = content.and_then(|c| c.as_array()) {
        array
            .iter()
            .flat_map(|part| {
                let part_type = part.get("type").and_then(|t| t.as_str()).unwrap_or("");
                let block = match part_type {
                    "text" => {
                        let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        Some(json!({"text": text}))
                    }
                    "image_url" => {
                        let url = part.pointer("/image_url/url").and_then(|u| u.as_str()).unwrap_or("");
                        if let Some((media_type, data)) = base64_data_url(url) {
                            Some(json!({
                                "image": {
                                    "format": format_from_media_type(media_type),
                                    "source": {"bytes": data}
                                }
                            }))
                        } else {
                            Some(json!({"text": url}))
                        }
                    }
                    "document" => Some(document_block(part)),
                    _ => None,
                };
                let mut blocks: Vec<Value> = block.into_iter().collect();
                if let Some(cache_control) = part.get("cache_control") {
                    blocks.extend(cache_points.block(cache_control));
                }
                blocks
            })
            .collect()
    } else {
        vec![json!({"text": ""})]
    }
}

/// Convert a `tool` message's content to `toolResult.content` blocks.
///
/// Converse's `toolResult.content` accepts text, image and document blocks with
/// inline bytes. A remote image URL, audio or any other part has no Converse
/// tool-result form, so it is a `BadRequest` naming the part rather than a text
/// rewrite or a silent drop. Converse rejects an empty `content` array, so an
/// empty result becomes one empty text block. A part's `cache_control` marker is
/// ignored here: a `cachePoint` nested in `toolResult.content` is invalid, so the
/// caller promotes it to the enclosing message. ~keep
pub(super) fn convert_tool_result_content_to_bedrock_blocks(content: Option<&Value>) -> Result<Vec<Value>> {
    use serde_json::json;

    let mut blocks = match content {
        None | Some(Value::Null) => vec![],
        Some(Value::String(text)) => vec![json!({"text": text})],
        Some(Value::Array(parts)) => {
            let mut blocks = Vec::with_capacity(parts.len());
            for part in parts {
                match part.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        blocks.push(json!({"text": text}));
                    }
                    Some("image_url") => blocks.push(tool_result_image_block(part)?),
                    Some("document") => blocks.push(document_block(part)),
                    other => return Err(unsupported_part("Bedrock", other)),
                }
            }
            blocks
        }
        Some(_) => {
            return Err(LiterLlmError::BadRequest {
                message: "Bedrock tool result content must be a string or a list of parts".to_owned(),
                status: 400,
                upstream: None,
            });
        }
    };
    if blocks.is_empty() {
        blocks.push(json!({"text": ""}));
    }
    Ok(blocks)
}

/// A Converse `image` tool-result block. The format takes bytes, so a remote URL
/// is a `BadRequest` rather than being sent as text.
fn tool_result_image_block(part: &Value) -> Result<Value> {
    use serde_json::json;

    let url = part.pointer("/image_url/url").and_then(|u| u.as_str()).unwrap_or("");
    let Some((media_type, data)) = base64_data_url(url) else {
        return Err(LiterLlmError::BadRequest {
            message: "Bedrock tool results take image bytes, not a remote URL; send the image as a \
                      base64 data URL"
                .to_owned(),
            status: 400,
            upstream: None,
        });
    };
    Ok(json!({
        "image": {
            "format": format_from_media_type(media_type),
            "source": {"bytes": data}
        }
    }))
}

/// A Converse `document` block, shared by user messages and tool results.
fn document_block(part: &Value) -> Value {
    use serde_json::json;

    let data = part.pointer("/document/data").and_then(|d| d.as_str()).unwrap_or("");
    let media_type = part
        .pointer("/document/media_type")
        .and_then(|m| m.as_str())
        .unwrap_or("application/pdf");
    json!({
        "document": {
            "name": "doc",
            "format": format_from_media_type(media_type),
            "source": {"bytes": data}
        }
    })
}
