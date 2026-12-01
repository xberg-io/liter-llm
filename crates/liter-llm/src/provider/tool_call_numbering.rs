//! Tool call numbers for providers that number tool calls by content block.

use std::collections::HashSet;

use crate::types::{ChatCompletionChunk, ServerToolBlock, StreamDelta};

/// Gives the tool calls of one stream their OpenAI numbers.
///
/// Anthropic and Bedrock number the blocks of a reply from 0, and text and thinking blocks count
/// too. A stream parser reports a tool call with the number of its block. The first tool call of
/// an OpenAI stream has `index` 0, whatever blocks come before it.
///
/// This type keeps the blocks that started a tool call, in order. The position of a block in that
/// list is the number of its tool call.
///
/// It also keeps the blocks of a hosted tool (Anthropic `server_tool_use`). Their input streams
/// as tool argument deltas, which belong to the hosted tool block rather than to a client call,
/// so they are moved there (#535).
#[derive(Debug, Default)]
pub(crate) struct ToolCallNumbering {
    blocks: Vec<u32>,
    server_blocks: HashSet<u32>,
}

impl ToolCallNumbering {
    /// Replace the block number in each tool call of `chunk` with the tool call number.
    ///
    /// A call with an `id` starts a tool call. A call without one carries an argument delta,
    /// and gets the number of the block that started it.
    pub(crate) fn renumber(&mut self, chunk: &mut ChatCompletionChunk) {
        for choice in &mut chunk.choices {
            self.record_server_blocks(&mut choice.delta);
            for call in choice.delta.tool_calls.iter_mut().flatten() {
                let block = call.index;
                let started = if call.id.is_some() {
                    None
                } else {
                    self.blocks.iter().rposition(|started| *started == block)
                };
                let position = started.unwrap_or_else(|| {
                    self.blocks.push(block);
                    self.blocks.len() - 1
                });
                call.index = u32::try_from(position).unwrap_or(u32::MAX);
            }
        }
    }

    /// Keep the hosted tool blocks of this chunk, and move the argument deltas of their
    /// input there: the stream carries no block type on a delta, so the block that started
    /// the delta says which one it belongs to.
    fn record_server_blocks(&mut self, delta: &mut StreamDelta) {
        for fragment in delta.server_tool_blocks.iter().flatten() {
            if let Some(index) = fragment.index {
                self.server_blocks.insert(index);
            }
        }
        let mut moved = Vec::new();
        if let Some(calls) = delta.tool_calls.as_mut() {
            calls.retain(|call| {
                if !self.server_blocks.contains(&call.index) {
                    return true;
                }
                moved.push(ServerToolBlock {
                    partial_json: call.function.as_ref().and_then(|function| function.arguments.clone()),
                    index: Some(call.index),
                    ..Default::default()
                });
                false
            });
            if calls.is_empty() {
                delta.tool_calls = None;
            }
        }
        if !moved.is_empty() {
            delta.server_tool_blocks.get_or_insert_with(Vec::new).extend(moved);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(block: u32, id: Option<&str>) -> ChatCompletionChunk {
        serde_json::from_value(serde_json::json!({
            "id": "",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": block, "id": id, "function": {"arguments": "{}"}}]},
                "finish_reason": null
            }]
        }))
        .expect("chunk")
    }

    fn numbered(numbering: &mut ToolCallNumbering, block: u32, id: Option<&str>) -> u32 {
        let mut chunk = chunk(block, id);
        numbering.renumber(&mut chunk);
        chunk.choices[0].delta.tool_calls.as_ref().expect("tool calls")[0].index
    }

    #[test]
    fn a_delta_without_a_start_gets_the_next_number_and_keeps_it() {
        let mut numbering = ToolCallNumbering::default();
        assert_eq!(numbered(&mut numbering, 3, None), 0);
        assert_eq!(numbered(&mut numbering, 3, None), 0);
        assert_eq!(numbered(&mut numbering, 5, Some("b")), 1);
    }

    #[test]
    fn a_block_that_starts_again_gets_a_new_number() {
        let mut numbering = ToolCallNumbering::default();
        assert_eq!(numbered(&mut numbering, 1, Some("a")), 0);
        assert_eq!(numbered(&mut numbering, 1, Some("b")), 1);
        assert_eq!(numbered(&mut numbering, 1, None), 1);
    }

    #[test]
    fn a_chunk_without_tool_calls_is_unchanged() {
        let mut chunk = chunk(4, Some("a"));
        chunk.choices[0].delta.tool_calls = None;
        let before = chunk.clone();
        ToolCallNumbering::default().renumber(&mut chunk);
        assert_eq!(chunk, before);
    }

    fn server_block_start(index: u32) -> ChatCompletionChunk {
        serde_json::from_value(serde_json::json!({
            "id": "",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "",
            "choices": [{
                "index": 0,
                "delta": {"server_tool_blocks": [{
                    "block": {"type": "server_tool_use", "id": "srvtoolu_01", "name": "web_search", "input": {}},
                    "index": index
                }]},
                "finish_reason": null
            }]
        }))
        .expect("chunk")
    }

    #[test]
    fn input_deltas_of_a_hosted_tool_block_are_not_client_tool_calls() {
        let mut numbering = ToolCallNumbering::default();
        let mut start = server_block_start(1);
        numbering.renumber(&mut start);
        assert!(start.choices[0].delta.tool_calls.is_none());

        let mut delta = chunk(1, None);
        delta.choices[0].delta.tool_calls.as_mut().expect("calls")[0].function =
            Some(crate::types::StreamFunctionCall {
                name: None,
                arguments: Some("{\"query\":\"x\"}".to_owned()),
            });
        numbering.renumber(&mut delta);
        assert!(delta.choices[0].delta.tool_calls.is_none(), "got: {delta:?}");
        let moved = delta.choices[0]
            .delta
            .server_tool_blocks
            .as_ref()
            .expect("server blocks");
        assert_eq!(moved[0].index, Some(1));
        assert_eq!(moved[0].partial_json.as_deref(), Some("{\"query\":\"x\"}"));

        // A client tool call in another block is numbered as usual.
        assert_eq!(numbered(&mut numbering, 2, Some("toolu_01")), 0);
    }
}
