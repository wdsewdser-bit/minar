//! The server side: one keeper stream as model events, with the retries.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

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
    /// 先交出同一批里已解出的事件，再报错 / Hand out the events already decoded from the same batch, then the error.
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
    pub(super) phase: KeeperStreamPhase,
}

impl Drop for KeeperModelStream {
    fn drop(&mut self) {
        if let Some(reg) = self.registration.take() {
            reg.tracker.unregister(&reg.session_id, &reg.stream_id_slot);
        }
        if !self.preserved.load(Ordering::Acquire) {
            cancel_in_background(&self.client, std::mem::take(&mut self.stream_id));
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

    fn process_bytes(&mut self, bytes: &[u8], emit: bool) -> Result<(), ProviderError> {
        if emit {
            self.decoding.push(bytes, &mut self.pending_events)
        } else {
            self.decoding.push(bytes, &mut VecDeque::new())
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

impl Stream for KeeperModelStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(ev) = this.pending_events.pop_front() {
                this.committed |= !is_keeper_fence_event(&ev) && commits_output(&ev);
                return Poll::Ready(Some(Ok(ev)));
            }
            // Poll cancel_fut so cancellation always registers a waker and wakes promptly
            // even while sleeping in retry backoff or awaiting upstream headers/chunks.
            if this.cancel.is_cancelled() || this.cancel_fut.as_mut().poll(cx).is_ready() {
                this.phase = KeeperStreamPhase::Done;
                return Poll::Ready(Some(Err(ProviderError::Cancelled)));
            }

            match &mut this.phase {
                KeeperStreamPhase::Done => return Poll::Ready(None),
                KeeperStreamPhase::Failed { err } => {
                    let err = err.take();
                    this.phase = KeeperStreamPhase::Done;
                    return Poll::Ready(err.map(Err));
                }
                KeeperStreamPhase::SleepingRetry { sleep } => match sleep.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(()) => {
                        let request = StreamRequest::Reopen(this.stream_id.clone());
                        this.phase = KeeperStreamPhase::Reopening { fut: this.replace_stream(request) };
                    }
                },
                KeeperStreamPhase::Reopening { fut } => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok((new_id, new_rx))) => {
                        this.stream_id = new_id.clone();
                        *this.stream_id_slot.lock().unwrap() = new_id;
                        this.rx = new_rx;
                        this.decoding.restart(this.decoder_spec.build());
                        this.phase = KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() };
                    }
                    Poll::Ready(Err(err)) => {
                        this.phase = KeeperStreamPhase::Done;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                KeeperStreamPhase::AwaitingHead { attempt_started } => {
                    let started = *attempt_started;
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            let err = ProviderError::Transport {
                                message: "keeper http attachment closed before response headers".to_owned(),
                                retryable: true,
                            };
                            this.handle_stream_failure(err, true, None, Some(started));
                        }
                        // A refusal arrives as an error frame: the keeper only reports a head for a 2xx answer.
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {
                            if let Some(request) = &this.agy_request {
                                request.rotation.served();
                            }
                            this.phase = KeeperStreamPhase::Streaming { consumed_offset: 0 };
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received })) => {
                            let ev = this.build_fence_event(deploy_id, offset, head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            if let Err(err) = this.handle_head_error(err_frame, started) {
                                this.phase = KeeperStreamPhase::Done;
                                return Poll::Ready(Some(Err(err)));
                            }
                        }
                        Poll::Ready(Some(_)) => {}
                    }
                }
                KeeperStreamPhase::Replaying { target_offset, replayed_offset } => {
                    let target = *target_offset;
                    let current = *replayed_offset;
                    if current >= target {
                        this.phase = KeeperStreamPhase::Streaming { consumed_offset: current };
                        continue;
                    }
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            this.phase = KeeperStreamPhase::Done;
                            return Poll::Ready(Some(Err(ProviderError::Transport {
                                message: "keeper http attachment closed during handoff replay".to_owned(),
                                retryable: false,
                            })));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {
                            // Expected first frame from attach(stream_id, 0); head was already validated.
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Chunk { offset, data_b64 })) => {
                            let bytes = match base64::engine::general_purpose::STANDARD.decode(&data_b64) {
                                Ok(b) => b,
                                Err(e) => {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(ProviderError::Protocol {
                                        message: format!("invalid keeper http base64 chunk: {e}"),
                                    })));
                                }
                            };
                            let end = offset.saturating_add(bytes.len() as u64);
                            if end <= target {
                                if let Err(err) = this.process_bytes(&bytes, false) {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(err)));
                                }
                                if end == target {
                                    this.phase = KeeperStreamPhase::Streaming { consumed_offset: end };
                                } else {
                                    this.phase =
                                        KeeperStreamPhase::Replaying { target_offset: target, replayed_offset: end };
                                }
                            } else {
                                // Chunk straddles `target`: replay prefix silently, emit suffix live.
                                let split = target.saturating_sub(offset) as usize;
                                if split > 0 {
                                    if let Err(err) = this.process_bytes(&bytes[..split], false) {
                                        this.phase = KeeperStreamPhase::Done;
                                        return Poll::Ready(Some(Err(err)));
                                    }
                                }
                                this.phase = match this.process_bytes(&bytes[split..], true) {
                                    Ok(()) => KeeperStreamPhase::Streaming { consumed_offset: end },
                                    Err(err) => KeeperStreamPhase::Failed { err: Some(err) },
                                };
                            }
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received })) => {
                            let ev = this.build_fence_event(deploy_id, offset, head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Eof { .. })) => {
                            // Stream reached EOF exactly at cut_offset before we transitioned.
                            this.phase = match this.decoding.finish(&mut this.pending_events) {
                                Ok(()) => KeeperStreamPhase::Done,
                                Err(err) => KeeperStreamPhase::Failed { err: Some(err) },
                            };
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            let (mapped, _, _) = err_frame.into_retry_parts(this.decoder_spec.is_gemini());
                            this.phase = KeeperStreamPhase::Done;
                            return Poll::Ready(Some(Err(mapped)));
                        }
                    }
                }
                KeeperStreamPhase::Streaming { consumed_offset } => {
                    let cur_off = *consumed_offset;
                    match this.rx.poll_recv(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            let err = ProviderError::Transport {
                                message: "keeper http attachment closed unexpectedly".to_owned(),
                                retryable: true,
                            };
                            this.handle_stream_failure(err, true, None, None);
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Head { .. })) => {}
                        Poll::Ready(Some(KeeperHttpFrame::Chunk { offset, data_b64 })) => {
                            let bytes = match base64::engine::general_purpose::STANDARD.decode(&data_b64) {
                                Ok(b) => b,
                                Err(e) => {
                                    this.phase = KeeperStreamPhase::Done;
                                    return Poll::Ready(Some(Err(ProviderError::Protocol {
                                        message: format!("invalid keeper http base64 chunk: {e}"),
                                    })));
                                }
                            };
                            let end = offset.saturating_add(bytes.len() as u64);
                            if let Err(err) = this.process_bytes(&bytes, true) {
                                this.handle_decode_failure(err);
                                continue;
                            }
                            this.phase = KeeperStreamPhase::Streaming { consumed_offset: end.max(cur_off) };
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Fence { deploy_id, offset, head_received })) => {
                            let ev = this.build_fence_event(deploy_id, offset.max(cur_off), head_received);
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Poll::Ready(Some(KeeperHttpFrame::Eof { .. })) => {
                            match this.decoding.finish(&mut this.pending_events) {
                                Ok(()) => this.phase = KeeperStreamPhase::Done,
                                Err(err) => this.handle_decode_failure(err),
                            }
                        }
                        Poll::Ready(Some(err_frame @ KeeperHttpFrame::Error { .. })) => {
                            let (mapped, retryable, retry_after_ms) =
                                err_frame.into_retry_parts(this.decoder_spec.is_gemini());
                            this.handle_stream_failure(mapped, retryable, retry_after_ms, None);
                        }
                    }
                }
            }
        }
    }
}
