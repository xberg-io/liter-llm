//! Coverage for the Anthropic `stop_reason` -> OpenAI `finish_reason` mapping.

use serde_json::json;

use super::tests::provider;
use super::*;

use crate::types::{ChatCompletionResponse, FinishReason};

#[test]
fn transform_response_stop_reason_context_window_exceeded_maps_to_length() {
    let mut body = json!({
        "id": "msg_ctx",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "truncated"}],
        "model": "claude-sonnet-4-5",
        "stop_reason": "model_context_window_exceeded",
        "usage": {"input_tokens": 5, "output_tokens": 50}
    });

    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");

    let response: ChatCompletionResponse = serde_json::from_value(body).expect("response should deserialize");
    assert_eq!(response.choices[0].finish_reason, Some(FinishReason::Length));
}

#[test]
fn transform_response_stop_reason_pause_turn_maps_to_other() {
    let mut body = json!({
        "id": "msg_pause",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "partial"}],
        "model": "claude-sonnet-4-5",
        "stop_reason": "pause_turn",
        "usage": {"input_tokens": 5, "output_tokens": 50}
    });

    provider()
        .transform_response(&mut body)
        .expect("transform_response should not fail");

    let response: ChatCompletionResponse = serde_json::from_value(body).expect("response should deserialize");
    assert_eq!(response.choices[0].finish_reason, Some(FinishReason::Other));
}

/// Collects the messages of the warnings that a closure logs.
struct WarningLog(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::field::Visit for WarningLog {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

struct WarningSubscriber(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::Subscriber for WarningSubscriber {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            event.record(&mut WarningLog(self.0.clone()));
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn transform_response_unknown_stop_reason_warns_and_maps_to_a_valid_finish_reason() {
    let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut body = json!({
        "id": "msg_unknown",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "hi"}],
        "model": "claude-sonnet-4-5",
        "stop_reason": "a_reason_from_a_newer_api",
        "usage": {"input_tokens": 5, "output_tokens": 50}
    });

    tracing::subscriber::with_default(WarningSubscriber(warnings.clone()), || {
        provider()
            .transform_response(&mut body)
            .expect("transform_response should not fail");
    });

    let response: ChatCompletionResponse = serde_json::from_value(body).expect("response should deserialize");
    assert_eq!(response.choices[0].finish_reason, Some(FinishReason::Stop));
    let warnings = warnings.lock().unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("a_reason_from_a_newer_api"), "{warnings:?}");
}
