use std::collections::HashMap;

/// Opaque tenant identifier.
///
/// A transparent `String` newtype that implements common traits so it can be
/// used as a `HashMap` key, compared for equality, and serialized.
#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TenantId(pub String);

impl AsRef<str> for TenantId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for TenantId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for TenantId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for TenantId {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

/// Per-key limits a resolver supplied for one request.
///
/// Carried on [`TenantContext::limits`] so the per-key enforcement layers
/// (rate limits, budget) apply a resolver's limits to the key it authenticated,
/// not only to keys listed in the proxy's own configuration.
///
/// A limit left `None` is unlimited, so an absent [`TenantContext::limits`] and
/// a default `RequestLimits` mean the same thing: the request carries no
/// resolver-supplied caps.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct RequestLimits {
    /// Maximum requests per minute for this key.
    pub rpm: Option<u32>,
    /// Maximum tokens per minute for this key.
    pub tpm: Option<u64>,
    /// Spending cap in US dollars for the ledger's budget window.
    pub budget_usd: Option<f64>,
}

impl RequestLimits {
    /// Build a limit set; `None` leaves that dimension unlimited.
    #[must_use]
    pub fn new(rpm: Option<u32>, tpm: Option<u64>, budget_usd: Option<f64>) -> Self {
        Self { rpm, tpm, budget_usd }
    }
}

/// Identity and attributes associated with a single request.
///
/// Carried on [`LlmRequest`][crate::tower::types::LlmRequest] via
/// [`LlmRequest::with_context`] so every Tower layer can read the tenant, the
/// user, the API key and application attributes without re-resolving them from
/// raw credentials.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TenantContext {
    /// Identifies the organisation (tenant) that owns this request.
    pub tenant_id: TenantId,
    /// Optional end-user identifier within the tenant.
    pub user_id: Option<String>,
    /// Optional stable, non-secret identifier for the API key used to
    /// authenticate the request.
    pub key_id: Option<String>,
    /// Per-key limits resolved for this request, when its key resolver
    /// supplied them.
    pub limits: Option<RequestLimits>,
    /// Arbitrary key-value attributes (e.g. `"environment"`, `"region"`).
    pub attributes: HashMap<String, String>,
}

impl TenantContext {
    /// Create a new context for the given tenant with no user or extra attributes.
    pub fn new(tenant_id: impl Into<TenantId>) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            user_id: None,
            key_id: None,
            limits: None,
            attributes: HashMap::new(),
        }
    }

    /// Attach the per-key limits resolved for this request.
    ///
    /// Enforcement layers apply these only to a key their static configuration
    /// does not already cover, so a configured `[[keys]]` entry always wins.
    #[must_use]
    pub fn with_limits(mut self, limits: RequestLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// Attach an end-user identifier to this context.
    #[must_use]
    pub fn with_user_id(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    /// Attach a stable, non-secret API key identifier to this context.
    ///
    /// This must not be the raw credential: layers write it to budgets, metrics
    /// and usage sinks, whose access controls are weaker than the key store's.
    #[must_use]
    pub fn with_key_id(mut self, key_id: impl Into<String>) -> Self {
        self.key_id = Some(key_id.into());
        self
    }

    /// Attach a single key-value attribute.
    #[must_use]
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }
}
