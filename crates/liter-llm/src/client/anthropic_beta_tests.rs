//! Regression coverage for a caller-configured `anthropic-beta` header.
//!
//! The Anthropic provider computes betas from the request body; a client-level header is a
//! reqwest default that the computed header used to replace. These tests check the header the
//! request carries once both sources are merged.

use serde_json::json;

use super::*;

fn client_with_beta(beta: &str) -> DefaultClient {
    let mut config = ClientConfig::new("test-key");
    config
        .extra_headers
        .push(("anthropic-beta".to_owned(), beta.to_owned()));
    DefaultClient::new(config, Some("claude-sonnet-4-5")).expect("client should build")
}

fn beta_header(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
        .map(|(_, value)| value.as_str())
}

fn request_headers(client: &DefaultClient, body: &serde_json::Value) -> Vec<(String, String)> {
    client
        .all_headers(None, "POST", "https://api.anthropic.com/v1/messages", body, b"{}")
        .expect("headers should build")
}

#[test]
fn configured_and_computed_betas_are_each_sent_once() {
    let client = client_with_beta("context-1m-2025-08-07");
    let body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "Hi"}],
        "tools": [{"type": "computer_20250124"}]
    });

    assert_eq!(
        beta_header(&request_headers(&client, &body)),
        Some("context-1m-2025-08-07,computer-use-2025-01-24")
    );
}

#[test]
fn caller_only_beta_is_unchanged_when_the_body_needs_none() {
    let client = client_with_beta("context-1m-2025-08-07");
    let body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "Hi"}]
    });

    assert!(client.provider.dynamic_headers(&body).is_empty());
    assert_eq!(
        beta_header(&request_headers(&client, &body)),
        None,
        "no computed beta: the configured default header is left in place, not rebuilt per request"
    );
    assert_eq!(
        client
            .config
            .headers()
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            .map(|(_, value)| value.as_str()),
        Some("context-1m-2025-08-07")
    );
}

#[test]
fn repeated_configured_beta_values_merge_only_the_last() {
    let mut config = ClientConfig::new("test-key");
    config
        .extra_headers
        .push(("anthropic-beta".to_owned(), "invalid-beta-name".to_owned()));
    config
        .extra_headers
        .push(("anthropic-beta".to_owned(), "context-1m-2025-08-07".to_owned()));
    let client = DefaultClient::new(config, Some("claude-sonnet-4-5")).expect("client should build");
    let body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "Hi"}],
        "tools": [{"type": "computer_20250124"}]
    });

    assert_eq!(
        beta_header(&request_headers(&client, &body)),
        Some("context-1m-2025-08-07,computer-use-2025-01-24"),
        "only the last configured value (the one the default HeaderMap kept) is merged"
    );
}

#[test]
fn merged_beta_order_is_stable() {
    let client = client_with_beta("context-1m-2025-08-07,code-execution-2025-05-22");
    let body = json!({
        "model": "claude-sonnet-4-5",
        "messages": [{"role": "user", "content": "Hi"}],
        "tools": [
            {"type": "code_execution_20250522"},
            {"type": "computer_20250124"}
        ]
    });
    let expected = "context-1m-2025-08-07,code-execution-2025-05-22,computer-use-2025-01-24";

    for _ in 0..3 {
        assert_eq!(beta_header(&request_headers(&client, &body)), Some(expected));
    }
}

#[test]
fn merge_keeps_non_beta_dynamic_headers_and_leaves_beta_to_the_default() {
    let configured = [("anthropic-beta".to_owned(), "context-1m-2025-08-07".to_owned())];
    let dynamic = vec![("x-provider-header".to_owned(), "value".to_owned())];

    let merged = merge_beta_headers(&configured, &dynamic);

    assert!(merged.contains(&("x-provider-header".to_owned(), "value".to_owned())));
    assert_eq!(
        beta_header(&merged),
        None,
        "no computed beta: the configured default header remains responsible for it"
    );
}
