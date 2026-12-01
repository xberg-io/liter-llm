//! [`Service`] implementation for [`BudgetLedgerService`].

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;

use tower::Service;

use super::{
    AttemptDispatch, BudgetAdmission, BudgetDimension, BudgetLedger, BudgetLedgerService, BudgetVerdict,
    CostCheckContext, CostRecordContext, Enforcement, Reservation, UnknownCostPolicy, begin_attempt_preflight,
    current_attempt_dispatch, mark_attempt_accounted, mark_attempt_dispatched, provider_of, rejection_error,
    scope_budget_admission, user_id_of,
};
use crate::client::BoxFuture;
use crate::cost;
use crate::cost::PricingSource;
use crate::error::{LiterLlmError, Result};
use crate::tower::cache::observe_cache_state;
use crate::tower::cost::observe_stream_usage;
use crate::tower::types::{LlmRequest, LlmRequestKind, LlmResponse};
use crate::types::{AssistantContent, AssistantPart, ContentPart, Message, Usage, UserContent};

/// Owned per-request attribution captured before the request is handed to the
/// inner service, so it outlives the borrowed [`LlmRequest`].
struct LedgerCallMeta {
    model: String,
    provider: String,
    tenant_id: Option<String>,
    user_id: Option<String>,
    /// The context's key id: a stable, non-secret handle for the API key.
    api_key_id: Option<String>,
    budget_limit_usd: Option<f64>,
}

impl LedgerCallMeta {
    fn from_request(req: &LlmRequest) -> Self {
        let model = req.model().unwrap_or("unknown").to_owned();
        let provider = provider_of(&model).to_owned();
        Self {
            tenant_id: req.tenant_id().map(|t| t.as_ref().to_owned()),
            user_id: user_id_of(req).map(str::to_owned),
            api_key_id: req.context().and_then(|ctx| ctx.key_id.clone()),
            budget_limit_usd: req
                .context()
                .and_then(|ctx| ctx.limits)
                .and_then(|limits| limits.budget_usd),
            model,
            provider,
        }
    }

    fn check_ctx(&self) -> CostCheckContext<'_> {
        CostCheckContext {
            model: &self.model,
            provider: &self.provider,
            tenant_id: self.tenant_id.as_deref(),
            user_id: self.user_id.as_deref(),
            api_key_id: self.api_key_id.as_deref(),
            budget_limit_usd: self.budget_limit_usd,
            timestamp: SystemTime::now(),
        }
    }

    fn record_ctx(&self, usd: f64, usage: &Usage) -> CostRecordContext<'_> {
        CostRecordContext {
            model: &self.model,
            provider: &self.provider,
            tenant_id: self.tenant_id.as_deref(),
            user_id: self.user_id.as_deref(),
            api_key_id: self.api_key_id.as_deref(),
            cost_usd: usd,
            tokens_in: usage.prompt_tokens,
            tokens_out: usage.completion_tokens,
            timestamp: SystemTime::now(),
        }
    }

    /// Cost of `usage` for this request's model, or `None` when the model has
    /// no pricing data.
    fn cost_of(&self, usage: &Usage, pricing: Option<&dyn PricingSource>) -> Option<f64> {
        cost::usage_cost_with_source(pricing, &self.model, usage)
    }

    /// Whether the model resolves to a price, so a call to it can be charged.
    fn is_priced(&self, pricing: Option<&dyn PricingSource>) -> bool {
        cost::model_is_priced(pricing, &self.model)
    }

    /// Attribution for an estimate-only charge (a loser whose usage never arrived).
    fn estimate_ctx(&self, usd: f64) -> CostRecordContext<'_> {
        CostRecordContext {
            model: &self.model,
            provider: &self.provider,
            tenant_id: self.tenant_id.as_deref(),
            user_id: self.user_id.as_deref(),
            api_key_id: self.api_key_id.as_deref(),
            cost_usd: usd,
            tokens_in: 0,
            tokens_out: 0,
            timestamp: SystemTime::now(),
        }
    }
}

/// Map a ledger rejection onto the error returned to the caller.
fn budget_exceeded(reason: String, dimension: &super::BudgetDimension) -> LiterLlmError {
    rejection_error(&reason, dimension)
}

/// The error [`UnknownCostPolicy::Reject`] returns for a model with no price.
fn unknown_cost_rejection(model: &str) -> LiterLlmError {
    LiterLlmError::BudgetExceeded {
        message: format!("unknown cost: model {model} has no pricing entry and the budget policy refuses it"),
        model: Some(model.to_owned()),
    }
}

/// Decide what a pre-flight reservation means for dispatch.
///
/// Returns the deferred denial for a cache-eligible rejection, or an error when
/// rejection must happen before the inner service is invoked.
fn decide_admission(
    reservation: &Option<Reservation>,
    charge_cache_hits: bool,
    defer_cache_admission: bool,
    admission: &BudgetAdmission,
) -> Result<Option<(String, BudgetDimension)>> {
    let Some(reservation) = reservation else {
        return Ok(None);
    };
    let BudgetVerdict::Reject { reason, dimension } = reservation.verdict() else {
        return Ok(None);
    };
    if charge_cache_hits || !defer_cache_admission {
        // ~keep The hit would be charged, or the inner service cannot honour a deferred
        // ~keep denial: reject before invoking it.
        return Err(budget_exceeded(reason.clone(), dimension));
    }
    // ~keep A free cache hit must still be served; only a call that would reach the
    // ~keep provider is refused, by the cache or provider boundary reading this.
    admission.deny(BudgetVerdict::Reject {
        reason: reason.clone(),
        dimension: dimension.clone(),
    });
    Ok(Some((reason.clone(), dimension.clone())))
}

/// Bytes per token assumed when estimating a prompt without loading a tokenizer.
///
/// Loading the real tokenizer can hit the network, which a pre-flight budget
/// check must not do, so [`estimate_request_cost_usd`] approximates instead.
const ESTIMATED_BYTES_PER_TOKEN: u64 = 4;
/// Per-message framing overhead (role, separators, formatting) in tokens.
const ESTIMATED_MESSAGE_OVERHEAD_TOKENS: u64 = 4;
/// Completion tokens assumed when a chat request caps neither `max_tokens` nor
/// `max_completion_tokens`.
const DEFAULT_ESTIMATED_COMPLETION_TOKENS: u64 = 1024;

/// Conservative pre-call cost estimate used to reserve budget headroom.
///
/// Prompt tokens are approximated from the chat text at four bytes per token;
/// completion tokens come from `max_completion_tokens`/`max_tokens`, defaulting
/// to [`DEFAULT_ESTIMATED_COMPLETION_TOKENS`]. Returns `0.0` when the model has
/// no price, matching the record path.
///
/// This is a heuristic, not a proven upper bound, so hard enforcement bounds at
/// most the amount reserved rather than the call's real cost:
///
/// - Only chat requests are estimated. Embedding, image, audio, rerank, search,
///   OCR, moderation and model-list calls reserve nothing and can therefore
///   overshoot a hard limit under concurrency; their cost is recorded after the
///   call like the pre-reservation best-effort path.
/// - Text outside `messages` (tools, images, structured output) is not counted.
/// - A chat request with no `max_tokens`/`max_completion_tokens` reserves
///   [`DEFAULT_ESTIMATED_COMPLETION_TOKENS`], which a longer reply can exceed.
///
/// Set both token caps and use chat requests when strict enforcement matters.
pub(super) fn estimate_request_cost_usd(req: &LlmRequest, pricing: Option<&dyn PricingSource>) -> f64 {
    let (prompt_tokens, completion_tokens) = estimated_tokens(req);
    if prompt_tokens == 0 && completion_tokens == 0 {
        return 0.0;
    }
    let usage = Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens: prompt_tokens.saturating_add(completion_tokens),
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    cost::usage_cost_with_source(pricing, req.model().unwrap_or("unknown"), &usage).unwrap_or(0.0)
}

fn estimated_tokens(req: &LlmRequest) -> (u64, u64) {
    let (LlmRequestKind::Chat(chat) | LlmRequestKind::ChatStream(chat)) = &req.kind else {
        return (0, 0);
    };
    let text_bytes: u64 = chat
        .messages
        .iter()
        .fold(0u64, |total, message| total.saturating_add(message_text_bytes(message)));
    let prompt_tokens = (text_bytes / ESTIMATED_BYTES_PER_TOKEN)
        .saturating_add((chat.messages.len() as u64).saturating_mul(ESTIMATED_MESSAGE_OVERHEAD_TOKENS));
    let completion_tokens = chat
        .max_completion_tokens
        .or(chat.max_tokens)
        .unwrap_or(DEFAULT_ESTIMATED_COMPLETION_TOKENS);
    (prompt_tokens, completion_tokens)
}

fn message_text_bytes(message: &Message) -> u64 {
    match message {
        Message::System(m) => content_text_bytes(&m.content),
        Message::User(m) => content_text_bytes(&m.content),
        Message::Tool(m) => content_text_bytes(&m.content),
        Message::Assistant(m) => m.content.as_ref().map_or(0, assistant_text_bytes),
        Message::Developer(m) => m.content.len() as u64,
        Message::Function(m) => m.content.len() as u64,
    }
}

fn content_text_bytes(content: &UserContent) -> u64 {
    match content {
        UserContent::Text(text) => text.len() as u64,
        UserContent::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text, .. } => text.len() as u64,
                _ => 0,
            })
            .sum(),
    }
}

fn assistant_text_bytes(content: &AssistantContent) -> u64 {
    match content {
        AssistantContent::Text(text) => text.len() as u64,
        AssistantContent::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                AssistantPart::Text { text } => text.len() as u64,
                _ => 0,
            })
            .sum(),
    }
}

/// Owns a call's reservation and discharges it if the call never settles.
///
/// Dropping a future mid-call (caller cancellation, hedge loser) must not leak
/// a hold. A losing hedged attempt that already reached the provider is settled
/// at its estimate instead, through the ledger's atomic hold-to-spend path, so
/// its charge is never briefly invisible to admission. Everything else is
/// released. The release or settlement is spawned on the runtime handle
/// captured when the guard was created, falling back to the current handle if
/// the call is dropped elsewhere. Discharge with [`Self::discharge`] to settle
/// or release explicitly. The captured runtime must outlive the spawned work:
/// drop or cancel in-flight calls before shutting the runtime down.
struct ReservationGuard<L: BudgetLedger> {
    ledger: Arc<L>,
    reservation: Option<Reservation>,
    runtime: Option<tokio::runtime::Handle>,
    dispatch: Option<Arc<AttemptDispatch>>,
}

impl<L: BudgetLedger> ReservationGuard<L> {
    fn new(ledger: Arc<L>, reservation: Reservation) -> Self {
        Self {
            ledger,
            reservation: Some(reservation),
            runtime: tokio::runtime::Handle::try_current().ok(),
            dispatch: current_attempt_dispatch(),
        }
    }

    fn discharge(mut self) -> Reservation {
        self.reservation
            .take()
            .expect("reservation guard is discharged exactly once")
    }

    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        self.runtime.clone()
    }

    /// A dispatched hedged attempt that lost the race and was not selected.
    fn is_loser(&self) -> bool {
        self.dispatch.as_ref().is_some_and(|dispatch| dispatch.is_loser())
    }
}

impl<L: BudgetLedger> Drop for ReservationGuard<L> {
    fn drop(&mut self) {
        let Some(reservation) = self.reservation.take() else {
            return;
        };
        let ledger = Arc::clone(&self.ledger);
        let settle = self
            .dispatch
            .as_ref()
            .is_some_and(|dispatch| dispatch.is_dispatched() && dispatch.race_won());
        // ~keep Drop is not async; spawn it, as the stream settle path does. Prefer the handle
        // ~keep captured on the runtime that created the reservation, so a drop on another
        // ~keep thread still schedules the discharge.
        let discharge = async move {
            if settle {
                ledger.settle(reservation, None, None).await;
            } else {
                ledger.release(reservation).await;
            }
        };
        if let Some(handle) = self
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            handle.spawn(discharge);
        } else {
            tracing::warn!("budget ledger: no Tokio runtime available to discharge a cancelled reservation");
        }
    }
}

/// Run `task` on the current runtime and wait for it.
///
/// Spawning detaches the work from the caller's future: if the caller is
/// cancelled while settlement is in flight, dropping the [`tokio::task::JoinHandle`]
/// no longer cancels the settlement, so a remote ledger still commits the
/// reservation instead of leaking it. The normal path still waits for the task.
async fn run_detached(task: impl Future<Output = ()> + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        // ~keep Dropping the `JoinHandle` when the caller is cancelled detaches the task; a
        // ~keep caller that is still waiting must see an accounting panic, as it did inline.
        if let Err(join_error) = handle.spawn(task).await
            && join_error.is_panic()
        {
            std::panic::resume_unwind(join_error.into_panic());
        }
    } else {
        task.await;
    }
}

/// Cost resolution for one call: the pricing source and the policy for a call
/// that source cannot price.
#[derive(Clone)]
struct CallCosting {
    pricing: Option<Arc<dyn PricingSource>>,
    unknown_cost: UnknownCostPolicy,
}

impl CallCosting {
    /// Observed cost of `usage`, or `None` when the model has no price.
    fn cost_of(&self, meta: &LedgerCallMeta, usage: Option<&Usage>) -> Option<f64> {
        usage.and_then(|usage| meta.cost_of(usage, self.pricing.as_deref()))
    }

    /// The amount to charge when no cost could be observed.
    fn unknown_charge(&self) -> Option<f64> {
        self.unknown_cost.charge_usd()
    }

    /// The amount to reserve before dispatch.
    ///
    /// An unpriced model estimates to zero, which would admit every concurrent
    /// call against the same headroom; hold the configured unknown-call charge
    /// instead so a hard limit cannot be overshot by one charge per call.
    fn reservation_estimate(&self, meta: &LedgerCallMeta, estimate_usd: f64) -> f64 {
        if meta.is_priced(self.pricing.as_deref()) {
            estimate_usd
        } else {
            self.unknown_charge().unwrap_or(estimate_usd)
        }
    }

    /// The refusal a hard `Reject` policy returns for an unpriced model.
    fn reject_unpriced(&self, meta: &LedgerCallMeta, enforcement: Enforcement) -> Option<LiterLlmError> {
        (enforcement == Enforcement::Hard
            && self.unknown_cost == UnknownCostPolicy::Reject
            && !meta.is_priced(self.pricing.as_deref()))
        .then(|| unknown_cost_rejection(&meta.model))
    }
}

/// Settle a call's reservation with the observed cost, or release it when the
/// provider billed nothing (cache hit). Without a reservation — soft
/// enforcement declined the hold — record the cost as before.
///
/// The discharge runs in a spawned task, detached from the caller's future, so
/// cancelling the caller mid-settlement cannot drop a reservation that a remote
/// ledger has already taken.
async fn discharge_call<L: BudgetLedger>(
    ledger: Arc<L>,
    guard: Option<ReservationGuard<L>>,
    meta: LedgerCallMeta,
    usage: Option<Usage>,
    cache_hit: bool,
    costing: CallCosting,
) {
    let cost = if cache_hit {
        None
    } else {
        costing.cost_of(&meta, usage.as_ref())
    };
    // ~keep A cache hit is free: its stored usage was billed to the call that populated it.
    let unknown_charge = if cache_hit { None } else { costing.unknown_charge() };

    let task = async move {
        match guard {
            Some(guard) => {
                // ~keep A successful call with no observed usage is not charged the estimate
                // ~keep under the default policy: that matches the pre-reservation path. A
                // ~keep losing hedge attempt is settled by its guard's drop instead.
                if cache_hit || (cost.is_none() && unknown_charge.is_none()) {
                    ledger.release(guard.discharge()).await;
                } else {
                    ledger.settle(guard.discharge(), cost.or(unknown_charge), usage).await;
                }
            }
            None => {
                if let Some(usd) = cost.or(unknown_charge) {
                    let ctx = match usage.as_ref() {
                        Some(usage) => meta.record_ctx(usd, usage),
                        None => meta.estimate_ctx(usd),
                    };
                    ledger.record(&ctx).await;
                }
            }
        }
    };
    run_detached(task).await;
}

/// Account for a response that reached the provider despite a rejected
/// admission, then return the rejection.
async fn reject_after_response<L: BudgetLedger>(
    ledger: Arc<L>,
    guard: Option<ReservationGuard<L>>,
    meta: LedgerCallMeta,
    resp: Result<LlmResponse>,
    denied: (String, BudgetDimension),
    costing: CallCosting,
) -> Result<LlmResponse> {
    if let Ok(response) = &resp {
        let usage = response.usage().cloned();
        discharge_call(ledger, guard, meta, usage, false, costing).await;
    }
    Err(budget_exceeded(denied.0, &denied.1))
}

/// Wrap a streamed response so its usage is recorded and its reservation
/// settled once the stream completes or is dropped.
fn record_stream_on_completion<L: BudgetLedger>(
    ledger: Arc<L>,
    meta: LedgerCallMeta,
    costing: CallCosting,
    guard: Option<ReservationGuard<L>>,
    resp: LlmResponse,
) -> LlmResponse {
    let LlmResponse::ChatStream(stream) = resp else {
        return resp;
    };
    // ~keep Capture the attempt state and runtime now: the stream may be dropped outside
    // ~keep Tokio or after the hedge selected a winner.
    let dispatch = current_attempt_dispatch();
    let runtime = guard
        .as_ref()
        .and_then(ReservationGuard::runtime)
        .or_else(|| tokio::runtime::Handle::try_current().ok());
    let wrapped = observe_stream_usage(stream, move |usage| {
        // ~keep BudgetLedger is async but this callback runs synchronously inside poll_next; spawn
        // ~keep so recording never blocks the caller draining the stream.
        let settle = async move {
            match guard {
                Some(guard) => {
                    let cost = costing.cost_of(&meta, usage.as_ref());
                    if let Some(usd) = cost.or(costing.unknown_charge()) {
                        ledger.settle(guard.discharge(), Some(usd), usage).await;
                    } else if guard.is_loser() {
                        // ~keep A discarded losing stream that reported no usage still reached
                        // ~keep the provider; settle its held estimate once.
                        ledger.settle(guard.discharge(), None, None).await;
                    } else {
                        // ~keep The selected stream (or a non-hedged call) observed no usage:
                        // ~keep release rather than charge an estimate.
                        ledger.release(guard.discharge()).await;
                    }
                }
                None => {
                    if let Some(usd) = costing.cost_of(&meta, usage.as_ref()).or(costing.unknown_charge()) {
                        let ctx = match usage.as_ref() {
                            Some(usage) => meta.record_ctx(usd, usage),
                            None => meta.estimate_ctx(usd),
                        };
                        ledger.record(&ctx).await;
                    } else if let Some(dispatch) = &dispatch
                        && dispatch.is_loser()
                        && dispatch.policy_estimate() > 0.0
                    {
                        // ~keep Soft mode has no reservation guard; a discarded loser still
                        // ~keep reached the provider, so charge the policy's estimate.
                        let ctx = meta.estimate_ctx(dispatch.policy_estimate());
                        ledger.record(&ctx).await;
                    }
                }
            }
        };
        if let Some(handle) = runtime.clone().or_else(|| tokio::runtime::Handle::try_current().ok()) {
            handle.spawn(settle);
        } else {
            tracing::warn!(
                "budget ledger: no Tokio runtime available to record streamed usage; spend was not recorded"
            );
        }
    });
    LlmResponse::ChatStream(wrapped)
}

impl<L, S> Service<LlmRequest> for BudgetLedgerService<L, S>
where
    L: BudgetLedger,
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: LlmRequest) -> Self::Future {
        let meta = LedgerCallMeta::from_request(&req);
        let ledger = Arc::clone(&self.ledger);
        let enforcement = self.enforcement;
        let charge_cache_hits = self.charge_cache_hits;
        let defer_cache_admission = self.defer_cache_admission;
        let costing = CallCosting {
            pricing: self.pricing.clone(),
            unknown_cost: self.unknown_cost,
        };
        let request_estimate = estimate_request_cost_usd(&req, self.pricing.as_deref());
        let estimate_usd = costing.reservation_estimate(&meta, request_estimate);

        // ~keep The pre-flight reservation is async (ledger-backed), so it must run inside the returned
        // ~keep future, before `inner.call(req)`. Consume the polled-ready instance and leave a fresh
        // ~keep standby clone, matching the Tower contract other layers in this crate follow.
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            // ~keep A hedged attempt that is cancelled while this reservation is pending never
            // ~keep reaches the provider, so the hedge layer must not charge it an estimate.
            begin_attempt_preflight();
            if let Some(err) = costing.reject_unpriced(&meta, enforcement) {
                return Err(err);
            }
            let admission = Arc::new(BudgetAdmission::default());
            // ~keep Soft enforcement never blocked dispatch on the ledger before reservations
            // ~keep existed; do not start waiting on a legacy ledger's `check` now. Hard mode
            // ~keep still awaits admission before dispatch.
            let reservation = if enforcement == Enforcement::Hard {
                Some(ledger.reserve(&meta.check_ctx(), estimate_usd).await)
            } else {
                None
            };

            let denied = decide_admission(&reservation, charge_cache_hits, defer_cache_admission, &admission)?;
            let mut guard = reservation
                .filter(|reservation| !reservation.is_rejected())
                .map(|reservation| ReservationGuard::new(Arc::clone(&ledger), reservation));
            if guard.is_some() {
                // ~keep The guard owns settlement; a soft-mode attempt has no guard and its
                // ~keep post-call record is marked as accounted below.
                mark_attempt_accounted();
            }

            // ~keep Default for stacks without a cache: the attempt is about to reach its
            // ~keep provider. A cache layer clears this while it looks up, then sets it again
            // ~keep only before forwarding a miss.
            mark_attempt_dispatched();
            let (resp, served_from_cache) =
                scope_budget_admission(Arc::clone(&admission), observe_cache_state(inner.call(req))).await;
            // ~keep A hit carries the usage stored with the cache entry, which no provider
            // ~keep call billed; recording it again would drain budget and tpm per hit.
            let cache_hit = served_from_cache && !charge_cache_hits;

            if let Some(denied) = denied
                && !cache_hit
            {
                return reject_after_response(ledger, guard.take(), meta, resp, denied, costing).await;
            }

            // ~keep Dropping `guard` here discharges the hold for a failed call.
            let resp = resp?;
            // ~keep The response path now owns the charge: a soft-mode record task must not be
            // ~keep accompanied by an estimated hedge settlement for the same attempt.
            mark_attempt_accounted();

            if matches!(resp, LlmResponse::ChatStream(_)) {
                return Ok(record_stream_on_completion(ledger, meta, costing, guard.take(), resp));
            }

            let usage = resp.usage().cloned();
            discharge_call(Arc::clone(&ledger), guard.take(), meta, usage, cache_hit, costing).await;
            Ok(resp)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tower::tests_common::{CACHE_PRICED_MODEL, CACHE_PRICED_USAGE_COST, cache_priced_usage, chat_req};

    /// The ledger layer prices cache reads and writes through the same path as
    /// every other layer, so its recorded cost includes the cache-write
    /// surcharge.
    #[test]
    fn cost_of_prices_cache_creation_tokens() {
        let req = LlmRequest::Chat(chat_req(CACHE_PRICED_MODEL));
        let meta = LedgerCallMeta::from_request(&req);

        let usd = meta
            .cost_of(&cache_priced_usage(), None)
            .expect("the fixture model must have pricing");
        assert!(
            (usd - CACHE_PRICED_USAGE_COST).abs() < 1e-12,
            "expected {}, got {usd}",
            CACHE_PRICED_USAGE_COST
        );
    }
}
