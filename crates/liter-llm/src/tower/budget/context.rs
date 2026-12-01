//! Constructors for the pre-flight and post-call budget ledger contexts.

use std::time::SystemTime;

/// Contextual metadata passed to [`super::BudgetLedger::record`] after a successful
/// completion.
#[non_exhaustive]
pub struct CostRecordContext<'a> {
    /// The model name (e.g. `"gpt-4"`).
    pub model: &'a str,
    /// The provider name (e.g. `"openai"`).
    pub provider: &'a str,
    /// Optional organisation / tenant identifier.
    pub tenant_id: Option<&'a str>,
    /// Optional end-user identifier.
    pub user_id: Option<&'a str>,
    /// Optional API-key identifier (not the raw secret — an opaque handle).
    pub api_key_id: Option<&'a str>,
    /// Actual cost of this call in US dollars.
    pub cost_usd: f64,
    /// Number of prompt (input) tokens consumed.
    pub tokens_in: u64,
    /// Number of completion (output) tokens consumed.
    pub tokens_out: u64,
    /// Wall-clock time at which the response was received.
    pub timestamp: SystemTime,
}

/// Contextual metadata passed to [`super::BudgetLedger::check`] before a call is
/// dispatched.  Identical to [`CostRecordContext`] except that `cost_usd`,
/// `tokens_in`, and `tokens_out` are not yet known.
#[non_exhaustive]
pub struct CostCheckContext<'a> {
    /// The model name (e.g. `"gpt-4"`).
    pub model: &'a str,
    /// The provider name (e.g. `"openai"`).
    pub provider: &'a str,
    /// Optional organisation / tenant identifier.
    pub tenant_id: Option<&'a str>,
    /// Optional end-user identifier.
    pub user_id: Option<&'a str>,
    /// Optional API-key identifier (not the raw secret — an opaque handle).
    pub api_key_id: Option<&'a str>,
    /// Per-request spending cap in USD from the request's key resolver, applied
    /// to `api_key_id` when present, else the tenant. Configured limits win.
    pub budget_limit_usd: Option<f64>,
    /// Wall-clock time at which the pre-flight check is performed.
    pub timestamp: SystemTime,
}

impl<'a> CostCheckContext<'a> {
    /// Build a check context for `model` and `provider` at `timestamp`.
    ///
    /// Tenant, user and key identifiers stay unset; assign the public fields
    /// (or the matching `with_*` builders) when the ledger needs them.
    #[must_use]
    pub fn new(model: &'a str, provider: &'a str, timestamp: SystemTime) -> Self {
        Self {
            model,
            provider,
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            budget_limit_usd: None,
            timestamp,
        }
    }

    /// Attribute the call to a tenant, user and API-key identifier.
    #[must_use]
    pub fn with_identities(
        mut self,
        tenant_id: Option<&'a str>,
        user_id: Option<&'a str>,
        api_key_id: Option<&'a str>,
    ) -> Self {
        self.tenant_id = tenant_id;
        self.user_id = user_id;
        self.api_key_id = api_key_id;
        self
    }

    /// Apply the request's resolver-supplied spending cap.
    #[must_use]
    pub fn with_budget_limit_usd(mut self, budget_limit_usd: Option<f64>) -> Self {
        self.budget_limit_usd = budget_limit_usd;
        self
    }
}

impl<'a> CostRecordContext<'a> {
    /// Build a record context for `model` and `provider` at `timestamp`.
    ///
    /// Tenant, user and key identifiers, cost and token counts stay unset;
    /// assign the public fields when the ledger needs them.
    #[must_use]
    pub fn new(model: &'a str, provider: &'a str, timestamp: SystemTime) -> Self {
        Self {
            model,
            provider,
            tenant_id: None,
            user_id: None,
            api_key_id: None,
            cost_usd: 0.0,
            tokens_in: 0,
            tokens_out: 0,
            timestamp,
        }
    }

    /// Attribute the call to a tenant, user and API-key identifier.
    #[must_use]
    pub fn with_identities(
        mut self,
        tenant_id: Option<&'a str>,
        user_id: Option<&'a str>,
        api_key_id: Option<&'a str>,
    ) -> Self {
        self.tenant_id = tenant_id;
        self.user_id = user_id;
        self.api_key_id = api_key_id;
        self
    }

    /// Record the call's cost and token usage.
    #[must_use]
    pub fn with_usage(mut self, cost_usd: f64, tokens_in: u64, tokens_out: u64) -> Self {
        self.cost_usd = cost_usd;
        self.tokens_in = tokens_in;
        self.tokens_out = tokens_out;
        self
    }
}
