//! Assemble a streamed chat reply into the response a non-streaming call returns.
//!
//! [`ChatStreamAccumulator`] collects the [`ChatCompletionChunk`]s of one reply and builds the
//! [`ChatCompletionResponse`] that the same turn returns without streaming: the joined content,
//! the tool calls with their argument fragments joined and validated, the thinking blocks with
//! their signatures, the usage of the final chunk and the finish reason of each choice.
//!
//! ```
//! use liter_llm::types::{ChatCompletionChunk, ChatStreamAccumulator};
//!
//! let chunks: Vec<ChatCompletionChunk> = serde_json::from_str(r#"[
//!     {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gpt-4",
//!      "choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"},"finish_reason":null}]},
//!     {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gpt-4",
//!      "choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":null}]},
//!     {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gpt-4",
//!      "choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}
//! ]"#).expect("chunks are valid");
//!
//! let mut accumulator = ChatStreamAccumulator::new();
//! for chunk in &chunks {
//!     accumulator.push(chunk);
//! }
//! let response = accumulator.finish().expect("stream completes");
//! assert_eq!(response.choices[0].message.text().as_deref(), Some("Hello"));
//! ```
//!
//! A whole stream is drained with [`ChatStreamAccumulator::collect_response`], which accepts the
//! stream [`LlmClient::chat_stream`](crate::client::LlmClient::chat_stream) returns.
//!
//! Rust only: binding users merge chunks themselves.

use std::collections::BTreeMap;

use futures_core::Stream;

use super::{
    AssistantContent, AssistantMessage, ChatCompletionChunk, ChatCompletionResponse, Choice, FinishReason,
    FunctionCall, StreamChoice, StreamToolCall, ThinkingBlockAccumulator, ToolCall, ToolType, Usage,
};
use crate::error::{LiterLlmError, Result};

/// How [`ChatStreamAccumulator::finish`] handles a tool call whose assembled arguments are not
/// valid JSON.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(alef, alef(skip))]
pub enum InvalidToolArguments {
    /// Return [`LiterLlmError::Streaming`] naming the call, so a caller never runs a tool with
    /// arguments it cannot parse. The default.
    #[default]
    Error,
    /// Keep the assembled string in the call as the stream carried it.
    Preserve,
}

/// Collects the chunks of one streamed reply into the [`ChatCompletionResponse`] a non-streaming
/// call returns.
///
/// The accumulator joins content, reasoning and refusal fragments, merges tool calls by their
/// `index` (the client already numbers Anthropic, Gemini and Bedrock calls as OpenAI does, so
/// [#435] and [#439] streams merge in order), accumulates thinking blocks through
/// [`ThinkingBlockAccumulator`], and collects usage across the stream, including a final
/// usage-only chunk with no choices.
///
/// Tool-call arguments are validated as JSON in [`finish`](Self::finish). Empty arguments stand
/// for a call with no arguments and become `{}`; an invalid string returns
/// [`LiterLlmError::Streaming`] unless [`with_invalid_tool_arguments`](Self::with_invalid_tool_arguments)
/// selects [`InvalidToolArguments::Preserve`].
///
/// A stream that ends without a finish reason was cut: [`finish`](Self::finish) returns
/// [`LiterLlmError::Streaming`], as the stream layer does. Stream errors themselves are returned
/// by [`collect_response`](Self::collect_response).
///
/// [#435]: https://github.com/xberg-io/liter-llm/issues/435
/// [#439]: https://github.com/xberg-io/liter-llm/issues/439
///
/// Rust only: binding users merge chunks themselves.
#[derive(Debug, Clone, Default)]
#[cfg_attr(alef, alef(skip))]
pub struct ChatStreamAccumulator {
    choices: BTreeMap<u32, ChoiceAccumulator>,
    id: String,
    created: u64,
    model: String,
    usage: Option<Usage>,
    system_fingerprint: Option<String>,
    service_tier: Option<String>,
    saw_finish_reason: bool,
    invalid_tool_arguments: InvalidToolArguments,
}

impl ChatStreamAccumulator {
    /// An empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Choose what [`finish`](Self::finish) does with tool-call arguments that are not valid JSON.
    #[must_use]
    pub fn with_invalid_tool_arguments(mut self, policy: InvalidToolArguments) -> Self {
        self.invalid_tool_arguments = policy;
        self
    }

    /// Take in the next chunk of the stream.
    pub fn push(&mut self, chunk: &ChatCompletionChunk) {
        if self.id.is_empty() {
            self.id.clone_from(&chunk.id);
        }
        if self.created == 0 {
            self.created = chunk.created;
        }
        if self.model.is_empty() {
            self.model.clone_from(&chunk.model);
        }
        if chunk.system_fingerprint.is_some() {
            self.system_fingerprint.clone_from(&chunk.system_fingerprint);
        }
        if chunk.service_tier.is_some() {
            self.service_tier.clone_from(&chunk.service_tier);
        }
        if let Some(usage) = &chunk.usage {
            self.merge_usage(usage);
        }

        for stream_choice in &chunk.choices {
            if stream_choice.finish_reason.is_some() {
                self.saw_finish_reason = true;
            }
            let choice = self.choices.entry(stream_choice.index).or_default();
            choice.push(stream_choice);
        }
    }

    /// Build the response the stream described.
    ///
    /// # Errors
    ///
    /// Returns [`LiterLlmError::Streaming`] when the stream carried no finish reason (it was cut),
    /// and when a tool call's arguments are not valid JSON under [`InvalidToolArguments::Error`].
    pub fn finish(self) -> Result<ChatCompletionResponse> {
        if !self.saw_finish_reason {
            return Err(LiterLlmError::Streaming {
                message: "chat stream ended without a finish reason; the response is incomplete".into(),
            });
        }
        let mut choices = Vec::with_capacity(self.choices.len());
        for (index, choice) in self.choices {
            choices.push(choice.finish(index, self.invalid_tool_arguments)?);
        }
        Ok(ChatCompletionResponse {
            id: self.id,
            object: "chat.completion".into(),
            created: self.created,
            model: self.model,
            choices,
            usage: self.usage,
            system_fingerprint: self.system_fingerprint,
            service_tier: self.service_tier,
        })
    }

    /// Drain `stream` into one response.
    ///
    /// A stream item error is returned as it is; a stream that ends cleanly without a finish
    /// reason is reported by [`finish`](Self::finish).
    ///
    /// # Errors
    ///
    /// Returns the first error the stream yields, and the errors [`finish`](Self::finish) returns.
    pub async fn collect_response<S>(stream: S) -> Result<ChatCompletionResponse>
    where
        S: Stream<Item = Result<ChatCompletionChunk>>,
    {
        let mut stream = std::pin::pin!(stream);
        let mut accumulator = Self::new();
        while let Some(item) = std::future::poll_fn(|context| stream.as_mut().poll_next(context)).await {
            accumulator.push(&item?);
        }
        accumulator.finish()
    }

    fn merge_usage(&mut self, usage: &Usage) {
        let Some(current) = self.usage.as_mut() else {
            self.usage = Some(usage.clone());
            return;
        };
        current.prompt_tokens = current.prompt_tokens.max(usage.prompt_tokens);
        current.completion_tokens = current.completion_tokens.max(usage.completion_tokens);
        current.total_tokens = current
            .total_tokens
            .max(usage.total_tokens)
            .max(current.prompt_tokens.saturating_add(current.completion_tokens));
        if let Some(incoming) = &usage.prompt_tokens_details {
            let details = current.prompt_tokens_details.get_or_insert_with(Default::default);
            details.cached_tokens = details.cached_tokens.max(incoming.cached_tokens);
            details.cache_creation_tokens = details.cache_creation_tokens.max(incoming.cache_creation_tokens);
            details.audio_tokens = details.audio_tokens.max(incoming.audio_tokens);
        }
        if let Some(incoming) = &usage.completion_tokens_details {
            let details = current.completion_tokens_details.get_or_insert_with(Default::default);
            details.reasoning_tokens = details.reasoning_tokens.max(incoming.reasoning_tokens);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ChoiceAccumulator {
    content: String,
    has_content: bool,
    reasoning_content: String,
    has_reasoning_content: bool,
    refusal: String,
    has_refusal: bool,
    tool_calls: Vec<ToolCallBuilder>,
    thinking_blocks: ThinkingBlockAccumulator,
    finish_reason: Option<FinishReason>,
}

impl ChoiceAccumulator {
    fn push(&mut self, stream_choice: &StreamChoice) {
        let delta = &stream_choice.delta;
        if let Some(content) = delta.content.as_deref() {
            self.content.push_str(content);
            self.has_content = true;
        }
        if let Some(reasoning) = delta.reasoning_content.as_deref() {
            self.reasoning_content.push_str(reasoning);
            self.has_reasoning_content = true;
        }
        if let Some(refusal) = delta.refusal.as_deref() {
            self.refusal.push_str(refusal);
            self.has_refusal = true;
        }
        for fragment in delta.tool_calls.iter().flatten() {
            self.push_tool_call(fragment);
        }
        if stream_choice.finish_reason.is_some() {
            self.finish_reason.clone_from(&stream_choice.finish_reason);
        }

        // ~keep The thinking accumulator reads only the first choice of a chunk; give each
        // ~keep choice its own view so text and tool-call offsets stay per choice.
        let single_choice = ChatCompletionChunk {
            choices: vec![stream_choice.clone()],
            ..Default::default()
        };
        self.thinking_blocks.push(&single_choice);
    }

    fn push_tool_call(&mut self, fragment: &StreamToolCall) {
        let existing = self.tool_calls.iter_mut().rev().find(|call| {
            call.index == fragment.index && !(fragment.id.is_some() && call.id.is_some() && call.id != fragment.id)
        });
        let Some(call) = existing else {
            let mut call = ToolCallBuilder {
                index: fragment.index,
                ..Default::default()
            };
            merge_tool_call(&mut call, fragment);
            self.tool_calls.push(call);
            return;
        };
        merge_tool_call(call, fragment);
    }

    fn finish(self, index: u32, policy: InvalidToolArguments) -> Result<Choice> {
        let (tool_calls, thought_signatures) = if self.tool_calls.is_empty() {
            (None, None)
        } else {
            let (tool_calls, thought_signatures) = finish_tool_calls(self.tool_calls, policy)?;
            (Some(tool_calls), thought_signatures)
        };
        let thinking_blocks = self.thinking_blocks.finish();
        Ok(Choice {
            index,
            message: AssistantMessage {
                content: self.has_content.then_some(AssistantContent::Text(self.content)),
                tool_calls,
                refusal: self.has_refusal.then_some(self.refusal),
                reasoning_content: self.has_reasoning_content.then_some(self.reasoning_content),
                thinking_blocks: (!thinking_blocks.is_empty()).then_some(thinking_blocks),
                thought_signatures,
                ..Default::default()
            },
            finish_reason: self.finish_reason,
            logprobs: None,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct ToolCallBuilder {
    index: u32,
    id: Option<String>,
    call_type: Option<ToolType>,
    name: String,
    arguments: String,
    thought_signature: Option<String>,
}

fn merge_tool_call(call: &mut ToolCallBuilder, fragment: &StreamToolCall) {
    if let Some(id) = &fragment.id {
        call.id = Some(id.clone());
    }
    if let Some(call_type) = &fragment.call_type {
        call.call_type = Some(call_type.clone());
    }
    if let Some(thought_signature) = &fragment.thought_signature {
        call.thought_signature = Some(thought_signature.clone());
    }
    let Some(function) = &fragment.function else {
        return;
    };
    if let Some(name) = &function.name {
        call.name.push_str(name);
    }
    if let Some(arguments) = &function.arguments {
        call.arguments.push_str(arguments);
    }
}

fn finish_tool_calls(
    mut calls: Vec<ToolCallBuilder>,
    policy: InvalidToolArguments,
) -> Result<(Vec<ToolCall>, Option<Vec<String>>)> {
    calls.sort_by_key(|call| call.index);
    let mut thought_signatures = Vec::with_capacity(calls.len());
    let mut has_signature = false;
    let tool_calls = calls
        .into_iter()
        .map(|call| {
            let signature = call.thought_signature.unwrap_or_default();
            has_signature |= !signature.is_empty();
            thought_signatures.push(signature);
            let arguments = if call.arguments.trim().is_empty() {
                "{}".to_owned()
            } else {
                call.arguments
            };
            if policy == InvalidToolArguments::Error && serde_json::from_str::<serde_json::Value>(&arguments).is_err() {
                return Err(LiterLlmError::Streaming {
                    message: format!(
                        "tool call {:?} arguments are not valid JSON: {arguments}",
                        call.id.as_deref().unwrap_or("")
                    ),
                });
            }
            Ok(ToolCall {
                id: call.id.unwrap_or_default(),
                call_type: call.call_type.unwrap_or_default(),
                function: FunctionCall {
                    name: call.name,
                    arguments,
                },
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((tool_calls, has_signature.then_some(thought_signatures)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::error::LiterLlmError;
    use crate::types::{ChatCompletionChunk, ChatCompletionResponse, FinishReason, ThinkingBlock, Usage};

    const EXPECTED_TURNS: &str = include_str!("../../tests/fixtures/stream_accumulator/expected_turns.json");
    const OPENAI_USAGE_STREAM: &str = include_str!("../../../../fixtures/streaming/stream_with_usage.json");
    const OPENAI_TOOL_STREAM: &str = include_str!("../../../../fixtures/streaming/stream_with_tool_calls.json");
    const ANTHROPIC_STREAM: &str = include_str!("../../../../fixtures/providers/anthropic_stream.json");
    const GEMINI_STREAM: &str = include_str!("../../../../fixtures/providers/vertex_stream.json");
    const BEDROCK_STREAM: &str = include_str!("../../../../fixtures/providers/bedrock_stream.json");
    const BASIC_STREAM: &str = include_str!("../../../../fixtures/streaming/basic_stream.json");
    const MULTIPLE_CHOICES_STREAM: &str = include_str!("../../../../fixtures/streaming/stream_multiple_choices.json");

    #[derive(Debug, serde::Deserialize)]
    struct ExpectedTurn {
        #[serde(default)]
        content: Option<String>,
        #[serde(default)]
        reasoning_content: Option<String>,
        #[serde(default)]
        tool_calls: Vec<ExpectedToolCall>,
        #[serde(default)]
        thinking_blocks: Option<Vec<ThinkingBlock>>,
        #[serde(default)]
        usage: Option<Usage>,
        #[serde(default)]
        finish_reason: Option<FinishReason>,
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct ExpectedToolCall {
        id: String,
        name: String,
        arguments: String,
    }

    fn fixture_chunks(source: &str) -> Vec<ChatCompletionChunk> {
        let fixture: serde_json::Value = serde_json::from_str(source).expect("fixture is valid JSON");
        fixture["mock_response"]["stream_chunks"]
            .as_array()
            .expect("fixture has stream chunks")
            .iter()
            .map(|chunk| serde_json::from_value(chunk.clone()).expect("chunk is valid"))
            .collect()
    }

    fn chunk(delta: serde_json::Value, finish_reason: Option<FinishReason>) -> ChatCompletionChunk {
        serde_json::from_value(json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        }))
        .expect("chunk is valid")
    }

    fn usage_chunk(usage: Usage) -> ChatCompletionChunk {
        serde_json::from_value(json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 1,
            "model": "test-model",
            "choices": [],
            "usage": usage,
        }))
        .expect("chunk is valid")
    }

    fn accumulate(chunks: &[ChatCompletionChunk]) -> ChatCompletionResponse {
        let mut accumulator = ChatStreamAccumulator::new();
        for chunk in chunks {
            accumulator.push(chunk);
        }
        accumulator.finish().expect("stream completes")
    }

    fn assert_turn(response: &ChatCompletionResponse, expected: &ExpectedTurn) {
        let choice = response.choices.first().expect("response has one choice");
        assert_eq!(choice.message.text(), expected.content, "content");
        assert_eq!(
            choice.message.reasoning_content, expected.reasoning_content,
            "reasoning content"
        );
        assert_eq!(choice.finish_reason, expected.finish_reason, "finish reason");
        assert_eq!(response.usage, expected.usage, "usage");
        assert_eq!(
            choice.message.thinking_blocks, expected.thinking_blocks,
            "thinking blocks"
        );
        let tool_calls: Vec<ExpectedToolCall> = choice
            .message
            .tool_calls
            .iter()
            .flatten()
            .map(|call| ExpectedToolCall {
                id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
            })
            .collect();
        assert_eq!(tool_calls, expected.tool_calls, "tool calls");
    }

    #[test]
    fn recorded_provider_streams_accumulate_to_the_expected_turn() {
        let expected: BTreeMap<String, ExpectedTurn> =
            serde_json::from_str(EXPECTED_TURNS).expect("expected turns are valid JSON");
        let streams = [
            ("openai_usage", OPENAI_USAGE_STREAM),
            ("openai_tool_calls", OPENAI_TOOL_STREAM),
            ("anthropic", ANTHROPIC_STREAM),
            ("gemini", GEMINI_STREAM),
            ("bedrock", BEDROCK_STREAM),
        ];
        for (name, source) in streams {
            let response = accumulate(&fixture_chunks(source));
            let expected = expected.get(name).expect("expected turn exists");
            assert_turn(&response, expected);
        }
    }

    #[test]
    fn recorded_multiple_choice_stream_accumulates_each_choice() {
        let response = accumulate(&fixture_chunks(MULTIPLE_CHOICES_STREAM));
        assert_eq!(response.choices.len(), 2);
        assert_eq!(response.choices[0].message.text().as_deref(), Some("Hi"));
        assert_eq!(response.choices[1].message.text().as_deref(), Some("Hey"));
        assert!(
            response
                .choices
                .iter()
                .all(|choice| choice.finish_reason == Some(FinishReason::Stop))
        );
    }

    #[test]
    fn parallel_tool_calls_with_interleaved_fragments_keep_their_order() {
        let response = accumulate(&[
            chunk(json!({"role": "assistant"}), None),
            chunk(
                json!({"tool_calls": [
                    {"index": 0, "id": "call_a", "type": "function",
                     "function": {"name": "get_weather", "arguments": "{\"ci"}},
                    {"index": 1, "id": "call_b", "type": "function",
                     "function": {"name": "get_time", "arguments": "{\"zo"}}
                ]}),
                None,
            ),
            chunk(
                json!({"tool_calls": [
                    {"index": 1, "function": {"arguments": "ne\":\"UTC\"}"}},
                    {"index": 0, "function": {"arguments": "ty\":\"Paris\"}"}}
                ]}),
                None,
            ),
            chunk(json!({}), Some(FinishReason::ToolCalls)),
        ]);
        let calls: Vec<ExpectedToolCall> = response.choices[0]
            .message
            .tool_calls
            .iter()
            .flatten()
            .map(|call| ExpectedToolCall {
                id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
            })
            .collect();
        assert_eq!(
            calls,
            [
                ExpectedToolCall {
                    id: "call_a".into(),
                    name: "get_weather".into(),
                    arguments: "{\"city\":\"Paris\"}".into(),
                },
                ExpectedToolCall {
                    id: "call_b".into(),
                    name: "get_time".into(),
                    arguments: "{\"zone\":\"UTC\"}".into(),
                },
            ]
        );
    }

    #[test]
    fn a_stream_without_a_finish_reason_is_an_error() {
        let mut accumulator = ChatStreamAccumulator::new();
        accumulator.push(&chunk(json!({"content": "cut"}), None));
        let error = accumulator.finish().expect_err("cut stream must not complete");
        assert!(
            matches!(error, LiterLlmError::Streaming { ref message } if message.contains("finish reason")),
            "expected a Streaming error about the missing finish reason, got {error:?}"
        );
    }

    #[test]
    fn invalid_tool_arguments_follow_the_documented_policy() {
        fn invalid_stream() -> Vec<ChatCompletionChunk> {
            vec![
                chunk(
                    json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                     "function": {"name": "get_weather", "arguments": "{\"city\":"}}]}),
                    None,
                ),
                chunk(json!({}), Some(FinishReason::ToolCalls)),
            ]
        }

        let mut strict = ChatStreamAccumulator::new();
        for chunk in invalid_stream() {
            strict.push(&chunk);
        }
        let error = strict.finish().expect_err("invalid JSON must fail by default");
        assert!(
            matches!(error, LiterLlmError::Streaming { ref message } if message.contains("not valid JSON")),
            "expected a Streaming error about invalid JSON, got {error:?}"
        );

        let mut preserving = ChatStreamAccumulator::new().with_invalid_tool_arguments(InvalidToolArguments::Preserve);
        for chunk in invalid_stream() {
            preserving.push(&chunk);
        }
        let response = preserving.finish().expect("preserve keeps the raw arguments");
        assert_eq!(
            response.choices[0].message.tool_calls.as_ref().expect("tool calls")[0]
                .function
                .arguments,
            "{\"city\":"
        );
    }

    #[test]
    fn empty_tool_arguments_are_valid_with_no_arguments() {
        let response = accumulate(&[
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                 "function": {"name": "get_time", "arguments": ""}}]}),
                None,
            ),
            chunk(json!({}), Some(FinishReason::ToolCalls)),
        ]);
        let call = &response.choices[0].message.tool_calls.as_ref().expect("tool calls")[0];
        assert_eq!(call.function.arguments, "{}");
    }

    #[test]
    fn thinking_blocks_keep_their_text_and_signature() {
        let response = accumulate(&[
            chunk(
                json!({"thinking_blocks": [{"index": 0, "type": "thinking", "thinking": "Need "}],
                 "reasoning_content": "Need "}),
                None,
            ),
            chunk(
                json!({"thinking_blocks": [{"index": 0, "thinking": "weather."}],
                 "reasoning_content": "weather."}),
                None,
            ),
            chunk(json!({"thinking_blocks": [{"index": 0, "signature": "sig-1"}]}), None),
            chunk(json!({"content": "Checking."}), None),
            chunk(json!({}), Some(FinishReason::Stop)),
        ]);
        assert_eq!(
            response.choices[0].message.reasoning_content.as_deref(),
            Some("Need weather.")
        );
        assert_eq!(
            response.choices[0].message.thinking_blocks,
            Some(vec![ThinkingBlock {
                block_type: Some("thinking".into()),
                thinking: Some("Need weather.".into()),
                signature: Some("sig-1".into()),
                index: Some(0),
                text_offset: Some(0),
                tool_call_offset: Some(0),
                ..Default::default()
            }])
        );
    }

    #[test]
    fn streamed_thought_signatures_reach_the_message() {
        let response = accumulate(&[
            chunk(
                json!({"tool_calls": [
                    {"index": 0, "id": "call_a", "type": "function",
                     "function": {"name": "get_weather", "arguments": "{}"},
                     "thought_signature": "sig-weather"},
                    {"index": 1, "id": "call_b", "type": "function",
                     "function": {"name": "get_time", "arguments": "{}"}}
                ]}),
                None,
            ),
            chunk(json!({}), Some(FinishReason::ToolCalls)),
        ]);
        assert_eq!(
            response.choices[0].message.thought_signatures,
            Some(vec!["sig-weather".into(), String::new()])
        );
    }

    #[test]
    fn a_stream_without_thought_signatures_leaves_the_field_out() {
        let response = accumulate(&[
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                 "function": {"name": "get_time", "arguments": "{}"}}]}),
                None,
            ),
            chunk(json!({}), Some(FinishReason::ToolCalls)),
        ]);
        assert_eq!(response.choices[0].message.thought_signatures, None);
    }

    #[test]
    fn a_usage_only_final_chunk_contributes_usage_without_a_choice() {
        let usage = Usage {
            prompt_tokens: 5,
            completion_tokens: 2,
            total_tokens: 7,
            ..Default::default()
        };
        let response = accumulate(&[
            chunk(json!({"content": "Hi"}), None),
            chunk(json!({}), Some(FinishReason::Stop)),
            usage_chunk(usage.clone()),
        ]);
        assert_eq!(response.usage, Some(usage));
        assert_eq!(response.choices.len(), 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn collect_response_adapts_a_stream() {
        let chunks = fixture_chunks(BASIC_STREAM);
        let stream = futures_util::stream::iter(chunks.into_iter().map(Ok::<_, LiterLlmError>));
        let response = ChatStreamAccumulator::collect_response(stream)
            .await
            .expect("stream completes");
        assert_eq!(response.choices[0].message.text().as_deref(), Some("1 2 3"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn collect_response_returns_the_stream_error() {
        let items: Vec<std::result::Result<ChatCompletionChunk, LiterLlmError>> = vec![
            Ok(chunk(json!({"content": "cut"}), None)),
            Err(LiterLlmError::Streaming {
                message: "connection reset".into(),
            }),
        ];
        let error = ChatStreamAccumulator::collect_response(futures_util::stream::iter(items))
            .await
            .expect_err("stream error is returned");
        assert!(
            matches!(error, LiterLlmError::Streaming { ref message } if message == "connection reset"),
            "got {error:?}"
        );
    }
}
