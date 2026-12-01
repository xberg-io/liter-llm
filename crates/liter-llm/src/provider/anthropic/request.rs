//! OpenAI chat request -> Anthropic Messages API request translation.

use serde_json::{Value, json};

use super::replay::{insert_by_index, positioned_blocks, replayed_blocks};
use super::{DEFAULT_MAX_TOKENS, is_hosted_tool_type};
use crate::error::{LiterLlmError, Result};

mod tool_message;

use tool_message::{convert_function_message, convert_tool_message};

/// Transform an OpenAI-format request body into Anthropic Messages API format.
///
/// See [`super::AnthropicProvider`]'s `transform_request` for the full list of
/// differences handled. The steps run in the order below; each mutates `body`
/// in place.
pub(super) fn transform_request(body: &mut Value) -> Result<()> {
    // ~keep Anthropic's Messages API documents temperature as 0.0-1.0, narrower than this
    // ~keep crate's OpenAI-shaped 0.0-2.0 doc; reject out-of-range values locally rather than
    // ~keep forwarding a value Anthropic will 400 on. See
    // ~keep https://platform.claude.com/docs/en/api/messages ("Defaults to 1.0. Ranges from
    // ~keep 0.0 to 1.0."). `top_p` has no documented range in Anthropic's own reference and is
    // ~keep intentionally left unchecked.
    crate::provider::validate_sampling_param_range(body, "temperature", "Anthropic", 0.0, 1.0)?;

    let messages = take_messages(body)?;
    let (system_blocks, non_system_messages) = split_system_messages(messages);

    if !system_blocks.is_empty() {
        body["system"] = json!(system_blocks);
    }

    let converted_messages: Vec<Value> = non_system_messages
        .into_iter()
        .map(convert_message_to_anthropic)
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(has_content)
        .collect();

    let merged_messages = merge_consecutive_same_role(converted_messages);
    if merged_messages.is_empty() {
        return Err(LiterLlmError::BadRequest {
            message: "messages must contain at least one non-empty message".to_owned(),
            status: 400,
            upstream: None,
        });
    }

    body["messages"] = json!(merged_messages);

    let caller_set_max_tokens = body.get("max_tokens").is_some() || body.get("max_completion_tokens").is_some();
    apply_max_tokens(body);
    apply_stop_sequences(body);
    apply_tool_choice(body);
    apply_parallel_tool_calls(body);
    convert_tools(body);
    apply_reasoning_effort(body, caller_set_max_tokens);
    apply_response_format(body);
    warn_on_dropped_params(body);
    apply_user_and_service_tier(body);
    strip_unsupported_params(body);
    prepare_extra_body(body);

    Ok(())
}

fn prepare_extra_body(body: &mut Value) {
    let generated_output_config = body.get("output_config").and_then(Value::as_object).cloned();
    let Some(extra) = body.get_mut("extra_body").and_then(Value::as_object_mut) else {
        return;
    };
    extra.remove("reasoning_effort");
    if let Some(mut config) = generated_output_config
        && let Some(native) = extra.get_mut("output_config").and_then(Value::as_object_mut)
    {
        config.append(native);
        *native = config;
    }
}

/// Take the `messages` array out of `body`, rejecting a missing or empty one.
fn take_messages(body: &mut Value) -> Result<Vec<Value>> {
    let messages = body
        .as_object_mut()
        .and_then(|o| o.remove("messages"))
        .and_then(|v| match v {
            Value::Array(arr) => Some(arr),
            _ => None,
        })
        .unwrap_or_default();

    if messages.is_empty() {
        return Err(LiterLlmError::BadRequest {
            message: "messages array must not be empty".to_owned(),
            status: 400,
            upstream: None,
        });
    }
    Ok(messages)
}

/// Split system/developer messages (as Anthropic `system` content blocks)
/// from every other message, preserving order within each group.
fn split_system_messages(messages: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut non_system_messages: Vec<Value> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
        match role {
            "system" | "developer" => match msg.get("content") {
                Some(Value::String(s)) if !is_blank(s) => {
                    let mut block = json!({"type": "text", "text": s});
                    if let Some(cc) = msg.get("cache_control") {
                        block["cache_control"] = cc.clone();
                    }
                    system_blocks.push(block);
                }
                Some(Value::Array(parts)) => {
                    for part in parts {
                        let is_text = part.get("type").and_then(Value::as_str) == Some("text");
                        let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                        if is_text && is_blank(text) {
                            continue;
                        }
                        system_blocks.push(part.clone());
                    }
                }
                _ => {}
            },
            _ => non_system_messages.push(msg),
        }
    }

    (system_blocks, non_system_messages)
}

/// Default `max_tokens` from `max_completion_tokens`, catalog metadata, or [`DEFAULT_MAX_TOKENS`];
/// Anthropic requires the field.
fn apply_max_tokens(body: &mut Value) {
    if body.get("max_tokens").is_none() {
        if let Some(mct) = body.get("max_completion_tokens").cloned() {
            body["max_tokens"] = mct;
        } else {
            let catalog_limit = body
                .get("model")
                .and_then(Value::as_str)
                .and_then(crate::cost::model_info)
                .and_then(|info| info.max_output_tokens);
            body["max_tokens"] = json!(catalog_limit.unwrap_or(DEFAULT_MAX_TOKENS));
        }
    }
    body.as_object_mut().map(|o| o.remove("max_completion_tokens"));
}

/// Rename `stop` to `stop_sequences`, normalised to an array.
fn apply_stop_sequences(body: &mut Value) {
    if let Some(stop) = body.as_object_mut().and_then(|o| o.remove("stop")) {
        let stop_sequences = match stop {
            Value::String(s) => json!([s]),
            arr @ Value::Array(_) => arr,
            _ => json!([]),
        };
        body["stop_sequences"] = stop_sequences;
    }
}

/// Map `tool_choice` to Anthropic semantics. With tools, `"none"` becomes
/// `{"type": "none"}` and the tools stay, because a history that holds `tool_use`
/// blocks needs them. Without tools Anthropic takes no `tool_choice`, so `"none"` drops it.
fn apply_tool_choice(body: &mut Value) {
    let Some(tool_choice) = body.as_object_mut().and_then(|o| o.remove("tool_choice")) else {
        return;
    };
    let has_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty());
    if !has_tools && tool_choice.as_str() == Some("none") {
        body.as_object_mut().map(|o| o.remove("tools"));
        return;
    }
    body["tool_choice"] = convert_tool_choice(&tool_choice);
}

/// Map `parallel_tool_calls: false` onto `tool_choice.disable_parallel_tool_use`, creating an
/// `auto` choice only when tools are present; `{"type": "none"}` is left alone.
fn apply_parallel_tool_calls(body: &mut Value) {
    let Some(parallel) = body.as_object_mut().and_then(|o| o.remove("parallel_tool_calls")) else {
        return;
    };
    if parallel.as_bool() != Some(false) {
        return;
    }
    if let Some(choice) = body.get_mut("tool_choice").and_then(Value::as_object_mut) {
        if matches!(choice["type"].as_str(), Some("auto" | "any" | "tool")) {
            choice.insert("disable_parallel_tool_use".to_owned(), Value::Bool(true));
        }
        return;
    }
    let has_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty());
    if has_tools {
        body["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
    }
}

/// Convert OpenAI `function` tool wrappers to Anthropic `input_schema` tools,
/// passing hosted tool types through unchanged.
fn convert_tools(body: &mut Value) {
    if let Some(tools) = body.as_object_mut().and_then(|o| o.remove("tools"))
        && let Some(tools_array) = tools.as_array()
    {
        let anthropic_tools: Vec<Value> = tools_array
            .iter()
            .map(|tool| {
                let tool_type = tool.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if is_hosted_tool_type(tool_type) {
                    tool.clone()
                } else {
                    convert_tool_to_anthropic(tool)
                }
            })
            .collect();
        body["tools"] = json!(anthropic_tools);
    }
}

/// Map `reasoning_effort` (top-level or `extra_body`) to Anthropic's thinking controls.
///
/// Models that think adaptively (Claude Opus 4.6+, Sonnet 4.6+, Haiku 5+, Fable,
/// Mythos) get `thinking: {"type": "adaptive"}` plus `output_config.effort`; most of
/// them reject `budget_tokens`. Older models, and model names this crate cannot parse,
/// keep an extended-thinking budget, raising `max_tokens` above the budget when needed.
/// Adaptive thinking spends `max_tokens` on thinking and answer together, so a default
/// `max_tokens` (one the caller did not set) is raised to leave room for both.
fn apply_reasoning_effort(body: &mut Value, caller_set_max_tokens: bool) {
    let reasoning_effort = body
        .as_object_mut()
        .and_then(|o| o.remove("reasoning_effort"))
        .and_then(|v| v.as_str().map(String::from))
        .or_else(|| {
            body.pointer("/extra_body/reasoning_effort")
                .and_then(|v| v.as_str().map(String::from))
        });

    let Some(effort) = reasoning_effort.map(|effort| effort.to_ascii_lowercase()) else {
        return;
    };
    let model = body.get("model").and_then(Value::as_str).and_then(ClaudeModel::parse);

    let effort = if effort == "none" {
        if let Some(thinking) = disabled_thinking(model) {
            body["thinking"] = thinking;
            return;
        }
        "low"
    } else {
        effort.as_str()
    };

    if let Some(model) = model.filter(|m| m.thinks_adaptively()) {
        let level = model.effort_level(effort);
        body["thinking"] = json!({"type": "adaptive"});
        set_output_config(body, "effort", json!(level));
        if !caller_set_max_tokens {
            let output_limit = body
                .get("model")
                .and_then(Value::as_str)
                .and_then(crate::cost::model_info)
                .and_then(|info| info.max_output_tokens);
            raise_max_tokens(body, adaptive_max_tokens_floor(level, output_limit));
        }
        return;
    }

    // ~keep 1024 is Anthropic's documented minimum thinking budget_tokens, so
    // "minimal" and "low" both floor there — the duplicate value is intentional.
    let budget_tokens: u64 = match effort {
        "minimal" => 1024,
        "low" => 1024,
        "medium" => 4096,
        "high" => 16384,
        "xhigh" => 24576,
        "max" => 32768,
        _ => 4096,
    };
    body["thinking"] = json!({
        "type": "enabled",
        "budget_tokens": budget_tokens
    });
    raise_max_tokens(body, budget_tokens + 1);
}

/// The `max_tokens` adaptive thinking at `level` needs when the caller set none, capped
/// at the model's output limit when the catalog knows it.
pub(super) fn adaptive_max_tokens_floor(level: &str, output_limit: Option<u64>) -> u64 {
    // ~keep Anthropic's guidance: at least 64K at `xhigh`/`max` so output does not
    // truncate mid-thought, and a generous 16K otherwise.
    let floor = if matches!(level, "xhigh" | "max") {
        64_000
    } else {
        16_000
    };
    output_limit.map_or(floor, |limit| floor.min(limit))
}

/// Raise `max_tokens` to at least `floor`.
fn raise_max_tokens(body: &mut Value, floor: u64) {
    let current_max = body.get("max_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    if current_max < floor {
        body["max_tokens"] = json!(floor);
    }
}

pub(in crate::provider) fn disabled_thinking(model: Option<ClaudeModel<'_>>) -> Option<Value> {
    match model.map(|model| (model.family, model.version)) {
        Some(("fable", _) | ("opus", (5, 5))) => None,
        Some(("sonnet", (5, 5))) => Some(json!({"type": "between_tools"})),
        _ => Some(json!({"type": "disabled"})),
    }
}

/// Set one field of `output_config`, which both effort and structured output use.
fn set_output_config(body: &mut Value, key: &str, value: Value) {
    if !body.get("output_config").is_some_and(Value::is_object) {
        body["output_config"] = json!({});
    }
    body["output_config"][key] = value;
}

/// Family and version of a Claude model id such as `claude-opus-5-5` or
/// `claude-haiku-4-5-20251001`.
#[derive(Clone, Copy)]
pub(in crate::provider) struct ClaudeModel<'a> {
    pub(super) family: &'a str,
    pub(super) version: (u32, u32),
}

impl<'a> ClaudeModel<'a> {
    /// Parse the `claude-<family>-<major>[-<minor>][-<date>]` naming. The older
    /// `claude-3-7-sonnet-…` naming predates adaptive thinking and is not parsed.
    pub(in crate::provider) fn parse(model: &'a str) -> Option<Self> {
        let start = model.find("claude-")? + "claude-".len();
        let mut parts = model[start..].split('-');
        let family = parts.next().filter(|f| f.chars().all(|c| c.is_ascii_alphabetic()))?;
        // ~keep Versions may carry a suffix (`4-6@20260101`, `4-6[1m]`, `5-5:0`), and a date
        // (8 digits) or a tag such as `latest` in the minor position is not a minor version.
        // ~keep A major of more than two digits is a date (`claude-sonnet-20250514`).
        let major = parts.next().and_then(|p| leading_number(p, 2))?;
        let minor = parts.next().and_then(|p| leading_number(p, 2)).unwrap_or(0);
        Some(Self {
            family,
            version: (major, minor),
        })
    }

    /// Whether the model takes adaptive thinking with `output_config.effort`.
    /// Opus 4.6 and Sonnet 4.6 still accept `budget_tokens`, but Anthropic
    /// deprecated it there in favour of adaptive thinking.
    /// An unknown family counts as adaptive from Claude 5 on, where every model rejects
    /// `budget_tokens`.
    pub(in crate::provider) fn thinks_adaptively(self) -> bool {
        match self.family {
            "fable" | "mythos" => true,
            "opus" | "sonnet" | "haiku" => self.version >= (4, 6),
            _ => self.version >= (5, 0),
        }
    }

    /// The `output_config.effort` level this model accepts for a `reasoning_effort` value.
    /// Anthropic has no `minimal` (its lowest is `low`); Opus 4.6 and Sonnet 4.6 have no
    /// `xhigh`, so it rounds up to `max` there; an unknown value falls back to `medium`.
    pub(in crate::provider) fn effort_level(self, effort: &str) -> &'static str {
        match effort {
            "minimal" | "low" => "low",
            "high" => "high",
            "xhigh" if self.version < (4, 7) && !matches!(self.family, "fable" | "mythos") => "max",
            "xhigh" => "xhigh",
            "max" => "max",
            _ => "medium",
        }
    }
}

/// The number `part` starts with, when it starts with 1 to `max_digits` digits.
fn leading_number(part: &str, max_digits: usize) -> Option<u32> {
    let digits = part.len() - part.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 || digits > max_digits {
        return None;
    }
    part[..digits].parse().ok()
}

/// Translate supported JSON schemas natively and emulate other formats with a system instruction.
fn apply_response_format(body: &mut Value) {
    let Some(response_format) = body.as_object_mut().and_then(|o| o.remove("response_format")) else {
        return;
    };
    let rf_type = response_format.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let supports_structured_output = body
        .get("model")
        .and_then(Value::as_str)
        .and_then(crate::cost::model_info)
        .is_some_and(|info| info.supports_structured_output == Some(true));
    if rf_type == "json_schema"
        && supports_structured_output
        && let Some(schema) = response_format.pointer("/json_schema/schema").cloned()
    {
        let mut schema = schema;
        close_object_schemas(&mut schema);
        set_output_config(
            body,
            "format",
            json!({
                "type": "json_schema",
                "schema": schema
            }),
        );
        return;
    }
    if rf_type == "json_schema" && response_format.pointer("/json_schema/strict").and_then(Value::as_bool) == Some(true)
    {
        tracing::warn!(
            "strict JSON schema output is unavailable for this Anthropic model; falling back to prompt-based formatting"
        );
    }
    let instruction = match rf_type {
        "json_object" => {
            json!({"type": "text", "text": "Respond with valid JSON only. Do not include any text outside the JSON object."})
        }
        "json_schema" => {
            let Some(schema_def) = response_format.get("json_schema") else {
                return;
            };
            let schema_name = schema_def.get("name").and_then(|n| n.as_str()).unwrap_or("output");
            let schema = schema_def.get("schema").cloned().unwrap_or(json!({}));
            let schema_str = serde_json::to_string_pretty(&schema).unwrap_or_default();
            let instruction_text = format!(
                "Respond with valid JSON matching the following schema named '{schema_name}':\n```json\n{schema_str}\n```\nDo not include any text outside the JSON object."
            );
            json!({"type": "text", "text": instruction_text})
        }
        _ => return,
    };
    append_system_instruction(body, instruction);
}

/// Set `additionalProperties: false` on every object node of `schema` that leaves it unset.
///
/// Anthropic's structured outputs require the keyword on objects. A value the caller set is kept.
///
/// `not`, `if`, `then` and `else` are left as they are: closing an object under `not` inverts the
/// schema, and the Anthropic SDK's `transform_schema` does not walk them either.
fn close_object_schemas(schema: &mut Value) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    let is_object = match node.get("type") {
        Some(Value::String(t)) => t == "object",
        Some(Value::Array(types)) => types.iter().any(|t| t == "object"),
        _ => node.contains_key("properties"),
    };
    if is_object && !node.contains_key("additionalProperties") {
        node.insert("additionalProperties".to_owned(), Value::Bool(false));
    }
    for key in ["properties", "$defs", "definitions", "patternProperties"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_object_mut) {
            children.values_mut().for_each(close_object_schemas);
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_array_mut) {
            children.iter_mut().for_each(close_object_schemas);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = node.get_mut(key) {
            close_object_schemas(child);
        }
    }
}

/// Insert `instruction` after caller-provided `system` blocks, creating `system` when it
/// is absent or not an array.
fn append_system_instruction(body: &mut Value, instruction: Value) {
    if let Some(system) = body.get_mut("system").and_then(|s| s.as_array_mut()) {
        system.push(instruction);
    } else {
        body["system"] = json!([instruction]);
    }
}

/// Warn about requested fields that [`strip_unsupported_params`] is about to
/// drop and whose absence changes the response the caller gets.
fn warn_on_dropped_params(body: &Value) {
    // ~keep Unlike vertex.rs/bedrock.rs, this function mutates `body` in place rather than
    // ~keep rebuilding it wholesale, so any field not explicitly named below is forwarded
    // ~keep to Anthropic verbatim. `metadata`, `store`, `prediction`, `audio`,
    // ~keep `web_search_options`, `logprobs`, `top_logprobs`, `modalities` and `seed` have
    // ~keep no Anthropic equivalent and must be stripped here or they leak onto the wire —
    // ~keep and Anthropic's Messages API validates the body strictly, rejecting *any*
    // ~keep unrecognized top-level key with a 400 "Extra inputs are not permitted" error,
    // ~keep so an unstripped field does not merely go unused, it fails every request that
    // ~keep sets it, even a value that would otherwise be a no-op (e.g. `modalities:
    // ~keep ["text"]`). For `metadata` specifically, Anthropic has its own `metadata:
    // ~keep {user_id}` field, so forwarding our arbitrary tag map would collide with a real
    // ~keep field, not just add an unrecognized one.
    let logprobs_requested = body.get("logprobs").and_then(Value::as_bool).unwrap_or(false);
    let top_logprobs_requested = body.get("top_logprobs").is_some();
    if logprobs_requested || top_logprobs_requested {
        tracing::warn!(
            "chat request set logprobs/top_logprobs, which Anthropic's Messages API does not \
             support; the fields were dropped and the response will not include log \
             probabilities"
        );
    }
    if body.get("metadata").is_some() {
        tracing::warn!(
            "chat request set `metadata`, which was dropped: Anthropic's own `metadata` \
             field only accepts `user_id` and is not compatible with arbitrary key/value tags"
        );
    }
    if body.get("audio").is_some() {
        tracing::warn!(
            "chat request set `audio`, which was dropped: Anthropic's Messages API has no \
             audio output support"
        );
    }
    if body.get("web_search_options").is_some() {
        tracing::warn!(
            "chat request set `web_search_options`, which was dropped: Anthropic has no \
             equivalent top-level field; use a `web_search_20250305` tool in `tools` instead"
        );
    }
    // ~keep `modalities: ["text"]` is a no-op for Anthropic (text is the only output it can
    // ~keep produce), so that case is dropped silently like `store`/`prediction`. A caller
    // ~keep asking for a modality Claude cannot produce (`audio`, `image`) gets text instead
    // ~keep with no indication otherwise, so that case warns like `audio` above.
    let modalities_want_non_text = body
        .get("modalities")
        .and_then(Value::as_array)
        .is_some_and(|modalities| modalities.iter().any(|m| m.as_str() != Some("text")));
    if modalities_want_non_text {
        tracing::warn!(
            "chat request set `modalities` to include a non-text modality, which Anthropic's \
             Messages API cannot produce; the field was dropped and the response will be \
             text only"
        );
    }
    if body.get("seed").is_some() {
        tracing::warn!(
            "chat request set `seed`, which Anthropic's Messages API has no equivalent for; \
             the field was dropped and output will not be reproducible via a fixed seed"
        );
    }
}

/// Anthropic's maximum `metadata.user_id` length, in characters.
const MAX_METADATA_USER_ID_CHARS: usize = 512;

/// Map `user` and `service_tier` onto their Messages API equivalents. `metadata` is always
/// removed; a valid `user` rebuilds the field as the opaque `metadata.user_id`.
fn apply_user_and_service_tier(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.remove("metadata");
    if let Some(user) = obj.remove("user") {
        match user.as_str() {
            Some(user) if user.chars().count() <= MAX_METADATA_USER_ID_CHARS => {
                obj.insert("metadata".to_owned(), json!({"user_id": user}));
            }
            Some(_) => {
                tracing::warn!("`user` exceeds Anthropic's 512-character `metadata.user_id` limit; field dropped")
            }
            None => tracing::warn!("`user` is not a string; field dropped"),
        }
    }
    if let Some(tier) = obj.remove("service_tier") {
        if matches!(tier.as_str(), Some("auto" | "standard_only")) {
            obj.insert("service_tier".to_owned(), tier);
        } else {
            tracing::warn!("`service_tier` must be `auto` or `standard_only` for Anthropic; field dropped");
        }
    }
}

/// Remove fields Anthropic does not accept.
fn strip_unsupported_params(body: &mut Value) {
    // ~keep Keep `stream` in the body; Anthropic requires it for streaming responses.
    if let Some(obj) = body.as_object_mut() {
        for key in &[
            "n",
            "presence_penalty",
            "frequency_penalty",
            "logit_bias",
            "stream_options",
            "reasoning_effort",
            "logprobs",
            "top_logprobs",
            "store",
            "prediction",
            "audio",
            "web_search_options",
            "modalities",
            "seed",
        ] {
            obj.remove(*key);
        }
    }
}

/// Convert an OpenAI `image_url` URL to an Anthropic image source block.
///
/// Handles two cases:
/// - Data URIs (`data:<media_type>;base64,<data>`) → base64 source.
/// - Plain URLs → url source.
fn convert_image_url_to_anthropic_source(url: &str) -> Value {
    if url.starts_with("data:")
        && let Some((header, data)) = url.split_once(',')
    {
        let media_type = header.trim_start_matches("data:").trim_end_matches(";base64");
        return json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data
            }
        });
    }
    json!({
        "type": "image",
        "source": {"type": "url", "url": url}
    })
}

/// Merge consecutive messages with the same role by concatenating their content blocks.
/// Anthropic requires strictly alternating user/assistant roles.
fn merge_consecutive_same_role(messages: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");

        if let Some(last) = merged.last_mut()
            && last.get("role").and_then(|r| r.as_str()).unwrap_or("") == role
        {
            let incoming_content = content_as_blocks(msg.get("content"));

            if let Some(Value::Array(existing)) = last.get_mut("content") {
                existing.extend(incoming_content);
            } else {
                let mut combined = content_as_blocks(last.get("content"));
                combined.extend(incoming_content);
                last["content"] = json!(combined);
            }
            continue;
        }

        merged.push(msg);
    }

    merged
}

/// A message `content` value as a list of content blocks: arrays as-is, a
/// string or any other value as a single text block, absent as empty.
fn content_as_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::Array(arr)) => arr.clone(),
        Some(Value::String(s)) if is_blank(s) => vec![],
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(other) => vec![json!({"type": "text", "text": other.to_string()})],
        None => vec![],
    }
}

/// Anthropic rejects a text block that is empty or only whitespace.
pub(super) fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// False for a converted `user` or `assistant` turn with no content blocks.
/// Anthropic rejects an empty text block, so such a turn is dropped and its
/// neighbours merge.
fn has_content(msg: &Value) -> bool {
    !matches!(
        (msg.get("role").and_then(Value::as_str), msg.get("content")),
        (Some("user" | "assistant"), Some(Value::Array(blocks))) if blocks.is_empty()
    )
}

/// Convert an OpenAI-format message JSON value to Anthropic Messages API format.
fn convert_message_to_anthropic(msg: Value) -> Result<Value> {
    let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");

    Ok(match role {
        "user" => convert_user_message(&msg),
        "assistant" => convert_assistant_message(&msg)?,
        "tool" => convert_tool_message(&msg)?,
        "function" => convert_function_message(&msg)?,
        _ => msg,
    })
}

/// A `user` message: content parts become blocks, and a message-level
/// `cache_control` lands on the last block.
fn convert_user_message(msg: &Value) -> Value {
    let content = convert_user_content_to_anthropic(msg.get("content"));
    let mut user_msg = json!({"role": "user", "content": content});
    if let Some(cc) = msg.get("cache_control")
        && let Some(blocks) = user_msg.get_mut("content").and_then(|c| c.as_array_mut())
        && let Some(last) = blocks.last_mut()
    {
        last["cache_control"] = cc.clone();
    }
    user_msg
}

/// An `assistant` message: text and client tool calls become `text` / `tool_use` blocks,
/// while `thinking_blocks` and `server_tool_blocks` go back where the reply had them. A
/// turn with none of these gets an empty `content`; [`has_content`] drops it.
fn convert_assistant_message(msg: &Value) -> Result<Value> {
    let replayed = replayed_blocks(msg)?;
    let tool_uses = tool_use_blocks(msg);

    let positioned = match msg.get("content") {
        Some(Value::String(text)) => positioned_blocks(text, msg.get("cache_control"), &tool_uses, &replayed),
        None | Some(Value::Null) => positioned_blocks("", None, &tool_uses, &replayed),
        Some(_) => None,
    };
    let mut blocks = positioned.unwrap_or_else(|| {
        let mut blocks = text_blocks(msg);
        blocks.extend(tool_uses);
        insert_by_index(&mut blocks, replayed);
        blocks
    });
    attach_citations(&mut blocks, msg.get("citations"));

    Ok(json!({"role": "assistant", "content": blocks}))
}

/// Put each citation back on the text block it cited. Anthropic requires a web search
/// citation's `encrypted_index` back in later turns.
///
/// A typed citation carries the offset of its text block, so it goes back on the block that
/// contains that offset. A citation without one (a raw body, or a hand-built message) falls
/// back to the block whose text contains its `cited_text`, and then to the last text block:
/// a citation is never dropped.
fn attach_citations(blocks: &mut [Value], citations: Option<&Value>) {
    let Some(citations) = citations.and_then(Value::as_array) else {
        return;
    };
    let ranges = text_block_ranges(blocks);
    let Some(last) = ranges.last().map(|(index, _, _)| *index) else {
        return;
    };
    for entry in citations {
        let Some((citation, text_offset)) = citation_entry(entry) else {
            continue;
        };
        let target = text_offset
            .and_then(|offset| ranges.iter().find(|(_, start, end)| (*start..=*end).contains(&offset)))
            .map(|(index, _, _)| *index)
            .or_else(|| cited_text_block(blocks, &ranges, &citation))
            .unwrap_or(last);
        if let Some(existing) = blocks[target].get_mut("citations").and_then(Value::as_array_mut) {
            existing.push(citation);
        } else {
            blocks[target]["citations"] = json!([citation]);
        }
    }
}

/// The `(block index, start, end)` text range of each text block, in byte offsets of the
/// turn's joined `content`.
fn text_block_ranges(blocks: &[Value]) -> Vec<(usize, u32, u32)> {
    let mut ranges = Vec::new();
    let mut offset = 0u32;
    for (index, block) in blocks.iter().enumerate() {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let length = block
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, |text| u32::try_from(text.len()).unwrap_or(u32::MAX));
        ranges.push((index, offset, offset.saturating_add(length)));
        offset = offset.saturating_add(length);
    }
    ranges
}

/// The citation and its text block offset. A typed message carries a `CitationEntry` object; a
/// raw body carries the citation itself, and an older payload carries compact JSON text.
fn citation_entry(entry: &Value) -> Option<(Value, Option<u32>)> {
    if let Some(citation) = entry.get("citation") {
        let citation = match citation {
            Value::String(text) => serde_json::from_str(text).ok()?,
            value => value.clone(),
        };
        let text_offset = entry
            .get("text_offset")
            .and_then(Value::as_u64)
            .and_then(|offset| u32::try_from(offset).ok());
        return Some((citation, text_offset));
    }
    match entry {
        Value::String(text) => serde_json::from_str(text).ok().map(|citation| (citation, None)),
        Value::Object(_) => Some((entry.clone(), None)),
        _ => None,
    }
}

/// The text block whose text contains the citation's `cited_text`, when it names one.
fn cited_text_block(blocks: &[Value], ranges: &[(usize, u32, u32)], citation: &Value) -> Option<usize> {
    let cited_text = citation.get("cited_text").and_then(Value::as_str)?;
    if cited_text.is_empty() {
        return None;
    }
    ranges.iter().find_map(|(index, _, _)| {
        blocks[*index]
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains(cited_text))
            .then_some(*index)
    })
}

/// The `text` blocks of an assistant message's content.
fn text_blocks(msg: &Value) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    match msg.get("content") {
        Some(Value::String(text)) if !is_blank(text) => {
            let mut block = json!({"type": "text", "text": text});
            if let Some(cc) = msg.get("cache_control") {
                block["cache_control"] = cc.clone();
            }
            blocks.push(block);
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                if part.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                if is_blank(text) {
                    continue;
                }
                let mut block = json!({"type": "text", "text": text});
                if let Some(cc) = part.get("cache_control") {
                    block["cache_control"] = cc.clone();
                }
                blocks.push(block);
            }
        }
        _ => {}
    }
    blocks
}

/// The `tool_use` blocks of an assistant message's `tool_calls`.
fn tool_use_blocks(msg: &Value) -> Vec<Value> {
    let Some(tool_calls) = msg.get("tool_calls").and_then(|tc| tc.as_array()) else {
        return Vec::new();
    };
    tool_calls
        .iter()
        .map(|tc| {
            let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let name = tc.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments_str = tc
                .pointer("/function/arguments")
                .and_then(|v| v.as_str())
                .unwrap_or("{}");
            let input: Value = serde_json::from_str(arguments_str).unwrap_or_else(|error| {
                tracing::warn!(
                    %error,
                    "Anthropic tool_calls[].function.arguments was not valid JSON; using an \
                     empty object"
                );
                json!({})
            });
            json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input
            })
        })
        .collect()
}

/// Convert OpenAI user content (string or content-part array) to Anthropic content blocks.
pub(super) fn convert_user_content_to_anthropic(content: Option<&Value>) -> Vec<Value> {
    match content {
        None => vec![],
        Some(Value::String(s)) if is_blank(s) => vec![],
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(parts)) => {
            let blocks: Vec<Value> = parts
                .iter()
                .filter_map(|part| {
                    let part_type = part.get("type").and_then(|t| t.as_str())?;
                    match part_type {
                        "text" => {
                            let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            if is_blank(text) {
                                return None;
                            }
                            let mut block = json!({"type": "text", "text": text});
                            if let Some(cc) = part.get("cache_control") {
                                block["cache_control"] = cc.clone();
                            }
                            Some(block)
                        }
                        "image_url" => {
                            let url = part.pointer("/image_url/url").and_then(|u| u.as_str())?;
                            let mut block = convert_image_url_to_anthropic_source(url);
                            if let Some(cc) = part.get("cache_control") {
                                block["cache_control"] = cc.clone();
                            }
                            Some(block)
                        }
                        "document" => {
                            let data = part.pointer("/document/data").and_then(|d| d.as_str())?;
                            let media_type = part
                                .pointer("/document/media_type")
                                .and_then(|m| m.as_str())
                                .unwrap_or("application/pdf");
                            let mut block = json!({
                                "type": "document",
                                "source": {
                                    "type": "base64",
                                    "media_type": media_type,
                                    "data": data
                                }
                            });
                            if let Some(cc) = part.get("cache_control") {
                                block["cache_control"] = cc.clone();
                            }
                            Some(block)
                        }
                        _ => {
                            tracing::warn!(
                                part_type = part_type,
                                "unrecognized user content part type; falling back to text"
                            );
                            let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            if is_blank(text) {
                                None
                            } else {
                                Some(json!({"type": "text", "text": text}))
                            }
                        }
                    }
                })
                .collect();
            blocks
        }
        Some(other) => vec![json!({"type": "text", "text": other.to_string()})],
    }
}

/// Map an OpenAI `tool_choice` value to Anthropic format.
///
/// `"none"` maps to `{"type": "none"}`, which Anthropic accepts with `tools` present.
fn convert_tool_choice(tool_choice: &Value) -> Value {
    match tool_choice {
        Value::String(s) => match s.as_str() {
            "none" => json!({"type": "none"}),
            "required" => json!({"type": "any"}),
            _ => json!({"type": "auto"}),
        },
        Value::Object(_) => {
            let name = tool_choice.pointer("/function/name").and_then(|v| v.as_str());
            if let Some(name) = name {
                json!({"type": "tool", "name": name})
            } else {
                json!({"type": "auto"})
            }
        }
        _ => json!({"type": "auto"}),
    }
}

/// Convert an OpenAI tool definition to Anthropic format.
///
/// OpenAI: `{"type": "function", "function": {"name": "X", "description": "Y", "parameters": Z}}`
/// Anthropic: `{"name": "X", "description": "Y", "input_schema": Z}`
///
/// Also normalises `input_schema.type` to `"object"` if absent or mistyped.
fn convert_tool_to_anthropic(tool: &Value) -> Value {
    let function = tool.get("function");
    let name = function.and_then(|f| f.get("name")).cloned().unwrap_or(json!(""));
    let description = function.and_then(|f| f.get("description")).cloned();
    let mut parameters = function
        .and_then(|f| f.get("parameters"))
        .cloned()
        .unwrap_or(json!({"type": "object", "properties": {}}));

    if parameters.get("type").and_then(|t| t.as_str()) != Some("object") {
        parameters["type"] = json!("object");
    }

    let mut tool_def = json!({
        "name": name,
        "input_schema": parameters
    });

    if let Some(desc) = description {
        tool_def["description"] = desc;
    }

    if let Some(cc) = tool.get("cache_control") {
        tool_def["cache_control"] = cc.clone();
    } else if let Some(cc) = function.and_then(|f| f.get("cache_control")) {
        tool_def["cache_control"] = cc.clone();
    }

    tool_def
}
