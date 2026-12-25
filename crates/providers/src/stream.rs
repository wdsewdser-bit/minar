//! One model call over HTTP: sends the request, starts over while nothing of the answer was used, and turns the SSE
//! answer into model events.

mod decode;
mod errors;
mod opening;
mod retry;
mod retry_after;
mod sse;
mod transport;

pub(crate) use decode::{event_contains, SseDecoding, CREDENTIAL_ECHOED};
pub use decode::{
    sse_bytes_to_model_stream, sse_bytes_to_model_stream_with_idle_timeout, SseEventDecoder,
    DEFAULT_STREAM_IDLE_TIMEOUT,
};
pub use errors::classify_http_failure;
pub(crate) use errors::{classify_inband_error, is_retryable, labelled_error_message};
pub(crate) use opening::{commits_output, is_idle_timeout, open_model_stream, open_model_stream_with_opener};
#[cfg(test)]
pub(crate) use retry::is_header_timeout;
pub(crate) use retry::{current_retry_observer, notify_retry, post_within_budget, SharedRetryBudget};
pub use retry::{
    with_retry_observer, RetryBudget, RetryNotice, RetryObserver, RetryPolicy, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
pub use retry_after::parse_retry_after_ms;
pub use sse::{SseEvent, SseParser};
pub use transport::{
    ByteChunkStream, ClientOptions, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTimeoutConfig,
    HttpTransport, HttpTransportError, ReqwestTransport, DEFAULT_CONNECT_TIMEOUT, DEFAULT_ERROR_BODY_TIMEOUT,
    DEFAULT_RESPONSE_HEADER_TIMEOUT,
};

#[cfg(test)]
mod tests;
