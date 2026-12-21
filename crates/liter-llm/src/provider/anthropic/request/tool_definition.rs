//! OpenAI `tools`, `tool_choice` and `parallel_tool_calls` -> Anthropic translation.

use serde_json::{Value, json};

use super::super::is_hosted_tool_type;

/// Map `tool_choice` to Anthropic semantics. With tools, `"none"` becomes
/// `{"type": "none"}` and the tools stay, because a history that holds `tool_use`
/// blocks needs them. Without tools Anthropic takes no `tool_choice`, so `"none"` drops it.
pub(super) fn apply_tool_choice(body: &mut Value) {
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
pub(super) fn apply_parallel_tool_calls(body: &mut Value) {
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
pub(super) fn convert_tools(body: &mut Value) {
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
