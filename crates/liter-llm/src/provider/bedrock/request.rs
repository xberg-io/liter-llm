//! OpenAI chat request -> Bedrock Converse request translation.

use serde_json::{Value, json};

use super::cache::CachePoints;
use super::{
    convert_content_to_bedrock_blocks, convert_tool_result_content_to_bedrock_blocks, reasoning_effort_to_budget_tokens,
};
use crate::error::Result;
use crate::provider::anthropic::replay::{insert_by_index, positioned_blocks, replayed_thinking_blocks};
use crate::provider::anthropic::request::{ClaudeModel, disabled_thinking};

/// Convert an OpenAI-style chat request to Bedrock Converse API format.
///
/// See [`super::BedrockProvider`]'s `transform_request` for the differences
/// handled. The body is rebuilt wholesale, so any field not mapped here is
/// dropped; the caller's `extra_body` is re-attached for the client's
/// post-transform merge.
pub(super) fn transform_converse_request(body: &mut Value) -> Result<()> {
    // ~keep The Bedrock Converse API's InferenceConfiguration documents both `temperature`
    // ~keep and `topP` as 0-1, narrower than this crate's OpenAI-shaped 0.0-2.0 doc for
    // ~keep `temperature`, regardless of the underlying foundation model (Anthropic, Titan,
    // ~keep Llama, ...) since Converse enforces this at the gateway, not the model. See
    // ~keep https://docs.aws.amazon.com/bedrock/latest/APIReference/API_runtime_InferenceConfiguration.html.
    // ~keep Reject out-of-range values locally rather than forwarding them for a 400.
    crate::provider::validate_sampling_param_range(body, "temperature", "Bedrock", 0.0, 1.0)?;
    crate::provider::validate_sampling_param_range(body, "top_p", "Bedrock", 0.0, 1.0)?;

    let messages = body
        .as_object_mut()
        .and_then(|o| o.remove("messages"))
        .and_then(|v| match v {
            serde_json::Value::Array(arr) => Some(arr),
            _ => None,
        })
        .unwrap_or_default();

    let cache_points = CachePoints::for_model(body.get("model").and_then(Value::as_str).unwrap_or_default());
    let (mut system_parts, converse_messages) = convert_messages(&messages, cache_points)?;
    let inference_config = inference_config(body);
    let tool_config = tool_config(body, tool_choice(body), cache_points);
    let additional_model_fields = additional_model_fields(body);
    append_response_format_instruction(body, &mut system_parts);
    let guardrail_config = body.get("extra_body").and_then(|eb| eb.get("guardrailConfig")).cloned();

    let mut new_body = json!({
        "messages": converse_messages,
    });
    if !system_parts.is_empty() {
        new_body["system"] = json!(system_parts);
    }
    if let Some(obj) = inference_config.as_object()
        && !obj.is_empty()
    {
        new_body["inferenceConfig"] = inference_config;
    }
    if let Some(tc) = tool_config {
        new_body["toolConfig"] = tc;
    }
    if let Some(amf) = additional_model_fields {
        new_body["additionalModelRequestFields"] = amf;
    }
    if let Some(gc) = guardrail_config {
        new_body["guardrailConfig"] = gc;
    }

    crate::provider::carry_extra_body(body, &mut new_body);
    merge_extra_body_objects(&mut new_body);

    apply_service_tier_and_metadata(body, &mut new_body);
    warn_on_dropped_params(body);

    *body = new_body;
    Ok(())
}

/// Convert OpenAI messages into Converse `system` blocks and `messages`,
/// converting each role's content; unknown roles are dropped. A `cache_control`
/// marker becomes a `cachePoint` block after the content it marks, where the model
/// accepts one.
fn convert_messages(messages: &[Value], cache_points: CachePoints) -> Result<(Vec<Value>, Vec<Value>)> {
    let mut system_parts = vec![];
    let mut converse_messages = vec![];

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        let content = msg.get("content");

        match role {
            "system" | "developer" => system_parts.extend(system_text_parts(msg, cache_points)),
            "user" => {
                let mut parts = convert_content_to_bedrock_blocks(content, cache_points);
                push_message_cache_point(&mut parts, msg, cache_points);
                converse_messages.push(json!({"role": "user", "content": parts}));
            }
            "assistant" => converse_messages.push(assistant_message(msg, content, cache_points)?),
            "tool" => converse_messages.push(tool_result_message(msg, content, cache_points)?),
            _ => {}
        }
    }

    Ok((system_parts, merge_consecutive_same_role(converse_messages)))
}

/// Append a `cachePoint` after a message's blocks when the message itself carries the
/// marker, as Anthropic's transform does for a message-level `cache_control`.
fn push_message_cache_point(parts: &mut Vec<Value>, msg: &Value, cache_points: CachePoints) {
    if let Some(cache_control) = msg.get("cache_control") {
        parts.extend(cache_points.block(cache_control));
    }
}

/// Merge adjacent same-role messages, concatenating their content blocks with
/// `toolResult` blocks first: Converse rejects consecutive same-role messages
/// for Anthropic models and expects a turn's tool results before any other
/// user blocks.
fn merge_consecutive_same_role(messages: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if let Some(last) = merged.last_mut()
            && last.get("role").and_then(Value::as_str).unwrap_or("") == role
        {
            let mut blocks = last
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            blocks.extend(
                msg.get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            // ~keep The sort is stable, so tool results move ahead of other blocks
            // ~keep without reordering the blocks within either group.
            blocks.sort_by_key(|block| block.get("toolResult").is_none());
            last["content"] = json!(blocks);
            continue;
        }

        merged.push(msg);
    }

    merged
}

/// Text blocks from a system/developer message: a plain string, or the `text`
/// of each array part that has one. A `cache_control` marker, on the message or on a
/// part, becomes a `cachePoint` after the content it marks.
fn system_text_parts(msg: &Value, cache_points: CachePoints) -> Vec<Value> {
    let content = msg.get("content");
    if let Some(text) = content.and_then(|c| c.as_str()) {
        let mut parts = vec![json!({"text": text})];
        push_message_cache_point(&mut parts, msg, cache_points);
        parts
    } else if let Some(array) = content.and_then(|c| c.as_array()) {
        let mut parts = Vec::new();
        for part in array {
            let Some(text) = part.get("text").and_then(|t| t.as_str()) else {
                continue;
            };
            parts.push(json!({"text": text}));
            if let Some(cache_control) = part.get("cache_control") {
                parts.extend(cache_points.block(cache_control));
            }
        }
        push_message_cache_point(&mut parts, msg, cache_points);
        parts
    } else {
        vec![]
    }
}

/// An assistant turn: non-empty text plus one `toolUse` block per tool call,
/// or a single empty text block when there is neither.
fn assistant_message(msg: &Value, content: Option<&Value>, cache_points: CachePoints) -> Result<Value> {
    let text = assistant_text(content);
    let tools: Vec<_> = msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|tc| {
            json!({"toolUse": {
                "toolUseId": tc.get("id"),
                "name": tc.pointer("/function/name"),
                "input": tool_call_input(tc)
            }})
        })
        .collect();
    let thinking = replayed_thinking_blocks(msg.get("thinking_blocks"))?;
    let mut parts = positioned_blocks(&text, None, &tools, &thinking).unwrap_or_else(|| {
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(json!({"text": text}));
        }
        parts.extend(tools);
        insert_by_index(&mut parts, thinking);
        parts
    });
    for part in &mut parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => *part = json!({"text": part["text"]}),
            Some("thinking") => {
                *part = json!({"reasoningContent": {"reasoningText": {
                    "text": part["thinking"], "signature": part["signature"]
                }}})
            }
            Some("redacted_thinking") => *part = json!({"reasoningContent": {"redactedContent": part["data"]}}),
            _ => {}
        }
    }
    if parts.is_empty() {
        parts.push(json!({"text": ""}));
    }
    push_message_cache_point(&mut parts, msg, cache_points);
    Ok(json!({"role": "assistant", "content": parts}))
}

/// The text of an assistant message: a plain string, or the `text` parts of an
/// array joined in order, read the way [`convert_content_to_bedrock_blocks`]
/// reads user parts.
fn assistant_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// Parse a tool call's JSON `arguments` string into the `toolUse.input` object,
/// falling back to `{}` (with a warning when the string is not valid JSON).
fn tool_call_input(tc: &Value) -> Value {
    match tc.pointer("/function/arguments").and_then(|a| a.as_str()) {
        Some(args_str) => serde_json::from_str(args_str).unwrap_or_else(|error| {
            tracing::warn!(
                %error,
                "Bedrock tool_calls[].function.arguments was not valid JSON; using an \
                 empty object"
            );
            json!({})
        }),
        None => json!({}),
    }
}

/// A `tool` message: a user turn carrying one `toolResult` block.
///
/// The result content is converted strictly: text, image and document parts map to
/// blocks, and a part Converse cannot carry is a `BadRequest` instead of a text
/// rewrite or a drop. `toolResult.content` must not be empty, and a `cachePoint`
/// cannot nest in it, so a part's `cache_control` marker is promoted to a sibling
/// `cachePoint` block.
fn tool_result_message(msg: &Value, content: Option<&Value>, cache_points: CachePoints) -> Result<Value> {
    let tool_call_id = msg.get("tool_call_id").and_then(|t| t.as_str()).unwrap_or("");
    let result_content = convert_tool_result_content_to_bedrock_blocks(content)?;
    let is_error = msg.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
    let status = if is_error { "error" } else { "success" };
    let mut blocks = vec![json!({
        "toolResult": {
            "toolUseId": tool_call_id,
            "content": result_content,
            "status": status
        }
    })];
    let marked = content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|part| part.get("cache_control"));
    if let Some(cache_control) = marked {
        blocks.extend(cache_points.block(cache_control));
    }
    Ok(json!({"role": "user", "content": blocks}))
}

/// `inferenceConfig` from `max_tokens` / `max_completion_tokens`,
/// `temperature`, `top_p` and `stop`.
fn inference_config(body: &Value) -> Value {
    let mut inference_config = json!({});
    if let Some(max_tokens) = body.get("max_tokens").or_else(|| body.get("max_completion_tokens")) {
        inference_config["maxTokens"] = max_tokens.clone();
    }
    if let Some(temp) = body.get("temperature") {
        inference_config["temperature"] = temp.clone();
    }
    if let Some(top_p) = body.get("top_p") {
        inference_config["topP"] = top_p.clone();
    }
    if let Some(stop) = body.get("stop") {
        let sequences = if let Some(s) = stop.as_str() {
            vec![json!(s)]
        } else {
            stop.as_array().cloned().unwrap_or_default()
        };
        inference_config["stopSequences"] = json!(sequences);
    }
    inference_config
}

/// `toolConfig` from OpenAI `tools`, when present. A tool's `cache_control` marker
/// becomes a `cachePoint` after its `toolSpec` where the model accepts one there.
fn tool_config(body: &Value, tool_choice: Option<Value>, cache_points: CachePoints) -> Option<Value> {
    body.get("tools").and_then(|tools| {
        tools.as_array().map(|arr| {
            let mut bedrock_tools: Vec<serde_json::Value> = Vec::new();
            for t in arr {
                let parameters = t
                    .pointer("/function/parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object"}));
                bedrock_tools.push(json!({
                    "toolSpec": {
                        "name": t.pointer("/function/name"),
                        "description": t.pointer("/function/description"),
                        "inputSchema": {"json": parameters}
                    }
                }));
                if cache_points.tools
                    && let Some(cache_control) = t.get("cache_control").or_else(|| t.pointer("/function/cache_control"))
                {
                    bedrock_tools.extend(cache_points.block(cache_control));
                }
            }
            let mut tool_config = json!({"tools": bedrock_tools});
            if let Some(tool_choice) = tool_choice {
                tool_config["toolChoice"] = tool_choice;
            }
            tool_config
        })
    })
}

/// Map an OpenAI `tool_choice` value to Converse's `toolChoice`.
///
/// ~keep Converse has no `none`: the field is omitted and the tools stay, because a history
/// ~keep that contains `toolUse` blocks needs their definitions. `any` and `tool` are only
/// ~keep accepted by some model families (Anthropic Claude and Amazon Nova; Titan and the
/// ~keep text-generation Llama models reject them), so forcing one can still fail at the
/// ~keep provider.
fn tool_choice(body: &Value) -> Option<Value> {
    match body.get("tool_choice")? {
        Value::String(choice) => match choice.as_str() {
            "none" => {
                tracing::warn!(
                    "chat request set tool_choice `none`, which Bedrock's Converse API cannot \
                     express; `toolChoice` was omitted and the tools were kept because history \
                     may contain toolUse blocks"
                );
                None
            }
            "required" => Some(json!({"any": {}})),
            _ => Some(json!({"auto": {}})),
        },
        Value::Object(_) => {
            let name = body.pointer("/tool_choice/function/name").and_then(Value::as_str);
            Some(match name {
                Some(name) => json!({"tool": {"name": name}}),
                None => json!({"auto": {}}),
            })
        }
        _ => None,
    }
}

/// Merge the caller's object-valued `extra_body` fields into the generated Converse
/// objects key by key.
///
/// `carry_extra_body` leaves `extra_body` on the body for the client to merge into the
/// root after the transform, which would replace a whole object and drop the fields
/// generated from typed request settings (`thinking`, `maxTokens`, ...). A merged object
/// is removed from `extra_body` so the root-level merge cannot replace it again. ~keep
fn merge_extra_body_objects(new_body: &mut Value) {
    let Some(mut extra_body) = new_body.as_object_mut().and_then(|o| o.remove("extra_body")) else {
        return;
    };
    if let Some(extra_fields) = extra_body.as_object_mut() {
        for key in ["additionalModelRequestFields", "inferenceConfig"] {
            let Some(caller_fields) = extra_fields.remove(key) else {
                continue;
            };
            let Value::Object(caller_fields) = caller_fields else {
                // ~keep Not an object: leave it for the root-level merge, which replaces
                // ~keep the generated object exactly as it did before this mapping.
                extra_fields.insert(key.to_owned(), caller_fields);
                continue;
            };
            let generated = new_body
                .as_object_mut()
                .expect("new_body is an object")
                .entry(key)
                .or_insert_with(|| json!({}));
            if let Some(generated) = generated.as_object_mut() {
                generated.extend(caller_fields);
            }
        }
    }
    new_body["extra_body"] = extra_body;
}

/// `additionalModelRequestFields` enabling extended thinking for `reasoning_effort`.
fn additional_model_fields(body: &Value) -> Option<Value> {
    let effort = body.get("reasoning_effort")?.as_str()?.to_ascii_lowercase();
    let model = body.get("model").and_then(Value::as_str).and_then(ClaudeModel::parse);
    let requested_none = effort == "none";
    let effort = if requested_none {
        if let Some(thinking) = disabled_thinking(model) {
            return Some(json!({"thinking": thinking}));
        }
        "low"
    } else {
        effort.as_str()
    };
    if let Some(model) = model.filter(|model| requested_none || model.thinks_adaptively()) {
        return Some(json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": model.effort_level(effort)},
        }));
    }
    Some(json!({
        "thinking": {
            "type": "enabled",
            "budget_tokens": reasoning_effort_to_budget_tokens(effort),
        },
    }))
}

/// Emulate `response_format` with a JSON instruction appended to `system`.
fn append_response_format_instruction(body: &Value, system_parts: &mut Vec<Value>) {
    if let Some(response_format) = body.get("response_format") {
        let rf_type = response_format.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match rf_type {
            "json_schema" => {
                let schema = response_format.get("json_schema").and_then(|js| js.get("schema"));
                let schema_str = schema
                    .map(|s| serde_json::to_string_pretty(s).unwrap_or_default())
                    .unwrap_or_default();
                let instruction = if schema_str.is_empty() {
                    "You MUST respond with valid JSON only. No other text.".to_owned()
                } else {
                    format!(
                        "You MUST respond with valid JSON only that conforms to this schema:\n```json\n{schema_str}\n```\nNo other text outside the JSON."
                    )
                };
                system_parts.push(json!({"text": instruction}));
            }
            "json_object" => {
                system_parts.push(json!({"text": "You MUST respond with valid JSON only. No other text."}));
            }
            _ => {}
        }
    }
}

/// Map `service_tier` (except `"auto"`) and `metadata` onto their Converse equivalents.
fn apply_service_tier_and_metadata(body: &Value, new_body: &mut Value) {
    // ~keep Bedrock's Converse API has real equivalents for these two OpenAI fields:
    // ~keep `serviceTier: {type}` accepts "priority"|"default"|"flex"|"reserved", so every
    // ~keep OpenAI value except "auto" maps directly; "auto" has no Bedrock counterpart and
    // ~keep omitting `serviceTier` already gives provider-default behaviour, which is the
    // ~keep same effect. `requestMetadata` is a string-to-string map used for CloudTrail/
    // ~keep CloudWatch filtering, the same shape as our `metadata` tag map.
    if let Some(tier) = body.get("service_tier").and_then(|v| v.as_str())
        && tier != "auto"
    {
        new_body["serviceTier"] = json!({"type": tier});
    }
    if let Some(metadata) = body.get("metadata").and_then(|v| v.as_object())
        && !metadata.is_empty()
    {
        new_body["requestMetadata"] = json!(metadata);
    }
}

/// Warn about requested fields the wholesale rebuild dropped and whose absence
/// changes the response the caller gets.
fn warn_on_dropped_params(body: &Value) {
    // ~keep `logprobs`/`top_logprobs`, `audio` and `web_search_options` have no Bedrock
    // ~keep Converse API equivalent (InferenceConfiguration has no logprobs field; Claude on
    // ~keep Bedrock has no audio-output or built-in web-search-tool configuration). They are
    // ~keep already dropped by the wholesale rebuild above; warn so a caller who asked for
    // ~keep any of them can tell the request silently ignored that part of the ask.
    let logprobs_requested = body.get("logprobs").and_then(|v| v.as_bool()).unwrap_or(false);
    if logprobs_requested || body.get("top_logprobs").is_some() {
        tracing::warn!(
            "chat request set logprobs/top_logprobs, which Bedrock's Converse API does not \
             support; the fields were dropped and the response will not include log \
             probabilities"
        );
    }
    if body.get("audio").is_some() {
        tracing::warn!(
            "chat request set `audio`, which was dropped: Bedrock's Converse API has no \
             audio output support"
        );
    }
    if body.get("web_search_options").is_some() {
        tracing::warn!(
            "chat request set `web_search_options`, which was dropped: Bedrock's Converse \
             API has no built-in web-search tool configuration equivalent"
        );
    }
    if body.get("parallel_tool_calls").is_some() {
        tracing::warn!(
            "chat request set `parallel_tool_calls`, which Bedrock's Converse API has no field \
             for; the setting was dropped and the model decides how many tools to call"
        );
    }
}
