//! The server side: one keeper stream as model events, with the retries.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};

use base64::Engine as _;
use futures_core::Stream;
use harness_types::{ModelEvent, NativeItem, ProviderError};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::handoff::{NativeStreamHandoff, NativeStreamTracker};
use super::open::{cancel_in_background, open_and_attach, AttachedStream, StreamRequest};
use super::protocol::{KeeperHttpClient, KeeperHttpFrame, KeeperHttpOpen, NativeDecoderSpec};
use super::{is_keeper_fence_event, KEEPER_FENCE_KIND, NATIVE_KEEPER_BACKEND};
use crate::agy_accounts::{AfterRefusal, AgyRotation};
use crate::stream::{
    commits_output, is_idle_timeout, is_retryable, notify_retry, RetryBudget, RetryObserver, SseDecoding,
    SseEventDecoder,
};
use crate::BoxFuture;

type StreamItem = Result<ModelEvent, ProviderError>;

pub(super) enum KeeperStreamPhase {
    AwaitingHead {
        attempt_started: tokio::time::Instant,
    },
    Replaying {
        target_offset: u64,
        replayed_offset: u64,
    },
    Streaming {
        consumed_offset: u64,
    },
    SleepingRetry {
        sleep: Pin<Box<tokio::time::Sleep>>,
    },
    Reopening {
        fut: BoxFuture<Result<AttachedStream, ProviderError>>,
    },
    /// The events decoded before the error go out first.
    Failed {
        err: Option<ProviderError>,
    },
    Done,
}

pub(super) struct KeeperStreamRegistration {
    pub(super) session_id: String,
    pub(super) tracker: Arc<NativeStreamTracker>,
    pub(super) stream_id_slot: Arc<Mutex<String>>,
}

/// A request that another account can send when the current one is refused.
pub(super) struct RotatingRequest {
    pub(super) rotation: AgyRotation,
    pub(super) open: KeeperHttpOpen,
}

pub(super) struct KeeperModelStream {
    pub(super) client: Arc<dyn KeeperHttpClient>,
    pub(super) stream_id: String,
    pub(super) stream_id_slot: Arc<Mutex<String>>,
    pub(super) preserved: Arc<AtomicBool>,
    pub(super) registration: Option<KeeperStreamRegistration>,
    pub(super) rx: mpsc::Receiver<KeeperHttpFrame>,
    pub(super) cancel: CancellationToken,
    pub(super) cancel_fut: Pin<Box<WaitForCancellationFutureOwned>>,
    pub(super) idle_timeout_ms: u64,
    pub(super) decoder_spec: NativeDecoderSpec,
    pub(super) budget: RetryBudget,
    pub(super) retry_observer: Option<RetryObserver>,
    pub(super) agy_request: Option<RotatingRequest>,
    pub(super) decoding: SseDecoding<Box<dyn SseEventDecoder>>,
    pub(super) pending_events: VecDeque<ModelEvent>,
    /// Something other than metadata went out, so the request must not be sent again here.
    pub(super) committed: bool,
    /// The last event of the answer went out.
    pub(super) complete: bool,
    pub(super) phase: KeeperStreamPhase,
}

impl Drop for KeeperModelStream {
    fn drop(&mut self) {
        if let Some(reg) = self.registration.take() {
            reg.tracker.unregister(&reg.session_id, &reg.stream_id_slot);
        }
        if !self.preserved.load(Ordering::Acquire) {
            let rest = self.complete.then(|| std::mem::replace(&mut self.rx, mpsc::channel(1).1));
            cancel_in_background(&self.client, std::mem::take(&mut self.stream_id), rest);
        }
    }
}

impl KeeperModelStream {
    fn build_fence_event(&self, deploy_id: u64, cut_offset: u64, head_received: bool) -> ModelEvent {
        let handoff = NativeStreamHandoff {
            stream_id: self.stream_id.clone(),
            cut_offset,
            head_received,
            idle_timeout_ms: self.idle_timeout_ms,
            decoder: self.decoder_spec.clone(),
            retry_spec: Some(self.budget.clone()),
        };
        ModelEvent::NativeItemCaptured {
            item: NativeItem {
                backend: NATIVE_KEEPER_BACKEND.to_owned(),
                kind: KEEPER_FENCE_KIND.to_owned(),
                payload: json!({
                    "deploy_id": deploy_id,
                    "native": handoff,
                }),
            },
        }
    }

    /// The answer broke off. While nothing of it was used this is like a refused request; after that only the turn
    /// can decide, because it has to drop the partial output first.
    fn handle_stream_failure(
        &mut self,
        err: ProviderError,
        retryable: bool,
        retry_after_ms: Option<u64>,
        attempt_started: Option<tokio::time::Instant>,
    ) {
        let used = self.committed || self.pending_events.iter().any(commits_output);
        let outcome = if used || is_idle_timeout(&err) {
            Err(err)
        } else {
            self.handle_retryable_failure(err, retryable, retry_after_ms, attempt_started)
        };
        if let Err(err) = outcome {
            self.phase = KeeperStreamPhase::Failed { err: Some(err) };
        }
    }

    fn handle_decode_failure(&mut self, err: ProviderError) {
        let retryable = is_retryable(&err);
        self.handle_stream_failure(err, retryable, None, None);
    }

    fn handle_head_error(
        &mut self,
        frame: KeeperHttpFrame,
        attempt_started: tokio::time::Instant,
    ) -> Result<(), ProviderError> {
        let (mapped, retryable, retry_after_ms) = frame.into_retry_parts(self.decoder_spec.is_gemini());
        self.handle_retryable_failure(mapped, retryable, retry_after_ms, Some(attempt_started))
    }

    fn handle_retryable_failure(
        &mut self,
        mut err: ProviderError,
        retryable: bool,
        retry_after_ms: Option<u64>,
        attempt_started: Option<tokio::time::Instant>,
    ) -> Result<(), ProviderError> {
        if let Some(RotatingRequest { rotation, open }) = &mut self.agy_request {
            err = match rotation.refused(err) {
                AfterRefusal::NextAccount => {
                    rotation.set_account_header(&mut open.headers);
                    let request = StreamRequest::Open(open.clone());
                    self.budget.reset();
                    self.pending_events.clear();
                    self.phase = KeeperStreamPhase::Reopening { fut: self.replace_stream(request) };
                    return Ok(());
                }
                AfterRefusal::GiveUp(err) => return Err(err),
                AfterRefusal::SameAccount(err) => err,
            };
        }
        let waited = attempt_started.map(|started| started.elapsed());
        let (notice, delay) = self.budget.next(err, retryable, retry_after_ms, waited)?;
        if let Some(obs) = &self.retry_observer {
            obs(notice);
        } else {
            notify_retry(notice);
        }
        self.pending_events.clear();
        self.phase = KeeperStreamPhase::SleepingRetry { sleep: Box::pin(tokio::time::sleep(delay)) };
        Ok(())
    }

    fn replace_stream(&self, request: StreamRequest) -> BoxFuture<Result<AttachedStream, ProviderError>> {
        open_and_attach(Arc::clone(&self.client), request, Some(self.stream_id.clone()))
    }
}

impl KeeperModelStream {
    /// Ends the stream with `err`.
    fn fail(&mut self, err: ProviderError) -> Option<StreamItem> {
        self.phase = KeeperStreamPhase::Done;
        Some(Err(err))
    }

    /// The keeper has a new stream for this request.
    fn switch_to(&mut self, (stream_id, rx): AttachedStream) {
        self.stream_id = stream_id.clone();
        *self.stream_id_slot.lock().unwrap() = stream_id;
        self.rx = rx;
        self.decoding.restart(self.decoder_spec.build());
        self.phase = KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() };
    }

    /// Before the answer begins. Like the other `on_` functions it returns what the reader gets now, if anything.
    fn on_head(&mut self, frame: Option<KeeperHttpFrame>, attempt_started: tokio::time::Instant) -> Option<StreamItem> {
        match frame {
            // A refusal arrives as an error frame: the keeper only reports a head for a 2xx answer.
            Some(KeeperHttpFrame::Head { .. }) => {
                if let Some(request) = &self.agy_request {
                    request.rotation.served();
                }
                self.phase = KeeperStreamPhase::Streaming { consumed_offset: 0 };
            }
            Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received }) => {
                return Some(Ok(self.build_fence_event(deploy_id, offset, head_received)));
            }
            Some(frame @ KeeperHttpFrame::Error { .. }) => {
                if let Err(err) = self.handle_head_error(frame, attempt_started) {
                    return self.fail(err);
                }
            }
            Some(KeeperHttpFrame::Chunk { .. } | KeeperHttpFrame::Eof { .. }) => {}
            None => {
                let err = detached("before response headers", true);
                self.handle_stream_failure(err, true, None, Some(attempt_started));
            }
        }
        None
    }

    /// Decodes again, without showing it, what the previous server process has already shown: the bytes before
    /// `target`.
    fn on_replay(&mut self, frame: Option<KeeperHttpFrame>, target: u64) -> Option<StreamItem> {
        match frame {
            // The previous process has already judged the head.
            Some(KeeperHttpFrame::Head { .. }) => {}
            Some(KeeperHttpFrame::Chunk { offset, data_b64 }) => {
                let bytes = match decode_chunk(&data_b64) {
                    Ok(bytes) => bytes,
                    Err(err) => return self.fail(err),
                };
                let end = offset.saturating_add(bytes.len() as u64);
                let shown = target.saturating_sub(offset).min(bytes.len() as u64) as usize;
                if let Err(err) = self.decoding.push(&bytes[..shown], &mut VecDeque::new()) {
                    return self.fail(err);
                }
                if end < target {
                    self.phase = KeeperStreamPhase::Replaying { target_offset: target, replayed_offset: end };
                    return None;
                }
                self.phase = match self.decoding.push(&bytes[shown..], &mut self.pending_events) {
                    Ok(()) => KeeperStreamPhase::Streaming { consumed_offset: end },
                    Err(err) => KeeperStreamPhase::Failed { err: Some(err) },
                };
            }
            Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received }) => {
                return Some(Ok(self.build_fence_event(deploy_id, offset, head_received)));
            }
            // The answer ended exactly at the cut.
            Some(KeeperHttpFrame::Eof { .. }) => {
                self.phase = match self.decoding.finish(&mut self.pending_events) {
                    Ok(()) => KeeperStreamPhase::Done,
                    Err(err) => KeeperStreamPhase::Failed { err: Some(err) },
                };
            }
            Some(frame @ KeeperHttpFrame::Error { .. }) => {
                let (err, _, _) = frame.into_retry_parts(self.decoder_spec.is_gemini());
                return self.fail(err);
            }
            None => return self.fail(detached("during handoff replay", false)),
        }
        None
    }

    fn on_answer(&mut self, frame: Option<KeeperHttpFrame>, consumed_offset: u64) -> Option<StreamItem> {
        match frame {
            Some(KeeperHttpFrame::Head { .. }) => {}
            Some(KeeperHttpFrame::Chunk { offset, data_b64 }) => {
                let bytes = match decode_chunk(&data_b64) {
                    Ok(bytes) => bytes,
                    Err(err) => return self.fail(err),
                };
                let end = offset.saturating_add(bytes.len() as u64);
                match self.decoding.push(&bytes, &mut self.pending_events) {
                    Ok(()) => {
                        self.phase = KeeperStreamPhase::Streaming { consumed_offset: end.max(consumed_offset) };
                    }
                    Err(err) => self.handle_decode_failure(err),
                }
            }
            Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received }) => {
                return Some(Ok(self.build_fence_event(deploy_id, offset.max(consumed_offset), head_received)));
            }
            Some(KeeperHttpFrame::Eof { .. }) => match self.decoding.finish(&mut self.pending_events) {
                Ok(()) => self.phase = KeeperStreamPhase::Done,
                Err(err) => self.handle_decode_failure(err),
            },
            Some(frame @ KeeperHttpFrame::Error { .. }) => {
                let (err, retryable, retry_after_ms) = frame.into_retry_parts(self.decoder_spec.is_gemini());
                self.handle_stream_failure(err, retryable, retry_after_ms, None);
            }
            None => self.handle_stream_failure(detached("unexpectedly", true), true, None, None),
        }
        None
    }
}

fn decode_chunk(data_b64: &str) -> Result<Vec<u8>, ProviderError> {
    let decoded = base64::engine::general_purpose::STANDARD.decode(data_b64);
    decoded.map_err(|e| ProviderError::Protocol { message: format!("invalid keeper http base64 chunk: {e}") })
}

/// The keeper stopped sending frames without a last one.
fn detached(when: &str, retryable: bool) -> ProviderError {
    ProviderError::Transport { message: format!("keeper http attachment closed {when}"), retryable }
}

impl Stream for KeeperModelStream {
    type Item = StreamItem;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(ev) = this.pending_events.pop_front() {
                this.committed |= !is_keeper_fence_event(&ev) && commits_output(&ev);
                this.complete |= matches!(ev, ModelEvent::Finished { .. });
                return Poll::Ready(Some(Ok(ev)));
            }
            // Polled in every phase, so that a cancelled stream wakes at once, even in a pause before a retry.
            if this.cancel.is_cancelled() || this.cancel_fut.as_mut().poll(cx).is_ready() {
                return Poll::Ready(this.fail(ProviderError::Cancelled));
            }

            let item = match &mut this.phase {
                KeeperStreamPhase::Done => return Poll::Ready(None),
                KeeperStreamPhase::Failed { err } => {
                    let err = err.take();
                    this.phase = KeeperStreamPhase::Done;
                    return Poll::Ready(err.map(Err));
                }
                KeeperStreamPhase::SleepingRetry { sleep } => {
                    ready!(sleep.as_mut().poll(cx));
                    let request = StreamRequest::Reopen(this.stream_id.clone());
                    this.phase = KeeperStreamPhase::Reopening { fut: this.replace_stream(request) };
                    None
                }
                KeeperStreamPhase::Reopening { fut } => match ready!(fut.as_mut().poll(cx)) {
                    Ok(attached) => {
                        this.switch_to(attached);
                        None
                    }
                    Err(err) => this.fail(err),
                },
                &mut KeeperStreamPhase::AwaitingHead { attempt_started } => {
                    let frame = ready!(this.rx.poll_recv(cx));
                    this.on_head(frame, attempt_started)
                }
                &mut KeeperStreamPhase::Replaying { target_offset, replayed_offset }
                    if replayed_offset >= target_offset =>
                {
                    this.phase = KeeperStreamPhase::Streaming { consumed_offset: replayed_offset };
                    None
                }
                &mut KeeperStreamPhase::Replaying { target_offset, .. } => {
                    let frame = ready!(this.rx.poll_recv(cx));
                    this.on_replay(frame, target_offset)
                }
                &mut KeeperStreamPhase::Streaming { consumed_offset } => {
                    let frame = ready!(this.rx.poll_recv(cx));
                    this.on_answer(frame, consumed_offset)
                }
            };
            if item.is_some() {
                return Poll::Ready(item);
            }
        }
    }
}
