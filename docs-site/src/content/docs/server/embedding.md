---
description: "Embed the liter-llm proxy as a library in your Rust application."
title: "Embedding the Proxy"
---

The `liter-llm-proxy` crate exports `ProxyServer` as a library, so you can mount
the proxy inside a larger Rust binary and control authentication and usage
tracking directly.

## Quick start

Build and serve the proxy with custom authentication:

```rust
use std::sync::Arc;
use liter_llm_proxy::{ProxyServer, config::ProxyConfig};
use liter_llm::tenant::InMemoryKeyResolver;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = ProxyConfig::from_file("liter-llm-proxy.toml")?;

    // Create a custom key resolver (in-memory for this example)
    let resolver = Arc::new(InMemoryKeyResolver::with_entries(vec![
        (
            "sk-my-api-key".to_string(),
            liter_llm::tenant::ResolvedKey {
                tenant_id: "tenant-123".into(),
                allowed_models: vec!["openai/gpt-4o".to_string()],
                monthly_budget: None,
                currency: None,
                metadata: std::collections::HashMap::new(),
                active: true,
            },
        ),
    ]));

    // Build and serve with the custom resolver
    ProxyServer::new(config)
        .with_key_resolver(resolver)
        .serve_with_shutdown(None)
        .await?;

    Ok(())
}
```

## Builder methods

### `with_key_resolver`

Override the default `KeyStore`-backed key resolver:

```rust
pub fn with_key_resolver(
    mut self,
    resolver: Arc<dyn KeyResolver>
) -> Self
```

When set, the supplied resolver is used instead of the built-in `KeyStore`
constructed from `ProxyConfig.keys`. Use this to plug in database-backed or
remote resolvers without forking `AppState`.

### `with_usage_sink`

Attach a custom usage sink:

```rust
pub fn with_usage_sink<S: UsageSink>(
    mut self,
    sink: Arc<S>
) -> Self
```

When set, `HooksLayer` is pushed outermost in the Tower middleware stack so
every completed request (success or error) emits a `UsageEvent` to the sink.
The sink receives request metadata, token counts, latency, and cache state.
Default behaviour (no sink) is unchanged when unset.

### `with_layer` / `with_layer_for`

Apply any Tower `Layer` to every model's stack, or to one named model:

```rust
pub fn with_layer<L>(self, layer: L) -> Self
pub fn with_layer_for<L>(self, model: impl Into<String>, layer: L) -> Self
```

Injected layers wrap the assembled stack outside `CacheStateLayer`, so they see
every request — cache hit or live upstream — and can rewrite the request before
the cache lookup and the response after it. Built-in layers still run
underneath; from the injected layer inward the order is cache state, usage
hooks, tracing, guardrails, global/per-model budget, cost tracking, per-key
budget, per-key rate limits, per-model rate limits, cooldown, health check and
cache. Layers registered later wrap those registered earlier, so the last one
is outermost. `with_layer_for` matches the `[[models]]` name, not the provider
model, and an unknown name is ignored.

### `with_secret_manager`

Register a secret backend under a URI scheme:

```rust
pub fn with_secret_manager(
    self,
    scheme: impl Into<String>,
    manager: Arc<dyn SecretManager>,
) -> Self
```

The registry routes `scheme://path` lookups to this manager and replaces the
built-in backend for `env` if that scheme is reused. A scheme registered here is
recognized by `SecretManagerRegistry::resolve_api_key`; an unregistered scheme
stays a literal.

### `with_service_factory`

Replace how model clients are built:

```rust
pub fn with_service_factory<F>(self, factory: F) -> Self
where
    F: Fn(&ModelEntry, &ProxyConfig) -> Result<DefaultClient, String>
        + Send + Sync + 'static
```

The factory runs for every `[[models]]` entry and replaces the default
construction from the entry's `api_key`, `base_url`, timeout and the global
retry count. Routing classifier clients are not model entries and keep their
own construction.

### `into_router`

Take the assembled router instead of serving it:

```rust
pub async fn into_router(self) -> Result<(Router, BackgroundTasks), ProxyServerError>
```

The returned router is ready for any axum-compatible server, so the embedder
owns the listener. `BackgroundTasks` owns the config watcher when a `WatchMode`
is set: call `shutdown()` to stop it gracefully, `abort()` to stop it
immediately, or drop it to detach the tasks. With no watch mode the set is
empty.

## Wiring both builders

Combine key resolver and usage sink overrides:

```rust
use std::sync::Arc;
use liter_llm_proxy::ProxyServer;
use liter_llm::observability::LoggingUsageSink;
use liter_llm::tenant::InMemoryKeyResolver;

let config = ProxyConfig::from_file("liter-llm-proxy.toml")?;

let resolver = Arc::new(InMemoryKeyResolver::new(my_keys));
let sink = Arc::new(LoggingUsageSink);

ProxyServer::new(config)
    .with_key_resolver(resolver)
    .with_usage_sink(sink)
    .serve_with_shutdown(None)
    .await?;
```

## When to use embedding

Embed the proxy when you:

- Control a larger Rust microservice and want the proxy to run in-process
- Need fine-grained control over auth without implementing a separate HTTP service
- Want to emit usage events to a custom backend or observability system
- Already have credential and storage infrastructure to wire in

For standalone deployments, run `liter-llm serve` as a separate binary.

## Default behavior

When neither builder is called, the proxy uses:

- Built-in `KeyStore` loaded from `ProxyConfig.keys` (static or etcd-synced)
- No usage sink (requests complete without emission)

Calling the builders is always optional.
