//! Enforcement of limits that an injected [`KeyResolver`] supplies (#531).
//!
//! The proxy's own `[[keys]]` entries were the only source of per-key rpm, tpm
//! and budget limits. A key resolved by an embedder's resolver was admitted
//! without any limit. These tests drive the real router with an injected
//! resolver and assert the resolved limits are enforced.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::mock_upstream::{MockRoute, MockUpstream};
use common::test_proxy::TestProxy;
use liter_llm::tenant::{InMemoryKeyResolver, ResolvedKey, TenantId};
use liter_llm_proxy::config::ProxyConfig;
use rust_decimal::Decimal;
use tower::ServiceExt;

const CHAT_BODY: &str = r#"{"id":"cmpl-1","object":"chat.completion","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;

const REQUEST_BODY: &str = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#;

/// A single priced model and no `[[keys]]`: every non-master token must come
/// from the injected resolver, and the model name matches the pricing catalog
/// so the budget ledger can charge the response it records.
fn config_without_keys(mock_url: &str) -> ProxyConfig {
    ProxyConfig::from_toml_str(&format!(
        r#"
[general]
master_key = "sk-master"

[[models]]
name = "gpt-4o"
provider_model = "openai/gpt-4o"
api_key = "sk-upstream"
base_url = "{mock_url}"
"#
    ))
    .expect("valid TOML")
}

fn resolved_key(tenant: &str, rpm: Option<u32>, monthly_budget: Option<Decimal>) -> ResolvedKey {
    ResolvedKey {
        tenant_id: TenantId::from(tenant),
        key_id: None,
        allowed_models: vec![],
        rpm,
        tpm: None,
        monthly_budget,
        currency: None,
        metadata: std::collections::HashMap::new(),
        active: true,
    }
}

fn proxy_with_resolver(mock_url: &str, key: &'static str, resolved: ResolvedKey) -> TestProxy {
    let resolver = InMemoryKeyResolver::with_entries(vec![(key.to_string(), resolved)]);
    TestProxy::with_config_and_injection(config_without_keys(mock_url), Some(Arc::new(resolver)), None)
}

async fn post_chat(proxy: &TestProxy) -> axum::response::Response {
    proxy
        .router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", "Bearer sk-resolved")
                .header("content-type", "application/json")
                .body(Body::from(REQUEST_BODY.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn upstream_ok() -> MockUpstream {
    MockUpstream::start(vec![MockRoute {
        path: "/chat/completions".into(),
        method: "POST".into(),
        status: 200,
        body: CHAT_BODY.into(),
        stream_chunks: vec![],
    }])
    .await
}

/// A key the config does not list must still be held to the rpm its resolver
/// reports. Without the fix both requests are served.
#[tokio::test]
async fn injected_resolver_key_is_rate_limited_at_its_rpm() {
    let upstream = upstream_ok().await;
    let proxy = proxy_with_resolver(&upstream.url, "sk-resolved", resolved_key("acme", Some(1), None));

    let first = post_chat(&proxy).await;
    assert_eq!(first.status(), StatusCode::OK);

    let second = post_chat(&proxy).await;
    assert_eq!(
        second.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the resolved rpm=1 must reject the second request"
    );

    upstream.shutdown();
}

/// A resolved `monthly_budget` must be charged and then enforced. The first
/// call fits and records its cost under the resolved tenant; the second one,
/// after that spend, is rejected. Without the fix no limit exists for a tenant
/// the config does not list, so both are served.
#[tokio::test]
async fn injected_resolver_key_budget_is_enforced_once_spent() {
    let upstream = upstream_ok().await;
    let proxy = proxy_with_resolver(
        &upstream.url,
        "sk-resolved",
        resolved_key("acme", None, Some(Decimal::new(10, 6))),
    );

    let first = post_chat(&proxy).await;
    assert_eq!(first.status(), StatusCode::OK);

    let second = post_chat(&proxy).await;
    assert_eq!(
        second.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "spend from the first call must exhaust the resolved budget"
    );

    upstream.shutdown();
}
