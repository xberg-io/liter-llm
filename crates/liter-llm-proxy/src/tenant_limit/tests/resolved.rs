//! Per-key enforcement for keys an injected resolver authenticates (#531).
//!
//! The limits a `ResolvedKey` carries are attached to the request, so these
//! tests exercise the same layer and ledger a proxy request goes through
//! without needing an HTTP round trip.

use liter_llm::tenant::{ResolvedKey, TenantContext};
use liter_llm::tower::{BudgetLedgerLayer, Enforcement, InMemoryRateLimitStore, RateLimitStore};

use super::*;

/// A resolver-supplied key: the limits travel on the request it authenticates.
fn resolved_key(tenant: &str, rpm: Option<u32>, tpm: Option<u64>, budget: Option<f64>) -> ResolvedKey {
    resolved_key_with_id(tenant, None, rpm, tpm, budget)
}

/// Resolver key with an explicit stable `key_id`, so two keys of one tenant can
/// be told apart in budget attribution.
fn resolved_key_with_id(
    tenant: &str,
    key_id: Option<&str>,
    rpm: Option<u32>,
    tpm: Option<u64>,
    budget: Option<f64>,
) -> ResolvedKey {
    ResolvedKey {
        tenant_id: TenantId::from(tenant),
        key_id: key_id.map(str::to_owned),
        allowed_models: vec![],
        rpm,
        tpm,
        monthly_budget: budget.map(|usd| rust_decimal::Decimal::from_f64_retain(usd).expect("finite budget")),
        currency: None,
        metadata: HashMap::new(),
        active: true,
    }
}

fn resolved_context(key: &ResolvedKey) -> TenantContext {
    crate::auth::KeyContext::from_resolved("sk-resolved", key).tenant_context()
}

/// Regression test for #531: a key from an injected `KeyResolver` must be
/// rate-limited at the rpm it resolves to, even though the config lists no
/// such tenant. On main the layer finds no map entry and admits every call.
#[tokio::test]
async fn resolved_key_rpm_is_enforced() {
    let layer = KeyLimitLayer::new(HashMap::new());
    let mut svc = layer.layer(ReachedInner);
    let ctx = resolved_context(&resolved_key("acme", Some(1), None, None));

    assert_reached_inner(svc.call(chat_request("gpt-4o").with_context(ctx.clone())).await);

    let second = svc.call(chat_request("gpt-4o").with_context(ctx)).await;
    assert!(
        matches!(second, Err(LiterLlmError::RateLimited { .. })),
        "second request must exceed the resolved rpm=1, got: {second:?}"
    );
}

/// The token half of the same gap: tokens recorded for a resolved key's
/// responses must count against the tpm it resolved to.
#[tokio::test]
async fn resolved_key_tpm_is_enforced() {
    let layer = KeyLimitLayer::new(HashMap::new());
    let mut svc = layer.layer(ChatWithUsage);
    let ctx = resolved_context(&resolved_key("acme", None, Some(10), None));

    svc.call(chat_request("gpt-4o").with_context(ctx.clone()))
        .await
        .expect("the first request is inside the token window");

    let second = svc.call(chat_request("gpt-4o").with_context(ctx)).await;
    assert!(
        matches!(second, Err(LiterLlmError::RateLimited { .. })),
        "the first response's 40 tokens must exhaust the resolved tpm=10, got: {second:?}"
    );
}

/// A resolver returns fresh limits on every resolve, so a raised limit must
/// apply to the next request without rebuilding the layer or its service.
#[tokio::test]
async fn resolved_key_limit_change_is_picked_up_without_rebuilding() {
    let layer = KeyLimitLayer::new(HashMap::new());
    let mut svc = layer.layer(ReachedInner);

    let limited = resolved_context(&resolved_key("acme", Some(1), None, None));
    assert_reached_inner(svc.call(chat_request("gpt-4o").with_context(limited.clone())).await);
    let exhausted = svc.call(chat_request("gpt-4o").with_context(limited)).await;
    assert!(matches!(exhausted, Err(LiterLlmError::RateLimited { .. })));

    let raised = resolved_context(&resolved_key("acme", Some(5), None, None));
    assert_reached_inner(svc.call(chat_request("gpt-4o").with_context(raised)).await);
}

/// The configured `[[keys]]` entry stays authoritative for its tenant: a
/// resolver cannot widen an operator-configured cap by attaching a larger
/// one to the request.
#[tokio::test]
async fn configured_key_limits_take_precedence_over_resolved_limits() {
    let limits = limits_map(&[(
        "acme",
        KeyLimits {
            rpm: Some(1),
            tpm: None,
        },
    )]);
    let layer = KeyLimitLayer::new(limits);
    let mut svc = layer.layer(ReachedInner);
    let ctx = resolved_context(&resolved_key("acme", Some(100), None, None));

    assert_reached_inner(svc.call(chat_request("gpt-4o").with_context(ctx.clone())).await);

    let second = svc.call(chat_request("gpt-4o").with_context(ctx)).await;
    assert!(
        matches!(second, Err(LiterLlmError::RateLimited { .. })),
        "the configured rpm=1 must win over the request's rpm=100, got: {second:?}"
    );
}

/// The store-backed path reads resolved limits too, so a resolver key gets
/// the same cross-replica rpm enforcement a configured key does.
#[tokio::test]
async fn resolved_key_rpm_is_enforced_by_the_rate_limit_store() {
    let layer = KeyLimitLayer::new(HashMap::new())
        .with_store(Arc::new(InMemoryRateLimitStore::default()) as Arc<dyn RateLimitStore>);
    let mut svc = layer.layer_store_backed(ReachedInner);
    let ctx = resolved_context(&resolved_key("acme", Some(1), None, None));

    assert_reached_inner(svc.call(chat_request("gpt-4o").with_context(ctx.clone())).await);

    let second = svc.call(chat_request("gpt-4o").with_context(ctx)).await;
    assert!(
        matches!(second, Err(LiterLlmError::RateLimited { .. })),
        "the store must reject once the resolved rpm=1 is exhausted, got: {second:?}"
    );
}

/// A resolved budget is recorded against the tenant and the key, so later
/// requests see the spend the resolved key accumulated.
#[tokio::test]
async fn resolved_key_budget_is_recorded() {
    let ledger = Arc::new(PerKeyBudgetLedger::new(&[]));
    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(ChatWithUsage);
    let ctx = resolved_context(&resolved_key("acme", None, None, Some(100.0)));
    let key_id = ctx.key_id.clone().expect("tenant context always carries a key id");

    svc.call(chat_request("gpt-4o").with_context(ctx))
        .await
        .expect("a spend inside the resolved budget must be admitted");

    let snapshot = ledger.snapshot();
    let spend = snapshot.per_tenant.get("acme").copied().unwrap_or_default();
    assert!(
        spend > 0.0,
        "the response cost must be recorded under the resolved tenant, got ${spend}"
    );
    let key_spend = snapshot.per_api_key.get(&key_id).copied().unwrap_or_default();
    assert!(
        key_spend > 0.0,
        "the response cost must be recorded under the resolved key id, got ${key_spend}"
    );
}

/// Two resolver keys of one tenant keep independent budgets: spend through one
/// must not reject the other.
#[tokio::test]
async fn resolved_keys_in_one_tenant_have_independent_budgets() {
    let ledger = Arc::new(PerKeyBudgetLedger::new(&[]));
    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(ChatWithUsage);

    let key_a = resolved_context(&resolved_key_with_id("acme", Some("key-a"), None, None, Some(0.000001)));
    let key_b = resolved_context(&resolved_key_with_id("acme", Some("key-b"), None, None, Some(0.000001)));

    svc.call(chat_request("gpt-4o").with_context(key_a.clone()))
        .await
        .expect("the first request for key A is inside its budget");
    svc.call(chat_request("gpt-4o").with_context(key_b))
        .await
        .expect("key B spent nothing, so key A's spend must not reject it");

    let second_a = svc.call(chat_request("gpt-4o").with_context(key_a)).await;
    assert!(
        matches!(second_a, Err(LiterLlmError::BudgetExceeded { .. })),
        "key A's own spend must exhaust its budget, got: {second_a:?}"
    );
}

/// A configured `[[keys]]` budget for the tenant still wins over a larger
/// resolver-supplied cap: the operator's limit is authoritative.
#[tokio::test]
async fn configured_budget_limit_wins_over_resolved_budget() {
    let keys = vec![virtual_key("vk-a", None, None, Some(1.0))];
    let ledger = PerKeyBudgetLedger::new(&keys);
    let tenant = tenant_str("vk-a");

    ledger.record(&record_cost("gpt-4o", tenant, 1.5)).await;

    let verdict = ledger
        .check(&CostCheckContext {
            model: "gpt-4o",
            provider: "openai",
            tenant_id: Some(tenant),
            user_id: None,
            api_key_id: Some("key-a"),
            budget_limit_usd: Some(100.0),
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    assert!(
        matches!(verdict, BudgetVerdict::Reject { .. }),
        "the configured $1 limit must win over the request's $100, got: {verdict:?}"
    );
}

/// Regression test for #531's budget half: once the key's recorded spend
/// reaches the budget the resolver supplied, the next request is rejected.
/// On main the ledger has no limit for a tenant absent from `[[keys]]` and
/// admits it.
#[tokio::test]
async fn resolved_key_budget_rejects_once_spent() {
    let ledger = Arc::new(PerKeyBudgetLedger::new(&[]));
    let ctx = resolved_context(&resolved_key("acme", None, None, Some(1.0)));
    let key_id = ctx.key_id.clone().expect("tenant context always carries a key id");
    ledger
        .record(&CostRecordContext {
            model: "gpt-4o",
            provider: "openai",
            tenant_id: Some("acme"),
            user_id: None,
            api_key_id: Some(&key_id),
            cost_usd: 1.5,
            tokens_in: 0,
            tokens_out: 0,
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    let mut svc = BudgetLedgerLayer::new(Arc::clone(&ledger), Enforcement::Hard).layer(ReachedInner);

    let rejected = svc.call(chat_request("gpt-4o").with_context(ctx)).await;
    assert!(
        matches!(rejected, Err(LiterLlmError::BudgetExceeded { .. })),
        "spend above the resolved budget must be rejected, got: {rejected:?}"
    );
}
