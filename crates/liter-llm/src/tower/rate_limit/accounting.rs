//! Cancellation-safe store writes for the rate-limit layers.
//!
//! Accounting runs after the provider response, on a future the caller owns:
//! dropping that future — a cancelled call, an abandoned stream — would cancel a
//! pending store write and lose usage the provider already billed.  These
//! helpers hand every post-response write to the runtime that called the
//! service, and let a caller that stays wait for it to commit.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use super::RateLimitStore;
use super::RateLimitStoreError;
use super::upstream::{QuotaObservingStream, observe_retry_after};
use crate::client::{BoxFuture, BoxStream};
use crate::error::{LiterLlmError, Result as LiterResult};
use crate::tower::cost::observe_stream_usage;
use crate::tower::types::LlmResponse;
use crate::types::ChatCompletionChunk;

/// Map a [`RateLimitStoreError`] to [`LiterLlmError::InternalError`].
pub(super) fn store_error(error: RateLimitStoreError) -> LiterLlmError {
    LiterLlmError::InternalError {
        message: format!("rate limit store: {error}"),
    }
}

/// A post-response store write that outlives the future that started it.
///
/// [`start`](Self::start) polls the write once inside `runtime`, so the default
/// [`InMemoryRateLimitStore`](super::InMemoryRateLimitStore) — whose futures
/// resolve immediately — completes inline, and hands a pending write to that
/// runtime so it finishes whatever the caller does.  A caller that stays calls
/// [`commit`](Self::commit), or polls [`poll_commit`](Self::poll_commit) from its
/// stream, and therefore observes the write before its next admission check.
pub(super) enum StoreWrite {
    /// Nothing left to wait for.
    Done,
    /// Detached on the originating runtime; dropping the handle lets it finish.
    Spawned(tokio::task::JoinHandle<()>),
    /// Pending without a runtime to own it: the caller's executor drives it.
    Pending(DetachedWrite),
}

impl StoreWrite {
    /// Submit `write` on `runtime`, completing inline when it is already ready.
    pub(super) fn start(write: BoxFuture<'static, ()>, runtime: Option<&tokio::runtime::Handle>) -> Self {
        let mut write = write;
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match runtime {
            // ~keep Enter the originating runtime before the first poll: a store that
            // ~keep arms a timer or starts reactor I/O on that poll panics outside one.
            Some(runtime) => {
                let _entered = runtime.enter();
                if write.as_mut().poll(&mut cx).is_ready() {
                    return Self::Done;
                }
                Self::Spawned(runtime.spawn(write))
            }
            // ~keep Without a runtime the store cannot need one — the same futures are
            // ~keep polled by whatever executor drives the layers — so this single poll
            // ~keep lets a store that resolves immediately record before the callback
            // ~keep returns, and a write that suspends waits for a runtime to hand it to.
            None => {
                if write.as_mut().poll(&mut cx).is_ready() {
                    Self::Done
                } else {
                    Self::Pending(DetachedWrite(Some(write)))
                }
            }
        }
    }

    /// Wait for the write to finish.
    async fn commit(self) {
        match self {
            Self::Done => {}
            Self::Spawned(task) => warn_on_join_error(task.await),
            Self::Pending(mut detached) => {
                // ~keep Keep the write in the guard while polling: a caller cancelled
                // ~keep mid-wait drops `detached`, whose `Drop` hands the unfinished
                // ~keep future to the runtime that is current then, so the windows the
                // ~keep write has not reached yet are not lost.
                std::future::poll_fn(|cx| {
                    let Some(write) = detached.0.as_mut() else {
                        return Poll::Ready(());
                    };
                    let ready = write.as_mut().poll(cx).is_ready();
                    if ready {
                        detached.0 = None;
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
        }
    }

    /// Poll the write to completion, registering `cx` for the wakeup.
    pub(super) fn poll_commit(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let finished = match self {
            Self::Done => return Poll::Ready(()),
            Self::Spawned(task) => match Pin::new(task).poll(cx) {
                Poll::Ready(result) => Some(result),
                Poll::Pending => None,
            },
            Self::Pending(detached) => {
                // ~keep A completed write is cleared here so dropping the wrapper does
                // ~keep not hand a finished future to a runtime or log it as uncounted.
                let ready = match detached.0.as_mut() {
                    Some(write) => write.as_mut().poll(cx).is_ready(),
                    None => true,
                };
                if ready {
                    detached.0 = None;
                    Some(Ok(()))
                } else {
                    None
                }
            }
        };
        match finished {
            None => Poll::Pending,
            Some(result) => {
                warn_on_join_error(result);
                *self = Self::Done;
                Poll::Ready(())
            }
        }
    }
}

/// Report a write whose task ended without running to completion.
fn warn_on_join_error(result: std::result::Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::warn!(%error, "rate limit store: accounting task did not finish");
    }
}

/// A store write that no runtime owns yet.
///
/// Dropping it hands the write to the runtime that is available now — the layer
/// itself may have been called outside Tokio while its stream is polled inside
/// it — instead of discarding tokens the provider already billed.  With no
/// runtime at all there is no executor to finish the write, so the shortfall is
/// logged.
pub(super) struct DetachedWrite(Option<BoxFuture<'static, ()>>);

impl Drop for DetachedWrite {
    fn drop(&mut self) {
        let Some(write) = self.0.take() else { return };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(write);
            }
            Err(_) => {
                tracing::warn!("rate limit store: no runtime to finish a suspended store write; it was not counted")
            }
        }
    }
}

/// Hand-off point from a synchronous usage callback to its stream.
pub(super) type WriteSlot = Arc<Mutex<Option<StoreWrite>>>;

/// Create an empty hand-off slot.
pub(super) fn write_slot() -> WriteSlot {
    Arc::new(Mutex::new(None))
}

/// Start `write` on `runtime` and leave it in `slot` for the stream to settle.
///
/// The usage callback runs synchronously inside `poll_next`, and also while an
/// abandoned stream drains, so it cannot await its own accounting.
pub(super) fn dispatch(slot: &WriteSlot, write: BoxFuture<'static, ()>, runtime: Option<&tokio::runtime::Handle>) {
    let write = StoreWrite::start(write, runtime);
    *lock_slot(slot) = Some(write);
}

/// Submit `write`, then wait for it to commit.
pub(super) async fn commit_write(write: BoxFuture<'static, ()>, runtime: Option<&tokio::runtime::Handle>) {
    StoreWrite::start(write, runtime).commit().await;
}

/// Take the store write a usage callback left for its stream.
fn lock_slot(slot: &Mutex<Option<StoreWrite>>) -> MutexGuard<'_, Option<StoreWrite>> {
    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Stream adapter that settles post-response accounting before it reports the
/// end of the stream.
///
/// Waiting for the write means a consumer that starts its next request the
/// moment the stream ends sees the usage, instead of reading a total that is
/// still short by the response it just consumed.
pub(super) struct SettlingStream {
    inner: BoxStream<'static, LiterResult<ChatCompletionChunk>>,
    /// Filled by the usage callback when the inner stream ends.
    slot: WriteSlot,
    /// The write taken from `slot`, or set on an earlier poll.
    settling: Option<StoreWrite>,
}

impl SettlingStream {
    /// Wrap `inner`, whose usage callback hands its write to `slot`.
    pub(super) fn new(inner: BoxStream<'static, LiterResult<ChatCompletionChunk>>, slot: WriteSlot) -> Self {
        Self {
            inner,
            slot,
            settling: None,
        }
    }
}

impl futures_core::Stream for SettlingStream {
    type Item = LiterResult<ChatCompletionChunk>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(write) = this.settling.as_mut() {
                match write.poll_commit(cx) {
                    Poll::Ready(()) => {
                        this.settling = None;
                        return Poll::Ready(None);
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(None) => {
                    this.settling = lock_slot(&this.slot).take();
                    if this.settling.is_none() {
                        return Poll::Ready(None);
                    }
                }
                emitted => return emitted,
            }
        }
    }
}

/// Record the wait a failed call asked for, when it carries one.
///
/// The error already reached the caller, so a failed write is logged: the call
/// still stands, and the next admission falls back to the local window.
pub(super) async fn record_error_retry_after(
    store: &Arc<dyn RateLimitStore>,
    key: &str,
    error: &LiterLlmError,
    window: Duration,
) {
    if let Some(retry_after) = error.retry_after() {
        observe_retry_after(Arc::clone(store), key.to_owned(), retry_after, window).await;
    }
}

/// Account an admitted response: its tokens, and any rate-limit event inside
/// a stream.
///
/// // ~keep LlmResponse::usage() always returns None for ChatStream; a stream's
/// tokens are recorded once it completes instead of silently skipping every
/// streamed request.
pub(super) async fn account_response(
    resp: LlmResponse,
    store: &Arc<dyn RateLimitStore>,
    key: String,
    window: Duration,
    cache_hit: bool,
    runtime: Option<tokio::runtime::Handle>,
) -> LiterResult<LlmResponse> {
    match resp {
        LlmResponse::ChatStream(stream) => {
            let stream = accounted_stream(stream, store, key, window, runtime);
            Ok(LlmResponse::ChatStream(stream))
        }
        other => {
            if !cache_hit && let Some(usage) = other.usage() {
                let tokens = usage.prompt_tokens + usage.completion_tokens;
                let tokens_record = Box::pin(record_tokens(Arc::clone(store), key, tokens, window));
                commit_write(tokens_record, runtime.as_ref()).await;
            }
            Ok(other)
        }
    }
}

/// Wrap a stream so its token usage and mid-stream error delays reach the store.
///
/// // ~keep A rate-limit event inside the stream arrives after the call returned,
/// so the quota wrapper records its `Retry-After` as it passes through.
fn accounted_stream(
    stream: BoxStream<'static, LiterResult<ChatCompletionChunk>>,
    store: &Arc<dyn RateLimitStore>,
    key: String,
    window: Duration,
    runtime: Option<tokio::runtime::Handle>,
) -> BoxStream<'static, LiterResult<ChatCompletionChunk>> {
    let observed_stream = Box::pin(QuotaObservingStream::new(
        stream,
        Arc::clone(store),
        key.clone(),
        window,
        runtime.clone(),
    ));
    let slot = write_slot();
    let callback_slot = Arc::clone(&slot);
    let stored = Arc::clone(store);
    let callback_runtime = runtime;
    let observed = observe_stream_usage(observed_stream, move |usage| {
        let Some(usage) = usage else { return };
        let tokens = usage.prompt_tokens + usage.completion_tokens;
        // ~keep The callback is synchronous and also runs while an abandoned
        // ~keep stream drains, so the write starts here and the stream wrapper
        // ~keep settles it once the stream ends.
        let tokens_record = Box::pin(record_tokens(Arc::clone(&stored), key.clone(), tokens, window));
        dispatch(&callback_slot, tokens_record, callback_runtime.as_ref());
    });
    Box::pin(SettlingStream::new(observed, slot))
}

/// Add `tokens` to `key`'s window, logging a store failure.
///
/// The response already reached the caller, so a failed token write has nowhere
/// to be returned; the call stands and the shortfall is reported in the log.
async fn record_tokens(store: Arc<dyn RateLimitStore>, key: String, tokens: u64, window: Duration) {
    if let Err(error) = store.record(&key, tokens, window).await {
        tracing::warn!(%error, "rate limit store: token accounting failed");
    }
}
