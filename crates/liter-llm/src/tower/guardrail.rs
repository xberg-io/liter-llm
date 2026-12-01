//! Tower middleware layer that enforces guardrail checks at each request stage.
//!
//! [`GuardrailLayer`] wraps any [`Service<LlmRequest>`] and runs the registered
//! guardrails at three lifecycle points:
//!
//! - **`Input`** — before forwarding the request to the inner service. A
//!   `Block` decision returns [`LiterLlmError::HookRejected`] immediately;
//!   `Mutate` rewrites the request that is forwarded.
//! - **`Output`** — after the inner service returns a non-streaming response.
//!   A `Block` decision returns an error; `Mutate` replaces the response JSON.
//! - **`OutputChunk`** — for each streamed choice that carries new text. The
//!   stage inspects a bounded window of recent content, tool-call argument and
//!   reasoning text ending at the current chunk, so a phrase split across
//!   chunks is visible. A `Block` decision terminates the stream; `Mutate`
//!   rewrites only the content delta of the current chunk.
//!
//! # Example
//!
//! ```rust,ignore
//! use std::sync::Arc;
//! use liter_llm::guardrail::registry::GuardrailRegistry;
//! use liter_llm::tower::guardrail::GuardrailLayer;
//! use tower::ServiceBuilder;
//!
//! let registry = Arc::new(GuardrailRegistry::new());
//! let service = ServiceBuilder::new()
//!     .layer(GuardrailLayer::new(registry, Default::default()))
//!     .service(inner_service);
//! ```

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_core::Stream;
use tower::Layer;
use tower::Service;

use crate::client::{BoxFuture, BoxStream};
use crate::error::{LiterLlmError, Result};
use crate::guardrail::registry::GuardrailRegistry;
use crate::guardrail::{GuardrailContext, GuardrailDecision, GuardrailStage};
use crate::types::{ChatCompletionChunk, StreamChoice};

use super::types::{LlmRequest, LlmRequestKind, LlmResponse};

/// Serialize a guardrail-inspectable response body, failing closed.
///
/// ~keep A response that cannot be serialized is treated as blocked rather
/// ~keep than passed through unchecked: silently falling back to `Ok(response)`
/// ~keep here would let arbitrary un-inspected content reach the caller
/// ~keep whenever a response happens to serialize badly, defeating the
/// ~keep purpose of the Output guardrail stage.
fn serialize_for_guardrail<T: serde::Serialize>(value: &T) -> Result<serde_json::Value> {
    serde_json::to_value(value).map_err(|e| LiterLlmError::InternalError {
        message: format!("guardrail: failed to serialize response for output-stage inspection: {e}"),
    })
}

/// Build the JSON payload the `Input` guardrail stage inspects.
///
/// `LlmRequest` serializes as its `kind` alone, so this is the provider
/// payload only — `tenant_id` and `idempotency_key` are never shown to a
/// guardrail and so can never be rewritten by one. ~keep
fn request_to_guardrail_json(request: &LlmRequest) -> Result<serde_json::Value> {
    serde_json::to_value(request).map_err(|e| LiterLlmError::InternalError {
        message: format!("guardrail: failed to serialize request: {e}"),
    })
}

/// `GuardrailContext::metadata` key carrying the request's tenant identity.
///
/// ~keep Part of the guardrail public contract: `AllowListGuardrail` /
/// ~keep `DenyListGuardrail` configured on this field name rely on it being
/// ~keep populated whenever `LlmRequest::tenant_id()` is set. Renaming this
/// ~keep constant is a breaking change for any deployed guardrail expression.
/// ~keep Exported so a caller that assembles the context itself — the proxy's realtime
/// ~keep relay proxies raw frames and has no `LlmRequest` to derive one from — uses this
/// ~keep exact key rather than its own copy of the string. Two spellings would make a
/// ~keep configured deny-list live on one path and silently dead on the other.
pub const TENANT_ID_METADATA_KEY: &str = "tenant_id";

/// Merge the layer's static metadata with per-call facts derived from `request`.
///
/// ~keep Only `tenant_id` is populated from the request today. `model` and
/// ~keep `user` were considered and rejected: `LlmRequest::model()` returns
/// ~keep `None` for `ListModels`, and the provider-level `user` field exists on
/// ~keep only some request kinds — either one would be structurally absent for
/// ~keep some request shapes rather than merely unset by the caller, which
/// ~keep reproduces the exact fail-open/fail-closed ambiguity this fix closes
/// ~keep for `tenant_id`, just triggered by request shape instead of caller
/// ~keep omission. Both remain fully inspectable by content-based guardrails
/// ~keep (Regex, LengthCap, CEL) via `ctx.request`, so there is no coverage gap
/// ~keep in leaving them out of `metadata`. `idempotency_key` is excluded as a
/// ~keep matter of policy: it is an infra-only dedup token with no bearing on
/// ~keep content or identity, already deliberately kept out of the guardrail's
/// ~keep view of the request by `request_to_guardrail_json`.
///
/// ~keep Static (layer-configured) values always win on key collision: an
/// ~keep operator who set a key via `GuardrailLayer::new`'s metadata map made a
/// ~keep deliberate choice that per-call plumbing must not silently override.
/// ~keep The collision is still surfaced via a WARN trace event rather than
/// ~keep swallowed, so a static default that unexpectedly shadows a real
/// ~keep per-call fact is diagnosable instead of silently wrong — the same
/// ~keep failure mode this function exists to close for `tenant_id` itself.
///
/// Returns the layer's `Arc` unchanged, without allocating, whenever the
/// request contributes no per-call facts (no `tenant_id` set) or the one fact
/// it contributes collides with an existing static key.
fn build_call_metadata(
    layer_metadata: &Arc<HashMap<String, String>>,
    request: &LlmRequest,
) -> Arc<HashMap<String, String>> {
    let Some(tenant_id) = request.tenant_id() else {
        return Arc::clone(layer_metadata);
    };

    if layer_metadata.contains_key(TENANT_ID_METADATA_KEY) {
        tracing::warn!(
            metadata_key = TENANT_ID_METADATA_KEY,
            "guardrail: static per-layer metadata already defines this key; discarding the per-call value"
        );
        return Arc::clone(layer_metadata);
    }

    let mut merged = (**layer_metadata).clone();
    merged.insert(TENANT_ID_METADATA_KEY.to_owned(), tenant_id.as_ref().to_owned());
    Arc::new(merged)
}

/// Apply an `Input`-stage `Mutate` decision to the request.
///
/// ~keep Fails closed. Forwarding the original request when the replacement
/// ~keep cannot be applied is how a redaction guardrail comes to leak exactly
/// ~keep the content it was installed to remove, so a payload that does not
/// ~keep deserialize aborts the request instead.
///
/// ~keep The operation type is pinned to the original: a guardrail may rewrite
/// ~keep the payload of the call being made, not turn a chat completion into a
/// ~keep different operation. `tenant_id`, the identity context and
/// ~keep `idempotency_key` are carried over from the original for the same reason.
fn apply_request_mutation(request: LlmRequest, new_payload: serde_json::Value) -> Result<LlmRequest> {
    let mutated: LlmRequestKind = serde_json::from_value(new_payload).map_err(|e| LiterLlmError::InternalError {
        message: format!("guardrail: Input stage Mutate payload is not a valid request: {e}"),
    })?;

    if std::mem::discriminant(&mutated) != std::mem::discriminant(&request.kind) {
        return Err(LiterLlmError::InternalError {
            message: "guardrail: Input stage Mutate payload changed the operation type".to_owned(),
        });
    }

    Ok(request.replace_kind(mutated))
}

/// Apply an `Output`-stage `Mutate` decision to the response.
///
/// Deserializes into the same variant the original response carried, and fails
/// closed for the same reason as [`apply_request_mutation`]. ~keep
fn apply_response_mutation(response: LlmResponse, new_payload: serde_json::Value) -> Result<LlmResponse> {
    fn parse<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> Result<T> {
        serde_json::from_value(value).map_err(|e| LiterLlmError::InternalError {
            message: format!("guardrail: Output stage Mutate payload is not a valid response: {e}"),
        })
    }

    match response {
        LlmResponse::Chat(_) => parse(new_payload).map(LlmResponse::Chat),
        LlmResponse::Embed(_) => parse(new_payload).map(LlmResponse::Embed),
        LlmResponse::ListModels(_) => parse(new_payload).map(LlmResponse::ListModels),
        LlmResponse::ImageGenerate(_) => parse(new_payload).map(LlmResponse::ImageGenerate),
        LlmResponse::Transcribe(_) => parse(new_payload).map(LlmResponse::Transcribe),
        LlmResponse::Moderate(_) => parse(new_payload).map(LlmResponse::Moderate),
        LlmResponse::Rerank(_) => parse(new_payload).map(LlmResponse::Rerank),
        LlmResponse::Search(_) => parse(new_payload).map(LlmResponse::Search),
        LlmResponse::Ocr(_) => parse(new_payload).map(LlmResponse::Ocr),
        // ~keep Speech is inspected as a synthetic {"byte_len": N} summary rather than
        // ~keep the audio itself, so there is no payload a guardrail could rewrite;
        // ~keep ChatStream is guarded per-chunk and never reaches the Output stage.
        LlmResponse::Speech(_) | LlmResponse::ChatStream(_) => Err(LiterLlmError::InternalError {
            message: "guardrail: Output stage Mutate is not supported for this response type".to_owned(),
        }),
    }
}

/// Build the JSON payload the `Output` guardrail stage inspects for a given
/// response, or `None` when no aggregate body is available yet to inspect.
fn response_to_guardrail_json(response: &LlmResponse) -> Result<Option<serde_json::Value>> {
    match response {
        LlmResponse::Chat(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Embed(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::ListModels(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::ImageGenerate(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Transcribe(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Moderate(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Rerank(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Search(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Ocr(r) => serialize_for_guardrail(r).map(Some),
        LlmResponse::Speech(audio_bytes) => Ok(Some(serde_json::json!({
            // ~keep Speech returns raw audio bytes, not a serializable struct.
            // ~keep Emitting the bytes verbatim would blow up the guardrail
            // ~keep payload; exposing the length is still enough for e.g.
            // ~keep length-cap guardrails to act on.
            "byte_len": audio_bytes.len(),
        }))),
        LlmResponse::ChatStream(_) => Ok(None),
    }
}

/// Default number of recent streamed characters retained per choice and field.
pub const DEFAULT_STREAM_BUFFER_CHARS: usize = 256;

/// Upper bound for [`GuardrailLayer::with_stream_buffer_chars`].
pub const MAX_STREAM_BUFFER_CHARS: usize = 8192;

/// A character-bounded window of recently streamed text for one field.
#[derive(Default)]
struct SlidingBuffer {
    text: String,
}

impl SlidingBuffer {
    /// Append `delta`, store at most `capacity` trailing characters, and return
    /// the full inspection window (retained history plus all of `delta`).
    ///
    /// Trimming uses character boundaries, not byte offsets, so it never splits
    /// a UTF-8 scalar value. ~keep
    fn push(&mut self, delta: &str, capacity: usize) -> String {
        self.text.push_str(delta);
        // ~keep The current chunk is inspected in full: only the *history*
        // ~keep is bounded, so a delta larger than `capacity` still has all of
        // ~keep its text checked. The retained buffer keeps the trailing window.
        let window = self.text.clone();
        self.trim(capacity);
        window
    }

    /// Replace the current delta (everything after `prefix`) with the text the
    /// caller will actually receive.
    ///
    /// ~keep Keeps the window in step with what was forwarded: without this a
    /// ~keep redacted chunk would stay unredacted in the buffer, re-match on
    /// ~keep the next chunk, and fail closed even though the leak was removed.
    fn replace_suffix(&mut self, prefix: &str, replacement: &str, capacity: usize) {
        self.text.clear();
        self.text.push_str(prefix);
        self.text.push_str(replacement);
        self.trim(capacity);
    }

    fn trim(&mut self, capacity: usize) {
        let excess = self.text.chars().count().saturating_sub(capacity);
        if excess > 0
            && let Some((cut, _)) = self.text.char_indices().nth(excess)
        {
            self.text.drain(..cut);
        }
    }
}

/// Per-choice sliding buffers for every streamed text field.
#[derive(Default)]
struct ChoiceBuffers {
    choices: HashMap<u32, ChoiceBuffer>,
}

#[derive(Default)]
struct ChoiceBuffer {
    content: SlidingBuffer,
    reasoning: SlidingBuffer,
    tool_args: BTreeMap<u32, SlidingBuffer>,
}

/// The inspection windows produced for one streamed choice.
struct ChoiceInspection {
    /// Content window and the byte length of the already-forwarded prefix.
    content: Option<(String, usize)>,
    reasoning: Option<String>,
    tool_calls: Option<String>,
}

impl ChoiceInspection {
    fn is_empty(&self) -> bool {
        self.content.is_none() && self.reasoning.is_none() && self.tool_calls.is_none()
    }
}

impl ChoiceBuffers {
    fn inspect(&mut self, choice: &StreamChoice, capacity: usize) -> ChoiceInspection {
        let buffer = self.choices.entry(choice.index).or_default();

        let content = choice
            .delta
            .content
            .as_deref()
            .filter(|delta| !delta.is_empty())
            .map(|delta| {
                let window = buffer.content.push(delta, capacity);
                let prefix_len = window.len() - delta.len();
                (window, prefix_len)
            });

        let reasoning = choice
            .delta
            .reasoning_content
            .as_deref()
            .filter(|delta| !delta.is_empty())
            .map(|delta| buffer.reasoning.push(delta, capacity));

        let mut saw_tool_arguments = false;
        for call in choice.delta.tool_calls.iter().flatten() {
            let Some(arguments) = call
                .function
                .as_ref()
                .and_then(|function| function.arguments.as_deref())
            else {
                continue;
            };
            if !arguments.is_empty() {
                saw_tool_arguments = true;
                buffer
                    .tool_args
                    .entry(call.index)
                    .or_default()
                    .push(arguments, capacity);
            }
        }
        let tool_calls = saw_tool_arguments.then(|| {
            buffer
                .tool_args
                .values()
                .map(|args| args.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });

        ChoiceInspection {
            content,
            reasoning,
            tool_calls,
        }
    }
}

/// Run the `OutputChunk` guardrail stage against a single streamed chunk.
///
/// ~keep The stage runs once per choice with new text, over the bounded buffer
/// ~keep window ending at this chunk. That per-choice split is what lets a
/// ~keep `Mutate` rewrite only the choice it was evaluated against instead of
/// ~keep stamping one replacement onto every choice in the chunk.
///
/// ~keep A `Mutate` can rewrite only the content delta of the current chunk.
/// ~keep Text already yielded to the caller cannot be recalled, so a payload
/// ~keep that changes the buffered prefix — or arrives for a tool-call or
/// ~keep reasoning field, which have no rewrite contract — fails closed rather
/// ~keep than forwarding the unredacted text.
async fn apply_output_chunk_guardrail(
    mut chunk: ChatCompletionChunk,
    registry: &GuardrailRegistry,
    request_json: &serde_json::Value,
    metadata: &HashMap<String, String>,
    buffers: &mut ChoiceBuffers,
    buffer_capacity: usize,
) -> Result<ChatCompletionChunk> {
    for choice in &mut chunk.choices {
        let inspection = buffers.inspect(choice, buffer_capacity);
        if inspection.is_empty() {
            continue;
        }

        let ctx = GuardrailContext {
            request: request_json,
            response: None,
            chunk: inspection.content.as_ref().map(|(window, _)| window.as_str()),
            chunk_tool_calls: inspection.tool_calls.as_deref(),
            chunk_reasoning: inspection.reasoning.as_deref(),
            metadata,
        };

        match registry.run_stage(GuardrailStage::OutputChunk, &ctx).await {
            GuardrailDecision::Block { reason, code } => {
                return Err(LiterLlmError::HookRejected {
                    message: format!("guardrail blocked output chunk [code={code}]: {reason}"),
                });
            }
            GuardrailDecision::Mutate { new_payload } => {
                let Some((window, prefix_len)) = inspection.content.as_ref() else {
                    return Err(LiterLlmError::InternalError {
                        message: "guardrail: OutputChunk Mutate is only supported for a content delta".to_owned(),
                    });
                };
                let new_content = new_payload.as_str().ok_or_else(|| LiterLlmError::InternalError {
                    message: "guardrail: OutputChunk Mutate payload must be a string".to_owned(),
                })?;
                let prefix = &window[..*prefix_len];
                let Some(replacement) = new_content.strip_prefix(prefix) else {
                    return Err(LiterLlmError::InternalError {
                        message: "guardrail: OutputChunk Mutate rewrote text that was already forwarded; only the \
                                  current chunk's content can be rewritten"
                            .to_owned(),
                    });
                };
                choice.delta.content = Some(replacement.to_owned());
                if let Some(buffer) = buffers.choices.get_mut(&choice.index) {
                    buffer.content.replace_suffix(prefix, replacement, buffer_capacity);
                }
            }
            GuardrailDecision::Allow => {}
        }
    }

    Ok(chunk)
}

/// A pending chunk inspection that hands the buffers back with its result.
type PendingChunkInspection = Pin<Box<dyn Future<Output = (Result<ChatCompletionChunk>, ChoiceBuffers)> + Send>>;

/// `Stream` adapter that runs the `OutputChunk` guardrail stage over each
/// chunk of a `ChatStream` response as it is polled.
///
/// # Blocking policy
///
/// ~keep A blocked chunk terminates the stream: the block is yielded once as
/// ~keep `Err(HookRejected)`, and every subsequent poll returns `None` rather
/// ~keep than continuing to yield later chunks. Chunks already handed to the
/// ~keep caller cannot be recalled — but this at minimum guarantees no further
/// ~keep content, blocked or not, reaches the caller after a violation is
/// ~keep detected, which mirrors the fail-closed policy this layer already
/// ~keep applies to the non-streaming `Output` stage. Emitting a redacted
/// ~keep replacement chunk and continuing was considered and rejected: it
/// ~keep would let the stream keep running past a detected violation on the
/// ~keep hope that only that one chunk was bad, silently downgrading a
/// ~keep "block" decision to a "redact" decision the guardrail never made.
struct GuardedChunkStream {
    inner: BoxStream<'static, Result<ChatCompletionChunk>>,
    registry: Arc<GuardrailRegistry>,
    request_json: Arc<serde_json::Value>,
    metadata: Arc<HashMap<String, String>>,
    buffer_capacity: usize,
    buffers: ChoiceBuffers,
    pending: Option<PendingChunkInspection>,
    blocked: bool,
}

impl Stream for GuardedChunkStream {
    type Item = Result<ChatCompletionChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.blocked {
            return Poll::Ready(None);
        }

        loop {
            if let Some(fut) = this.pending.as_mut() {
                return match fut.as_mut().poll(cx) {
                    Poll::Ready((result, buffers)) => {
                        this.pending = None;
                        this.buffers = buffers;
                        if result.is_err() {
                            this.blocked = true;
                        }
                        Poll::Ready(Some(result))
                    }
                    Poll::Pending => Poll::Pending,
                };
            }

            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    let registry = Arc::clone(&this.registry);
                    let request_json = Arc::clone(&this.request_json);
                    let metadata = Arc::clone(&this.metadata);
                    let buffer_capacity = this.buffer_capacity;
                    // ~keep The buffers move into the pending future so the
                    // ~keep state stays owned by one task at a time; the future
                    // ~keep hands them back with the inspected chunk.
                    let mut buffers = std::mem::take(&mut this.buffers);
                    this.pending = Some(Box::pin(async move {
                        let result = apply_output_chunk_guardrail(
                            chunk,
                            &registry,
                            &request_json,
                            &metadata,
                            &mut buffers,
                            buffer_capacity,
                        )
                        .await;
                        (result, buffers)
                    }));
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// Wrap a `ChatStream` response so each chunk is passed through the
/// `OutputChunk` guardrail stage as it is polled. See [`GuardedChunkStream`]
/// for the blocking policy.
fn guard_output_chunk_stream(
    stream: BoxStream<'static, Result<ChatCompletionChunk>>,
    registry: Arc<GuardrailRegistry>,
    request_json: Arc<serde_json::Value>,
    metadata: Arc<HashMap<String, String>>,
    buffer_capacity: usize,
) -> BoxStream<'static, Result<ChatCompletionChunk>> {
    Box::pin(GuardedChunkStream {
        inner: stream,
        registry,
        request_json,
        metadata,
        buffer_capacity,
        buffers: ChoiceBuffers::default(),
        pending: None,
        blocked: false,
    })
}

/// Tower [`Layer`] that enforces guardrail checks around an inner service.
///
/// `registry` holds the ordered list of guardrails to evaluate.
/// `metadata` provides per-layer static tags (e.g., route, deployment) that are
/// merged with per-call metadata derived from each [`LlmRequest`] — currently
/// just `tenant_id` (see `build_call_metadata`). Static values win on a key
/// collision.
#[cfg_attr(alef, alef(skip))]
#[derive(Clone)]
pub struct GuardrailLayer {
    registry: Arc<GuardrailRegistry>,
    metadata: Arc<HashMap<String, String>>,
    stream_buffer_chars: usize,
}

impl GuardrailLayer {
    /// Create a new [`GuardrailLayer`] with the given registry and static metadata.
    ///
    /// `metadata` is merged into the [`GuardrailContext`] for every request,
    /// alongside per-call facts this layer derives automatically from the
    /// [`LlmRequest`] being served (currently `tenant_id()`). This constructor
    /// accepts the layer-level static tags only; static keys take precedence
    /// over same-named per-call facts.
    #[must_use]
    pub fn new(registry: Arc<GuardrailRegistry>, metadata: HashMap<String, String>) -> Self {
        Self {
            registry,
            metadata: Arc::new(metadata),
            stream_buffer_chars: DEFAULT_STREAM_BUFFER_CHARS,
        }
    }

    /// Create a new [`GuardrailLayer`] with no static metadata.
    #[must_use]
    pub fn with_registry(registry: Arc<GuardrailRegistry>) -> Self {
        Self::new(registry, HashMap::new())
    }

    /// Set how many recent streamed characters are retained per choice and
    /// field for `OutputChunk` inspection.
    ///
    /// The retained window plus the new text of a chunk is what the stage sees,
    /// so a phrase split across chunks is only visible while its earlier part
    /// is still in the window. Bigger windows catch longer splits at the cost of
    /// more per-stream memory. The value is clamped to
    /// `1..=MAX_STREAM_BUFFER_CHARS`, and defaults to
    /// `DEFAULT_STREAM_BUFFER_CHARS`.
    #[must_use]
    pub fn with_stream_buffer_chars(mut self, chars: usize) -> Self {
        self.stream_buffer_chars = chars.clamp(1, MAX_STREAM_BUFFER_CHARS);
        self
    }
}

impl<S> Layer<S> for GuardrailLayer {
    type Service = GuardrailService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        GuardrailService {
            inner,
            registry: Arc::clone(&self.registry),
            metadata: Arc::clone(&self.metadata),
            stream_buffer_chars: self.stream_buffer_chars,
        }
    }
}

/// Tower service produced by [`GuardrailLayer`].
#[cfg_attr(alef, alef(skip))]
pub struct GuardrailService<S> {
    inner: S,
    registry: Arc<GuardrailRegistry>,
    metadata: Arc<HashMap<String, String>>,
    stream_buffer_chars: usize,
}

impl<S: Clone> Clone for GuardrailService<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            registry: Arc::clone(&self.registry),
            metadata: Arc::clone(&self.metadata),
            stream_buffer_chars: self.stream_buffer_chars,
        }
    }
}

impl<S> Service<LlmRequest> for GuardrailService<S>
where
    S: Service<LlmRequest, Response = LlmResponse, Error = LiterLlmError> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = LlmResponse;
    type Error = LiterLlmError;
    type Future = BoxFuture<'static, Result<LlmResponse>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: LlmRequest) -> Self::Future {
        let registry = Arc::clone(&self.registry);
        // ~keep Skip the per-call metadata merge entirely when no guardrail is
        // ~keep registered: with the feature compiled in but unused (the common
        // ~keep shape today — see GuardrailLayer's own docs), this avoids a
        // ~keep HashMap clone + Arc allocation on every request that carries a
        // ~keep tenant_id, for a metadata map nothing would ever read.
        let metadata = if registry.is_empty() {
            Arc::clone(&self.metadata)
        } else {
            build_call_metadata(&self.metadata, &req)
        };
        let stream_buffer_chars = self.stream_buffer_chars;

        // ~keep The Input stage can rewrite the request, so the inner call must be made
        // ~keep inside the future, after that decision is known. Consume the polled-ready
        // ~keep instance and leave a fresh standby clone, matching BudgetLedgerService.
        let standby = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, standby);

        Box::pin(async move {
            let request_json = Arc::new(request_to_guardrail_json(&req)?);

            let input_ctx = GuardrailContext {
                request: &request_json,
                response: None,
                chunk: None,
                chunk_tool_calls: None,
                chunk_reasoning: None,
                metadata: &metadata,
            };

            let input_decision = registry.run_stage(GuardrailStage::Input, &input_ctx).await;
            let request_json = match input_decision {
                GuardrailDecision::Block { reason, code } => {
                    return Err(LiterLlmError::HookRejected {
                        message: format!("guardrail blocked [code={code}]: {reason}"),
                    });
                }
                GuardrailDecision::Mutate { new_payload } => {
                    req = apply_request_mutation(req, new_payload)?;
                    // ~keep Re-serialize so the later stages inspect the request that was
                    // ~keep actually sent rather than the pre-mutation original.
                    Arc::new(request_to_guardrail_json(&req)?)
                }
                GuardrailDecision::Allow => request_json,
            };

            let response = inner.call(req).await?;

            // ~keep ChatStream: no aggregate body exists yet at this point to run an
            // ~keep Output-stage guardrail against — instead, each chunk is passed
            // ~keep through the OutputChunk stage as it is polled, via
            // ~keep guard_output_chunk_stream. See GuardedChunkStream's doc comment
            // ~keep for the mid-stream blocking policy.
            if let LlmResponse::ChatStream(stream) = response {
                let guarded = guard_output_chunk_stream(
                    stream,
                    Arc::clone(&registry),
                    Arc::clone(&request_json),
                    Arc::clone(&metadata),
                    stream_buffer_chars,
                );
                return Ok(LlmResponse::ChatStream(guarded));
            }

            let Some(response_json) = response_to_guardrail_json(&response)? else {
                return Ok(response);
            };

            let output_ctx = GuardrailContext {
                request: &request_json,
                response: Some(&response_json),
                chunk: None,
                chunk_tool_calls: None,
                chunk_reasoning: None,
                metadata: &metadata,
            };

            let output_decision = registry.run_stage(GuardrailStage::Output, &output_ctx).await;
            match output_decision {
                GuardrailDecision::Block { reason, code } => Err(LiterLlmError::HookRejected {
                    message: format!("guardrail blocked output [code={code}]: {reason}"),
                }),
                GuardrailDecision::Mutate { new_payload } => apply_response_mutation(response, new_payload),
                GuardrailDecision::Allow => Ok(response),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use tower::{Layer, Service};

    use super::*;
    use crate::guardrail::Guardrail;
    use crate::guardrail::builtin::{AllowListGuardrail, DenyListGuardrail};
    use crate::guardrail::registry::GuardrailRegistry;
    use crate::tower::service::LlmService;
    use crate::tower::tests_common::{MockClient, chat_req, make_chat_response};
    use crate::tower::types::LlmRequest;
    use crate::types::audio::{CreateSpeechRequest, CreateTranscriptionRequest, TranscriptionResponse};
    use crate::types::common::{AssistantContent, Message, UserMessage};
    use crate::types::image::{CreateImageRequest, ImagesResponse};
    use crate::types::moderation::{ModerationRequest, ModerationResponse};
    use crate::types::ocr::{OcrRequest, OcrResponse};
    use crate::types::rerank::{RerankRequest, RerankResponse};
    use crate::types::search::{SearchRequest, SearchResponse};

    #[tokio::test]
    async fn guardrail_layer_allows_when_registry_is_empty() {
        let registry = Arc::new(GuardrailRegistry::new());
        let inner = LlmService::new(MockClient::ok());
        let mut svc = GuardrailLayer::with_registry(registry).layer(inner);

        let result = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
        assert!(result.is_ok(), "empty registry should allow all requests");
    }

    #[tokio::test]
    async fn guardrail_layer_input_block_prevents_inner_call() {
        let mut registry = GuardrailRegistry::new();
        let list: HashSet<String> = ["banned-user"].iter().map(|s| s.to_string()).collect();
        registry.register(Arc::new(DenyListGuardrail::new("ban", list, "user_id")));

        let mock = MockClient::ok();
        let call_count = Arc::clone(&mock.call_count);
        let inner = LlmService::new(mock);

        let mut meta = HashMap::new();
        meta.insert("user_id".to_string(), "banned-user".to_string());

        let mut svc = GuardrailLayer::new(Arc::new(registry), meta).layer(inner);
        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("banned user should be blocked");

        assert!(
            matches!(err, LiterLlmError::HookRejected { .. }),
            "guardrail block should surface as HookRejected"
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 0, "inner service must not be called");
    }

    /// A guardrail registered in one registry must not be visible to a layer
    /// built with another: the two stacks stay isolated, which is why the
    /// per-layer registry is the supported wiring instead of process-global
    /// registration.
    #[tokio::test]
    async fn guardrail_layers_with_separate_registries_do_not_share_guardrails() {
        let banned: HashSet<String> = ["banned-user"].iter().map(|s| s.to_string()).collect();
        let mut blocking_registry = GuardrailRegistry::new();
        blocking_registry.register(Arc::new(DenyListGuardrail::new("ban", banned, "user_id")));

        let mut meta = HashMap::new();
        meta.insert("user_id".to_string(), "banned-user".to_string());

        let mut blocked =
            GuardrailLayer::new(Arc::new(blocking_registry), meta.clone()).layer(LlmService::new(MockClient::ok()));
        let mut isolated =
            GuardrailLayer::new(Arc::new(GuardrailRegistry::new()), meta).layer(LlmService::new(MockClient::ok()));

        let err = blocked
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect_err("the registry with the deny list should block");
        assert!(
            matches!(err, LiterLlmError::HookRejected { .. }),
            "guardrail block should surface as HookRejected"
        );

        isolated
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("the other registry holds no guardrails and must allow");
    }

    #[tokio::test]
    async fn guardrail_layer_allows_non_blocked_user() {
        let mut registry = GuardrailRegistry::new();
        let list: HashSet<String> = ["banned-user"].iter().map(|s| s.to_string()).collect();
        registry.register(Arc::new(DenyListGuardrail::new("ban", list, "user_id")));

        let inner = LlmService::new(MockClient::ok());
        let mut meta = HashMap::new();
        meta.insert("user_id".to_string(), "good-user".to_string());

        let mut svc = GuardrailLayer::new(Arc::new(registry), meta).layer(inner);
        let result = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;
        assert!(result.is_ok(), "non-blocked user should pass through");
    }

    /// A trivial inner service that always returns a preset response,
    /// regardless of the request. Used to exercise every `LlmResponse`
    /// variant through the guardrail layer without depending on
    /// `MockClient`'s per-endpoint coverage (it doesn't implement every
    /// endpoint — e.g. `search`/`ocr` always return `EndpointNotSupported`).
    #[derive(Clone)]
    struct CannedService {
        build: Arc<dyn Fn() -> LlmResponse + Send + Sync>,
    }

    impl Service<LlmRequest> for CannedService {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = BoxFuture<'static, Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _req: LlmRequest) -> Self::Future {
            let resp = (self.build)();
            Box::pin(async move { Ok(resp) })
        }
    }

    /// A guardrail that unconditionally blocks whenever it runs at the
    /// `Output` stage. Used to prove the stage is actually invoked for a
    /// given response type — before the fix, most response variants never
    /// reached `run_stage` at all, so even an always-blocking guardrail
    /// would silently never fire for them.
    struct AlwaysBlockOutput;

    impl Guardrail for AlwaysBlockOutput {
        fn name(&self) -> &'static str {
            "always-block-output"
        }

        fn supported_stages(&self) -> &'static [GuardrailStage] {
            &[GuardrailStage::Output]
        }

        fn check<'a>(
            &'a self,
            _stage: GuardrailStage,
            _ctx: &'a GuardrailContext<'a>,
        ) -> Pin<Box<dyn std::future::Future<Output = GuardrailDecision> + Send + 'a>> {
            Box::pin(async move {
                GuardrailDecision::Block {
                    reason: "test: always blocks output".into(),
                    code: 9999,
                }
            })
        }
    }

    /// Wrap a `CannedService` that always returns a response built by
    /// `build_response` behind a `GuardrailLayer` containing only
    /// `AlwaysBlockOutput`, and assert the call is blocked — proving the
    /// Output stage actually inspected this response type instead of
    /// silently skipping it via the old `_ => return Ok(response)` catch-all.
    async fn assert_output_stage_inspects<F>(request: LlmRequest, build_response: F)
    where
        F: Fn() -> LlmResponse + Send + Sync + 'static,
    {
        let mut registry = GuardrailRegistry::new();
        registry.register(Arc::new(AlwaysBlockOutput));

        let inner = CannedService {
            build: Arc::new(build_response),
        };
        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);

        let err = svc
            .call(request)
            .await
            .expect_err("Output-stage guardrail should have blocked this response type");

        assert!(
            matches!(err, LiterLlmError::HookRejected { .. }),
            "expected HookRejected, got {err:?}"
        );
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_image_generate_response() {
        assert_output_stage_inspects(LlmRequest::ImageGenerate(CreateImageRequest::default()), || {
            LlmResponse::ImageGenerate(ImagesResponse::default())
        })
        .await;
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_speech_response() {
        assert_output_stage_inspects(LlmRequest::Speech(CreateSpeechRequest::default()), || {
            LlmResponse::Speech(bytes::Bytes::from_static(b"audio"))
        })
        .await;
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_transcribe_response() {
        assert_output_stage_inspects(LlmRequest::Transcribe(CreateTranscriptionRequest::default()), || {
            LlmResponse::Transcribe(TranscriptionResponse::default())
        })
        .await;
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_moderate_response() {
        assert_output_stage_inspects(LlmRequest::Moderate(ModerationRequest::default()), || {
            LlmResponse::Moderate(ModerationResponse {
                id: String::new(),
                model: String::new(),
                results: vec![],
            })
        })
        .await;
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_rerank_response() {
        assert_output_stage_inspects(LlmRequest::Rerank(RerankRequest::default()), || {
            LlmResponse::Rerank(RerankResponse {
                id: None,
                results: vec![],
                meta: None,
            })
        })
        .await;
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_search_response() {
        assert_output_stage_inspects(LlmRequest::Search(SearchRequest::default()), || {
            LlmResponse::Search(SearchResponse {
                results: vec![],
                model: "test-model".into(),
            })
        })
        .await;
    }

    #[tokio::test]
    async fn guardrail_output_stage_inspects_ocr_response() {
        assert_output_stage_inspects(LlmRequest::Ocr(OcrRequest::default()), || {
            LlmResponse::Ocr(OcrResponse {
                pages: vec![],
                model: "test-model".into(),
                usage: None,
            })
        })
        .await;
    }

    /// A type whose `Serialize` impl always fails, used to exercise the
    /// guardrail's fail-closed path for a response body that cannot be
    /// serialized into JSON.
    struct AlwaysFailsToSerialize;

    impl serde::Serialize for AlwaysFailsToSerialize {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> std::result::Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("intentional failure for test"))
        }
    }

    /// Regression test for the guardrail's fail-open bug: previously, a
    /// response that failed to serialize to JSON silently returned
    /// `Ok(response)`, letting un-inspected content reach the caller
    /// unchecked. It must now fail closed (return `Err`).
    ///
    /// None of `LlmResponse`'s concrete payload types can be coaxed into a
    /// real `serde_json::to_value` failure (no non-string map keys, and
    /// non-finite floats serialize to JSON `null` rather than erroring), so
    /// this exercises the extracted `serialize_for_guardrail` primitive
    /// directly with a type whose `Serialize` impl is built to fail.
    #[test]
    fn serialize_for_guardrail_fails_closed_on_serialization_error() {
        let result = serialize_for_guardrail(&AlwaysFailsToSerialize);
        assert!(
            result.is_err(),
            "a response body that cannot be serialized must fail closed (Err), not silently pass through"
        );
    }

    // --- OutputChunk streaming guardrail tests ---------------------------

    use crate::guardrail::builtin::{OnMatch, RegexGuardrail};
    use crate::types::{ChatCompletionChunk, StreamChoice, StreamDelta, StreamFunctionCall, StreamToolCall};
    use futures_util::StreamExt as _;

    /// Build a chunk carrying the given `content` in choice 0's delta.
    fn content_chunk(content: &str) -> Result<ChatCompletionChunk> {
        Ok(ChatCompletionChunk {
            id: "chunk".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "test-model".into(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    content: Some(content.to_owned()),
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
            system_fingerprint: None,
            service_tier: None,
        })
    }

    /// A stream that yields a fixed, owned sequence of chunk results.
    struct VecChunkStream {
        items: std::collections::VecDeque<Result<ChatCompletionChunk>>,
    }

    impl futures_core::Stream for VecChunkStream {
        type Item = Result<ChatCompletionChunk>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.items.pop_front())
        }
    }

    /// A `RegexGuardrail` registered at `OutputChunk` only, blocking on the word "SECRET".
    fn blocking_output_chunk_registry() -> GuardrailRegistry {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::OutputChunk];
        registry.register(Arc::new(RegexGuardrail::new(
            "block-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Block {
                code: 1042,
                reason_prefix: "secret leaked".into(),
            },
            STAGES,
        )));
        registry
    }

    /// Regression test for the core bug this fix addresses: before wiring
    /// `OutputChunk` into the streaming path, a guardrail that blocks a phrase
    /// in a normal completion did nothing when the same content was streamed,
    /// because `GuardrailStage::OutputChunk` was never invoked. A chunk
    /// carrying the blocked phrase must now surface as `Err(HookRejected)`
    /// when the caller polls the `ChatStream`.
    #[tokio::test]
    async fn guardrail_output_chunk_stage_blocks_streamed_phrase() {
        let registry = blocking_output_chunk_registry();

        let inner = CannedService {
            build: Arc::new(|| {
                let stream: crate::client::BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecChunkStream {
                    items: std::collections::VecDeque::from([
                        content_chunk("hello "),
                        content_chunk("this is SECRET data"),
                    ]),
                });
                LlmResponse::ChatStream(stream)
            }),
        };

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let response = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("ChatStream response itself must not be rejected up front");

        let LlmResponse::ChatStream(mut stream) = response else {
            panic!("expected ChatStream response");
        };

        let first = stream.next().await.expect("first chunk must be yielded").expect(
            "first chunk contains no blocked phrase and must pass through \
             the OutputChunk guardrail unchanged",
        );
        assert_eq!(first.choices[0].delta.content.as_deref(), Some("hello "));

        let second = stream.next().await.expect("second chunk must be yielded");
        assert!(
            matches!(second, Err(LiterLlmError::HookRejected { .. })),
            "chunk containing the blocked phrase must surface as HookRejected, got {second:?}"
        );
    }

    /// After a chunk is blocked, no further chunks may be yielded — even if
    /// the underlying stream still has more items queued up. This proves the chosen
    /// mid-stream blocking policy (terminate) actually terminates, rather
    /// than merely erroring on the offending chunk and continuing.
    #[tokio::test]
    async fn guardrail_output_chunk_stage_terminates_stream_after_block() {
        let registry = blocking_output_chunk_registry();

        let inner = CannedService {
            build: Arc::new(|| {
                let stream: crate::client::BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecChunkStream {
                    items: std::collections::VecDeque::from([
                        content_chunk("this is SECRET data"),
                        content_chunk("more content after the violation"),
                    ]),
                });
                LlmResponse::ChatStream(stream)
            }),
        };

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let response = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("ChatStream response itself must not be rejected up front");

        let LlmResponse::ChatStream(mut stream) = response else {
            panic!("expected ChatStream response");
        };

        let first = stream
            .next()
            .await
            .expect("blocked chunk must still be yielded once, as an Err");
        assert!(matches!(first, Err(LiterLlmError::HookRejected { .. })));

        let second = stream.next().await;
        assert!(
            second.is_none(),
            "stream must terminate after a block, not yield the remaining queued chunk; got {second:?}"
        );
    }

    /// A `Mutate` decision at `OutputChunk` must redact the chunk's content
    /// in place while allowing the stream to continue, distinguishing it
    /// from a `Block` decision.
    #[tokio::test]
    async fn guardrail_output_chunk_stage_mutate_redacts_and_continues() {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::OutputChunk];
        registry.register(Arc::new(RegexGuardrail::new(
            "redact-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Redact {
                replacement: "[REDACTED]".into(),
            },
            STAGES,
        )));

        let inner = CannedService {
            build: Arc::new(|| {
                let stream: crate::client::BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecChunkStream {
                    items: std::collections::VecDeque::from([content_chunk("this is SECRET data")]),
                });
                LlmResponse::ChatStream(stream)
            }),
        };

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let response = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("call must succeed");

        let LlmResponse::ChatStream(mut stream) = response else {
            panic!("expected ChatStream response");
        };

        let first = stream
            .next()
            .await
            .expect("chunk must be yielded")
            .expect("mutate decision must not error");
        assert_eq!(
            first.choices[0].delta.content.as_deref(),
            Some("this is [REDACTED] data"),
            "matched text must be redacted in place"
        );

        assert!(stream.next().await.is_none(), "stream must end after the single chunk");
    }

    // --- OutputChunk buffer and split-field tests ------------------------

    fn content(content: &str) -> ChatCompletionChunk {
        content_chunk(content).expect("test chunk is valid")
    }

    fn tool_call_chunk(arguments: &str) -> ChatCompletionChunk {
        ChatCompletionChunk {
            id: "chunk".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "test-model".into(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    tool_calls: Some(vec![StreamToolCall {
                        index: 0,
                        function: Some(StreamFunctionCall {
                            arguments: Some(arguments.to_owned()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
            system_fingerprint: None,
            service_tier: None,
        }
    }

    fn reasoning_chunk(reasoning: &str) -> ChatCompletionChunk {
        ChatCompletionChunk {
            id: "chunk".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "test-model".into(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    reasoning_content: Some(reasoning.to_owned()),
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
            system_fingerprint: None,
            service_tier: None,
        }
    }

    fn canned_chunk_stream(chunks: Vec<ChatCompletionChunk>) -> CannedService {
        CannedService {
            build: Arc::new(move || {
                let stream: crate::client::BoxStream<'static, Result<ChatCompletionChunk>> = Box::pin(VecChunkStream {
                    items: chunks.clone().into_iter().map(Ok).collect(),
                });
                LlmResponse::ChatStream(stream)
            }),
        }
    }

    async fn collect_chunk_results(
        layer: GuardrailLayer,
        chunks: Vec<ChatCompletionChunk>,
    ) -> Vec<Result<ChatCompletionChunk>> {
        let mut svc = layer.layer(canned_chunk_stream(chunks));
        let response = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("ChatStream response itself must not be rejected up front");
        let LlmResponse::ChatStream(mut stream) = response else {
            panic!("expected ChatStream response");
        };

        let mut results = Vec::new();
        while let Some(item) = stream.next().await {
            results.push(item);
        }
        results
    }

    /// A phrase split across two chunks must be visible to the `OutputChunk`
    /// stage. Without the sliding buffer the stage only sees `RET data`, which
    /// the `SECRET` pattern does not match.
    #[tokio::test]
    async fn guardrail_output_chunk_buffer_sees_phrase_split_across_two_chunks() {
        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())),
            vec![content("hello SEC"), content("RET data")],
        )
        .await;

        assert_eq!(results.len(), 2, "both chunks must be yielded");
        assert!(results[0].is_ok(), "the first chunk contains no complete phrase");
        assert!(
            matches!(results[1], Err(LiterLlmError::HookRejected { .. })),
            "the completed phrase must block the second chunk, got {:?}",
            results[1]
        );
    }

    /// The same split may span three chunks; the window must retain enough
    /// context to see the phrase once its final fragment arrives.
    #[tokio::test]
    async fn guardrail_output_chunk_buffer_sees_phrase_split_across_three_chunks() {
        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())),
            vec![content("hel"), content("lo SEC"), content("RET")],
        )
        .await;

        assert_eq!(results.len(), 3, "all chunks up to the block must be yielded");
        assert!(results[0].is_ok());
        assert!(results[1].is_ok());
        assert!(
            matches!(results[2], Err(LiterLlmError::HookRejected { .. })),
            "the phrase completed by the third chunk must block, got {:?}",
            results[2]
        );
    }

    /// Tool-call argument fragments are a separate inspected field: a blocked
    /// phrase split across argument deltas must terminate the stream even
    /// though no content delta carries it.
    #[tokio::test]
    async fn guardrail_output_chunk_inspects_tool_call_arguments() {
        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())),
            vec![tool_call_chunk("{\"query\":\"SEC"), tool_call_chunk("RET\"}")],
        )
        .await;

        assert_eq!(results.len(), 2);
        assert!(results[0].is_ok());
        assert!(
            matches!(results[1], Err(LiterLlmError::HookRejected { .. })),
            "tool-call argument text must be inspected and blocked, got {:?}",
            results[1]
        );
    }

    /// Reasoning/thinking deltas are a separate inspected field: a blocked
    /// phrase split across reasoning deltas must terminate the stream even
    /// though no content delta carries it.
    #[tokio::test]
    async fn guardrail_output_chunk_inspects_reasoning_deltas() {
        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())),
            vec![reasoning_chunk("hidden SEC"), reasoning_chunk("RET thought")],
        )
        .await;

        assert_eq!(results.len(), 2);
        assert!(results[0].is_ok());
        assert!(
            matches!(results[1], Err(LiterLlmError::HookRejected { .. })),
            "reasoning text must be inspected and blocked, got {:?}",
            results[1]
        );
    }

    /// The window is configurable and bounded: a two-character window retains
    /// only `EC` of `SEC`, so the following `RET` no longer completes the
    /// phrase, while a wider window catches it.
    #[tokio::test]
    async fn guardrail_output_chunk_buffer_size_is_configurable_and_bounded() {
        let chunks = || vec![content("SEC"), content("RET")];

        let narrow = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())).with_stream_buffer_chars(2),
            chunks(),
        )
        .await;
        assert!(
            narrow.iter().all(Result::is_ok),
            "a two-character window cannot retain the whole split phrase; got {narrow:?}"
        );

        let wide = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())).with_stream_buffer_chars(8),
            chunks(),
        )
        .await;
        assert!(
            matches!(wide[1], Err(LiterLlmError::HookRejected { .. })),
            "a wider configured window must catch the phrase, got {:?}",
            wide[1]
        );

        let empty = GuardrailLayer::with_registry(Arc::new(GuardrailRegistry::new())).with_stream_buffer_chars(0);
        assert_eq!(
            empty.stream_buffer_chars, 1,
            "a zero window must clamp to one character"
        );
        let huge =
            GuardrailLayer::with_registry(Arc::new(GuardrailRegistry::new())).with_stream_buffer_chars(usize::MAX);
        assert_eq!(
            huge.stream_buffer_chars, MAX_STREAM_BUFFER_CHARS,
            "an oversized window must clamp to the documented maximum"
        );
    }

    /// A `Mutate` payload is evaluated against the full buffered window, so it
    /// may include the already-forwarded prefix. Only the suffix belonging to
    /// the current chunk is applied; the prefix is not re-emitted.
    #[tokio::test]
    async fn guardrail_output_chunk_mutate_rewrites_only_the_current_chunk() {
        struct MutateSecondChunk {
            calls: std::sync::atomic::AtomicUsize,
        }

        impl Guardrail for MutateSecondChunk {
            fn name(&self) -> &'static str {
                "mutate-second-chunk"
            }

            fn supported_stages(&self) -> &'static [GuardrailStage] {
                static STAGES: &[GuardrailStage] = &[GuardrailStage::OutputChunk];
                STAGES
            }

            fn check<'a>(
                &'a self,
                _stage: GuardrailStage,
                _ctx: &'a GuardrailContext<'a>,
            ) -> Pin<Box<dyn Future<Output = GuardrailDecision> + Send + 'a>> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call == 0 {
                        GuardrailDecision::Allow
                    } else {
                        GuardrailDecision::Mutate {
                            new_payload: serde_json::json!("hello WORLD"),
                        }
                    }
                })
            }
        }

        let mut registry = GuardrailRegistry::new();
        registry.register(Arc::new(MutateSecondChunk {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }));

        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(registry)),
            vec![content("hello "), content("world")],
        )
        .await;

        let forwarded: String = results
            .iter()
            .map(|result| {
                result.as_ref().expect("no chunk may error").choices[0]
                    .delta
                    .content
                    .clone()
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(
            forwarded, "hello WORLD",
            "the buffered prefix must stay in the first chunk and must not be re-emitted"
        );
    }

    /// The buffer bounds retained history, not the current chunk: a single
    /// delta longer than the window must still be inspected in full.
    #[tokio::test]
    async fn guardrail_output_chunk_inspects_the_whole_new_delta_beyond_the_buffer() {
        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(blocking_output_chunk_registry())).with_stream_buffer_chars(4),
            vec![content("xxSECRETxx")],
        )
        .await;

        assert!(
            matches!(results[0], Err(LiterLlmError::HookRejected { .. })),
            "the whole current delta must be inspected even when it exceeds the buffer, got {:?}",
            results[0]
        );
    }

    /// After a chunk is mutated, the buffer must hold the text the caller
    /// actually received. Otherwise the unredacted original keeps re-matching
    /// and later chunks fail closed for a leak that was already removed.
    #[tokio::test]
    async fn guardrail_output_chunk_buffer_tracks_mutated_text() {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::OutputChunk];
        registry.register(Arc::new(RegexGuardrail::new(
            "redact-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Redact {
                replacement: "[REDACTED]".into(),
            },
            STAGES,
        )));

        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(registry)),
            vec![content("SECRET"), content(" data")],
        )
        .await;

        let forwarded: String = results
            .iter()
            .map(|result| {
                result.as_ref().expect("no chunk may error").choices[0]
                    .delta
                    .content
                    .clone()
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(forwarded, "[REDACTED] data");
    }

    /// A redaction whose match spans the buffer boundary necessarily rewrites
    /// the already-forwarded prefix (`SEC` here). That cannot be applied, so the
    /// stream fails closed rather than forwarding `SEC[REDACTED] data`, which
    /// would still leak the start of the secret.
    #[tokio::test]
    async fn guardrail_output_chunk_boundary_redaction_fails_closed() {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::OutputChunk];
        registry.register(Arc::new(RegexGuardrail::new(
            "redact-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Redact {
                replacement: "[REDACTED]".into(),
            },
            STAGES,
        )));

        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(registry)),
            vec![content("hello SEC"), content("RET data")],
        )
        .await;

        assert!(results[0].is_ok(), "the first chunk contains no complete phrase");
        assert!(
            matches!(results[1], Err(LiterLlmError::InternalError { .. })),
            "a redaction of already-forwarded text must fail closed, got {:?}",
            results[1]
        );
    }

    /// A `Mutate` that would rewrite text already handed to the caller cannot
    /// be applied; the stream must fail closed instead of forwarding the
    /// unredacted remainder or silently ignoring the mutation.
    #[tokio::test]
    async fn guardrail_output_chunk_mutate_rewriting_forwarded_text_fails_closed() {
        struct MutateSecondChunk {
            calls: std::sync::atomic::AtomicUsize,
        }

        impl Guardrail for MutateSecondChunk {
            fn name(&self) -> &'static str {
                "mutate-second-chunk"
            }

            fn supported_stages(&self) -> &'static [GuardrailStage] {
                static STAGES: &[GuardrailStage] = &[GuardrailStage::OutputChunk];
                STAGES
            }

            fn check<'a>(
                &'a self,
                _stage: GuardrailStage,
                _ctx: &'a GuardrailContext<'a>,
            ) -> Pin<Box<dyn Future<Output = GuardrailDecision> + Send + 'a>> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call == 0 {
                        GuardrailDecision::Allow
                    } else {
                        GuardrailDecision::Mutate {
                            new_payload: serde_json::json!("[X]"),
                        }
                    }
                })
            }
        }

        let mut registry = GuardrailRegistry::new();
        registry.register(Arc::new(MutateSecondChunk {
            calls: std::sync::atomic::AtomicUsize::new(0),
        }));

        let results = collect_chunk_results(
            GuardrailLayer::with_registry(Arc::new(registry)),
            vec![content("hello SEC"), content("RET")],
        )
        .await;

        assert!(results[0].is_ok(), "the first chunk is forwarded unchanged");
        assert!(
            matches!(results[1], Err(LiterLlmError::InternalError { .. })),
            "a mutation of already-forwarded text must fail closed, got {:?}",
            results[1]
        );
    }

    /// Records the request it was called with so a test can assert on what
    /// actually reached the inner service.
    #[derive(Clone)]
    struct RecordingService {
        seen: Arc<std::sync::Mutex<Option<LlmRequest>>>,
    }

    impl Service<LlmRequest> for RecordingService {
        type Response = LlmResponse;
        type Error = LiterLlmError;
        type Future = BoxFuture<'static, Result<LlmResponse>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: LlmRequest) -> Self::Future {
            *self.seen.lock().expect("lock") = Some(req);
            Box::pin(async move { Ok(LlmResponse::Chat(make_chat_response("gpt-4"))) })
        }
    }

    /// The text of the single user message on a recorded chat request.
    fn recorded_prompt(request: &LlmRequest) -> String {
        let LlmRequestKind::Chat(chat) = &request.kind else {
            panic!("expected a Chat request");
        };
        serde_json::to_string(&chat.messages).expect("messages must serialize")
    }

    /// A `Mutate` decision at the `Input` stage must rewrite the request that
    /// reaches the inner service.  It previously logged at DEBUG and forwarded
    /// the *original* request, so a redaction guardrail sent the provider
    /// exactly the content it was installed to strip.
    #[tokio::test]
    async fn guardrail_input_stage_mutate_rewrites_the_forwarded_request() {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::Input];
        registry.register(Arc::new(RegexGuardrail::new(
            "redact-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Redact {
                replacement: "[REDACTED]".into(),
            },
            STAGES,
        )));

        let seen = Arc::new(std::sync::Mutex::new(None));
        let inner = RecordingService {
            seen: Arc::clone(&seen),
        };

        let mut chat = chat_req("gpt-4");
        chat.messages = vec![Message::User(UserMessage {
            content: "my password is SECRET".into(),
            name: None,
        })];

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        svc.call(LlmRequest::Chat(chat)).await.expect("call must succeed");

        let forwarded = seen
            .lock()
            .expect("lock")
            .clone()
            .expect("inner service must be called");
        let prompt = recorded_prompt(&forwarded);

        assert!(
            prompt.contains("[REDACTED]"),
            "the mutated request must reach the inner service; got {prompt}"
        );
        assert!(
            !prompt.contains("SECRET"),
            "the original unredacted content must not reach the inner service; got {prompt}"
        );
    }

    /// An `Input`-stage `Mutate` must not be able to rewrite the tenant a
    /// request is scoped to.  `LlmRequest` serializes as its payload alone, so
    /// the guardrail never sees `tenant_id` — this pins that the surrounding
    /// code carries it over rather than reading it back from the payload.
    #[tokio::test]
    async fn guardrail_input_stage_mutate_preserves_tenant_scope() {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::Input];
        registry.register(Arc::new(RegexGuardrail::new(
            "redact-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Redact {
                replacement: "[REDACTED]".into(),
            },
            STAGES,
        )));

        let seen = Arc::new(std::sync::Mutex::new(None));
        let inner = RecordingService {
            seen: Arc::clone(&seen),
        };

        let mut chat = chat_req("gpt-4");
        chat.messages = vec![Message::User(UserMessage {
            content: "my password is SECRET".into(),
            name: None,
        })];

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        svc.call(
            LlmRequest::Chat(chat)
                .with_tenant_id("tenant-A")
                .with_idempotency_key("idem-1"),
        )
        .await
        .expect("call must succeed");

        let forwarded = seen
            .lock()
            .expect("lock")
            .clone()
            .expect("inner service must be called");

        assert_eq!(
            forwarded.tenant_id().map(|t| t.as_ref().to_owned()),
            Some("tenant-A".to_owned()),
            "tenant must survive an Input-stage mutation"
        );
        assert_eq!(
            forwarded.idempotency_key.as_deref(),
            Some("idem-1"),
            "idempotency key must survive an Input-stage mutation"
        );
    }

    /// A `Mutate` decision at the `Output` stage must rewrite the response the
    /// caller receives.  It previously returned the original response, so a
    /// redaction guardrail handed the caller the unredacted body.
    #[tokio::test]
    async fn guardrail_output_stage_mutate_rewrites_the_returned_response() {
        let mut registry = GuardrailRegistry::new();
        static STAGES: &[GuardrailStage] = &[GuardrailStage::Output];
        registry.register(Arc::new(RegexGuardrail::new(
            "redact-secret",
            regex::Regex::new("SECRET").expect("valid regex"),
            OnMatch::Redact {
                replacement: "[REDACTED]".into(),
            },
            STAGES,
        )));

        let inner = CannedService {
            build: Arc::new(|| {
                let mut resp = make_chat_response("gpt-4");
                resp.choices[0].message.content = Some("the answer is SECRET".into());
                LlmResponse::Chat(resp)
            }),
        };

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let response = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")))
            .await
            .expect("call must succeed");

        let LlmResponse::Chat(chat) = response else {
            panic!("expected a Chat response");
        };
        let Some(AssistantContent::Text(text)) = &chat.choices[0].message.content else {
            panic!("expected text content on the returned response");
        };
        assert_eq!(
            text, "the answer is [REDACTED]",
            "the mutated response must be what the caller receives"
        );
    }

    /// A `Mutate` payload that cannot be applied must fail the call rather than
    /// fall through to the original.  Silently forwarding the unmutated request
    /// is the exact failure mode this whole path exists to prevent, so a
    /// malformed rewrite has to fail closed.
    #[tokio::test]
    async fn guardrail_input_stage_inapplicable_mutate_fails_closed() {
        struct GarbageMutate;

        impl Guardrail for GarbageMutate {
            fn name(&self) -> &'static str {
                "garbage-mutate"
            }

            fn supported_stages(&self) -> &'static [GuardrailStage] {
                static STAGES: &[GuardrailStage] = &[GuardrailStage::Input];
                STAGES
            }

            fn check<'a>(
                &'a self,
                _stage: GuardrailStage,
                _ctx: &'a GuardrailContext<'a>,
            ) -> Pin<Box<dyn Future<Output = GuardrailDecision> + Send + 'a>> {
                Box::pin(async {
                    GuardrailDecision::Mutate {
                        new_payload: serde_json::json!({ "NotAVariant": 1 }),
                    }
                })
            }
        }

        let mut registry = GuardrailRegistry::new();
        registry.register(Arc::new(GarbageMutate));

        let seen = Arc::new(std::sync::Mutex::new(None));
        let inner = RecordingService {
            seen: Arc::clone(&seen),
        };

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let result = svc.call(LlmRequest::Chat(chat_req("gpt-4"))).await;

        assert!(result.is_err(), "an inapplicable Mutate must fail the call");
        assert!(
            seen.lock().expect("lock").is_none(),
            "the original request must not be forwarded when the mutation cannot be applied"
        );
    }

    // --- Per-call metadata: tenant_id plumbing ----------------------------

    /// A guardrail that records the full `metadata` map it was invoked with,
    /// then always allows. Used to assert on exactly what
    /// `GuardrailContext::metadata` contained for a given call, independent
    /// of any single field's block/allow semantics.
    struct RecordingMetadataGuardrail {
        seen: Arc<std::sync::Mutex<Option<HashMap<String, String>>>>,
    }

    impl Guardrail for RecordingMetadataGuardrail {
        fn name(&self) -> &'static str {
            "recording-metadata"
        }

        fn supported_stages(&self) -> &'static [GuardrailStage] {
            static STAGES: &[GuardrailStage] = &[GuardrailStage::Input];
            STAGES
        }

        fn check<'a>(
            &'a self,
            _stage: GuardrailStage,
            ctx: &'a GuardrailContext<'a>,
        ) -> Pin<Box<dyn Future<Output = GuardrailDecision> + Send + 'a>> {
            let seen = Arc::clone(&self.seen);
            let metadata = ctx.metadata.clone();
            Box::pin(async move {
                *seen.lock().expect("lock") = Some(metadata);
                GuardrailDecision::Allow
            })
        }
    }

    /// The core security-control proof: a `DenyListGuardrail` configured on
    /// `tenant_id` must actually block a request whose tenant is on the
    /// list. Before per-call metadata was wired up, `ctx.metadata` never
    /// carried `tenant_id`, so `DenyListGuardrail` always read `None` and
    /// (fail-open) allowed every request regardless of the list.
    ///
    /// Revert: replace `build_call_metadata(&self.metadata, &req)` in
    /// `GuardrailService::call` with `Arc::clone(&self.metadata)` — the
    /// tenant never reaches `metadata`, the deny-list sees no field to
    /// match, and this test fails (`result` becomes `Ok`, `call_count` becomes 1).
    #[tokio::test]
    async fn deny_list_guardrail_blocks_request_whose_tenant_is_on_the_list() {
        let mut registry = GuardrailRegistry::new();
        let list: HashSet<String> = ["evil-tenant"].iter().map(|s| s.to_string()).collect();
        registry.register(Arc::new(DenyListGuardrail::new("tenant-ban", list, "tenant_id")));

        let mock = MockClient::ok();
        let call_count = Arc::clone(&mock.call_count);
        let inner = LlmService::new(mock);

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let result = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")).with_tenant_id("evil-tenant"))
            .await;

        let err = result.expect_err("a tenant on the deny-list must be blocked");
        assert!(
            matches!(err, LiterLlmError::HookRejected { .. }),
            "guardrail block should surface as HookRejected, got {err:?}"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            0,
            "inner service must not be called for a denied tenant"
        );
    }

    /// Counterpart to the block test: a tenant absent from the deny-list must
    /// still be let through, and the per-call metadata the guardrail actually
    /// saw must carry the real tenant id (not merely "some map or other").
    ///
    /// Revert: same line as above — with `Arc::clone(&self.metadata)` in
    /// place of `build_call_metadata`, `recorded.get("tenant_id")` is `None`
    /// instead of `Some("good-tenant")`, failing the final assertion.
    #[tokio::test]
    async fn deny_list_guardrail_allows_tenant_absent_from_list() {
        let mut registry = GuardrailRegistry::new();
        let list: HashSet<String> = ["evil-tenant"].iter().map(|s| s.to_string()).collect();
        registry.register(Arc::new(DenyListGuardrail::new("tenant-ban", list, "tenant_id")));

        let seen = Arc::new(std::sync::Mutex::new(None));
        registry.register(Arc::new(RecordingMetadataGuardrail {
            seen: Arc::clone(&seen),
        }));

        let mock = MockClient::ok();
        let call_count = Arc::clone(&mock.call_count);
        let inner = LlmService::new(mock);

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let result = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")).with_tenant_id("good-tenant"))
            .await;

        assert!(
            result.is_ok(),
            "a tenant absent from the deny-list must be allowed through"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "inner service must be called exactly once for an allowed tenant"
        );

        let recorded = seen
            .lock()
            .expect("lock")
            .clone()
            .expect("recording guardrail must have run");
        assert_eq!(
            recorded.get("tenant_id").map(String::as_str),
            Some("good-tenant"),
            "the per-call tenant_id must reach GuardrailContext::metadata; got {recorded:?}"
        );
    }

    /// An `AllowListGuardrail` on `tenant_id` must permit a request whose
    /// tenant is on the list. Before the fix, the field was always absent
    /// from `metadata`, so `AllowListGuardrail` (fail-closed on an absent
    /// field) blocked every request regardless of the list.
    ///
    /// Revert: same as above — with the tenant never reaching `metadata`,
    /// `AllowListGuardrail` blocks (code 1002, field absent) instead of
    /// allowing, and `result.is_ok()` fails.
    #[tokio::test]
    async fn allow_list_guardrail_permits_listed_tenant() {
        let mut registry = GuardrailRegistry::new();
        let list: HashSet<String> = ["good-tenant"].iter().map(|s| s.to_string()).collect();
        registry.register(Arc::new(AllowListGuardrail::new("tenant-allow", list, "tenant_id")));

        let mock = MockClient::ok();
        let call_count = Arc::clone(&mock.call_count);
        let inner = LlmService::new(mock);

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let result = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")).with_tenant_id("good-tenant"))
            .await;

        assert!(
            result.is_ok(),
            "a tenant on the allow-list must be permitted, got {result:?}"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "inner service must be called once"
        );
    }

    /// An `AllowListGuardrail` on `tenant_id` must block a request whose
    /// tenant is *not* on the list — and it must block it for the right
    /// reason (value rejected, code 1001), not merely because the field was
    /// absent (code 1002), which is what happened for every tenant before
    /// per-call metadata was wired up.
    ///
    /// Revert: same line as above. With the tenant never reaching `metadata`,
    /// the block still happens (fail-closed either way) but with code 1002
    /// and the message "required field 'tenant_id' is absent from metadata"
    /// instead of code 1001 / "is not permitted" — the `contains("code=1001")`
    /// assertion fails.
    #[tokio::test]
    async fn allow_list_guardrail_blocks_unlisted_tenant() {
        let mut registry = GuardrailRegistry::new();
        let list: HashSet<String> = ["good-tenant"].iter().map(|s| s.to_string()).collect();
        registry.register(Arc::new(AllowListGuardrail::new("tenant-allow", list, "tenant_id")));

        let mock = MockClient::ok();
        let call_count = Arc::clone(&mock.call_count);
        let inner = LlmService::new(mock);

        let mut svc = GuardrailLayer::with_registry(Arc::new(registry)).layer(inner);
        let err = svc
            .call(LlmRequest::Chat(chat_req("gpt-4")).with_tenant_id("bad-tenant"))
            .await
            .expect_err("a tenant absent from the allow-list must be blocked");

        let LiterLlmError::HookRejected { message } = err else {
            panic!("expected HookRejected, got {err:?}");
        };
        assert!(
            message.contains("code=1001") && message.contains("is not permitted"),
            "block must be an evaluated value rejection, not a missing-field fail-closed; got {message}"
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 0, "inner service must not be called");
    }

    /// Static per-layer metadata (an existing, pre-dating feature) must still
    /// reach every guardrail alongside the newly-populated per-call
    /// `tenant_id`, side by side, both with their exact values.
    ///
    /// Revert: same line as the block/allow tests above — `recorded` would be
    /// missing the `tenant_id` entry entirely, failing that assertion (the
    /// `route` assertion alone would still pass, which is why both are
    /// checked).
    #[tokio::test]
    async fn static_layer_metadata_reaches_guardrail_alongside_per_call_tenant_id() {
        let mut registry = GuardrailRegistry::new();
        let seen = Arc::new(std::sync::Mutex::new(None));
        registry.register(Arc::new(RecordingMetadataGuardrail {
            seen: Arc::clone(&seen),
        }));

        let mut static_meta = HashMap::new();
        static_meta.insert("route".to_string(), "prod-us-east".to_string());

        let inner = LlmService::new(MockClient::ok());
        let mut svc = GuardrailLayer::new(Arc::new(registry), static_meta).layer(inner);
        svc.call(LlmRequest::Chat(chat_req("gpt-4")).with_tenant_id("tenant-A"))
            .await
            .expect("call must succeed");

        let recorded = seen
            .lock()
            .expect("lock")
            .clone()
            .expect("recording guardrail must have run");
        assert_eq!(
            recorded.get("route").map(String::as_str),
            Some("prod-us-east"),
            "static per-layer metadata must survive the merge; got {recorded:?}"
        );
        assert_eq!(
            recorded.get("tenant_id").map(String::as_str),
            Some("tenant-A"),
            "per-call tenant_id must be merged in alongside static metadata; got {recorded:?}"
        );
    }

    /// On a key collision between static per-layer metadata and a per-call
    /// fact, the static (operator-configured) value must win — silently
    /// dropping an operator's explicit configuration in favour of automatic
    /// per-call plumbing would be a new instance of the exact bug class this
    /// fix closes.
    ///
    /// Revert: remove the `layer_metadata.contains_key(TENANT_ID_METADATA_KEY)`
    /// guard in `build_call_metadata` (i.e. always insert the per-call value).
    /// `recorded.get("tenant_id")` becomes `Some("request-tenant")` instead of
    /// `Some("static-tenant")`, failing the assertion.
    #[tokio::test]
    async fn static_metadata_wins_on_key_collision_with_per_call_tenant_id() {
        let mut registry = GuardrailRegistry::new();
        let seen = Arc::new(std::sync::Mutex::new(None));
        registry.register(Arc::new(RecordingMetadataGuardrail {
            seen: Arc::clone(&seen),
        }));

        let mut static_meta = HashMap::new();
        static_meta.insert("tenant_id".to_string(), "static-tenant".to_string());

        let inner = LlmService::new(MockClient::ok());
        let mut svc = GuardrailLayer::new(Arc::new(registry), static_meta).layer(inner);
        svc.call(LlmRequest::Chat(chat_req("gpt-4")).with_tenant_id("request-tenant"))
            .await
            .expect("call must succeed");

        let recorded = seen
            .lock()
            .expect("lock")
            .clone()
            .expect("recording guardrail must have run");
        assert_eq!(
            recorded.get("tenant_id").map(String::as_str),
            Some("static-tenant"),
            "the static per-layer value must win on collision, not the per-call value; got {recorded:?}"
        );
    }
}
