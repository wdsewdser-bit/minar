//! Opening a keeper stream, or attaching to one that an older server process left behind.

use std::collections::VecDeque;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use harness_types::ProviderError;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::handoff::{NativeStreamContext, NativeStreamHandoff};
use super::model_stream::{KeeperModelStream, KeeperStreamPhase, KeeperStreamRegistration, RotatingRequest};
use super::protocol::{KeeperHttpClient, KeeperHttpFrame, KeeperHttpOpen};
use crate::agy_accounts::AgyRotation;
use crate::native::NativeRequest;
use crate::stream::{
    RetryBudget, RetryObserver, RetryPolicy, SseDecoding, BODY_END_LIMIT, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
use crate::{BoxFuture, ModelStream};

/// Gives a stream up. `rest` is what may follow a complete answer: a cancel before the end of the body would close a
/// connection that can serve the next request.
pub(super) fn cancel_in_background(
    client: &Arc<dyn KeeperHttpClient>,
    stream_id: String,
    rest: Option<mpsc::Receiver<KeeperHttpFrame>>,
) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    if !stream_id.is_empty() {
        let client = Arc::clone(client);
        runtime.spawn(async move {
            if let Some(mut frames) = rest {
                let end = async { while frames.recv().await.is_some() {} };
                let _ = tokio::time::timeout(BODY_END_LIMIT, end).await;
            }
            let _ = client.cancel(stream_id).await;
        });
    }
}

pub(super) enum StreamRequest {
    Open(KeeperHttpOpen),
    /// Send the request of this stream again; the keeper still has it, credentials included.
    Reopen(String),
}

pub(super) type AttachedStream = (String, mpsc::Receiver<KeeperHttpFrame>);

/// A stream that exists in the keeper but has no owner yet; dropping it cancels the request.
struct UnclaimedStream {
    client: Arc<dyn KeeperHttpClient>,
    id: String,
}

impl Drop for UnclaimedStream {
    fn drop(&mut self) {
        cancel_in_background(&self.client, std::mem::take(&mut self.id), None);
    }
}

/// Starts a request in the keeper and attaches to it. `previous` is given up once the new one exists.
///
/// The keeper reads an answer to its end even when nobody listens, and that output is paid for. So the work runs in
/// its own task: a caller that gives up halfway cannot leave a stream behind whose id it never learned.
pub(super) fn open_and_attach(
    client: Arc<dyn KeeperHttpClient>,
    request: StreamRequest,
    previous: Option<String>,
) -> BoxFuture<Result<AttachedStream, ProviderError>> {
    let (answer, attached) = oneshot::channel();
    tokio::spawn(async move {
        let result = async {
            let id = match request {
                StreamRequest::Open(open) => client.open(open).await?,
                StreamRequest::Reopen(previous) => client.reopen(previous).await?,
            };
            let opened = UnclaimedStream { client: Arc::clone(&client), id };
            if let Some(previous) = previous {
                let _ = client.cancel(previous).await;
            }
            let rx = client.attach(opened.id.clone(), 0).await?;
            Ok::<_, ProviderError>((opened, rx))
        };
        let _ = answer.send(result.await);
    });
    Box::pin(async move {
        let gone =
            || ProviderError::Transport { message: "keeper http open was interrupted".to_owned(), retryable: true };
        let (mut opened, rx) = attached.await.map_err(|_| gone())??;
        Ok((std::mem::take(&mut opened.id), rx))
    })
}

/// Open a new keeper-hosted native model stream (non-blocking: returns immediately before
/// upstream response headers arrive, so the turn is fenceable even during long TTFT waits).
pub async fn open_keeper_model_stream(
    ctx: NativeStreamContext,
    request: NativeRequest,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    let mut open = KeeperHttpOpen::new(&request, ctx.agy_gen_id.clone());
    let NativeRequest {
        spec,
        decoder: decoder_spec,
        timeouts,
        retry_policy,
        max_header_wait,
        agy_accounts,
        retry_observer,
        ..
    } = request;
    let decoding = SseDecoding::new(decoder_spec.build(), Some(spec.secrets()));
    let agy_request = AgyRotation::start(agy_accounts.as_ref())?.map(|rotation| {
        rotation.set_account_header(&mut open.headers);
        RotatingRequest { rotation, open: open.clone() }
    });
    let (stream_id, rx) = open_and_attach(Arc::clone(&ctx.client), StreamRequest::Open(open), None).await?;
    let stream_id_slot = Arc::new(Mutex::new(stream_id.clone()));
    let preserved = Arc::new(AtomicBool::new(false));
    ctx.tracker.register(
        ctx.session_id.clone(),
        ctx.run_id.clone(),
        Arc::clone(&stream_id_slot),
        Arc::clone(&preserved),
        Arc::clone(&ctx.client),
    );
    let cancel_fut = Box::pin(cancel.clone().cancelled_owned());
    Ok(Box::pin(KeeperModelStream {
        client: ctx.client,
        stream_id,
        stream_id_slot: Arc::clone(&stream_id_slot),
        preserved,
        registration: Some(KeeperStreamRegistration {
            session_id: ctx.session_id,
            tracker: ctx.tracker,
            stream_id_slot,
        }),
        rx,
        cancel,
        cancel_fut,
        idle_timeout_ms: timeouts.stream_idle_timeout.as_millis().min(u64::MAX as u128) as u64,
        decoder_spec,
        budget: RetryBudget::new(retry_policy, max_header_wait),
        retry_observer,
        agy_request,
        decoding,
        pending_events: VecDeque::new(),
        committed: false,
        complete: false,
        phase: KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() },
    }))
}

/// Resume a keeper-hosted native model stream on the new brain after hot-deploy handoff.
pub async fn resume_keeper_model_stream(
    ctx: NativeStreamContext,
    handoff: NativeStreamHandoff,
    retry_observer: Option<RetryObserver>,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    let rx = ctx.client.attach(handoff.stream_id.clone(), 0).await?;
    let stream_id_slot = Arc::new(Mutex::new(handoff.stream_id.clone()));
    let preserved = Arc::new(AtomicBool::new(false));
    ctx.tracker.register(
        ctx.session_id.clone(),
        ctx.run_id.clone(),
        Arc::clone(&stream_id_slot),
        Arc::clone(&preserved),
        Arc::clone(&ctx.client),
    );
    let decoding = SseDecoding::new(handoff.decoder.build(), None);
    let phase = if !handoff.head_received {
        KeeperStreamPhase::AwaitingHead { attempt_started: tokio::time::Instant::now() }
    } else if handoff.cut_offset == 0 {
        KeeperStreamPhase::Streaming { consumed_offset: 0 }
    } else {
        KeeperStreamPhase::Replaying { target_offset: handoff.cut_offset, replayed_offset: 0 }
    };
    // An older server sent none once the headers were there.
    let budget = handoff.retry_spec.unwrap_or_else(|| {
        let header_timeouts = if handoff.decoder.is_gemini() {
            crate::gemini_native::MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL
        } else {
            MAX_HEADER_TIMEOUT_RETRY_TOTAL
        };
        RetryBudget::new(RetryPolicy::default(), header_timeouts)
    });
    let cancel_fut = Box::pin(cancel.clone().cancelled_owned());
    Ok(Box::pin(KeeperModelStream {
        client: ctx.client,
        stream_id: handoff.stream_id,
        stream_id_slot: Arc::clone(&stream_id_slot),
        preserved,
        registration: Some(KeeperStreamRegistration {
            session_id: ctx.session_id,
            tracker: ctx.tracker,
            stream_id_slot,
        }),
        rx,
        cancel,
        cancel_fut,
        idle_timeout_ms: handoff.idle_timeout_ms,
        decoder_spec: handoff.decoder,
        budget,
        retry_observer,
        agy_request: None,
        decoding,
        pending_events: VecDeque::new(),
        committed: handoff.head_received && handoff.cut_offset > 0,
        complete: false,
        phase,
    }))
}
