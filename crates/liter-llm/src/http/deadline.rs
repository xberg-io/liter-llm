//! Time limits for HTTP calls.
//!
//! `reqwest` applies a timeout through its client builder, which a caller-supplied transport
//! and a per-request option cannot change. This module applies the same two limits above the
//! transport instead, on every target: a deadline for one attempt of a call that returns one
//! reply, and an idle limit for the gap between the chunks of a stream. Both resolve to
//! [`LiterLlmError::Timeout`], the error kind a `reqwest` timeout reports.
//!
//! The limits are independent of the transport, so a client built by the crate, a
//! caller-supplied `reqwest::Client`, and a custom transport all get the same behaviour, and
//! [`CallOptions::timeout`](crate::CallOptions::timeout) can change them for one call.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;

use crate::error::LiterLlmError;

/// The longest delay the browser `setTimeout` honours: a larger value fires at once. A limit
/// above this is no limit.
#[cfg(target_arch = "wasm32")]
const MAX_TIMER: Duration = Duration::from_millis(i32::MAX as u64);

/// The timer that ends one chunk's wait: `tokio` on native targets, `setTimeout` in a browser.
#[cfg(target_arch = "wasm32")]
type TimerFuture = gloo_timers::future::TimeoutFuture;
#[cfg(not(target_arch = "wasm32"))]
type TimerFuture = tokio::time::Sleep;

fn start_timer(limit: Duration) -> Pin<Box<TimerFuture>> {
    #[cfg(target_arch = "wasm32")]
    {
        Box::pin(gloo_timers::future::sleep(limit))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        Box::pin(tokio::time::sleep(limit))
    }
}

/// The clock a deadline is measured against: the browser clock in a browser, Tokio's elsewhere.
#[cfg(target_arch = "wasm32")]
type Clock = web_time::Instant;
#[cfg(not(target_arch = "wasm32"))]
type Clock = tokio::time::Instant;

/// The time limit of one attempt, from the moment the attempt starts.
///
/// One value covers the whole attempt: sending the request and reading the reply body. The
/// absolute end is fixed when the attempt starts, so several races against the same `Deadline`
/// share one budget instead of each starting a fresh one.
#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    end: Option<Clock>,
}

/// The attempt outlived its `Deadline`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Elapsed;

impl Deadline {
    /// Start the clock for one attempt. `None` means the attempt has no limit.
    ///
    /// A limit the clock cannot represent as an instant is treated as unlimited rather than
    /// panicking, which is what [`Duration::MAX`] would otherwise do.
    pub(crate) fn after(limit: Option<Duration>) -> Self {
        #[cfg(target_arch = "wasm32")]
        let limit = limit.filter(|limit| *limit <= MAX_TIMER);
        Self {
            end: limit.and_then(|limit| Clock::now().checked_add(limit)),
        }
    }

    /// Await `fut` unless the deadline passes first. A reply that is ready wins over the timer.
    ///
    /// Dropping `fut` aborts the request that it holds: `reqwest`'s wasm client aborts its
    /// `fetch` when the send future or the response is dropped, and the native client drops the
    /// connection attempt with it.
    pub(crate) async fn race<F: Future>(self, fut: F) -> Result<F::Output, Elapsed> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            match self.end {
                None => Ok(fut.await),
                Some(end) => tokio::time::timeout_at(end, fut).await.map_err(|_| Elapsed),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            use std::task::Poll;

            let Some(end) = self.end else {
                return Ok(fut.await);
            };
            let mut fut = std::pin::pin!(fut);
            let mut timer = std::pin::pin!(gloo_timers::future::sleep(end.saturating_duration_since(Clock::now())));
            std::future::poll_fn(|cx| {
                if let Poll::Ready(output) = fut.as_mut().poll(cx) {
                    return Poll::Ready(Ok(output));
                }
                if timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(Elapsed));
                }
                Poll::Pending
            })
            .await
        }
    }

    /// Await a fallible `fut`, mapping a passed deadline to `LiterLlmError::Timeout`.
    pub(crate) async fn run<T, F>(self, fut: F) -> crate::error::Result<T>
    where
        F: Future<Output = crate::error::Result<T>>,
    {
        match self.race(fut).await {
            Ok(result) => result,
            Err(Elapsed) => Err(LiterLlmError::Timeout),
        }
    }
}

pin_project_lite::pin_project! {
    /// A byte stream that ends with `LiterLlmError::Timeout` when no chunk arrives within `limit`.
    ///
    /// The timer restarts after every chunk, as a read timeout does. After the timeout the
    /// stream is finished, and dropping it aborts the request.
    pub(crate) struct IdleTimeout<S> {
        #[pin]
        inner: S,
        limit: Option<Duration>,
        timer: Option<Pin<Box<TimerFuture>>>,
        finished: bool,
    }
}

/// Limit the gap between the chunks of `stream` to `limit`. `None` means no limit.
pub(crate) fn idle_timeout<S>(stream: S, limit: Option<Duration>) -> IdleTimeout<S> {
    #[cfg(target_arch = "wasm32")]
    let limit = limit.filter(|limit| *limit <= MAX_TIMER);
    IdleTimeout {
        inner: stream,
        limit,
        timer: None,
        finished: false,
    }
}

impl<S, E> Stream for IdleTimeout<S>
where
    S: Stream<Item = Result<Bytes, E>>,
    LiterLlmError: From<E>,
{
    type Item = Result<Bytes, LiterLlmError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        use std::future::Future;
        use std::task::Poll;

        let mut this = self.project();
        if *this.finished {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(item) => {
                *this.timer = None;
                Poll::Ready(item.map(|chunk| chunk.map_err(LiterLlmError::from)))
            }
            Poll::Pending => {
                let Some(limit) = *this.limit else {
                    return Poll::Pending;
                };
                let timer = this.timer.get_or_insert_with(|| start_timer(limit));
                if timer.as_mut().poll(cx).is_ready() {
                    *this.timer = None;
                    *this.finished = true;
                    return Poll::Ready(Some(Err(LiterLlmError::Timeout)));
                }
                Poll::Pending
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn races_against_one_deadline_share_its_budget() {
        let deadline = Deadline::after(Some(Duration::from_millis(100)));

        let first = deadline.race(tokio::time::sleep(Duration::from_millis(60))).await;
        assert!(first.is_ok(), "the send must fit in the attempt budget");

        let second = deadline.race(tokio::time::sleep(Duration::from_millis(60))).await;
        assert!(
            matches!(second, Err(Elapsed)),
            "the body read must see the 40 ms left, not a fresh 100 ms"
        );
    }

    #[tokio::test]
    async fn a_deadline_without_a_limit_passes_through() {
        let deadline = Deadline::after(None);
        assert!(deadline.race(async { 7 }).await.is_ok());
    }

    #[tokio::test]
    async fn an_unrepresentable_limit_is_unlimited() {
        let deadline = Deadline::after(Some(Duration::MAX));
        assert!(
            deadline.race(async { 7 }).await.is_ok(),
            "a limit the clock cannot represent must not panic"
        );
    }
}
