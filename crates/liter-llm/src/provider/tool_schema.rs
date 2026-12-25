//! Per-provider dialects for tool parameter schemas.
//!
//! [`FunctionDefinition::parameters`](crate::types::FunctionDefinition::parameters) is a JSON
//! Schema document. Providers accept different subsets of it, and a keyword outside the subset is
//! a 400 that names neither the tool nor the keyword. The client adapts
//! `tools[].function.parameters` once, before the request transform, with
//! [`adapt_request_tools`]. The caller's [`ChatCompletionTool`](crate::types::ChatCompletionTool)
//! is never touched: the adaptation runs on the serialized body.
//!
//! Per-provider dialect:
//!
//! | Provider | Wire field | What the adapter does |
//! | --- | --- | --- |
//! | OpenAI, Azure, OpenAI-compatible, custom, Vertex AI MaaS (except `google/`) | `tools[].function.parameters` | With `strict: true`: `const` becomes a one-value `enum`, `oneOf` becomes `anyOf`, every object is closed with `additionalProperties: false`, every property is listed in `required`, and a property the caller left optional becomes nullable. A keyword strict mode has no equivalent for is rejected, and the advisory `format` is dropped. With `strict` absent or `false`: unchanged. |
//! | Anthropic | `input_schema` | Unchanged: the Messages API takes JSON Schema. |
//! | Bedrock | `toolSpec.inputSchema.json` | Unchanged: Converse takes a JSON Schema document. |
//! | Gemini, Vertex AI Gemini, Google AI | `parameters` | The OpenAPI 3.0 subset: local `$ref`s are inlined and `$defs`/`definitions` dropped, `const` becomes a one-value `enum`, `oneOf` becomes `anyOf`, a nullable type array becomes `type` plus `nullable: true`, a boolean `additionalProperties` is dropped, and a keyword the schema cannot express is rejected. |
//! | Cohere, Mistral, Ollama | `tools[].function.parameters` | Unchanged: JSON Schema. |
//!
//! Every provider also constrains tool names. A name outside the provider's rule is a
//! `BadRequest` naming the tool and the rule, instead of a provider-side 400:
//!
//! | Providers | Rule |
//! | --- | --- |
//! | OpenAI, Azure, OpenAI-compatible, custom, Anthropic, Bedrock, Cohere, Mistral, Ollama | `[A-Za-z0-9_-]{1,64}` |
//! | Gemini, Vertex AI Gemini, Google AI | starts with a letter or `_`, then at most 63 of `[A-Za-z0-9_.:-]` |
//!
//! [`validate_tools`] runs the same checks on a typed tool list, before the first request.
//!
//! Set [`ClientConfig::adapt_tool_schemas`](crate::client::ClientConfig) to `false`, or call
//! [`ClientConfigBuilder::adapt_tool_schemas`](crate::client::ClientConfigBuilder::adapt_tool_schemas)
//! with `false`, to send every schema as written. A `ProviderAdapter` is never adapted: its
//! transform owns the schema it sends.

use serde_json::{Map, Value, json};

use crate::error::{LiterLlmError, Result};
use crate::provider::vertex::is_maas_model;
use crate::types::ChatCompletionTool;

/// The JSON Schema subset a provider's tool parameters accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// OpenAI `function.parameters`, with strict-mode rules applied when `strict: true`.
    OpenAi,
    /// Gemini `parameters`: the OpenAPI 3.0 schema subset.
    Gemini,
    /// Full JSON Schema, as Anthropic, Bedrock, Cohere, Mistral and Ollama take it.
    JsonSchema,
}

/// The characters and length a provider allows in a tool name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameRule {
    /// `[A-Za-z0-9_-]{1,64}`.
    AlphanumericDashUnderscore,
    /// A letter or `_`, then at most 63 of `[A-Za-z0-9_.:-]`.
    Gemini,
}

impl NameRule {
    fn check(self, name: &str) -> bool {
        match self {
            Self::AlphanumericDashUnderscore => {
                (1..=64).contains(&name.len())
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            }
            Self::Gemini => {
                let mut chars = name.chars();
                let Some(first) = chars.next() else {
                    return false;
                };
                (first.is_ascii_alphabetic() || first == '_')
                    && name.len() <= 64
                    && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            }
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::AlphanumericDashUnderscore => "must be 1-64 characters of letters, digits, `_` or `-`",
            Self::Gemini => {
                "must start with a letter or `_`, then at most 63 characters of letters, digits, `_`, `-`, `.` or `:`"
            }
        }
    }
}

/// How one provider's tool parameters and tool names are adapted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    /// Name used in errors, such as `"Gemini"`.
    provider: &'static str,
    dialect: Dialect,
    names: NameRule,
}

impl Policy {
    const OPENAI: Self = Self {
        provider: "OpenAI",
        dialect: Dialect::OpenAi,
        names: NameRule::AlphanumericDashUnderscore,
    };
    const ANTHROPIC: Self = Self {
        provider: "Anthropic",
        dialect: Dialect::JsonSchema,
        names: NameRule::AlphanumericDashUnderscore,
    };
    const BEDROCK: Self = Self {
        provider: "Bedrock",
        dialect: Dialect::JsonSchema,
        names: NameRule::AlphanumericDashUnderscore,
    };
    const GEMINI: Self = Self {
        provider: "Gemini",
        dialect: Dialect::Gemini,
        names: NameRule::Gemini,
    };
    const COHERE: Self = Self {
        provider: "Cohere",
        dialect: Dialect::JsonSchema,
        names: NameRule::AlphanumericDashUnderscore,
    };
    const MISTRAL: Self = Self {
        provider: "Mistral",
        dialect: Dialect::JsonSchema,
        names: NameRule::AlphanumericDashUnderscore,
    };
    const OLLAMA: Self = Self {
        provider: "Ollama",
        dialect: Dialect::JsonSchema,
        names: NameRule::AlphanumericDashUnderscore,
    };

    fn check_name(self, tool: &str) -> Result<()> {
        if self.names.check(tool) {
            return Ok(());
        }
        Err(LiterLlmError::BadRequest {
            message: format!(
                "tool name `{tool}` is not valid for {}: it {}",
                self.provider,
                self.names.description()
            ),
            status: 400,
            upstream: None,
        })
    }

    fn adapt_schema(self, tool: &str, schema: &mut Value, strict: bool) -> Result<()> {
        match (self.dialect, strict) {
            (Dialect::JsonSchema, _) | (Dialect::OpenAi, false) => Ok(()),
            (Dialect::OpenAi, true) => adapt_openai_strict(tool, schema),
            (Dialect::Gemini, _) => adapt_gemini(tool, schema),
        }
    }
}

/// The policy of a provider named `provider`, for a request whose model is `model`.
///
/// A name this function does not know is treated as OpenAI-compatible, the crate's default wire
/// shape. `vertex_ai` sends a Claude model to the same adapter as Anthropic and a Gemini model to
/// the Gemini adapter.
pub(crate) fn policy_for(provider: &str, model: &str) -> Policy {
    match provider.to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => Policy::ANTHROPIC,
        "bedrock" | "aws_bedrock" | "bedrock_runtime" => Policy::BEDROCK,
        "gemini" | "google" | "google_ai" | "googleai" | "google-ai" => Policy::GEMINI,
        "vertex" | "vertex_ai" | "vertexai" | "vertex-ai" => {
            if model.starts_with("claude-") {
                Policy::ANTHROPIC
            } else if is_maas_model(model) && !model.starts_with("google/") {
                Policy::OPENAI
            } else {
                Policy::GEMINI
            }
        }
        "cohere" => Policy::COHERE,
        "mistral" => Policy::MISTRAL,
        "ollama" => Policy::OLLAMA,
        _ => Policy::OPENAI,
    }
}

/// Adapt the tool parameter schemas in an OpenAI-shaped request body.
///
/// `body` is the serialized request, so the caller's typed tool list is not touched. A body
/// without a `tools` array, and a tool without a `function` object (a hosted tool), pass through.
pub(crate) fn adapt_request_tools(body: &mut Value, policy: Policy) -> Result<()> {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for tool in tools {
        let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) else {
            continue;
        };
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        policy.check_name(&name)?;
        let strict = function.get("strict").and_then(Value::as_bool).unwrap_or(false);
        let Some(parameters) = function.get_mut("parameters") else {
            continue;
        };
        policy.adapt_schema(&name, parameters, strict)?;
    }
    Ok(())
}

/// Check that `tools` are representable for `provider` without sending a request.
///
/// Runs the tool-name rule and the schema adapter of the provider's dialect, so a schema the
/// request transform would reject fails here with the same `BadRequest`. `provider` is a provider
/// or routing name, such as `"openai"`, `"anthropic"`, `"bedrock"`, `"gemini"`, `"vertex_ai"`,
/// `"cohere"`, `"mistral"` or `"ollama"`. A name this crate does not know is checked as
/// OpenAI-compatible. Vertex AI is checked as Gemini, because the model is not known here; a
/// Claude model on Vertex AI takes the Anthropic schema unchanged anyway.
///
/// # Errors
///
/// A `BadRequest` naming the tool and the rule or keyword it breaks.
///
/// # Example
///
/// ```
/// use liter_llm::provider::validate_tools;
/// use liter_llm::types::{ChatCompletionTool, FunctionDefinition, ToolType};
///
/// let tool = ChatCompletionTool {
///     tool_type: ToolType::Function,
///     function: FunctionDefinition {
///         name: "get_weather".into(),
///         description: None,
///         parameters: Some(serde_json::json!({
///             "type": "object",
///             "properties": {"city": {"type": "string"}},
///         })),
///         strict: Some(true),
///     },
///     cache_control: None,
/// };
/// validate_tools("openai", &[tool]).expect("the tool is representable");
/// ```
pub fn validate_tools(provider: &str, tools: &[ChatCompletionTool]) -> Result<()> {
    let policy = policy_for(provider, "");
    for tool in tools {
        policy.check_name(&tool.function.name)?;
        if let Some(parameters) = &tool.function.parameters {
            let mut schema = parameters.clone();
            policy.adapt_schema(&tool.function.name, &mut schema, tool.function.strict == Some(true))?;
        }
    }
    Ok(())
}

/// A `BadRequest` for a schema keyword the provider's dialect cannot express.
fn unsupported(provider: &str, tool: &str, keyword: &str) -> LiterLlmError {
    LiterLlmError::BadRequest {
        message: format!(
            "tool `{tool}`: {provider} cannot represent the `{keyword}` keyword in a tool parameter \
             schema; remove it or send the schema unchanged"
        ),
        status: 400,
        upstream: None,
    }
}

/// A `BadRequest` for a schema written as a boolean or an array rather than an object.
fn non_object_schema(provider: &str, tool: &str) -> LiterLlmError {
    LiterLlmError::BadRequest {
        message: format!(
            "tool `{tool}`: {provider} needs an object tool parameter schema; a boolean or array \
             schema cannot be represented, so write it as an object or send the schema unchanged"
        ),
        status: 400,
        upstream: None,
    }
}

fn recursive_ref(provider: &str, tool: &str, reference: &str) -> LiterLlmError {
    LiterLlmError::BadRequest {
        message: format!(
            "tool `{tool}`: {provider} `parameters` cannot represent the recursive `$ref` \
             `{reference}`; inline the recursion or send the schema unchanged"
        ),
        status: 400,
        upstream: None,
    }
}

/// Keywords OpenAI strict mode does not accept.
const OPENAI_STRICT_UNSUPPORTED: &[&str] = &[
    "allOf",
    "contains",
    "dependentRequired",
    "dependentSchemas",
    "else",
    "if",
    "maxContains",
    "minContains",
    "not",
    "patternProperties",
    "prefixItems",
    "propertyNames",
    "then",
    "unevaluatedItems",
    "unevaluatedProperties",
];

/// Annotation keywords that carry nothing strict mode reads, dropped before the schema is sent.
const ANNOTATIONS: &[&str] = &["$comment", "$id", "$schema", "examples"];

/// Apply OpenAI strict-mode rules to `schema`.
///
/// Strict mode requires objects to be closed and every property to be listed in `required`;
/// a property the caller left optional becomes nullable, which is how strict mode spells optional.
fn adapt_openai_strict(tool: &str, schema: &mut Value) -> Result<()> {
    let Value::Object(node) = schema else {
        return Err(non_object_schema("OpenAI", tool));
    };
    for annotation in ANNOTATIONS {
        node.remove(*annotation);
    }
    // ~keep `format` is advisory and strict mode does not validate it; dropping it keeps the
    // ~keep schema inside the supported subset without changing what strict mode accepts.
    node.remove("format");
    if let Some(keyword) = OPENAI_STRICT_UNSUPPORTED
        .iter()
        .find(|keyword| node.contains_key(**keyword))
    {
        return Err(unsupported("OpenAI", tool, keyword));
    }
    if let Some(value) = node.remove("const") {
        node.insert("enum".to_owned(), json!([value]));
    }
    if let Some(one_of) = node.remove("oneOf") {
        let any_of = node.entry("anyOf".to_owned()).or_insert_with(|| json!([]));
        let Some(any_of) = any_of.as_array_mut() else {
            return Err(unsupported("OpenAI", tool, "anyOf"));
        };
        match one_of {
            Value::Array(branches) => any_of.extend(branches),
            branch => any_of.push(branch),
        }
    }
    for key in ["properties", "$defs", "definitions"] {
        if let Some(children) = node.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                adapt_openai_strict(tool, child)?;
            }
        }
    }
    if let Some(items) = node.get_mut("items") {
        adapt_openai_strict(tool, items)?;
    }
    if let Some(branches) = node.get_mut("anyOf").and_then(Value::as_array_mut) {
        for branch in branches {
            adapt_openai_strict(tool, branch)?;
        }
    }

    match node.get("additionalProperties") {
        Some(Value::Object(_)) => return Err(unsupported("OpenAI", tool, "additionalProperties")),
        Some(_) => {
            node.insert("additionalProperties".to_owned(), Value::Bool(false));
        }
        None => {}
    }
    if !is_object_schema(node) {
        return Ok(());
    }
    node.insert("additionalProperties".to_owned(), Value::Bool(false));
    let original: Vec<String> = node
        .get("required")
        .and_then(Value::as_array)
        .map(|required| required.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let required = {
        let Some(properties) = node.get_mut("properties").and_then(Value::as_object_mut) else {
            return Ok(());
        };
        for (name, property) in properties.iter_mut() {
            if !original.iter().any(|required| required == name) {
                make_nullable(property);
            }
        }
        properties.keys().cloned().map(Value::String).collect()
    };
    node.insert("required".to_owned(), Value::Array(required));
    Ok(())
}

fn is_object_schema(node: &Map<String, Value>) -> bool {
    match node.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
        _ => node.contains_key("properties"),
    }
}

/// Make `schema` accept `null` alongside what it already accepts.
fn make_nullable(schema: &mut Value) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    match node.get_mut("type") {
        Some(Value::String(kind)) => {
            let kind = kind.clone();
            node.insert("type".to_owned(), json!([kind, "null"]));
            return;
        }
        Some(Value::Array(kinds)) => {
            if !kinds.iter().any(|kind| kind == "null") {
                kinds.push(json!("null"));
            }
            return;
        }
        _ => {}
    }
    if let Some(branches) = node.get_mut("anyOf").and_then(Value::as_array_mut) {
        if !branches.iter().any(is_null_schema) {
            branches.push(json!({"type": "null"}));
        }
        return;
    }
    let original = schema.take();
    *schema = json!({"anyOf": [original, {"type": "null"}]});
}

fn is_null_schema(schema: &Value) -> bool {
    schema.get("type").and_then(Value::as_str) == Some("null")
}

/// Keywords the Gemini `parameters` (OpenAPI 3.0 subset) schema accepts.
const GEMINI_KEYWORDS: &[&str] = &[
    "anyOf",
    "default",
    "description",
    "enum",
    "example",
    "format",
    "items",
    "maxItems",
    "maxLength",
    "maxProperties",
    "maximum",
    "minItems",
    "minLength",
    "minProperties",
    "minimum",
    "nullable",
    "pattern",
    "properties",
    "propertyOrdering",
    "required",
    "title",
    "type",
];

/// Rewrite `schema` into the Gemini `parameters` dialect.
fn adapt_gemini(tool: &str, schema: &mut Value) -> Result<()> {
    let mut resolved = resolve_refs(tool, schema, schema, &mut Vec::new())?;
    to_gemini(tool, &mut resolved)?;
    *schema = resolved;
    Ok(())
}

/// Inline every local `$ref` in `node`, resolving against `root`.
///
/// `stack` holds the references on the current expansion path, so a reference that comes back
/// before its expansion finishes is a cycle the Gemini dialect cannot express.
fn resolve_refs(tool: &str, node: &Value, root: &Value, stack: &mut Vec<String>) -> Result<Value> {
    let Value::Object(map) = node else {
        return match node {
            Value::Array(items) => {
                let items = items
                    .iter()
                    .map(|item| resolve_refs(tool, item, root, stack))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Value::Array(items))
            }
            other => Ok(other.clone()),
        };
    };
    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
        let pointer = reference
            .strip_prefix('#')
            .filter(|pointer| pointer.starts_with('/'))
            .ok_or_else(|| unsupported("Gemini", tool, "$ref"))?;
        if stack.iter().any(|seen| seen == reference) {
            return Err(recursive_ref("Gemini", tool, reference));
        }
        let target = root
            .pointer(pointer)
            .ok_or_else(|| unsupported("Gemini", tool, "$ref"))?;
        stack.push(reference.to_owned());
        let mut resolved = resolve_refs(tool, target, root, stack)?;
        stack.pop();
        if let Value::Object(resolved) = &mut resolved {
            for (key, value) in map {
                if key != "$ref" {
                    resolved.insert(key.clone(), value.clone());
                }
            }
        }
        return Ok(resolved);
    }
    let mut resolved = Map::new();
    for (key, value) in map {
        match key.as_str() {
            "$defs" | "definitions" => {}
            // A `properties` map holds property names, which are not schema keywords; only its
            // values are schemas, so a property named `$defs` must survive.
            "properties" => {
                let Value::Object(properties) = value else {
                    resolved.insert(key.clone(), value.clone());
                    continue;
                };
                let mut resolved_properties = Map::new();
                for (name, property) in properties {
                    resolved_properties.insert(name.clone(), resolve_refs(tool, property, root, stack)?);
                }
                resolved.insert(key.clone(), Value::Object(resolved_properties));
            }
            _ => {
                resolved.insert(key.clone(), resolve_refs(tool, value, root, stack)?);
            }
        }
    }
    Ok(Value::Object(resolved))
}

/// Translate an inlined JSON Schema document into the Gemini `parameters` subset.
fn to_gemini(tool: &str, node: &mut Value) -> Result<()> {
    let Value::Object(node) = node else {
        return Err(non_object_schema("Gemini", tool));
    };
    for annotation in ANNOTATIONS {
        node.remove(*annotation);
    }
    if let Some(value) = node.remove("const") {
        if !value.is_string() {
            return Err(unsupported("Gemini", tool, "const"));
        }
        node.insert("enum".to_owned(), json!([value]));
    }
    if let Some(one_of) = node.remove("oneOf") {
        let any_of = node.entry("anyOf".to_owned()).or_insert_with(|| json!([]));
        let Some(any_of) = any_of.as_array_mut() else {
            return Err(unsupported("Gemini", tool, "anyOf"));
        };
        match one_of {
            Value::Array(branches) => any_of.extend(branches),
            branch => any_of.push(branch),
        }
    }
    if let Some(additional) = node.remove("additionalProperties")
        && additional.as_object().is_some_and(|map| !map.is_empty())
    {
        return Err(unsupported("Gemini", tool, "additionalProperties"));
    }
    if let Some(Value::Array(kinds)) = node.get("type").cloned() {
        let mut kinds: Vec<Value> = kinds;
        let nullable = kinds.iter().any(|kind| kind.as_str() == Some("null"));
        kinds.retain(|kind| kind.as_str() != Some("null"));
        match kinds.as_slice() {
            [single] => {
                node.insert("type".to_owned(), single.clone());
                if nullable {
                    node.insert("nullable".to_owned(), Value::Bool(true));
                }
            }
            _ => return Err(unsupported("Gemini", tool, "type")),
        }
    }
    if let Some(Value::Array(values)) = node.get("enum")
        && values.iter().any(|value| !value.is_string())
    {
        return Err(unsupported("Gemini", tool, "enum"));
    }
    if let Some(keyword) = node.keys().find(|key| !GEMINI_KEYWORDS.contains(&key.as_str())) {
        return Err(unsupported("Gemini", tool, keyword));
    }
    if let Some(properties) = node.get_mut("properties").and_then(Value::as_object_mut) {
        for property in properties.values_mut() {
            to_gemini(tool, property)?;
        }
    }
    if let Some(items) = node.get_mut("items") {
        to_gemini(tool, items)?;
    }
    if let Some(branches) = node.get_mut("anyOf").and_then(Value::as_array_mut) {
        for branch in branches {
            to_gemini(tool, branch)?;
        }
    }
    Ok(())
}

/// Run the client's adaptation step for `provider`, for the request-shape tests.
#[cfg(test)]
pub(crate) fn adapt_for_provider(
    provider: &dyn crate::provider::Provider,
    body: &mut Value,
    model: &str,
) -> Result<()> {
    if let Some(policy) = provider.tool_schema_policy(model) {
        adapt_request_tools(body, policy)?;
    }
    Ok(())
}

/// The schema of the issue: `$defs`/`$ref`, `const`, `oneOf`, a nullable type array,
/// `format` and a nested object without `additionalProperties`.
///
/// Shared with the per-provider request-shape tests, which run the same schema through each
/// dialect.
#[cfg(test)]
pub(crate) fn representative_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "mode": {"const": "fast"},
            "pet": {"$ref": "#/$defs/Pet"},
            "home": {
                "type": "object",
                "properties": {
                    "city": {"type": ["string", "null"], "format": "city"},
                },
            },
            "either": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
        },
        "$defs": {
            "Pet": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "age": {"type": "integer"},
                },
                "required": ["name"],
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FunctionDefinition, ToolType};

    fn tool(name: &str, parameters: Value, strict: Option<bool>) -> ChatCompletionTool {
        ChatCompletionTool {
            tool_type: ToolType::Function,
            function: FunctionDefinition {
                name: name.to_owned(),
                description: None,
                parameters: Some(parameters),
                strict,
            },
            cache_control: None,
        }
    }

    fn body(tool: ChatCompletionTool) -> Value {
        json!({"tools": [tool], "messages": []})
    }

    fn adapted(policy: Policy, tool: ChatCompletionTool) -> Value {
        let mut body = body(tool);
        adapt_request_tools(&mut body, policy).expect("the schema should be representable");
        body
    }

    #[test]
    fn openai_strict_closes_objects_and_lists_every_property() {
        let body = adapted(Policy::OPENAI, tool("t", representative_schema(), Some(true)));
        let schema = &body["tools"][0]["function"]["parameters"];

        for object in [schema, &schema["properties"]["home"], &schema["$defs"]["Pet"]] {
            assert_eq!(object["additionalProperties"], false, "object must be closed: {object}");
        }
        assert_eq!(schema["required"], json!(["either", "home", "mode", "pet"]));
        assert_eq!(schema["$defs"]["Pet"]["required"], json!(["age", "name"]));
        assert_eq!(schema["properties"]["mode"]["anyOf"][0]["enum"], json!(["fast"]));
        assert_eq!(schema["properties"]["mode"]["anyOf"][1], json!({"type": "null"}));
        assert!(schema["properties"]["either"].get("oneOf").is_none());
        assert_eq!(
            schema["properties"]["either"]["anyOf"].as_array().map(Vec::len),
            Some(3)
        );
        assert_eq!(
            schema["properties"]["home"]["properties"]["city"]["type"],
            json!(["string", "null"])
        );
        assert!(
            schema["properties"]["home"]["properties"]["city"]
                .get("format")
                .is_none(),
            "strict mode does not validate `format`, so it is dropped"
        );
    }

    #[test]
    fn openai_strict_makes_an_optional_property_nullable() {
        let schema = json!({
            "type": "object",
            "properties": {
                "kept": {"type": "string"},
                "dropped": {"type": "integer"},
            },
            "required": ["kept"],
        });
        let body = adapted(Policy::OPENAI, tool("t", schema, Some(true)));
        let properties = &body["tools"][0]["function"]["parameters"]["properties"];

        assert_eq!(properties["kept"]["type"], "string");
        assert_eq!(properties["dropped"]["type"], json!(["integer", "null"]));
    }

    #[test]
    fn openai_strict_makes_an_optional_ref_and_enum_nullable() {
        let schema = json!({
            "type": "object",
            "properties": {
                "pet": {"$ref": "#/$defs/Pet"},
                "mode": {"enum": ["fast", "slow"]},
            },
            "$defs": {"Pet": {"type": "object", "properties": {}}},
        });
        let body = adapted(Policy::OPENAI, tool("t", schema, Some(true)));
        let properties = &body["tools"][0]["function"]["parameters"]["properties"];

        assert_eq!(
            properties["pet"]["anyOf"],
            json!([{"$ref": "#/$defs/Pet"}, {"type": "null"}])
        );
        assert_eq!(
            properties["mode"]["anyOf"],
            json!([{"enum": ["fast", "slow"]}, {"type": "null"}])
        );
    }

    #[test]
    fn openai_without_strict_leaves_the_schema_as_written() {
        let schema = representative_schema();
        let body = adapted(Policy::OPENAI, tool("t", schema.clone(), Some(false)));
        assert_eq!(body["tools"][0]["function"]["parameters"], schema);
    }

    #[test]
    fn openai_strict_rejects_a_keyword_it_cannot_express() {
        let schema = json!({
            "type": "object",
            "properties": {"value": {"not": {"type": "string"}}},
        });
        let mut body = body(tool("lookup", schema, Some(true)));
        let error = adapt_request_tools(&mut body, Policy::OPENAI).expect_err("`not` is unsupported");

        assert_eq!(error.status_code(), 400);
        let message = error.to_string();
        assert!(message.contains("lookup"), "the error names the tool: {message}");
        assert!(message.contains("not"), "the error names the keyword: {message}");
    }

    #[test]
    fn gemini_inlines_refs_and_rewrites_unsupported_keywords() {
        let body = adapted(Policy::GEMINI, tool("get_pet", representative_schema(), None));
        let parameters = &body["tools"][0]["function"]["parameters"];

        assert!(parameters.get("$defs").is_none(), "`$defs` must be inlined away");
        assert!(parameters.get("$schema").is_none(), "`$schema` is dropped");
        assert_eq!(parameters["properties"]["pet"]["type"], "object");
        assert_eq!(parameters["properties"]["pet"]["properties"]["name"]["type"], "string");
        assert_eq!(parameters["properties"]["mode"]["enum"], json!(["fast"]));
        assert!(parameters["properties"]["either"].get("oneOf").is_none());
        assert_eq!(
            parameters["properties"]["either"]["anyOf"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(parameters["properties"]["home"]["properties"]["city"]["type"], "string");
        assert_eq!(parameters["properties"]["home"]["properties"]["city"]["nullable"], true);
    }

    #[test]
    fn gemini_drops_a_boolean_additional_properties() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {"city": {"type": "string"}},
        });
        let body = adapted(Policy::GEMINI, tool("t", schema, None));
        let parameters = &body["tools"][0]["function"]["parameters"];

        assert!(parameters.get("additionalProperties").is_none());
        assert_eq!(parameters["properties"]["city"]["type"], "string");
    }

    #[test]
    fn gemini_rejects_a_recursive_ref() {
        let schema = json!({
            "type": "object",
            "properties": {"node": {"$ref": "#/$defs/Node"}},
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {"next": {"$ref": "#/$defs/Node"}},
                },
            },
        });
        let mut body = body(tool("tree", schema, None));
        let error = adapt_request_tools(&mut body, Policy::GEMINI).expect_err("a cycle is unrepresentable");

        assert_eq!(error.status_code(), 400);
        let message = error.to_string();
        assert!(message.contains("tree"), "the error names the tool: {message}");
        assert!(
            message.contains("$defs/Node"),
            "the error names the reference: {message}"
        );
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["$defs"]["Node"]["properties"]["next"]["$ref"],
            "#/$defs/Node"
        );
    }

    #[test]
    fn gemini_rejects_a_multi_type_array() {
        let schema = json!({"type": "object", "properties": {"id": {"type": ["string", "integer"]}}});
        let mut body = body(tool("lookup", schema, None));
        let error = adapt_request_tools(&mut body, Policy::GEMINI).expect_err("two types are unrepresentable");

        let message = error.to_string();
        assert!(message.contains("lookup"), "the error names the tool: {message}");
        assert!(message.contains("`type`"), "the error names the keyword: {message}");
    }

    #[test]
    fn a_json_schema_provider_leaves_the_schema_as_written() {
        let schema = representative_schema();
        for policy in [Policy::ANTHROPIC, Policy::BEDROCK, Policy::COHERE, Policy::MISTRAL] {
            let body = adapted(policy, tool("t", schema.clone(), Some(true)));
            assert_eq!(body["tools"][0]["function"]["parameters"], schema);
        }
    }

    #[test]
    fn every_provider_checks_the_tool_name() {
        let name = "tools/weather.get";
        for policy in [Policy::OPENAI, Policy::ANTHROPIC, Policy::GEMINI] {
            let mut body = json!({"tools": [{"type": "function", "function": {"name": name}}]});
            let error = adapt_request_tools(&mut body, policy).expect_err("the name is invalid");
            assert!(error.to_string().contains(name), "the error names the tool");
        }
    }

    #[test]
    fn gemini_accepts_a_dotted_name_that_anthropic_rejects() {
        let tool = json!({"type": "function", "function": {"name": "weather.get"}});
        let mut gemini = json!({"tools": [tool.clone()]});
        adapt_request_tools(&mut gemini, Policy::GEMINI).expect("Gemini allows dots in a tool name");

        let mut anthropic = json!({"tools": [tool]});
        assert!(adapt_request_tools(&mut anthropic, Policy::ANTHROPIC).is_err());
    }

    #[test]
    fn validate_tools_reports_the_transform_error() {
        let tools = [tool(
            "t",
            json!({"type": "object", "properties": {"x": {"not": {}}}}),
            Some(true),
        )];
        let error = validate_tools("openai", &tools).expect_err("strict mode cannot express `not`");
        assert!(error.to_string().contains("`not`"));
    }

    #[test]
    fn validate_tools_checks_names_and_accepts_a_valid_tool() {
        let valid = tool("get_weather", json!({"type": "object", "properties": {}}), None);
        validate_tools("openai", &[valid]).expect("a valid tool passes");

        let invalid = tool("get.weather", json!({"type": "object"}), None);
        let error = validate_tools("anthropic", &[invalid]).expect_err("a dot is invalid for Anthropic");
        assert!(error.to_string().contains("Anthropic"));
    }

    #[test]
    fn validate_tools_does_not_touch_the_caller_schema() {
        let schema = representative_schema();
        let tool = tool("t", schema.clone(), Some(true));
        validate_tools("openai", std::slice::from_ref(&tool)).expect("the tool is representable");
        assert_eq!(tool.function.parameters.as_ref(), Some(&schema));
    }

    #[test]
    fn an_unknown_provider_name_is_checked_as_openai_compatible() {
        assert_eq!(policy_for("my-gateway", ""), Policy::OPENAI);
        assert_eq!(policy_for("vertex_ai", "claude-sonnet-4"), Policy::ANTHROPIC);
        assert_eq!(policy_for("vertex_ai", "gemini-2.5-flash"), Policy::GEMINI);
    }
}
