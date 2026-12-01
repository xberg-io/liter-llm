use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use liter_llm::tenant::{InMemoryKeyResolver, KeyResolver, KeyResolverError, ResolvedKey, TenantContext, TenantId};
use liter_llm::tower::budget::{
    BudgetDimension, BudgetLedger, BudgetVerdict, CostCheckContext, CostRecordContext, DimensionLimits,
    InMemoryBudgetLedger,
};

#[cfg(feature = "tower")]
use liter_llm::tower::types::LlmRequest;

#[test]
fn tenant_id_from_str() {
    let id = TenantId::from("acme-corp");
    assert_eq!(id.as_ref(), "acme-corp");
    assert_eq!(id.to_string(), "acme-corp");
}

#[test]
fn tenant_id_from_string() {
    let id = TenantId::from("acme-corp".to_owned());
    assert_eq!(id.as_ref(), "acme-corp");
}

#[test]
fn tenant_id_eq_and_hash() {
    let a = TenantId::from("acme");
    let b = TenantId::from("acme");
    assert_eq!(a, b);

    let mut map = HashMap::new();
    map.insert(a, 1u32);
    assert_eq!(map.get(&b), Some(&1));
}

#[test]
fn tenant_context_builder() {
    let ctx = TenantContext::new("acme")
        .with_user_id("alice")
        .with_attribute("region", "eu-west-1");

    assert_eq!(ctx.tenant_id.as_ref(), "acme");
    assert_eq!(ctx.user_id.as_deref(), Some("alice"));
    assert_eq!(ctx.attributes.get("region").map(String::as_str), Some("eu-west-1"));
}

#[cfg(feature = "tower")]
#[test]
fn tenant_id_round_trip() {
    use liter_llm::types::{ChatCompletionRequest, Message, SystemMessage};

    let req = LlmRequest::Chat(ChatCompletionRequest {
        model: "gpt-4".into(),
        messages: vec![Message::System(SystemMessage {
            content: "test".into(),
            name: None,
            cache_control: None,
        })],
        ..Default::default()
    })
    .with_tenant_id("acme-corp");

    assert_eq!(req.tenant_id(), Some(&TenantId::from("acme-corp")));
}

#[cfg(feature = "tower")]
#[test]
fn request_without_tenant_returns_none() {
    use liter_llm::types::{ChatCompletionRequest, Message, SystemMessage};

    let req = LlmRequest::Chat(ChatCompletionRequest {
        model: "gpt-4".into(),
        messages: vec![Message::System(SystemMessage {
            content: "test".into(),
            name: None,
            cache_control: None,
        })],
        ..Default::default()
    });

    assert_eq!(req.tenant_id(), None);
}

#[cfg(feature = "tower")]
#[test]
fn request_with_context_carries_user_key_and_attributes() {
    use liter_llm::types::ChatCompletionRequest;

    let context = TenantContext::new("acme")
        .with_user_id("alice")
        .with_key_id("vk-1234")
        .with_attribute("region", "eu-west-1");
    let req = LlmRequest::Chat(ChatCompletionRequest {
        model: "gpt-4".into(),
        ..Default::default()
    })
    .with_context(context);

    assert_eq!(req.tenant_id(), Some(&TenantId::from("acme")));
    let context = req.context().expect("context must be carried");
    assert_eq!(context.user_id.as_deref(), Some("alice"));
    assert_eq!(context.key_id.as_deref(), Some("vk-1234"));
    assert_eq!(context.attributes.get("region").map(String::as_str), Some("eu-west-1"));
}

#[cfg(feature = "tower")]
#[test]
fn with_tenant_id_preserves_existing_context() {
    use liter_llm::types::ChatCompletionRequest;

    let req = LlmRequest::Chat(ChatCompletionRequest {
        model: "gpt-4".into(),
        ..Default::default()
    })
    .with_context(TenantContext::new("acme").with_user_id("alice"))
    .with_tenant_id("beta");

    assert_eq!(req.tenant_id(), Some(&TenantId::from("beta")));
    let context = req.context().expect("context must be carried");
    assert_eq!(context.tenant_id, TenantId::from("beta"));
    assert_eq!(context.user_id.as_deref(), Some("alice"));
}

/// `tenant_id()` and `context().tenant_id` are one value read two ways, so no
/// setter can make them disagree.
#[cfg(feature = "tower")]
#[test]
fn tenant_id_and_context_cannot_disagree() {
    use liter_llm::types::ChatCompletionRequest;

    let req = LlmRequest::Chat(ChatCompletionRequest {
        model: "gpt-4".into(),
        ..Default::default()
    })
    .with_tenant_id("acme");
    assert_eq!(req.context().map(|c| &c.tenant_id), req.tenant_id());

    let req = req.with_context(TenantContext::new("beta").with_user_id("alice"));
    assert_eq!(req.tenant_id(), Some(&TenantId::from("beta")));
    assert_eq!(req.context().map(|c| &c.tenant_id), req.tenant_id());

    let req = req.with_tenant_id("gamma");
    assert_eq!(req.tenant_id(), Some(&TenantId::from("gamma")));
    assert_eq!(req.context().map(|c| &c.tenant_id), req.tenant_id());
}

/// A custom tower layer can read an attribute an outer layer attached to the
/// request context.
#[cfg(feature = "tower")]
#[tokio::test]
async fn custom_layer_reads_context_attribute() {
    use std::task::{Context, Poll};

    use liter_llm::error::LiterLlmError;
    use liter_llm::tower::types::LlmResponse;
    use tower::{Layer, Service, ServiceExt};

    #[derive(Clone)]
    struct ReadAttributeLayer {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[derive(Clone)]
    struct ReadAttributeService<S> {
        inner: S,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl<S> Layer<S> for ReadAttributeLayer {
        type Service = ReadAttributeService<S>;

        fn layer(&self, inner: S) -> Self::Service {
            ReadAttributeService {
                inner,
                seen: Arc::clone(&self.seen),
            }
        }
    }

    impl<S> Service<LlmRequest> for ReadAttributeService<S>
    where
        S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError>,
    {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = S::Future;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: LlmRequest) -> Self::Future {
            if let Some(region) = request.context().and_then(|c| c.attributes.get("region")) {
                self.seen.lock().expect("probe lock poisoned").push(region.clone());
            }
            self.inner.call(request)
        }
    }

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let inner = tower::service_fn(|_request: LlmRequest| async {
        Ok::<_, LiterLlmError>(LlmResponse::ListModels(Default::default()))
    });
    let service = ReadAttributeLayer {
        seen: Arc::clone(&seen),
    }
    .layer(inner);

    let req = LlmRequest::ListModels().with_context(TenantContext::new("acme").with_attribute("region", "eu-west-1"));
    service.oneshot(req).await.expect("request must succeed");

    assert_eq!(seen.lock().expect("probe lock poisoned").as_slice(), ["eu-west-1"]);
}

fn sample_key(tenant: &str, active: bool) -> ResolvedKey {
    ResolvedKey {
        tenant_id: TenantId::from(tenant),
        key_id: None,
        allowed_models: vec!["gpt-4".into()],
        rpm: None,
        tpm: None,
        monthly_budget: None,
        currency: None,
        metadata: HashMap::new(),
        active,
    }
}

#[tokio::test]
async fn in_memory_resolver_basic() {
    let resolver = InMemoryKeyResolver::new();
    resolver.insert("sk-acme-key", sample_key("acme", true));

    let resolved = resolver
        .resolve("sk-acme-key".to_owned())
        .await
        .expect("should resolve");
    assert_eq!(resolved.tenant_id.as_ref(), "acme");
    assert_eq!(resolved.allowed_models, vec!["gpt-4"]);
    assert!(resolved.active);
}

#[tokio::test]
async fn in_memory_resolver_not_found() {
    let resolver = InMemoryKeyResolver::new();

    let err = resolver
        .resolve("sk-nonexistent".to_owned())
        .await
        .expect_err("should fail");
    assert!(matches!(err, KeyResolverError::NotFound));
}

#[tokio::test]
async fn in_memory_resolver_inactive() {
    let resolver = InMemoryKeyResolver::new();
    resolver.insert("sk-disabled", sample_key("acme", false));

    let err = resolver
        .resolve("sk-disabled".to_owned())
        .await
        .expect_err("should fail for inactive key");
    assert!(matches!(err, KeyResolverError::Inactive));
}

#[tokio::test]
async fn in_memory_resolver_remove() {
    let resolver = InMemoryKeyResolver::new();
    resolver.insert("sk-temp", sample_key("acme", true));

    assert!(resolver.resolve("sk-temp".to_owned()).await.is_ok());
    let removed = resolver.remove("sk-temp");
    assert!(removed.is_some());
    assert!(resolver.resolve("sk-temp".to_owned()).await.is_err());
}

#[tokio::test]
async fn in_memory_resolver_with_entries() {
    let entries = vec![
        ("sk-a".to_owned(), sample_key("tenant-a", true)),
        ("sk-b".to_owned(), sample_key("tenant-b", true)),
    ];
    let resolver = InMemoryKeyResolver::with_entries(entries);

    let a = resolver.resolve("sk-a".to_owned()).await.expect("should resolve a");
    assert_eq!(a.tenant_id.as_ref(), "tenant-a");

    let b = resolver.resolve("sk-b".to_owned()).await.expect("should resolve b");
    assert_eq!(b.tenant_id.as_ref(), "tenant-b");
}

#[tokio::test]
async fn budget_ledger_reads_tenant_from_request_context() {
    let mut limits = DimensionLimits::default();
    limits.per_tenant.insert("acme".to_owned(), 0.05);

    let ledger = InMemoryBudgetLedger::new(limits, Duration::from_secs(3600));

    let tenant_id_str = "acme";

    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: Some(tenant_id_str),
            user_id: None,
            api_key_id: None,
            cost_usd: 0.10,
            tokens_in: 1000,
            tokens_out: 500,
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    let verdict = ledger
        .check(&CostCheckContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: Some(tenant_id_str),
            user_id: None,
            api_key_id: None,
            budget_limit_usd: None,
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    match verdict {
        BudgetVerdict::Reject { dimension, .. } => {
            assert!(
                matches!(&dimension, BudgetDimension::Tenant(t) if t == "acme"),
                "expected Tenant(acme) dimension, got {dimension:?}"
            );
        }
        BudgetVerdict::Allow => panic!("expected Reject, got Allow"),
    }
}

#[tokio::test]
async fn budget_ledger_skips_tenant_check_when_none() {
    let mut limits = DimensionLimits::default();
    limits.per_tenant.insert("acme".to_owned(), 0.01);

    let ledger = InMemoryBudgetLedger::new(limits, Duration::from_secs(3600));

    ledger
        .record(&CostRecordContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            cost_usd: 10.0,
            tokens_in: 100,
            tokens_out: 50,
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    let verdict = ledger
        .check(&CostCheckContext {
            model: "gpt-4",
            provider: "openai",
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            budget_limit_usd: None,
            timestamp: std::time::SystemTime::now(),
        })
        .await;

    assert!(
        matches!(verdict, BudgetVerdict::Allow),
        "missing tenant_id should not trigger tenant budget check"
    );
}

/// `TenantId` must serialise to JSON as a transparent string and deserialise
/// back losslessly.
#[test]
fn tenant_id_serde_round_trip() {
    let id = TenantId::from("acme");
    let json = serde_json::to_string(&id).expect("serialize");
    assert_eq!(json, "\"acme\"", "TenantId must serialize as a bare string");

    let back: TenantId = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, id, "deserialized TenantId must equal the original");
    assert_eq!(back.as_ref(), "acme");
}

/// Spawn 50 readers and 5 removers against an `InMemoryKeyResolver` populated
/// with a fixed key set.  No panics, no deadlocks; the final state is
/// consistent (every key is either present-and-active or fully removed).
#[tokio::test]
async fn in_memory_resolver_concurrent_get_and_remove() {
    use tokio::task::JoinSet;

    let resolver = Arc::new(InMemoryKeyResolver::new());
    let keys: Vec<String> = (0..20).map(|i| format!("sk-{i}")).collect();
    for k in &keys {
        resolver.insert(k, sample_key("acme", true));
    }

    let mut set = JoinSet::new();

    for r in 0..50 {
        let resolver = Arc::clone(&resolver);
        let keys = keys.clone();
        set.spawn(async move {
            for i in 0..20 {
                let k = keys[(r + i) % keys.len()].clone();
                let _ = resolver.resolve(k).await;
            }
        });
    }

    for r in 0..5 {
        let resolver = Arc::clone(&resolver);
        let keys = keys.clone();
        set.spawn(async move {
            for (i, key) in keys.iter().enumerate() {
                if i % 5 == r {
                    let _ = resolver.remove(key);
                }
            }
        });
    }

    while let Some(res) = set.join_next().await {
        res.expect("no task should panic");
    }

    for k in &keys {
        let r = resolver.resolve(k.clone()).await;
        assert!(
            matches!(r, Err(KeyResolverError::NotFound)),
            "key {k} should have been removed, got {r:?}"
        );
    }
}

#[tokio::test]
async fn key_resolver_is_object_safe() {
    let resolver: Arc<dyn KeyResolver> = Arc::new(InMemoryKeyResolver::new());
    let err = resolver.resolve("anything".to_owned()).await.unwrap_err();
    assert!(matches!(err, KeyResolverError::NotFound));
}
