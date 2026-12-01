//! OpenAI chat request -> Gemini `generateContent` request translation.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::{
    convert_user_content_to_gemini, gemini_response::THOUGHT_SIGNATURE_SEPARATOR, reasoning_effort_to_thinking_budget,
    transform_gemini_embed_request, translate_tool_choice,
};
use crate::error::Result;
use crate::provider::tool_result::{base64_data_url, unsupported_part};

/// Convert an OpenAI-style chat request to Gemini `generateContent` format.
///
/// Key translations:
/// - System messages → `systemInstruction.parts[]`.
/// - Assistant role → `model` role.
/// - Tool calls → `functionCall` parts; tool results → `functionResponse` parts.
///   A text-only tool result goes into `response.result` as before; image, document
///   and audio parts become `inlineData`/`fileData` entries in `functionResponse.parts`
///   (with a `$ref` from `response.result`), and any other part type is a `BadRequest`
///   naming it.
/// - Generation parameters → `generationConfig`.
/// - Multimodal content arrays → Gemini's `inlineData` / `fileData` format.
/// - `response_format` → `generationConfig.responseMimeType`.
/// - `tool_choice` → `toolConfig.functionCallingConfig.mode`.
/// - `extra_body.safety_settings` → top-level `safetySettings` array.
/// - `extra_body.grounding_config` / `google_search_retrieval` → `tools` entry.
/// - `extra_body.cached_content` → top-level `cachedContent` field.
/// - `ContentPart::Document` → `inlineData` with the document's MIME type.
pub(crate) fn transform_gemini_request(body: &mut Value) -> Result<()> {
    if body.get("input").is_some() && body.get("messages").is_none() {
        return transform_gemini_embed_request(body);
    }

    let extra_body = body
        .as_object_mut()
        .and_then(|o| o.remove("extra_body"))
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });

    let messages = body
        .as_object_mut()
        .and_then(|o| o.remove("messages"))
        .and_then(|v| match v {
            Value::Array(arr) => Some(arr),
            _ => None,
        })
        .unwrap_or_default();

    let (system_parts, contents) = convert_messages(&messages)?;
    let gen_config = generation_config(body);
    let mut tools_value = function_declarations(body);
    let tool_config = translate_tool_choice(body.get("tool_choice"));
    let (safety_settings, cached_content) = extra_body_settings(extra_body.as_ref(), &mut tools_value);

    warn_on_dropped_params(body);

    let mut new_body = json!({"contents": contents});
    if !system_parts.is_empty() {
        new_body["systemInstruction"] = json!({"parts": system_parts});
    }
    if let Some(obj) = gen_config.as_object()
        && !obj.is_empty()
    {
        new_body["generationConfig"] = gen_config;
    }
    if let Some(tools) = tools_value {
        new_body["tools"] = tools;
    }
    if let Some(tc) = tool_config {
        new_body["toolConfig"] = tc;
    }
    if let Some(ss) = safety_settings {
        new_body["safetySettings"] = ss;
    }
    if let Some(cc) = cached_content {
        new_body["cachedContent"] = cc;
    }

    *body = new_body;
    Ok(())
}

/// Split OpenAI messages into Gemini `systemInstruction` parts and `contents`;
/// unknown roles are dropped.
fn convert_messages(messages: &[Value]) -> Result<(Vec<Value>, Vec<Value>)> {
    let mut system_parts: Vec<Value> = vec![];
    let mut contents: Vec<Value> = vec![];
    let mut call_names: HashMap<&str, &str> = HashMap::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let content = msg.get("content");

        match role {
            "system" | "developer" => system_parts.extend(text_parts(content)),
            "user" => {
                let parts = convert_user_content_to_gemini(content);
                contents.push(json!({"role": "user", "parts": parts}));
            }
            "assistant" => {
                record_call_names(msg, &mut call_names);
                contents.push(model_message(msg, content));
            }
            "tool" => contents.push(tool_result_message(msg, &call_names)?),
            _ => {}
        }
    }

    Ok((system_parts, contents))
}

/// Remember the function name of each tool call in an assistant message, keyed by call `id`.
fn record_call_names<'a>(msg: &'a Value, call_names: &mut HashMap<&'a str, &'a str>) {
    let Some(tool_calls) = msg.get("tool_calls").and_then(|t| t.as_array()) else {
        return;
    };
    for tc in tool_calls {
        if let (Some(id), Some(name)) = (
            tc.get("id").and_then(|i| i.as_str()),
            tc.pointer("/function/name").and_then(|n| n.as_str()),
        ) {
            call_names.insert(id, name);
        }
    }
}

/// The function name for a tool result. Gemini pairs a `functionResponse` with its
/// `functionCall` by name, so the name of the call that `tool_call_id` points at wins.
/// The message's own `name` applies only when no call matches, and `"tool"` is the last resort.
fn tool_result_name<'a>(msg: &'a Value, call_names: &HashMap<&str, &'a str>) -> &'a str {
    msg.get("tool_call_id")
        .and_then(|i| i.as_str())
        .and_then(|id| call_names.get(id).copied())
        .or_else(|| msg.get("name").and_then(|n| n.as_str()))
        .unwrap_or("tool")
}

/// A `tool` message as a Gemini `functionResponse` part.
fn tool_result_message(msg: &Value, call_names: &HashMap<&str, &str>) -> Result<Value> {
    let name = tool_result_name(msg, call_names);
    let (result, media) = gemini_tool_result(msg.get("content"))?;
    let mut function_response = json!({"name": name, "response": {"result": result}});
    if !media.is_empty() {
        function_response["parts"] = json!(media);
    }
    Ok(json!({"role": "user", "parts": [{"functionResponse": function_response}]}))
}

/// Split a tool result into `functionResponse.response.result` and the
/// `functionResponse.parts` that carry its media.
///
/// A text-only result keeps the shape it had before: the content value goes into
/// `result` unchanged. For a result with media, the text parts are joined into
/// `result.text` and each media part becomes an `inlineData` (bytes) or `fileData`
/// (remote URL) part under a `tool_result_<n>` display name, which `result.media`
/// references with `{"$ref": ...}` — Gemini's documented multimodal
/// function-response form. An `input_audio` part maps to `audio/<format>`
/// inline data. ~keep
fn gemini_tool_result(content: Option<&Value>) -> Result<(Value, Vec<Value>)> {
    let Some(parts) = content.and_then(Value::as_array) else {
        return Ok((content.cloned().unwrap_or(json!(null)), vec![]));
    };

    let mut texts = String::new();
    let mut media: Vec<(String, Value)> = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => texts.push_str(part.get("text").and_then(Value::as_str).unwrap_or("")),
            Some(part_type @ ("image_url" | "document" | "input_audio")) => {
                let display_name = format!("tool_result_{index}");
                media.push((display_name.clone(), gemini_media_part(part_type, part, &display_name)));
            }
            other => return Err(unsupported_part("Gemini", other)),
        }
    }

    if media.is_empty() {
        return Ok((content.cloned().unwrap_or(json!(null)), vec![]));
    }

    let mut result = serde_json::Map::new();
    if !texts.is_empty() {
        result.insert("text".into(), json!(texts));
    }
    let references: Vec<Value> = media.iter().map(|(name, _)| json!({"$ref": name})).collect();
    result.insert("media".into(), Value::Array(references));
    let parts = media.into_iter().map(|(_, part)| part).collect();
    Ok((Value::Object(result), parts))
}

/// One `functionResponse.parts[]` entry for a non-text tool-result part.
fn gemini_media_part(part_type: &str, part: &Value, display_name: &str) -> Value {
    match part_type {
        "image_url" => {
            let url = part.pointer("/image_url/url").and_then(Value::as_str).unwrap_or("");
            if let Some((mime_type, data)) = base64_data_url(url) {
                json!({
                    "inlineData": {
                        "mimeType": mime_type,
                        "data": data,
                        "displayName": display_name
                    }
                })
            } else {
                json!({
                    "fileData": {
                        "mimeType": "image/jpeg",
                        "fileUri": url,
                        "displayName": display_name
                    }
                })
            }
        }
        "document" => {
            let data = part.pointer("/document/data").and_then(Value::as_str).unwrap_or("");
            let mime_type = part
                .pointer("/document/media_type")
                .and_then(Value::as_str)
                .unwrap_or("application/pdf");
            json!({
                "inlineData": {
                    "mimeType": mime_type,
                    "data": data,
                    "displayName": display_name
                }
            })
        }
        _ => {
            let data = part.pointer("/input_audio/data").and_then(Value::as_str).unwrap_or("");
            let format = part
                .pointer("/input_audio/format")
                .and_then(Value::as_str)
                .unwrap_or("wav");
            json!({
                "inlineData": {
                    "mimeType": format!("audio/{format}"),
                    "data": data,
                    "displayName": display_name
                }
            })
        }
    }
}

/// The non-empty text of a message's `content`, given as a string or as an array of
/// `{"type": "text"}` parts, as Gemini text parts.
fn text_parts(content: Option<&Value>) -> Vec<Value> {
    let texts: Vec<&str> = match content {
        Some(Value::String(text)) => vec![text],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect(),
        _ => vec![],
    };
    texts
        .into_iter()
        .filter(|text| !text.is_empty())
        .map(|text| json!({"text": text}))
        .collect()
}

/// An assistant turn as a Gemini `model` turn: non-empty text plus one
/// `functionCall` part per tool call, or a single empty text part.
fn model_message(msg: &Value, content: Option<&Value>) -> Value {
    let mut parts = text_parts(content);
    if let Some(tool_calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for (index, tc) in tool_calls.iter().enumerate() {
            let mut part = json!({
                "functionCall": {
                    "name": tc.pointer("/function/name"),
                    "args": function_call_args(tc)
                }
            });
            // ~keep Gemini 3 requires the `thoughtSignature` from the returned
            // `functionCall` part to come back alongside the replayed part (#513).
            if let Some(signature) = thought_signature(msg, index, tc) {
                part["thoughtSignature"] = json!(signature);
            }
            parts.push(part);
        }
    }
    if parts.is_empty() {
        parts.push(json!({"text": ""}));
    }
    json!({"role": "model", "parts": parts})
}

/// The Gemini `thoughtSignature` to replay for the tool call at `index`: the
/// message's `thought_signatures` entry, or the signature an older version encoded
/// in the call id (#513).
fn thought_signature<'a>(msg: &'a Value, index: usize, tc: &'a Value) -> Option<&'a str> {
    let from_message = msg
        .get("thought_signatures")
        .and_then(Value::as_array)
        .and_then(|signatures| signatures.get(index))
        .and_then(Value::as_str)
        .filter(|signature| !signature.is_empty());
    from_message.or_else(|| {
        tc.get("id")
            .and_then(Value::as_str)
            .and_then(|id| id.split_once(THOUGHT_SIGNATURE_SEPARATOR))
            .map(|(_, signature)| signature)
            .filter(|signature| !signature.is_empty())
    })
}

/// Parse a tool call's JSON `arguments` string into `functionCall.args`,
/// falling back to `{}` (with a warning when the string is not valid JSON).
fn function_call_args(tc: &Value) -> Value {
    match tc.pointer("/function/arguments").and_then(|a| a.as_str()) {
        Some(args_str) => serde_json::from_str(args_str).unwrap_or_else(|error| {
            tracing::warn!(
                %error,
                "Gemini tool_calls[].function.arguments was not valid JSON; using an empty \
                 object"
            );
            json!({})
        }),
        None => json!({}),
    }
}

/// `generationConfig` from sampling, stop, logprobs, response-format,
/// modality and reasoning-effort fields.
fn generation_config(body: &Value) -> Value {
    let mut gen_config = json!({});
    if let Some(max_tokens) = body.get("max_completion_tokens").or_else(|| body.get("max_tokens")) {
        gen_config["maxOutputTokens"] = max_tokens.clone();
    }
    if let Some(temp) = body.get("temperature") {
        gen_config["temperature"] = temp.clone();
    }
    if let Some(top_p) = body.get("top_p") {
        gen_config["topP"] = top_p.clone();
    }
    if let Some(seed) = body.get("seed") {
        gen_config["seed"] = seed.clone();
    }
    if let Some(penalty) = body.get("presence_penalty") {
        gen_config["presencePenalty"] = penalty.clone();
    }
    if let Some(penalty) = body.get("frequency_penalty") {
        gen_config["frequencyPenalty"] = penalty.clone();
    }
    if let Some(stop) = body.get("stop") {
        let sequences = if let Some(s) = stop.as_str() {
            vec![json!(s)]
        } else {
            stop.as_array().cloned().unwrap_or_default()
        };
        gen_config["stopSequences"] = json!(sequences);
    }

    // ~keep Gemini's GenerationConfig has a direct equivalent: `responseLogprobs` (bool) turns
    // ~keep logprobs on, `logprobs` (int) is the top-N count — the same pair as OpenAI's
    // ~keep `logprobs`/`top_logprobs`, just under swapped field names.
    if let Some(logprobs) = body.get("logprobs").and_then(|v| v.as_bool()) {
        gen_config["responseLogprobs"] = json!(logprobs);
    }
    if let Some(top_logprobs) = body.get("top_logprobs") {
        gen_config["logprobs"] = top_logprobs.clone();
    }

    if let Some(rf) = body.get("response_format") {
        let rf_type = rf.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match rf_type {
            "json_object" => {
                gen_config["responseMimeType"] = json!("application/json");
            }
            "json_schema" => {
                gen_config["responseMimeType"] = json!("application/json");
                if let Some(schema) = rf.get("json_schema").and_then(|s| s.get("schema")) {
                    gen_config["responseJsonSchema"] = schema.clone();
                }
            }
            _ => {}
        }
    }

    if let Some(modalities) = body.get("modalities").and_then(|m| m.as_array()) {
        let gemini_modalities: Vec<Value> = modalities
            .iter()
            .filter_map(|m| m.as_str())
            .map(|m| json!(m.to_uppercase()))
            .collect();
        if !gemini_modalities.is_empty() {
            gen_config["responseModalities"] = json!(gemini_modalities);
        }
    }

    // ~keep `reasoning_effort` was previously dropped entirely (#52): map it to Gemini's
    // `thinkingConfig.thinkingBudget`, and request `includeThoughts` so the corresponding
    // thought parts actually come back (routed to `reasoning_content` in the response).
    if let Some(effort) = body.get("reasoning_effort").and_then(|e| e.as_str()) {
        let thinking_budget = reasoning_effort_to_thinking_budget(effort);
        // ~keep "none" asks for no reasoning, so it requests no thought parts either.
        gen_config["thinkingConfig"] = if effort == "none" {
            json!({ "thinkingBudget": thinking_budget })
        } else {
            json!({
                "thinkingBudget": thinking_budget,
                "includeThoughts": true
            })
        };
    }
    gen_config
}

/// Gemini `functionDeclarations` from OpenAI `tools`, when present.
fn function_declarations(body: &Value) -> Option<Value> {
    body.get("tools").and_then(|t| t.as_array()).map(|arr| {
        let declarations: Vec<Value> = arr
            .iter()
            .map(|t| {
                let name = t.pointer("/function/name").cloned().unwrap_or(json!("unknown"));
                let description = t.pointer("/function/description").cloned().unwrap_or(json!(""));
                let parameters = t
                    .pointer("/function/parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                json!({
                    "name": name,
                    "description": description,
                    "parameters": parameters
                })
            })
            .collect();
        json!([{"functionDeclarations": declarations}])
    })
}

/// `safetySettings` and `cachedContent` from `extra_body`, adding the
/// search-retrieval grounding tool to `tools_value` when requested.
fn extra_body_settings(
    extra_body: Option<&Map<String, Value>>,
    tools_value: &mut Option<Value>,
) -> (Option<Value>, Option<Value>) {
    let mut safety_settings: Option<Value> = None;
    let mut cached_content: Option<Value> = None;

    if let Some(eb) = extra_body {
        if let Some(ss) = eb.get("safety_settings") {
            safety_settings = Some(ss.clone());
        }

        if eb.contains_key("grounding_config") || eb.contains_key("google_search_retrieval") {
            push_grounding_tool(tools_value);
        }

        if let Some(cc) = eb.get("cached_content") {
            cached_content = Some(cc.clone());
        }
    }

    (safety_settings, cached_content)
}

/// Append the `google_search_retrieval` tool, creating the tools array if absent.
fn push_grounding_tool(tools_value: &mut Option<Value>) {
    let grounding_tool = json!({"google_search_retrieval": {}});
    match tools_value {
        Some(existing) => {
            if let Some(arr) = existing.as_array_mut() {
                arr.push(grounding_tool);
            }
        }
        None => {
            *tools_value = Some(json!([grounding_tool]));
        }
    }
}

/// Warn about requested fields with no Gemini equivalent, which the rebuild drops.
fn warn_on_dropped_params(body: &Value) {
    // ~keep `audio` (voice/format) and `web_search_options` have no Gemini equivalent that can
    // ~keep be mapped without guessing: Gemini's speech voices and search-grounding wiring use
    // ~keep different vocabularies/shapes than OpenAI's. Warn rather than silently drop, since a
    // ~keep caller who asked for a specific voice or web-grounded answers gets neither without
    // ~keep any signal. `modalities: ["audio"]` itself still maps to `responseModalities` above.
    if body.get("audio").is_some() {
        tracing::warn!(
            "chat request set `audio`, which has no Gemini equivalent and was dropped; voice and \
             format cannot be configured for this provider"
        );
    }
    if body.get("web_search_options").is_some() {
        tracing::warn!(
            "chat request set `web_search_options`, which has no Gemini equivalent and was \
             dropped; configure grounding via extra_body.grounding_config or \
             extra_body.google_search_retrieval instead"
        );
    }
}
