//! Sends one request and hands over the bytes of the answer.

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures_core::Stream;
use harness_types::ProviderError;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::decode::DEFAULT_STREAM_IDLE_TIMEOUT;
use super::errors::classify_http_failure;
use super::retry_after::parse_retry_after_ms;
use crate::{BoxFuture, RequestBody};

/// Default limit for TCP and TLS.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default limit for the response headers. It is wide: a provider can queue or think for long before the first byte.
/// Default limit on waiting for response headers. An upstream can queue or think for a long
/// time before its first byte, so the limit is generous.
pub const DEFAULT_RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(600);

/// Default limit on reading the body of an error response.
pub const DEFAULT_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Limits for connecting, for the response headers and for silence in the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpTimeoutConfig {
    pub connect_timeout: Duration,
    pub stream_idle_timeout: Duration,
}

impl Default for HttpTimeoutConfig {
    fn default() -> Self {
        Self { connect_timeout: DEFAULT_CONNECT_TIMEOUT, stream_idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT }
    }
}

/// Boxed stream of raw HTTP response byte chunks.
pub type ByteChunkStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>;

/// One POST request to a native API. `Debug` hides the authentication headers.
/// HTTP POST SSE request spec (custom `Debug` redacts sensitive auth headers, SEC1).
#[derive(Clone)]
pub struct HttpRequestSpec {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: RequestBody,
}

impl HttpRequestSpec {
    pub(crate) fn credentials(&self) -> impl Iterator<Item = &str> {
        self.headers
            .iter()
            .filter(|(name, _)| is_sensitive_header(name))
            .map(|(_, value)| value.strip_prefix("Bearer ").unwrap_or(value))
            .filter(|value| !value.is_empty())
    }

    pub(crate) fn secrets(&self) -> Vec<String> {
        self.credentials().map(str::to_owned).collect()
    }
}

impl fmt::Debug for HttpRequestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| if is_sensitive_header(k) { (k.as_str(), "[REDACTED]") } else { (k.as_str(), v.as_str()) })
            .collect();
        f.debug_struct("HttpRequestSpec")
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("body", &self.body)
            .finish()
    }
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "x-api-key" | "api-key" | "x-goog-api-key" | "proxy-authorization"
    )
}

/// Successful SSE HTTP response wrapping a byte stream.
pub struct HttpSseResponse {
    pub status: u16,
    pub stream: ByteChunkStream,
}

/// HTTP non-2xx failure payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpStatusFailure {
    pub status: u16,
    pub retry_after_ms: Option<u64>,
    pub body: String,
}

/// Pluggable async HTTP transport abstraction.
pub trait HttpTransport: Send + Sync + 'static {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>>;
}

/// Single-attempt error returned by `HttpTransport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpTransportError {
    Status(HttpStatusFailure),
    Transport { message: String, retryable: bool },
    Cancelled,
}

impl HttpTransportError {
    pub(crate) fn into_retry_parts(self) -> (ProviderError, bool, Option<u64>) {
        match self {
            Self::Status(failure) => classify_http_failure(failure),
            Self::Transport { message, retryable } => {
                (ProviderError::Transport { message, retryable }, retryable, None)
            }
            Self::Cancelled => (ProviderError::Cancelled, false, None),
        }
    }
}

/// How the HTTP client behaves; clients with equal options are interchangeable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    /// A service on this machine: never through the system proxy.
    pub loopback: bool,
    /// Off: a redirect is an error, so that the request cannot reach another host.
    pub follow_redirects: bool,
}

impl ClientOptions {
    pub fn new(connect_timeout: Duration) -> Self {
        Self { connect_timeout, loopback: false, follow_redirects: true }
    }

    pub fn build(self) -> reqwest::Client {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(self.connect_timeout)
            .pool_max_idle_per_host(if self.loopback { 16 } else { 8 })
            .pool_idle_timeout(Duration::from_secs(30))
            .tcp_keepalive(Some(Duration::from_secs(30)));
        if self.loopback {
            builder = builder.no_proxy();
        }
        if !self.follow_redirects {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        }
        builder.build().expect("reqwest rustls client builder should succeed")
    }
}

type HeaderObserver = Arc<dyn Fn(&reqwest::header::HeaderMap) + Send + Sync>;

/// The real transport, made with `reqwest` and `rustls`.
/// Default HTTP SSE transport backed by `reqwest` (`rustls-tls`) with explicit connect timeout.
#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    header_observer: Option<HeaderObserver>,
    response_header_timeout: Duration,
    error_body_timeout: Duration,
}

impl fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReqwestTransport")
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestTransport {
    /// Construct using default connect timeout (10s).
    pub fn new() -> Self {
        Self::with_timeouts(HttpTimeoutConfig::default())
    }

    /// Construct with explicit `HttpTimeoutConfig`.
    pub fn with_timeouts(timeouts: HttpTimeoutConfig) -> Self {
        Self::with_options(ClientOptions::new(timeouts.connect_timeout))
    }

    pub(crate) fn with_options(options: ClientOptions) -> Self {
        Self::with_client(options.build())
    }

    /// Construct with a preconfigured `reqwest::Client`.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self {
            client,
            header_observer: None,
            response_header_timeout: DEFAULT_RESPONSE_HEADER_TIMEOUT,
            error_body_timeout: DEFAULT_ERROR_BODY_TIMEOUT,
        }
    }

    /// Override the limits on awaiting headers and on reading an error body.
    pub fn with_response_timeouts(mut self, headers: Duration, error_body: Duration) -> Self {
        self.response_header_timeout = headers;
        self.error_body_timeout = error_body;
        self
    }
}

impl ReqwestTransport {
    pub fn with_header_observer(mut self, observer: HeaderObserver) -> Self {
        self.header_observer = Some(observer);
        self
    }
}

impl HttpTransport for ReqwestTransport {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        let client = self.client.clone();
        let observer = self.header_observer.clone();
        let (header_timeout, error_body_timeout) = (self.response_header_timeout, self.error_body_timeout);
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(HttpTransportError::Cancelled);
            }

            let mut builder = client.post(&req.url).body(req.body.bytes());
            for (k, v) in &req.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }

            let send_fut = builder.send();
            let resp = tokio::select! {
                _ = cancel.cancelled() => return Err(HttpTransportError::Cancelled),
                // A server that accepts the connection and then sends no headers: do not wait for ever.
                // The peer accepted the connection and never answered: stop waiting.
                _ = tokio::time::sleep(header_timeout) => return Err(HttpTransportError::Transport {
                    message: format!("no response headers after {}ms", header_timeout.as_millis()),
                    retryable: true,
                }),
                res = send_fut => res.map_err(|err| HttpTransportError::Transport {
                    retryable: err.is_timeout() || err.is_connect() || err.is_request(),
                    message: http_error_text(err),
                })?,
            };

            if let Some(observe) = observer {
                observe(resp.headers());
            }
            let status = resp.status().as_u16();
            if !resp.status().is_success() {
                let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_owned);
                let retry_after_ms_hdr =
                    resp.headers().get("retry-after-ms").and_then(|v| v.to_str().ok()).map(str::to_owned);
                let retry_after_ms =
                    parse_retry_after_ms(retry_after.as_deref(), retry_after_ms_hdr.as_deref(), SystemTime::now());
                // A cancel ends this read too.
                let body = tokio::select! {
                    _ = cancel.cancelled() => return Err(HttpTransportError::Cancelled),
                    // The status is known; a body that cannot be read counts as empty.
                    // The status is known; a body that never completes is reported as empty.
                    _ = tokio::time::sleep(error_body_timeout) => String::new(),
                    text_res = resp.text() => text_res.unwrap_or_default(),
                };
                // Upstreams sometimes echo the rejected credential in an error message.
                let mut body = body;
                for secret in req.credentials() {
                    body = body.replace(secret, "[REDACTED]");
                }
                return Err(HttpTransportError::Status(HttpStatusFailure { status, retry_after_ms, body }));
            }

            let byte_stream = ByteStreamAdapter { inner: Box::pin(resp.bytes_stream()) };
            Ok(HttpSseResponse { status, stream: Box::pin(byte_stream) })
        })
    }
}

/// What went wrong, down to the cause. The first layer alone reads the same for an unknown host, a refused connection
/// and a failed TLS handshake.
fn http_error_text(mut err: reqwest::Error) -> String {
    // Some services take the API key in the query.
    if let Some(url) = err.url_mut() {
        url.set_query(None);
    }
    let mut text = err.to_string();
    let mut cause = std::error::Error::source(&err);
    while let Some(err) = cause {
        let part = err.to_string();
        // Some layers already name their cause.
        if !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        cause = err.source();
    }
    text
}

struct ByteStreamAdapter<S> {
    inner: Pin<Box<S>>,
}

impl<S> Stream for ByteStreamAdapter<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    type Item = Result<Bytes, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(bytes))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(ProviderError::Transport {
                retryable: err.is_timeout() || err.is_body() || err.is_decode(),
                message: http_error_text(err),
            }))),
        }
    }
}
