//! Store-backed per-key rpm/tpm enforcement.
//!
//! [`StoreKeyLimitService`] is the [`RateLimitStore`]-backed counterpart of
//! `KeyLimitService`. It lives beside the default in-process service rather
//! than replacing it so the default proxy path keeps its exact construction and
//! non-`Clone` inner services stay usable with [`Layer`](tower::Layer).

use std::collections::HashMap;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use arc_swap::ArcSwap;
use tower::Service;

use liter_llm::client::BoxFuture;
use liter_llm::error::{LiterLlmError, Result as LlmResult};
use liter_llm::tenant::TenantId;
use liter_llm::tower::types::{LlmRequest, LlmResponse};
use liter_llm::tower::{
    RateLimitDecision, RateLimitExceeded, RateLimitLimits, RateLimitStore, current_cache_is_hit, observe_stream_usage,
};

use super::KeyLimits;
use crate::auth::MASTER_TENANT_ID;

/// Prefix distinguishing these counters from the per-model and cost keys other
/// layers write to the same [`RateLimitStore`].
fn key_window_key(tenant_id: &TenantId) -> String {
    format!("key:{tenant_id}")
}

/// Acquire one request against a store-backed key window.
pub(super) async fn acquire_key_window(
    store: &Arc<dyn RateLimitStore>,
    tenant_id: &TenantId,
    limits: KeyLimits,
    window: Duration,
) -> LlmResult<()> {
    let key = key_window_key(tenant_id);
    let mut rate_limits = RateLimitLimits::default();
    rate_limits.requests = limits.rpm;
    rate_limits.tokens = limits.tpm;

    match store.acquire(&key, rate_limits, window).await {
        Ok(RateLimitDecision::Admit) => Ok(()),
        Ok(RateLimitDecision::Reject { exceeded, retry_after }) => {
            Err(rate_limited_error(tenant_id, window, exceeded, retry_after))
        }
        Err(error) => Err(LiterLlmError::InternalError {
            message: format!("key rate limit store: {error}"),
        }),
    }
}

/// Map a store rejection onto the same error shape the in-process window uses.
fn rate_limited_error(
    tenant_id: &TenantId,
    window: Duration,
    exceeded: RateLimitExceeded,
    retry_after: Duration,
) -> LiterLlmError {
    let message = match exceeded {
        RateLimitExceeded::Requests { limit } => format!(
            "key '{tenant_id}' exceeded {limit} requests per {:.0}s window",
            window.as_secs_f64()
        ),
        RateLimitExceeded::Tokens { limit } => format!(
            "key '{tenant_id}' exceeded {limit} tokens per {:.0}s window",
            window.as_secs_f64()
        ),
        RateLimitExceeded::Upstream => {
            format!("provider reports no capacity left for key '{tenant_id}'")
        }
    };
    LiterLlmError::RateLimited {
        message,
        retry_after: Some(retry_after),
        upstream: None,
    }
}

/// Store-backed per-key rate-limit service produced by
/// `KeyLimitLayer::layer_store_backed`.
///
/// The pending [`RateLimitStore::acquire`] must resolve before the inner
/// service is invoked, so the service takes ownership of a standby clone — the
/// same pattern the core crate's `ModelRateLimitService` uses.
pub(crate) struct StoreKeyLimitService<S> {
    inner: S,
    limits: Arc<ArcSwap<HashMap<TenantId, KeyLimits>>>,
    window: Duration,
    store: Arc<dyn RateLimitStore>,
    charge_cache_hits: bool,
}

impl<S> StoreKeyLimitService<S> {
    pub(super) fn new(
        inner: S,
        limits: Arc<ArcSwap<HashMap<TenantId, KeyLimits>>>,
        window: Duration,
        store: Arc<dyn RateLimitStore>,
        charge_cache_hits: bool,
    ) -> Self {
        Self {
            inner,
            limits,
            window,
            store,
            charge_cache_hits,
        }
    }
}

impl<S: Clone> Clone for StoreKeyLimitService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            limits: Arc::clone(&self.limits),
            window: self.window,
            store: Arc::clone(&self.store),
            charge_cache_hits: self.charge_cache_hits,
        }
    }
}

impl<S> Service<LlmRequest> for StoreKeyLimitService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, LlmResult<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<LlmResult<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let Some(tenant_id) = req.tenant_id().cloned() else {
            return Box::pin(self.inner.call(req));
        };
        // ~keep Fail open for unlimited callers exactly like the in-process
        // ~keep window: master and unconfigured tenants never touch the store.
        if tenant_id.as_ref() == MASTER_TENANT_ID {
            return Box::pin(self.inner.call(req));
        }
        let request_limits = super::request_limits_of(&req);
        let Some(limits) = self.limits.load().get(&tenant_id).copied().or(request_limits) else {
            return Box::pin(self.inner.call(req));
        };

        let store = Arc::clone(&self.store);
        let window = self.window;
        let key = key_window_key(&tenant_id);
        let charge_cache_hits = self.charge_cache_hits;
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            acquire_key_window(&store, &tenant_id, limits, window).await?;

            let resp = inner.call(req).await?;
            let cache_hit = !charge_cache_hits && current_cache_is_hit();

            match resp {
                LlmResponse::ChatStream(stream) => {
                    let store = Arc::clone(&store);
                    let key = key.clone();
                    let wrapped = observe_stream_usage(stream, move |usage| {
                        let Some(usage) = usage else { return };
                        let tokens = usage.prompt_tokens + usage.completion_tokens;
                        let store = Arc::clone(&store);
                        let key = key.clone();
                        // ~keep The callback is synchronous and may run while an
                        // ~keep abandoned stream drains, so the write outlives it.
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            handle.spawn(async move {
                                if let Err(error) = store.record(&key, tokens, window).await {
                                    tracing::warn!(%error, "key rate limit store: token accounting failed");
                                }
                            });
                        }
                    });
                    Ok(LlmResponse::ChatStream(wrapped))
                }
                other => {
                    if !cache_hit && let Some(usage) = other.usage() {
                        let tokens = usage.prompt_tokens + usage.completion_tokens;
                        if let Err(error) = store.record(&key, tokens, window).await {
                            tracing::warn!(%error, "key rate limit store: token accounting failed");
                        }
                    }
                    Ok(other)
                }
            }
        })
    }
}
