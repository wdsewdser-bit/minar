//! A stream that starts over while nothing of the answer was used.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{ModelEvent, ProviderError};
use tokio_util::sync::CancellationToken;

use super::decode::{decode_response, SseEventDecoder};
use super::errors::is_retryable;
use super::retry::{
    current_retry_observer, post_within_budget, with_retry_observer, RetryBudget, RetryObserver, RetryPolicy,
    SharedRetryBudget, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
use super::transport::{HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError};
use crate::{BoxFuture, ModelStream};

/// The context snapshot, the count of thinking tokens and the service tier are metadata; a replay is still safe after
/// them.
pub(crate) fn commits_output(event: &ModelEvent) -> bool {
    match event {
        ModelEvent::ContextSnapshot { .. } | ModelEvent::ThinkingProgress { .. } => false,
        ModelEvent::NativeItemCaptured { item } => item.kind != "service_tier",
        _ => true,
    }
}

struct OpeningStream {
    inner: ModelStream,
    budget: SharedRetryBudget,
    committed: bool,
    observer: Option<RetryObserver>,
    reopen: Box<dyn Fn(Duration) -> BoxFuture<Result<ModelStream, ProviderError>> + Send>,
    pending: Option<BoxFuture<Result<ModelStream, ProviderError>>>,
}

impl Stream for OpeningStream {
    type Item = Result<ModelEvent, ProviderError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(future) = &mut self.pending {
                let result = std::task::ready!(future.as_mut().poll(cx));
                self.pending = None;
                match result {
                    Ok(stream) => self.inner = stream,
                    Err(e) => return Poll::Ready(Some(Err(e))),
                }
            }
            match std::task::ready!(self.inner.as_mut().poll_next(cx)) {
                // The upstream answered 200 and then refused, or the body broke off, before any model output.
                // Persistent sets max_retries=0 so it is never replayed here; idle timeouts
                // are excluded so long stalls do not multiply by max_retries.
                Some(Err(err)) if !self.committed && is_retryable(&err) && !is_idle_timeout(&err) => {
                    let next = self.budget.lock().unwrap().next(err, true, None, None);
                    match next {
                        Ok((notice, delay)) => {
                            if let Some(obs) = &self.observer {
                                obs(notice);
                            }
                            self.pending = Some((self.reopen)(delay));
                        }
                        Err(err) => return Poll::Ready(Some(Err(err))),
                    }
                }
                Some(Ok(event)) => {
                    self.committed |= commits_output(&event);
                    return Poll::Ready(Some(Ok(event)));
                }
                item => return Poll::Ready(item),
            }
        }
    }
}

/// A stall is reported and never replayed here: the next attempt would wait just as long.
pub(crate) fn is_idle_timeout(err: &ProviderError) -> bool {
    // The second text is what a keeper sends, which may be older than this server.
    const TEXTS: [&str; 2] = ["SSE stream read idle timeout after ", "SSE stream idle timeout after "];
    matches!(err, ProviderError::Transport { message, .. } if TEXTS.iter().any(|text| message.starts_with(text)))
}

/// Opens a stream that starts over while nothing of the answer was used. `opener` sends the request and shares the
/// retries with it.
pub(crate) async fn open_model_stream_with_opener<D, F>(
    opener: Arc<F>,
    budget: RetryBudget,
    cancel: CancellationToken,
    idle: Duration,
    decoder: impl Fn() -> D + Send + Sync + 'static,
) -> Result<ModelStream, ProviderError>
where
    D: SseEventDecoder + Unpin,
    F: Fn(SharedRetryBudget, CancellationToken) -> BoxFuture<Result<(HttpSseResponse, HttpRequestSpec), ProviderError>>
        + Send
        + Sync
        + 'static,
{
    let budget = Arc::new(Mutex::new(budget));
    let observer = current_retry_observer();
    let (response, spec) = opener(Arc::clone(&budget), cancel.clone()).await?;
    let inner = decode_response(response, &spec, decoder(), cancel.clone(), idle);
    let decoder = Arc::new(decoder);
    let (reopen_budget, reopen_observer) = (Arc::clone(&budget), observer.clone());
    let reopen = Box::new(move |delay| -> BoxFuture<Result<ModelStream, ProviderError>> {
        let (opener, decoder, budget) = (Arc::clone(&opener), Arc::clone(&decoder), Arc::clone(&reopen_budget));
        let (cancel, observer) = (cancel.clone(), reopen_observer.clone());
        Box::pin(async move {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = tokio::time::sleep(delay) => {}
            }
            let opened = opener(budget, cancel.clone());
            let (response, spec) = match observer {
                Some(observer) => with_retry_observer(observer, opened).await?,
                None => opened.await?,
            };
            Ok(decode_response(response, &spec, decoder(), cancel, idle))
        })
    });
    Ok(Box::pin(OpeningStream { inner, budget, committed: false, observer, reopen, pending: None }))
}

pub(crate) async fn open_model_stream<D: SseEventDecoder + Unpin>(
    transport: Arc<dyn HttpTransport>,
    spec: HttpRequestSpec,
    policy: RetryPolicy,
    cancel: CancellationToken,
    idle: Duration,
    decoder: impl Fn() -> D + Send + Sync + 'static,
) -> Result<ModelStream, ProviderError> {
    let opener = Arc::new(
        move |budget: SharedRetryBudget,
              cancel: CancellationToken|
              -> BoxFuture<Result<(HttpSseResponse, HttpRequestSpec), ProviderError>> {
            let (transport, spec) = (Arc::clone(&transport), spec.clone());
            Box::pin(async move {
                let classify = HttpTransportError::into_retry_parts;
                let response = post_within_budget(&transport, &spec, &budget, &cancel, classify).await?;
                Ok((response, spec))
            })
        },
    );
    let budget = RetryBudget::new(policy, MAX_HEADER_TIMEOUT_RETRY_TOTAL);
    open_model_stream_with_opener(opener, budget, cancel, idle, decoder).await
}
