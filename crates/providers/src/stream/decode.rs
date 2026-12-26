//! From the bytes of an answer to model events.

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use harness_types::text::clip_chars;
use harness_types::{ModelEvent, ProviderError};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::sse::{SseEvent, SseParser};
use super::transport::{ByteChunkStream, HttpRequestSpec, HttpSseResponse};
use crate::ModelStream;

/// Default idle limit of an SSE stream.
pub const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the end of a body may take after the last event of the answer.
pub(crate) const BODY_END_LIMIT: Duration = Duration::from_secs(5);

/// Turns one SSE event into any number of `ModelEvent`s.
pub trait SseEventDecoder: Send + 'static {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError>;

    /// At the end of the stream: an early end must be an error, and tool calls that were not confirmed must not come
    /// out.
    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        Ok(Vec::new())
    }
}

impl SseEventDecoder for Box<dyn SseEventDecoder> {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        (**self).on_sse_event(event)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        (**self).on_eof()
    }
}

/// Whether a model gets nowhere any more with the arguments of a call: it writes only blanks, or the same few characters
/// over and over. A quote that it did not escape ends the string too early, and from there some endpoints let nothing but
/// blanks through. It would go on to the output limit, which can take most of an hour. A decoder ends the answer there
/// as one that was cut off: the call does not run, and the model is asked to send it again.
pub(crate) fn is_stuck(arguments: &str) -> bool {
    const BLANKS: usize = 2_000;
    const REPEATED: usize = 16_000;
    const LONGEST_UNIT: usize = 128;
    let last = |count: usize| arguments.len().checked_sub(count).map(|from| &arguments.as_bytes()[from..]);
    last(BLANKS).is_some_and(|tail| tail.iter().rev().all(u8::is_ascii_whitespace))
        || last(REPEATED).is_some_and(|tail| (1..=LONGEST_UNIT).any(|unit| tail[unit..] == tail[..REPEATED - unit]))
}

/// How much of a body without any SSE event the error quotes.
const QUOTED_BODY_CHARS: usize = 200;

/// How much of it is kept until the first event. More than the quote, so that a credential is redacted as a whole.
const KEPT_BODY_BYTES: usize = 4096;

/// Shown instead of an answer that repeats a credential of its request. The keeper sends this text too.
pub(crate) const CREDENTIAL_ECHOED: &str = "Upstream echoed a credential; response suppressed";

/// From response bytes to model events. The direct stream and the keeper-hosted stream share it, so both judge a
/// body in the same way: one that holds no SSE event is an error, not an empty answer.
pub(crate) struct SseDecoding<D> {
    parser: SseParser,
    decoder: D,
    /// Start of the body, kept until the first event shows that it is an SSE stream.
    head: Option<Vec<u8>>,
    /// Credentials of the request. `None` after a hot deploy, when only the keeper still knows them.
    secrets: Option<Vec<String>>,
}

impl<D: SseEventDecoder> SseDecoding<D> {
    pub(crate) fn new(decoder: D, secrets: Option<Vec<String>>) -> Self {
        Self { parser: SseParser::new(), decoder, head: Some(Vec::new()), secrets }
    }

    /// Start over for a new response to the same request.
    pub(crate) fn restart(&mut self, decoder: D) {
        *self = Self::new(decoder, self.secrets.take());
    }

    /// Decode one chunk. Events decoded before an error are in `out`.
    pub(crate) fn push(&mut self, bytes: &[u8], out: &mut VecDeque<ModelEvent>) -> Result<(), ProviderError> {
        if let Some(head) = &mut self.head {
            let room = KEPT_BODY_BYTES.saturating_sub(head.len());
            head.extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
        let events = self.parser.push_bytes(bytes)?;
        self.decode(events, out)
    }

    /// The body ended: decode what is left and check that the answer is complete.
    pub(crate) fn finish(&mut self, out: &mut VecDeque<ModelEvent>) -> Result<(), ProviderError> {
        let events = self.parser.finish()?;
        self.decode(events, out)?;
        if let Some(head) = self.head.take() {
            return Err(self.no_event_error(&head));
        }
        out.extend(self.decoder.on_eof()?);
        Ok(())
    }

    fn decode(&mut self, events: Vec<SseEvent>, out: &mut VecDeque<ModelEvent>) -> Result<(), ProviderError> {
        if !events.is_empty() {
            self.head = None;
        }
        for event in events {
            // Whole events, not network chunks: an echoed key can straddle reads. Data that holds a credential
            // must never become a model event, a diagnostic or a tool call.
            if self.secrets.iter().flatten().any(|key| event_contains(&event, key)) {
                return Err(ProviderError::Protocol { message: CREDENTIAL_ECHOED.into() });
            }
            out.extend(self.decoder.on_sse_event(event)?);
        }
        Ok(())
    }

    fn no_event_error(&self, head: &[u8]) -> ProviderError {
        let mut message = "the upstream answered with a success status but without any SSE event".to_owned();
        if let Some(secrets) = &self.secrets {
            let mut body = String::from_utf8_lossy(head).into_owned();
            for secret in secrets {
                body = body.replace(secret.as_str(), "[REDACTED]");
            }
            let quote = clip_chars(body.trim(), QUOTED_BODY_CHARS, "...");
            if !quote.is_empty() {
                message = format!("{message}: {quote}");
            }
        }
        ProviderError::Transport { message, retryable: true }
    }
}

pub(crate) fn event_contains(event: &SseEvent, text: &str) -> bool {
    event.data.contains(text)
        || event.event.as_ref().is_some_and(|name| name.contains(text))
        || event.id.as_ref().is_some_and(|id| id.contains(text))
}

/// Combine raw byte chunks and `SseEventDecoder` into a `ModelStream` with default idle timeout.
pub fn sse_bytes_to_model_stream<D: SseEventDecoder + Unpin>(
    chunks: ByteChunkStream,
    decoder: D,
    cancel: CancellationToken,
) -> ModelStream {
    sse_bytes_to_model_stream_with_idle_timeout(chunks, decoder, cancel, DEFAULT_STREAM_IDLE_TIMEOUT)
}

/// Combine raw byte chunks and `SseEventDecoder` into a `ModelStream` with configurable idle timeout (S1/SEC2).
pub fn sse_bytes_to_model_stream_with_idle_timeout<D: SseEventDecoder + Unpin>(
    chunks: ByteChunkStream,
    decoder: D,
    cancel: CancellationToken,
    idle_timeout: Duration,
) -> ModelStream {
    model_stream(chunks, SseDecoding::new(decoder, Some(Vec::new())), cancel, idle_timeout)
}

/// Decode the response to `spec`, whose credentials must not show up in anything the model said.
pub(super) fn decode_response<D: SseEventDecoder + Unpin>(
    response: HttpSseResponse,
    spec: &HttpRequestSpec,
    decoder: D,
    cancel: CancellationToken,
    idle_timeout: Duration,
) -> ModelStream {
    model_stream(response.stream, SseDecoding::new(decoder, Some(spec.secrets())), cancel, idle_timeout)
}

fn model_stream<D: SseEventDecoder + Unpin>(
    chunks: ByteChunkStream,
    decoding: SseDecoding<D>,
    cancel: CancellationToken,
    idle_timeout: Duration,
) -> ModelStream {
    let cancel_fut = Box::pin(cancel.clone().cancelled_owned());
    let idle_sleep = Box::pin(tokio::time::sleep(idle_timeout));
    Box::pin(SseModelStream {
        chunks,
        decoding,
        cancel,
        cancel_fut,
        idle_timeout,
        idle_sleep,
        pending: VecDeque::new(),
        error: None,
        complete: false,
        finished: false,
    })
}

struct EmptyChunkStream;

impl Stream for EmptyChunkStream {
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

struct SseModelStream<D> {
    chunks: ByteChunkStream,
    decoding: SseDecoding<D>,
    cancel: CancellationToken,
    cancel_fut: Pin<Box<WaitForCancellationFutureOwned>>,
    idle_timeout: Duration,
    idle_sleep: Pin<Box<tokio::time::Sleep>>,
    pending: VecDeque<ModelEvent>,
    /// Reported once the events decoded before it are handed out.
    error: Option<ProviderError>,
    /// The last event of the answer is handed out.
    complete: bool,
    finished: bool,
}

/// Readers stop at the last event of an answer, which comes before the end of the body. A connection can only serve the
/// next request once its body was read to the end; otherwise that request has to connect again.
impl<D> Drop for SseModelStream<D> {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        if self.complete && !self.finished {
            let mut rest = std::mem::replace(&mut self.chunks, Box::pin(EmptyChunkStream));
            runtime.spawn(tokio::time::timeout(BODY_END_LIMIT, async move {
                while let Some(Ok(_)) = poll_fn(|cx| rest.as_mut().poll_next(cx)).await {}
            }));
        }
    }
}

impl<D> SseModelStream<D> {
    fn fail(&mut self, err: ProviderError) -> Poll<Option<Result<ModelEvent, ProviderError>>> {
        self.finished = true;
        self.pending.clear();
        self.chunks = Box::pin(EmptyChunkStream);
        Poll::Ready(Some(Err(err)))
    }
}

impl<D: SseEventDecoder + Unpin> Stream for SseModelStream<D> {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            // Poll the cancel future first to register the waker, so that an idle stream wakes immediately (S1).
            if !this.finished && (this.cancel.is_cancelled() || this.cancel_fut.as_mut().poll(cx).is_ready()) {
                return this.fail(ProviderError::Cancelled);
            }

            if let Some(event) = this.pending.pop_front() {
                this.complete |= matches!(event, ModelEvent::Finished { .. });
                return Poll::Ready(Some(Ok(event)));
            }
            if let Some(err) = this.error.take() {
                return this.fail(err);
            }
            if this.finished {
                return Poll::Ready(None);
            }

            let decoded = match this.chunks.as_mut().poll_next(cx) {
                Poll::Pending => {
                    if this.idle_sleep.as_mut().poll(cx).is_ready() {
                        let message = format!("SSE stream read idle timeout after {}ms", this.idle_timeout.as_millis());
                        return this.fail(ProviderError::Transport { message, retryable: true });
                    }
                    return Poll::Pending;
                }
                Poll::Ready(None) => {
                    this.finished = true;
                    this.decoding.finish(&mut this.pending)
                }
                Poll::Ready(Some(Err(err))) => return this.fail(err),
                Poll::Ready(Some(Ok(bytes))) => {
                    this.idle_sleep.as_mut().reset(tokio::time::Instant::now() + this.idle_timeout);
                    this.decoding.push(&bytes, &mut this.pending)
                }
            };
            this.error = decoded.err();
        }
    }
}
