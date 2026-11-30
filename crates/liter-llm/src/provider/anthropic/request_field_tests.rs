//! Coverage for request fields with an Anthropic Messages equivalent:
//! `parallel_tool_calls`, `user`, `service_tier`, and invalid replayed tool-call arguments.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::tests::provider;
use super::*;

/// Collects the messages of the warnings logged inside the guarded closure.
struct WarningLog(Arc<Mutex<Vec<String>>>);

impl tracing::field::Visit for WarningLog {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

struct WarningSubscriber(Arc<Mutex<Vec<String>>>);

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

fn transform_with_warnings(body: &mut Value) -> Vec<String> {
    let warnings = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::with_default(WarningSubscriber(warnings.clone()), || {
        provider()
            .transform_request(body)
            .expect("transform_request should not fail");
    });
    Arc::try_unwrap(warnings)
        .expect("no other warning handles")
        .into_inner()
        .expect("warning lock")
}

fn tools() -> Value {
    json!([{"type": "function", "function": {"name": "f", "parameters": {}}}])
}

#[test]
fn parallel_tool_calls_false_creates_auto_tool_choice_when_tools_are_present() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "parallel_tool_calls": false,
        "tools": tools()
    });

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(
        body["tool_choice"],
        json!({"type": "auto", "disable_parallel_tool_use": true})
    );
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn parallel_tool_calls_false_sets_flag_on_auto_any_and_tool_choices() {
    let cases = [
        (
            json!("auto"),
            json!({"type": "auto", "disable_parallel_tool_use": true}),
        ),
        (
            json!("required"),
            json!({"type": "any", "disable_parallel_tool_use": true}),
        ),
        (
            json!({"type": "function", "function": {"name": "f"}}),
            json!({"type": "tool", "name": "f", "disable_parallel_tool_use": true}),
        ),
    ];

    for (choice, expected) in cases {
        let mut body = json!({
            "model": "claude-3-5-sonnet-20241022",
            "messages": [{"role": "user", "content": "Hi"}],
            "parallel_tool_calls": false,
            "tool_choice": choice,
            "tools": tools()
        });

        provider()
            .transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["tool_choice"], expected);
    }
}

#[test]
fn parallel_tool_calls_false_leaves_none_tool_choice_unchanged() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "parallel_tool_calls": false,
        "tool_choice": "none",
        "tools": tools()
    });

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["tool_choice"], json!({"type": "none"}));
    assert_eq!(body["tools"].as_array().map(Vec::len), Some(1), "tools must stay");
}

#[test]
fn parallel_tool_calls_false_without_tools_creates_no_tool_choice() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "parallel_tool_calls": false
    });

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    assert!(body.get("tool_choice").is_none(), "no tools, so no tool_choice");
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn user_maps_to_metadata_user_id() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "user": "opaque-user-123"
    });

    provider()
        .transform_request(&mut body)
        .expect("transform_request should not fail");

    assert_eq!(body["metadata"], json!({"user_id": "opaque-user-123"}));
    assert!(body.get("user").is_none(), "`user` must not leak onto the wire");
}

#[test]
fn user_longer_than_512_characters_is_dropped_with_a_warning() {
    let long_user = "a".repeat(513);
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "user": long_user
    });

    let warnings = transform_with_warnings(&mut body);

    assert!(body.get("metadata").is_none(), "an over-length id must not be sent");
    assert!(body.get("user").is_none());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("512"), "{warnings:?}");
}

#[test]
fn service_tier_accepted_values_pass_through() {
    for tier in ["auto", "standard_only"] {
        let mut body = json!({
            "model": "claude-3-5-sonnet-20241022",
            "messages": [{"role": "user", "content": "Hi"}],
            "service_tier": tier
        });

        provider()
            .transform_request(&mut body)
            .expect("transform_request should not fail");

        assert_eq!(body["service_tier"], json!(tier));
    }
}

#[test]
fn service_tier_unsupported_value_is_dropped_with_a_warning() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [{"role": "user", "content": "Hi"}],
        "service_tier": "flex"
    });

    let warnings = transform_with_warnings(&mut body);

    assert!(body.get("service_tier").is_none());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("service_tier"), "{warnings:?}");
}

#[test]
fn invalid_replayed_tool_call_arguments_warn_and_use_an_empty_object() {
    let mut body = json!({
        "model": "claude-3-5-sonnet-20241022",
        "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "f", "arguments": "{not json"}
            }]}
        ]
    });

    let warnings = transform_with_warnings(&mut body);

    let tool_use = body["messages"][1]["content"]
        .as_array()
        .and_then(|blocks| blocks.iter().find(|block| block["type"] == "tool_use"))
        .expect("tool_use block");
    assert_eq!(tool_use["input"], json!({}));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("not valid JSON"), "{warnings:?}");
}
