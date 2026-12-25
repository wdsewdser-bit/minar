//! What the Claude and the AGY bridge share about a running turn: how others stop it, how they learn that it is
//! over, and how its events reach the caller.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{BackendEvent, ProviderError};
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::BackendStream;

/// A running turn as everyone but its own task sees it.
#[derive(Clone)]
pub(crate) struct TurnControl {
    run_id: String,
    stops: mpsc::UnboundedSender<()>,
    stopping: Arc<AtomicBool>,
    over: CancellationToken,
}

impl TurnControl {
    pub(crate) fn new(run_id: &str) -> (Self, TurnSignals) {
        let (stops, requests) = mpsc::unbounded_channel();
        let (stopping, over) = (Arc::new(AtomicBool::new(false)), CancellationToken::new());
        let signals = TurnSignals { requests, stopping: Arc::clone(&stopping), _over: over.clone().drop_guard() };
        (Self { run_id: run_id.to_owned(), stops, stopping, over }, signals)
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Asks the turn to stop. After the first request it ends in order, after the second one its process is killed.
    /// False when the turn no longer listens.
    pub(crate) fn stop(&self) -> bool {
        self.stopping.store(true, Ordering::Release);
        self.stops.send(()).is_ok()
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    pub(crate) fn is_over(&self) -> bool {
        self.over.is_cancelled()
    }

    /// Waits for the end of the turn. False when that takes longer than `limit`.
    pub(crate) async fn over_within(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, self.over.cancelled()).await.is_ok()
    }

    /// Makes room for the next turn of the session: asks this one to stop, unless someone already did, and waits.
    pub(crate) async fn supersede(&self, limit: Duration) -> bool {
        if !self.is_over() && !self.is_stopping() {
            self.stop();
        }
        self.over_within(limit).await
    }
}

/// The same turn as its own task sees it. Dropping this ends the turn for everyone else, also when the task panics.
pub(crate) struct TurnSignals {
    requests: mpsc::UnboundedReceiver<()>,
    stopping: Arc<AtomicBool>,
    _over: DropGuard,
}

impl TurnSignals {
    /// The next request to stop. Waits forever once nobody is left who could send one.
    pub(crate) async fn stop_requested(&mut self) {
        if self.requests.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Notes a stop that did not come through `TurnControl::stop`.
    pub(crate) fn mark_stopping(&self) {
        self.stopping.store(true, Ordering::Release);
    }
}

pub(crate) type TurnEvent = Result<BackendEvent, ProviderError>;

/// Where a turn puts its events. It goes on to its end even when the caller has dropped the stream.
pub(crate) struct TurnEvents(mpsc::UnboundedSender<TurnEvent>);

impl TurnEvents {
    pub(crate) fn channel() -> (Self, BackendStream) {
        let (events, received) = mpsc::unbounded_channel();
        (Self(events), Box::pin(ReceivedEvents(received)))
    }

    pub(crate) fn send(&self, event: TurnEvent) {
        let _ = self.0.send(event);
    }

    pub(crate) fn send_all(&self, events: impl IntoIterator<Item = TurnEvent>) {
        events.into_iter().for_each(|event| self.send(event));
    }

    pub(crate) fn fail(&self, error: ProviderError) {
        self.send(Err(error));
    }

    pub(crate) fn warn(&self, message: impl Into<String>) {
        self.send(Ok(BackendEvent::Warning { message: message.into() }));
    }
}

/// After a panic in the task of the turn the stream ends too, which looks like a complete answer.
impl Drop for TurnEvents {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let message = "the task of the turn stopped before its end".to_owned();
            self.fail(ProviderError::Transport { message, retryable: true });
        }
    }
}

struct ReceivedEvents(mpsc::UnboundedReceiver<TurnEvent>);

impl Stream for ReceivedEvents {
    type Item = TurnEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn a_turn_is_over_when_its_task_ends_or_panics() {
        for panics in [false, true] {
            let (control, signals) = TurnControl::new("run");
            let (events, mut stream) = TurnEvents::channel();
            assert!(!control.is_over());
            assert!(!control.over_within(Duration::ZERO).await);
            let task = tokio::spawn(async move {
                let _held = (signals, events);
                assert!(!panics, "a bug in the turn");
            });
            assert!(control.over_within(LONG).await, "panics: {panics}");
            assert!(control.is_over());
            assert_eq!(task.await.is_err(), panics);
            assert!(!control.stop(), "nobody listens any more");
            let last = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await;
            assert_eq!(matches!(last, Some(Err(ProviderError::Transport { retryable: true, .. }))), panics);
            assert_eq!(last.is_none(), !panics);
        }
    }

    #[tokio::test]
    async fn the_next_turn_does_not_repeat_a_stop_that_someone_already_asked_for() {
        let (control, mut signals) = TurnControl::new("run");
        assert!(!control.is_stopping());
        assert!(control.stop());
        assert!(control.is_stopping());
        assert!(!control.supersede(Duration::ZERO).await);
        signals.stop_requested().await;
        // A second request would kill the process instead of letting the turn end in order.
        assert!(tokio::time::timeout(Duration::from_millis(20), signals.stop_requested()).await.is_err());

        let (control, mut signals) = TurnControl::new("run");
        let turn = tokio::spawn(async move { signals.stop_requested().await });
        assert!(control.supersede(LONG).await, "nobody had asked it to stop yet");
        turn.await.unwrap();
    }
}
