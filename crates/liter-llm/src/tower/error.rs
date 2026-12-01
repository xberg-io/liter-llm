//! Tower-layer error variants for circuit breaker and hedged retry.
//!
//! This file is a staging area for new error variants that workstream 1.A
//! will merge into [`crate::error::LiterLlmError`].  Until that merge lands,
//! these variants convert to [`crate::error::LiterLlmError::InternalError`]
//! via the `From` impls below.

use std::time::Duration;

/// Error produced by [`super::circuit::CircuitLayer`] when the circuit is open.
#[derive(Debug, thiserror::Error)]
#[error("circuit open for provider {provider}: retry after {retry_after:?}")]
#[non_exhaustive]
pub struct CircuitOpenError {
    /// Provider or deployment name.
    pub provider: String,
    /// Suggested retry delay (exponential-backoff computed by the policy).
    pub retry_after: Duration,
}

impl CircuitOpenError {
    /// Build the error for `provider` with the policy's suggested retry delay.
    #[must_use]
    pub fn new(provider: impl Into<String>, retry_after: Duration) -> Self {
        Self {
            provider: provider.into(),
            retry_after,
        }
    }
}

/// Error produced by [`super::hedge::HedgeLayer`] when all attempts are
/// exhausted before any response arrives.
#[derive(Debug, thiserror::Error)]
#[error("all {attempts} hedged attempts exhausted")]
#[non_exhaustive]
pub struct HedgeExhaustedError {
    /// Number of attempts that were launched.
    pub attempts: u32,
}

impl HedgeExhaustedError {
    /// Build the error for a run that launched `attempts` hedged calls.
    #[must_use]
    pub fn new(attempts: u32) -> Self {
        Self { attempts }
    }
}

impl From<CircuitOpenError> for crate::error::LiterLlmError {
    fn from(e: CircuitOpenError) -> Self {
        Self::ServiceUnavailable {
            message: e.to_string(),
            status: 503,
            retry_after: None,
            upstream: None,
        }
    }
}

impl From<HedgeExhaustedError> for crate::error::LiterLlmError {
    fn from(_e: HedgeExhaustedError) -> Self {
        Self::Timeout
    }
}
