//! Gemini 3 function-call `thoughtSignature` carry and replay (#541).

use serde_json::json;

use super::gemini_response::THOUGHT_SIGNATURE_SEPARATOR;
use super::response_tests::function_call_candidate;
use super::tests::provider;
use super::*;
use crate::provider::Provider;

const THOUGHT_SIGNATURE: &str = "CjMKCWdlbUJhc2U2NA==";
const MAX_TOOL_CALL_ID_LEN: usize = 40;

fn signed_function_call_candidate() -> serde_json::Value {
    let mut body = function_call_candidate("STOP");
    body["candidates"][0]["content"]["parts"][0]["thoughtSignature"] = json!(THOUGHT_SIGNATURE);
    body
}

fn tool_call_id(body: &serde_json::Value) -> &str {
    body["choices"][0]["message"]["tool_calls"][0]["id"]
        .as_str()
        .expect("id should be a string")
}

#[test]
fn transform_response_keeps_a_function_call_thought_signature_outside_its_id() {
    let mut body = signed_function_call_candidate();

    provider().transform_response(&mut body).expect("transform_response");

    let id = tool_call_id(&body);
    assert!(id.starts_with("call_get_weather_"), "id was {id}");
    assert!(!id.contains(THOUGHT_SIGNATURE_SEPARATOR), "id was {id}");
    assert!(!id.contains(THOUGHT_SIGNATURE), "id was {id}");
    assert!(
        id.len() <= MAX_TOOL_CALL_ID_LEN,
        "id must fit a provider tool_call_id: {id}"
    );
    assert_eq!(
        body["choices"][0]["message"]["thought_signatures"],
        json!([THOUGHT_SIGNATURE])
    );
}

#[test]
fn transform_response_tool_call_ids_stay_within_the_limit_for_a_long_function_name() {
    let name = "a_very_long_function_name_that_would_not_fit_in_a_tool_call_id";
    let mut body = function_call_candidate("STOP");
    body["candidates"][0]["content"]["parts"][0]["functionCall"]["name"] = json!(name);
    body["candidates"][0]["content"]["parts"][0]["thoughtSignature"] = json!(THOUGHT_SIGNATURE);

    provider().transform_response(&mut body).expect("transform_response");

    let id = tool_call_id(&body);
    assert!(
        id.len() <= MAX_TOOL_CALL_ID_LEN,
        "id was {} bytes, expected at most {MAX_TOOL_CALL_ID_LEN}: {id}",
        id.len()
    );
}

#[test]
fn a_gemini_response_deserializes_the_signatures_onto_the_assistant_message() {
    let mut body = signed_function_call_candidate();
    provider().transform_response(&mut body).expect("transform_response");

    let response: crate::types::ChatCompletionResponse = serde_json::from_value(body).expect("deserialize");

    assert_eq!(
        response.choices[0].message.thought_signatures,
        Some(vec![THOUGHT_SIGNATURE.to_owned()])
    );
}

#[test]
fn transform_response_function_call_without_a_signature_keeps_a_plain_id() {
    let mut body = function_call_candidate("STOP");

    provider().transform_response(&mut body).expect("transform_response");

    let id = tool_call_id(&body);
    assert!(id.starts_with("call_get_weather_"), "id was {id}");
    assert!(!id.contains(THOUGHT_SIGNATURE_SEPARATOR), "id was {id}");
    assert!(
        body["choices"][0]["message"].get("thought_signatures").is_none(),
        "an unsigned turn must not emit thought_signatures: {body}"
    );
}

#[test]
fn gemini_3_thought_signature_round_trips_through_the_message_field() {
    // ~keep Gemini 3 rejects a replayed function-call turn whose part lost the
    // `thoughtSignature` returned with the call, so the signature must survive the
    // response -> request round trip unchanged (#513).
    let mut response = signed_function_call_candidate();
    provider()
        .transform_response(&mut response)
        .expect("transform_response");
    let message = response["choices"][0]["message"].clone();
    let call_id = message["tool_calls"][0]["id"]
        .as_str()
        .expect("id should be a string")
        .to_owned();

    let mut request = json!({
        "messages": [
            {"role": "user", "content": "What is the weather in Paris?"},
            message,
            {"role": "tool", "tool_call_id": call_id, "content": "Sunny, 22C"}
        ]
    });
    provider().transform_request(&mut request).expect("transform_request");

    let part = &request["contents"][1]["parts"][0];
    assert_eq!(part["thoughtSignature"], THOUGHT_SIGNATURE);
    assert_eq!(part["functionCall"]["name"], "get_weather");
    assert_eq!(part["functionCall"]["args"], json!({"city": "Paris"}));
    assert_eq!(
        request["contents"][2]["parts"][0]["functionResponse"]["name"],
        "get_weather"
    );
}

#[test]
fn a_composite_tool_call_id_from_an_older_version_still_replays_its_signature() {
    // ~keep Messages stored before #541 carry the signature inside the id; replaying
    // them must keep sending it.
    let mut request = json!({"messages": [{
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": format!("call_get_weather_0{THOUGHT_SIGNATURE_SEPARATOR}{THOUGHT_SIGNATURE}"),
            "type": "function",
            "function": {"name": "get_weather", "arguments": "{}"}
        }]
    }]});

    provider().transform_request(&mut request).expect("transform_request");

    let part = &request["contents"][0]["parts"][0];
    assert_eq!(part["functionCall"]["name"], "get_weather");
    assert_eq!(part["thoughtSignature"], THOUGHT_SIGNATURE);
}

#[test]
fn a_short_tool_call_id_replays_a_signature_from_the_message_field() {
    let mut request = json!({"messages": [{
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": "call_get_weather_0",
            "type": "function",
            "function": {"name": "get_weather", "arguments": "{}"}
        }],
        "thought_signatures": [THOUGHT_SIGNATURE]
    }]});

    provider().transform_request(&mut request).expect("transform_request");

    let part = &request["contents"][0]["parts"][0];
    assert_eq!(part["functionCall"]["name"], "get_weather");
    assert_eq!(part["thoughtSignature"], THOUGHT_SIGNATURE);
}

#[test]
fn thought_signatures_stay_aligned_with_their_function_calls() {
    let mut body = json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "get_weather", "args": {}}, "thoughtSignature": "sig-weather"},
                    {"functionCall": {"name": "get_time", "args": {}}}
                ]
            },
            "finishReason": "STOP"
        }]
    });

    provider().transform_response(&mut body).expect("transform_response");

    let message = body["choices"][0]["message"].clone();
    assert_eq!(message["thought_signatures"], json!(["sig-weather", ""]));

    let mut request = json!({"messages": [message]});
    provider().transform_request(&mut request).expect("transform_request");

    let parts = request["contents"][0]["parts"].as_array().expect("parts");
    assert_eq!(parts[0]["thoughtSignature"], "sig-weather");
    assert!(
        parts[1].get("thoughtSignature").is_none(),
        "the unsigned call must not gain a signature: {}",
        parts[1]
    );
}

#[test]
fn stream_chunk_carries_a_function_call_thought_signature_outside_its_id() {
    let event = signed_function_call_candidate().to_string();

    let chunk = parse_gemini_stream_event(&event).expect("parse").expect("a chunk");

    let call = &chunk.choices[0].delta.tool_calls.as_ref().expect("tool calls")[0];
    let id = call.id.as_deref().expect("id");
    assert!(id.starts_with("call_get_weather_"), "id was {id}");
    assert!(!id.contains(THOUGHT_SIGNATURE), "id was {id}");
    assert!(id.len() <= MAX_TOOL_CALL_ID_LEN, "id was {id}");
    assert_eq!(call.thought_signature.as_deref(), Some(THOUGHT_SIGNATURE));
}

#[test]
fn streaming_and_non_streaming_signed_tool_calls_agree() {
    let mut response = signed_function_call_candidate();
    provider()
        .transform_response(&mut response)
        .expect("transform_response");
    let message = &response["choices"][0]["message"];

    let chunk = parse_gemini_stream_event(&signed_function_call_candidate().to_string())
        .expect("parse")
        .expect("a chunk");
    let call = &chunk.choices[0].delta.tool_calls.as_ref().expect("tool calls")[0];

    assert!(
        call.id.as_deref().is_some_and(|id| id.starts_with("call_get_weather_")),
        "id was {:?}",
        call.id
    );
    assert_eq!(
        call.function.as_ref().and_then(|f| f.name.as_deref()),
        Some("get_weather")
    );
    assert_eq!(
        call.thought_signature.as_deref(),
        message["thought_signatures"][0].as_str()
    );
}
