//! Model-as-a-Service models on Vertex AI, served in the OpenAI wire format by
//! `{base}/endpoints/openapi/chat/completions`.
//! <https://docs.cloud.google.com/gemini/platform/models/maas/call-open-model-apis>

use serde_json::Value;

use crate::error::Result;

/// Message fields that the native Vertex AI routes read and the OpenAI wire format does not have.
const NATIVE_ONLY_MESSAGE_FIELDS: [&str; 5] = [
    "thinking_blocks",
    "server_tool_blocks",
    "citations",
    "thought_signatures",
    "is_error",
];

/// Whether a bare Vertex model id is publisher-qualified, as in `meta/llama-...-maas`.
pub(crate) fn is_maas_model(model: &str) -> bool {
    model
        .split_once('/')
        .is_some_and(|(publisher, name)| !publisher.is_empty() && !name.is_empty() && !name.contains('/'))
}

/// Keep the OpenAI request as it is, apart from the fields only the native routes read.
///
/// `model` stays in the body with its publisher: the endpoint URL does not name it.
pub(super) fn transform_maas_request(body: &mut Value) -> Result<()> {
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages.iter_mut().filter_map(Value::as_object_mut) {
            for field in NATIVE_ONLY_MESSAGE_FIELDS {
                message.remove(field);
            }
        }
    }
    Ok(())
}

/// Whether a reply or a stream event is in the OpenAI format: only that one has `choices`.
pub(super) fn is_openai_payload(body: &Value) -> bool {
    body.get("choices").is_some()
}
