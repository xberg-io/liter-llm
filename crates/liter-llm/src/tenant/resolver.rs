use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use super::context::TenantId;

/// A resolved virtual-key record returned by [`KeyResolver::resolve`].
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[non_exhaustive]
pub struct ResolvedKey {
    /// Tenant this key belongs to.
    pub tenant_id: TenantId,
    /// Optional stable, non-secret identifier for this key.
    ///
    /// Resolvers that know a key's configured id can supply it so budgets,
    /// metrics and usage events can attribute per-key spend. Omitted by
    /// resolvers that have no id; existing serialized records still load.
    #[serde(default)]
    pub key_id: Option<String>,
    /// Model names this key may access.  Empty means unrestricted.
    pub allowed_models: Vec<String>,
    /// Maximum requests per minute for this key.  `None` means unlimited.
    ///
    /// The proxy applies this only when the key is not already configured in
    /// its own `[[keys]]` list, so an injected resolver's keys get the same
    /// rate enforcement as configured ones.
    #[serde(default)]
    pub rpm: Option<u32>,
    /// Maximum tokens per minute for this key.  `None` means unlimited.
    #[serde(default)]
    pub tpm: Option<u64>,
    /// Optional per-period spending cap.
    ///
    /// The proxy enforces it as USD against its per-key budget window, a
    /// sliding 30-day approximation by default (see
    /// `ProxyServer::with_budget_window`). `currency` is informational.
    pub monthly_budget: Option<rust_decimal::Decimal>,
    /// ISO-4217 currency code for `monthly_budget`, e.g. `"EUR"`.
    pub currency: Option<String>,
    /// Arbitrary key-value metadata (e.g. `"tier"`, `"label"`).
    pub metadata: HashMap<String, String>,
    /// Whether the key is currently active.
    pub active: bool,
}

impl ResolvedKey {
    /// Build an unrestricted, active key for `tenant_id`.
    ///
    /// No model allow-list, no rate limits, no budget and no metadata; assign
    /// the public fields (or the `with_*` builders) for a narrower key.
    #[must_use]
    pub fn new(tenant_id: impl Into<TenantId>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            key_id: None,
            allowed_models: Vec::new(),
            rpm: None,
            tpm: None,
            monthly_budget: None,
            currency: None,
            metadata: HashMap::new(),
            active: true,
        }
    }

    /// Set the stable, non-secret key identifier.
    #[must_use]
    pub fn with_key_id(mut self, key_id: Option<String>) -> Self {
        self.key_id = key_id;
        self
    }

    /// Restrict the key to the listed models.
    #[must_use]
    pub fn with_allowed_models(mut self, allowed_models: Vec<String>) -> Self {
        self.allowed_models = allowed_models;
        self
    }

    /// Set the per-minute request and token limits.
    #[must_use]
    pub fn with_limits(mut self, rpm: Option<u32>, tpm: Option<u64>) -> Self {
        self.rpm = rpm;
        self.tpm = tpm;
        self
    }

    /// Set the per-period spending cap and its currency.
    #[must_use]
    pub fn with_monthly_budget(
        mut self,
        monthly_budget: Option<rust_decimal::Decimal>,
        currency: Option<String>,
    ) -> Self {
        self.monthly_budget = monthly_budget;
        self.currency = currency;
        self
    }

    /// Replace the arbitrary key-value metadata.
    #[must_use]
    pub fn with_metadata(mut self, metadata: HashMap<String, String>) -> Self {
        self.metadata = metadata;
        self
    }

    /// Mark the key active or inactive.
    #[must_use]
    pub fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
}

/// Errors returned by [`KeyResolver::resolve`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KeyResolverError {
    /// No key matching the supplied token exists.
    #[error("api key not found")]
    NotFound,
    /// The key exists but has been deactivated.
    #[error("api key is inactive")]
    Inactive,
    /// A backend-specific error prevented resolution.
    #[error("key resolver backend error: {0}")]
    Backend(String),
}

/// Resolves a raw API token to a [`ResolvedKey`].
///
/// Implement this trait to plug in a database-backed, remote, or in-process
/// key store.  The built-in implementation is [`super::InMemoryKeyResolver`].
///
/// All methods return `Pin<Box<dyn Future… + 'static>>` so the returned future
/// can be stored or spawned onto a Tokio executor without borrowing `self`.
/// The trait itself requires `'static` ownership; implement via `Arc<Self>` if
/// you need shared ownership across call sites.
pub trait KeyResolver: Send + Sync + 'static {
    /// Resolve `api_key` to its associated [`ResolvedKey`].
    ///
    /// Takes `api_key` by value so the returned future is `'static` and can be
    /// spawned onto a Tokio task or stored without borrowing the resolver.
    ///
    /// Returns [`KeyResolverError::NotFound`] when no record matches,
    /// [`KeyResolverError::Inactive`] when the record exists but
    /// `active == false`.
    fn resolve(
        &self,
        api_key: String,
    ) -> Pin<Box<dyn Future<Output = Result<ResolvedKey, KeyResolverError>> + Send + 'static>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenant::InMemoryKeyResolver;

    /// Compile-time assertion: the future returned by `InMemoryKeyResolver::resolve`
    /// is `Send + 'static` and can be stored or spawned without borrowing the resolver.
    #[allow(dead_code)]
    fn _assert_future_is_static_send<T: Future + Send + 'static>(_: T) {}

    #[allow(dead_code)]
    fn _check_resolve_future_bounds(resolver: &InMemoryKeyResolver) {
        _assert_future_is_static_send(resolver.resolve("sk-test".to_owned()));
    }
}
