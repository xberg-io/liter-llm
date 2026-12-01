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

use super::RateLimitStoreError;
use crate::client::{BoxFuture, BoxStream};
use crate::error::{LiterLlmError, Result as LiterResult};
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
