//! Guardrail plugin system for liter-llm.
//!
//! Provides a vendor-neutral, trait-based plugin system for content filtering,
//! safety checks, and policy enforcement across all LLM request/response stages.
//!
//! # Architecture
//!
//! - [`Guardrail`] — the core trait that every plugin must implement.
//! - [`GuardrailStage`] — the lifecycle stage at which a guardrail runs.
//! - [`GuardrailContext`] — the payload passed to each guardrail check.
//! - [`GuardrailDecision`] — the outcome: allow, block, or mutate.
//! - [`GuardrailRegistry`] — ordered registry; first `Block` short-circuits.
//!
//! # Vendor neutrality
//!
//! No vendor-specific guardrails (Presidio, Lakera, Bedrock Guardrails) ship
//! in this module. Users plug their own implementations via the [`Guardrail`]
//! trait into a local [`GuardrailRegistry`], which
//! `tower::guardrail::GuardrailLayer::with_registry` enforces. The
//! process-global registry functions are deprecated.
//!
//! # Example
//!
//! ```rust,ignore
//! use std::sync::Arc;
//! use liter_llm::guardrail::{GuardrailRegistry, builtin::DenyListGuardrail};
//!
//! let mut registry = GuardrailRegistry::new();
//! registry.register(Arc::new(DenyListGuardrail::new(
//!     "blocked-tenants",
//!     ["tenant-evil"].into_iter().map(String::from).collect(),
//!     "tenant_id",
//! )));
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

pub mod builtin;
#[cfg(feature = "guardrail-cel")]
pub mod cel;
pub mod registry;
#[cfg(test)]
mod tests;

pub use registry::GuardrailRegistry;

/// Core trait for all guardrail implementations.
///
/// Implement this trait to create a guardrail plugin. All implementations must
/// be `Send + Sync + 'static` to support concurrent request handling.
///
/// Vendor-specific guardrails (Presidio, Lakera, Bedrock Guardrails) are
/// intentionally excluded from this crate. Users plug them in via this trait.
#[cfg_attr(alef, alef(skip))]
pub trait Guardrail: Send + Sync + 'static {
    /// Human-readable identifier used in logs and metrics.
    ///
    /// Must be `'static` so it can be used as a metric label without allocation.
    fn name(&self) -> &'static str;

    /// The stages at which this guardrail can run.
    ///
    /// The guardrail will only be invoked at stages listed here.
    /// Returning an empty slice is valid (the guardrail never fires).
    fn supported_stages(&self) -> &'static [GuardrailStage];

    /// Run the guardrail check at the given stage with the provided context.
    ///
    /// Return [`GuardrailDecision::Allow`] to pass through, [`GuardrailDecision::Block`]
    /// to short-circuit with a rejection, or [`GuardrailDecision::Mutate`] to rewrite
    /// the payload (for redaction use cases).
    ///
    /// For [`GuardrailStage::OutputChunk`] implementations, this is called once
    /// per streamed choice that carries new text. `ctx.chunk`,
    /// `ctx.chunk_tool_calls` and `ctx.chunk_reasoning` each hold a bounded
    /// window ending at this chunk, so a phrase split across chunks is visible.
    /// A `Mutate` may rewrite only the content delta of the current chunk:
    /// text already forwarded cannot be recalled, and a mutation that would
    /// rewrite it fails the stream closed.
    fn check<'a>(
        &'a self,
        stage: GuardrailStage,
        ctx: &'a GuardrailContext<'a>,
    ) -> Pin<Box<dyn Future<Output = GuardrailDecision> + Send + 'a>>;
}

/// The lifecycle stage at which a guardrail runs.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GuardrailStage {
    /// The outgoing prompt / request, before forwarding to the upstream provider.
    Input,
    /// The full response from the upstream provider (non-streaming).
    Output,
    /// A streamed response, evaluated once per choice that carries new text.
    /// Guardrails here may block the stream or mutate the current chunk.
    OutputChunk,
}

/// Per-call context passed to every guardrail check.
///
/// At `Input` stage: `request` is populated, `response` and the `chunk_*`
/// fields are `None`.
/// At `Output` stage: both `request` and `response` are populated, the
/// `chunk_*` fields are `None`.
/// At `OutputChunk` stage: `request` is populated, `response` is `None` (the
/// full response is not yet available) and each non-`None` `chunk_*` field
/// holds a bounded window of recent streamed text ending at this chunk.
#[cfg_attr(alef, alef(skip))]
#[non_exhaustive]
pub struct GuardrailContext<'a> {
    /// The full JSON request body sent to the provider.
    pub request: &'a serde_json::Value,
    /// The full JSON response body received from the provider (`Output` stage only).
    pub response: Option<&'a serde_json::Value>,
    /// The buffered tail plus the new content text of the current streaming
    /// chunk (`OutputChunk` stage only).
    pub chunk: Option<&'a str>,
    /// The buffered tail plus the new tool-call argument fragments of the
    /// current streaming chunk (`OutputChunk` stage only).
    pub chunk_tool_calls: Option<&'a str>,
    /// The buffered tail plus the new reasoning/thinking text of the current
    /// streaming chunk (`OutputChunk` stage only).
    pub chunk_reasoning: Option<&'a str>,
    /// Per-call metadata tags such as `user_id`, `tenant_id`, and `route`.
    /// Populated by the caller (e.g., the Tower layer or the application).
    pub metadata: &'a HashMap<String, String>,
}

impl<'a> GuardrailContext<'a> {
    /// Build an `Input`-stage context with no response or streaming fields.
    ///
    /// Attach the fields a later stage needs through [`Self::with_response`],
    /// [`Self::with_chunk`], [`Self::with_chunk_tool_calls`] and
    /// [`Self::with_chunk_reasoning`].
    #[must_use]
    pub fn new(request: &'a serde_json::Value, metadata: &'a HashMap<String, String>) -> Self {
        Self {
            request,
            response: None,
            chunk: None,
            chunk_tool_calls: None,
            chunk_reasoning: None,
            metadata,
        }
    }

    /// Attach the full response body for an `Output`-stage check.
    #[must_use]
    pub fn with_response(mut self, response: Option<&'a serde_json::Value>) -> Self {
        self.response = response;
        self
    }

    /// Attach the current chunk's text for an `OutputChunk`-stage check.
    #[must_use]
    pub fn with_chunk(mut self, chunk: Option<&'a str>) -> Self {
        self.chunk = chunk;
        self
    }

    /// Attach the current chunk's tool-call argument fragments.
    #[must_use]
    pub fn with_chunk_tool_calls(mut self, chunk_tool_calls: Option<&'a str>) -> Self {
        self.chunk_tool_calls = chunk_tool_calls;
        self
    }

    /// Attach the current chunk's reasoning text.
    #[must_use]
    pub fn with_chunk_reasoning(mut self, chunk_reasoning: Option<&'a str>) -> Self {
        self.chunk_reasoning = chunk_reasoning;
        self
    }

    /// Every streamed text field present at the `OutputChunk` stage.
    ///
    /// Content, tool-call arguments and reasoning text are kept as separate
    /// fields so a guardrail can tell them apart; this iterator is for checks
    /// that simply scan all streamed text (for example a regex block rule). ~keep
    pub fn chunk_text_fields(&self) -> impl Iterator<Item = &'a str> + '_ {
        [self.chunk, self.chunk_tool_calls, self.chunk_reasoning]
            .into_iter()
            .flatten()
    }
}

/// The outcome of a guardrail check.
#[cfg_attr(alef, alef(skip))]
#[derive(Debug)]
#[non_exhaustive]
pub enum GuardrailDecision {
    /// The check passed. Continue to the next guardrail or to the inner service.
    Allow,
    /// The check failed. Short-circuit the request/response with this reason.
    ///
    /// `code` should be ≥ 1000 to avoid collision with HTTP status codes and
    /// to facilitate cross-language error mapping.
    Block {
        /// Human-readable explanation of why the request/response was blocked.
        reason: String,
        /// Numeric error code (≥ 1000) for programmatic handling and FFI mapping.
        code: u32,
    },
    /// Rewrite the payload. The provided `new_payload` replaces the original
    /// `request` or `response` before it reaches the next stage.
    ///
    /// For `OutputChunk` stage: `new_payload` replaces the chunk content.
    Mutate {
        /// The replacement JSON payload.
        new_payload: serde_json::Value,
    },
}

impl GuardrailDecision {
    /// Returns `true` if this decision blocks the request/response.
    #[must_use]
    pub fn is_block(&self) -> bool {
        matches!(self, Self::Block { .. })
    }

    /// Returns `true` if this decision allows the request/response through.
    #[must_use]
    pub fn is_allow(&self) -> bool {
        matches!(self, Self::Allow)
    }
}
