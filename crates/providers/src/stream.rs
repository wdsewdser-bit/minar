//! SSE 字节流解析、429/529 指数退避重试与异步 HTTP 传输层（W07）。
//! Byte-level SSE parser, 429/529 exponential backoff with retry-after, and async HTTP transport (W07).

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_core::Stream;
use harness_types::{ModelEvent, ProviderError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::{BoxFuture, ModelStream};

/// 默认连接超时（秒）/ Default HTTP TCP+TLS connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认流空闲读超时（秒）/ Default SSE stream idle read timeout.
pub const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// 等响应头的默认上限。上游出首个字节前可能排队或思考很久，所以取得很宽。
/// Default limit on waiting for response headers. An upstream can queue or think for a long
/// time before its first byte, so the limit is generous.
pub const DEFAULT_RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(600);
/// 读错误响应正文的默认上限 / Default limit on reading the body of an error response.
pub const DEFAULT_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// 单个解析后的 SSE 事件帧 / Single decoded SSE event frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry_ms: Option<u64>,
}

#[derive(Clone, Debug, Default)]
struct SseFrameState {
    event_type: Option<String>,
    data_lines: Vec<String>,
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
}

/// 字节级流式 SSE 解析器：正确拼接跨 chunk 的多字节 UTF-8 与分段 JSON 行（LF / CRLF）。
/// Byte-level streaming SSE parser: losslessly reassembles split multi-byte UTF-8 and chunked JSON.
#[derive(Clone, Debug, Default)]
pub struct SseParser {
    byte_buf: Vec<u8>,
    /// 缓冲区开头已确认不含换行的字节数，长行分片到达时不必每次从头找。
    /// Leading bytes of the buffer known to hold no newline, so a long line that arrives in
    /// pieces is not searched from its start on every push.
    scanned: usize,
    bom_checked: bool,
    state: SseFrameState,
}

impl SseParser {
    /// 创建新的 SSE 解析器 / Create a new SSE parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否仍有未闭合的事件或未换行字节 / Whether unclosed event data or partial line bytes remain.
    pub fn has_pending_data(&self) -> bool {
        !self.byte_buf.is_empty()
            || !self.state.data_lines.is_empty()
            || self.state.event_type.is_some()
    }

    /// 喂入一段原始字节切片，返回所有已完整闭合的 SSE 事件。
    /// Push a raw byte chunk and return all completely terminated SSE events.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        if !chunk.is_empty() {
            self.byte_buf.extend_from_slice(chunk);
        }

        if !self.bom_checked {
            const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
            if self.byte_buf.len() >= 3 {
                if self.byte_buf.starts_with(&BOM) {
                    self.byte_buf.drain(..3);
                }
                self.bom_checked = true;
            } else if !self.byte_buf.is_empty() && !BOM.starts_with(&self.byte_buf) {
                self.bom_checked = true;
            } else {
                return Ok(Vec::new());
            }
        }

        let mut out = Vec::new();
        let mut cursor = 0usize;
        let mut search_from = self.scanned;

        while let Some(rel_nl) = self.byte_buf[search_from..].iter().position(|&b| b == b'\n') {
            let line_end = search_from + rel_nl;
            let mut line_bytes = &self.byte_buf[cursor..line_end];
            if line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            let line = std::str::from_utf8(line_bytes).map_err(|err| ProviderError::Protocol {
                message: format!("invalid UTF-8 sequence in SSE stream: {err}"),
            })?;
            if let Some(ev) = self.state.process_line(line) {
                out.push(ev);
            }
            cursor = line_end + 1;
            search_from = cursor;
        }

        if cursor > 0 {
            self.byte_buf.drain(..cursor);
        }
        self.scanned = self.byte_buf.len();

        Ok(out)
    }

    /// 到达流 EOF 时收尾：未闭合的 SSE 帧安全丢弃且不崩溃。
    /// Finalize at stream EOF: unclosed trailing frames are safely discarded without panicking.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, ProviderError> {
        self.byte_buf.clear();
        self.scanned = 0;
        self.state.data_lines.clear();
        self.state.event_type = None;
        Ok(Vec::new())
    }
}

impl SseFrameState {
    fn process_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch_event();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.event_type = Some(value.to_owned());
            }
            "data" => {
                self.data_lines.push(value.to_owned());
            }
            "id" => {
                if !value.contains('\0') {
                    self.last_event_id = Some(value.to_owned());
                }
            }
            "retry" => {
                if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(ms) = value.parse::<u64>() {
                        self.retry_ms = Some(ms);
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn dispatch_event(&mut self) -> Option<SseEvent> {
        let event = self.event_type.take();
        if self.data_lines.is_empty() {
            return None;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        Some(SseEvent {
            event,
            data,
            id: self.last_event_id.clone(),
            retry_ms: self.retry_ms,
        })
    }
}

/// 429 / 529 / 5xx 指数退避重试策略 / Exponential backoff retry policy for 429 / 529 / 5xx.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub multiplier: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 4,
            initial_backoff_ms: 500,
            max_backoff_ms: 30_000,
            multiplier: 2.0,
        }
    }
}

impl RetryPolicy {
    /// 计算第 `attempt` 次重试（从 0 开始）的退避等待时长；若服务端给出 `retry_after_ms` 则严格尊重。
    /// Compute delay for zero-based retry `attempt`, strictly respecting `retry_after_ms` when present.
    pub fn delay_for_attempt(&self, attempt: u32, retry_after_ms: Option<u64>) -> Duration {
        let exp_f = (self.initial_backoff_ms as f64)
            * self.multiplier.max(1.0).powi(attempt.min(30) as i32);
        let exp_ms = if exp_f.is_finite() {
            (exp_f as u64).min(self.max_backoff_ms.max(self.initial_backoff_ms))
        } else {
            self.max_backoff_ms
        };
        let final_ms = match retry_after_ms {
            Some(ra) => ra.max(exp_ms),
            None => exp_ms,
        };
        Duration::from_millis(final_ms)
    }
}

/// HTTP 连接超时与流空闲超时配置（SEC2）/ HTTP connect and stream idle read timeout settings (SEC2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpTimeoutConfig {
    pub connect_timeout: Duration,
    pub stream_idle_timeout: Duration,
}

impl Default for HttpTimeoutConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            stream_idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT,
        }
    }
}

/// 解析 `retry-after-ms` 或 `retry-after`（整数/小数秒或 IMF-fixdate HTTP 日期）为毫秒。
/// Parse `retry-after-ms` or `retry-after` (numeric seconds or IMF-fixdate HTTP date) into milliseconds.
pub fn parse_retry_after_ms(
    retry_after: Option<&str>,
    retry_after_ms_header: Option<&str>,
    now: SystemTime,
) -> Option<u64> {
    if let Some(raw_ms) = retry_after_ms_header.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(ms) = raw_ms.parse::<f64>() {
            if ms.is_finite() && ms >= 0.0 {
                return Some(ms.ceil() as u64);
            }
        }
    }

    let raw = retry_after.map(str::trim).filter(|s| !s.is_empty())?;
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some((secs * 1000.0).ceil() as u64);
        }
    }

    if let Some(target_unix_secs) = parse_imf_fixdate_unix_secs(raw) {
        let now_secs = now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let delta = (target_unix_secs - now_secs).max(0) as u64;
        return Some(delta.saturating_mul(1000));
    }

    None
}

fn parse_imf_fixdate_unix_secs(raw: &str) -> Option<i64> {
    let (_, rest) = raw.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let min: i64 = hms[1].parse().ok()?;
    let sec: i64 = hms[2].parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 原始字节块流类型别名 / Boxed stream of raw HTTP response byte chunks.
pub type ByteChunkStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>;

/// 发往原生 API 端点的 HTTP POST 请求描述（自定义 `Debug` 屏蔽认证头，SEC1）。
/// HTTP POST SSE request spec (custom `Debug` redacts sensitive auth headers, SEC1).
#[derive(Clone)]
pub struct HttpRequestSpec {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl HttpRequestSpec {
    fn credentials(&self) -> impl Iterator<Item = &str> {
        self.headers.iter().filter(|(name, _)| is_sensitive_header(name))
            .map(|(_, value)| value.strip_prefix("Bearer ").unwrap_or(value))
            .filter(|value| !value.is_empty())
    }

    pub(crate) fn protected<D>(&self, inner: D) -> ProtectedDecoder<D> {
        ProtectedDecoder { inner, secrets: self.credentials().map(str::to_owned).collect() }
    }
}

// Inspect complete frames, not network chunks: an echoed key can straddle reads.
// Never let credential-bearing data become a model event, diagnostic or tool call.
pub(crate) struct ProtectedDecoder<D> {
    inner: D,
    secrets: Vec<String>,
}

impl<D: SseEventDecoder> SseEventDecoder for ProtectedDecoder<D> {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        if self.secrets.iter().any(|key| event.data.contains(key)
            || event.event.as_ref().is_some_and(|s| s.contains(key))
            || event.id.as_ref().is_some_and(|s| s.contains(key))) {
            return Err(ProviderError::Protocol { message: "Upstream echoed a credential; response suppressed".into() });
        }
        self.inner.on_sse_event(event)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> { self.inner.on_eof() }
}

impl fmt::Debug for HttpRequestSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if is_sensitive_header(k) {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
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

/// 成功的 SSE HTTP 响应 / Successful SSE HTTP response wrapping a byte stream.
pub struct HttpSseResponse {
    pub status: u16,
    pub stream: ByteChunkStream,
}

/// HTTP 状态码失败描述 / HTTP non-2xx failure payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpStatusFailure {
    pub status: u16,
    pub retry_after_ms: Option<u64>,
    pub body: String,
}

/// 判断 4xx 响应体是否在抱怨 max_tokens 过大 / Whether a 4xx body complains that the requested max_tokens is too large.
pub(crate) fn is_max_tokens_rejection(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let names_field = lower.contains("max_tokens")
        || lower.contains("max_completion_tokens")
        || lower.contains("max_output_tokens")
        || lower.contains("max tokens")
        || lower.contains("maxoutputtokens");
    let too_large = ["too large", "too high", "exceed", "greater than", "larger than", "maximum", "at most", "less than or equal", "must be <=", "out of range", "invalid"]
        .iter()
        .any(|w| lower.contains(w));
    names_field && too_large
}

/// 将 HTTP 非 2xx 状态码映射为 `(ProviderError, retryable, retry_after_ms)`。
/// Classify a non-2xx HTTP status into `(ProviderError, retryable, retry_after_ms)`.
pub fn classify_http_failure(failure: HttpStatusFailure) -> (ProviderError, bool, Option<u64>) {
    let summary = truncate_error_body(&failure.body, 400);
    match failure.status {
        403 if serde_json::from_str::<serde_json::Value>(&failure.body).is_ok_and(|body| {
            body["error"]["code"] == "insufficient_user_quota" || body["code"] == "insufficient_user_quota"
        }) => (
            ProviderError::RateLimited {
                message: format!("HTTP 403 insufficient_user_quota (account balance exhausted; check billing or add credit): {summary}"),
                retry_after_ms: None,
            },
            false,
            None,
        ),
        401 | 403 => (
            ProviderError::AuthRequired {
                message: format!("HTTP {}: {summary}", failure.status),
            },
            false,
            None,
        ),
        status if status == 529 || failure.body.to_ascii_lowercase().contains("overloaded_error") => (
            ProviderError::Transport {
                message: format!("HTTP {status} overloaded_error: {summary}"),
                retryable: true,
            },
            true,
            failure.retry_after_ms,
        ),
        429 if failure.body.to_ascii_lowercase().contains("insufficient_quota") => (
            ProviderError::RateLimited {
                message: format!("HTTP 429 insufficient_quota: {summary}"),
                retry_after_ms: None,
            },
            false,
            None,
        ),
        429 if serde_json::from_str::<serde_json::Value>(&failure.body)
            .is_ok_and(|body| body["type"] == "subscription_reset") => (
            ProviderError::RateLimited {
                message: format!("HTTP 429 rate limited: {summary}"),
                retry_after_ms: failure.retry_after_ms,
            },
            false,
            None,
        ),
        429 => (
            ProviderError::RateLimited {
                message: format!("HTTP 429 rate limited: {summary}"),
                retry_after_ms: failure.retry_after_ms,
            },
            true,
            failure.retry_after_ms,
        ),
        status if status >= 500 => (
            ProviderError::Transport {
                message: format!("HTTP {status} upstream error: {summary}"),
                retryable: true,
            },
            true,
            failure.retry_after_ms,
        ),
        400 | 413 | 422 if is_max_tokens_rejection(&failure.body) => (
            ProviderError::Protocol {
                message: format!(
                    "上游拒绝了请求的输出上限（max_tokens 过大，HTTP {}）。请在 设置 > 可用模型 中为该模型单独设置较小的“输出上限”，或调低全局默认输出上限。上游返回：{summary}",
                    failure.status
                ),
            },
            false,
            None,
        ),
        status => (
            ProviderError::Protocol {
                message: format!("HTTP {status} client error: {summary}"),
            },
            false,
            None,
        ),
    }
}

#[test]
fn oversized_max_tokens_400_gets_a_clear_message() {
    let (error, retryable, _) = classify_http_failure(HttpStatusFailure {
        status: 400, retry_after_ms: None,
        body: r#"{"error":{"message":"max_tokens: 131072 > 65536, which is the maximum allowed"}}"#.into(),
    });
    assert!(!retryable);
    assert!(matches!(error, ProviderError::Protocol { message } if message.contains("输出上限") && message.contains("131072")));
    let (plain, _, _) = classify_http_failure(HttpStatusFailure { status: 400, retry_after_ms: None, body: "bad tools".into() });
    assert!(matches!(plain, ProviderError::Protocol { message } if message.contains("client error")));
}

#[test]
fn native_http_429_keeps_quota_reset_detail() {
    let detail = "Quota exceeded; resets at 16:30 UTC";
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 429, retry_after_ms: Some(1000), body: detail.into(),
    });
    assert!(retryable);
    assert_eq!(delay, Some(1000));
    assert!(matches!(error, ProviderError::RateLimited { message, .. } if message.contains(detail)));
}

#[test]
fn native_403_insufficient_user_quota_is_not_a_credential_error() {
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 403, retry_after_ms: Some(1200),
        body: r#"{"error":{"code":"insufficient_user_quota","message":"account balance insufficient"}}"#.into(),
    });
    assert!(!retryable);
    assert_eq!(delay, None);
    assert!(matches!(error, ProviderError::RateLimited { message, retry_after_ms: None } if message.contains("account balance exhausted")));
    let (error, _, _) = classify_http_failure(HttpStatusFailure {
        status: 401, retry_after_ms: None, body: r#"{"error":{"code":"invalid_api_key"}}"#.into(),
    });
    assert!(matches!(error, ProviderError::AuthRequired { .. }));
}

#[test]
fn native_overload_and_billing_errors_are_not_generic_429s() {
    for status in [429, 503, 529] {
        let body = format!(r#"{{"error":{{"message":"{}","type":"overloaded_error"}}}}"#, "x".repeat(450));
        let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
            status, retry_after_ms: Some(1200), body,
        });
        assert!(retryable);
        assert_eq!(delay, Some(1200));
        assert!(matches!(error, ProviderError::Transport { message, retryable: true } if message.contains("overloaded_error")));
    }
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 429, retry_after_ms: Some(1200), body: r#"{"error":{"code":"insufficient_quota"}}"#.into(),
    });
    assert!(!retryable);
    assert_eq!(delay, None);
    assert!(matches!(error, ProviderError::RateLimited { message, retry_after_ms: None } if message.contains("insufficient_quota")));
}

fn truncate_error_body(body: &str, max_chars: usize) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

/// 可替换的异步 HTTP 传输抽象 / Pluggable async HTTP transport abstraction.
pub trait HttpTransport: Send + Sync + 'static {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>>;
}

/// 传输层单次尝试结果错误 / Single-attempt error returned by `HttpTransport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpTransportError {
    Status(HttpStatusFailure),
    Transport { message: String, retryable: bool },
    Cancelled,
}

impl HttpTransportError {
    fn into_retry_parts(self) -> (ProviderError, bool, Option<u64>) {
        match self {
            Self::Status(failure) => classify_http_failure(failure),
            Self::Transport { message, retryable } => (
                ProviderError::Transport { message, retryable },
                retryable,
                None,
            ),
            Self::Cancelled => (ProviderError::Cancelled, false, None),
        }
    }
}

/// 基于 `reqwest`（`rustls-tls`）的默认生产 HTTP SSE 传输实现（含连接超时配置）。
/// Default HTTP SSE transport backed by `reqwest` (`rustls-tls`) with explicit connect timeout.
type HeaderObserver = Arc<dyn Fn(&reqwest::header::HeaderMap) + Send + Sync>;
#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
    header_observer: Option<HeaderObserver>,
    response_header_timeout: Duration,
    error_body_timeout: Duration,
}
impl std::fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReqwestTransport")
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestTransport {
    /// 使用默认连接超时（10s）构建 `rustls` 客户端 / Construct using default connect timeout (10s).
    pub fn new() -> Self {
        Self::with_timeouts(HttpTimeoutConfig::default())
    }

    /// 使用指定超时配置构建 `rustls` 客户端 / Construct with explicit `HttpTimeoutConfig`.
    pub fn with_timeouts(timeouts: HttpTimeoutConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(timeouts.connect_timeout)
            .build()
            .expect("reqwest rustls client builder should succeed");
        Self::with_client(client)
    }

    pub(crate) fn without_redirects(timeouts: HttpTimeoutConfig) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(timeouts.connect_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest rustls client builder should succeed");
        Self::with_client(client)
    }

    /// 使用自定义 `reqwest::Client` 构建传输实例 / Construct with a preconfigured `reqwest::Client`.
    pub fn with_client(client: reqwest::Client) -> Self {
        Self {
            client,
            header_observer: None,
            response_header_timeout: DEFAULT_RESPONSE_HEADER_TIMEOUT,
            error_body_timeout: DEFAULT_ERROR_BODY_TIMEOUT,
        }
    }

    /// 覆盖等响应头与读错误正文的上限 / Override the limits on awaiting headers and on reading an error body.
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

            let body_bytes = serde_json::to_vec(&req.body).map_err(|err| {
                HttpTransportError::Transport {
                    message: format!("failed to serialize request JSON: {err}"),
                    retryable: false,
                }
            })?;
            let mut builder = client.post(&req.url).body(body_bytes);
            for (k, v) in &req.headers {
                builder = builder.header(k.as_str(), v.as_str());
            }

            let send_fut = builder.send();
            let resp = tokio::select! {
                _ = cancel.cancelled() => return Err(HttpTransportError::Cancelled),
                // 连接建立后对端一直不回响应头：不再无限等。
                // The peer accepted the connection and never answered: stop waiting.
                _ = tokio::time::sleep(header_timeout) => return Err(HttpTransportError::Transport {
                    message: format!("no response headers after {}ms", header_timeout.as_millis()),
                    retryable: true,
                }),
                res = send_fut => res.map_err(|err| HttpTransportError::Transport {
                    message: err.to_string(),
                    retryable: err.is_timeout() || err.is_connect() || err.is_request(),
                })?,
            };

            if let Some(observe) = observer {
                observe(resp.headers());
            }
            let status = resp.status().as_u16();
            if !resp.status().is_success() {
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let retry_after_ms_hdr = resp
                    .headers()
                    .get("retry-after-ms")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let retry_after_ms = parse_retry_after_ms(
                    retry_after.as_deref(),
                    retry_after_ms_hdr.as_deref(),
                    SystemTime::now(),
                );
                // 错误响应体读取同样响应取消（S1）/ Make error-body read responsive to cancellation (S1).
                let body = tokio::select! {
                    _ = cancel.cancelled() => return Err(HttpTransportError::Cancelled),
                    // 状态码已经拿到；正文读不完就按空正文上报这个状态。
                    // The status is known; a body that never completes is reported as empty.
                    _ = tokio::time::sleep(error_body_timeout) => String::new(),
                    text_res = resp.text() => text_res.unwrap_or_default(),
                };
                // Upstreams sometimes echo the rejected credential in an error message.
                let mut body = body;
                for secret in req.credentials() {
                    body = body.replace(secret, "[REDACTED]");
                }
                return Err(HttpTransportError::Status(HttpStatusFailure {
                    status,
                    retry_after_ms,
                    body,
                }));
            }

            let byte_stream = ByteStreamAdapter {
                inner: Box::pin(resp.bytes_stream()),
            };
            Ok(HttpSseResponse {
                status,
                stream: Box::pin(byte_stream),
            })
        })
    }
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
                message: err.to_string(),
                retryable: err.is_timeout() || err.is_body() || err.is_decode(),
            }))),
        }
    }
}

/// 带 429/529 指数退避重试的 SSE 请求执行器（支持取消）。
/// Execute an SSE POST request with 429/529 exponential backoff retry and cancellation support.
pub async fn post_sse_with_retry(
    transport: &Arc<dyn HttpTransport>,
    req: HttpRequestSpec,
    policy: &RetryPolicy,
    cancel: CancellationToken,
) -> Result<HttpSseResponse, ProviderError> {
    let mut attempt: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        match transport.post_sse(req.clone(), cancel.clone()).await {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                let (mapped, retryable, retry_after_ms) = err.into_retry_parts();
                if !retryable || attempt >= policy.max_retries {
                    return Err(mapped);
                }
                let delay = policy.delay_for_attempt(attempt, retry_after_ms);
                attempt += 1;
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

/// Only a structured in-band rejection can authorize replay, never a lost connection.
#[derive(Clone, Debug, Default)]
pub(crate) struct RetrySignal(Arc<std::sync::atomic::AtomicBool>);
impl RetrySignal {
    pub(crate) fn reject(&self) { self.0.store(true, std::sync::atomic::Ordering::Release); }
}

struct OpeningStream {
    inner: ModelStream,
    signal: RetrySignal,
    policy: RetryPolicy,
    attempt: u32,
    committed: bool,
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
            let item = std::task::ready!(self.inner.as_mut().poll_next(cx));
            match &item {
                Some(Err(ProviderError::Protocol { .. })) if !self.committed && self.attempt < self.policy.max_retries
                    && self.signal.0.swap(false, std::sync::atomic::Ordering::AcqRel) => {
                    let delay = self.policy.delay_for_attempt(self.attempt, None);
                    self.attempt += 1;
                    self.pending = Some((self.reopen)(delay));
                    continue;
                }
                Some(Ok(ModelEvent::ContextSnapshot { .. })) => {}
                Some(Ok(ModelEvent::NativeItemCaptured { item })) if item.kind == "service_tier" => {}
                Some(Ok(_)) => self.committed = true,
                _ => {}
            }
            return Poll::Ready(item);
        }
    }
}

pub(crate) async fn open_model_stream<D: SseEventDecoder + Unpin>(
    transport: Arc<dyn HttpTransport>, spec: HttpRequestSpec, policy: RetryPolicy,
    cancel: CancellationToken, idle: Duration, decoder: impl Fn(RetrySignal) -> D + Send + 'static,
) -> Result<ModelStream, ProviderError> {
    let signal = RetrySignal::default();
    let response = post_sse_with_retry(&transport, spec.clone(), &policy, cancel.clone()).await?;
    let inner = sse_bytes_to_model_stream_with_idle_timeout(response.stream, spec.protected(decoder(signal.clone())), cancel.clone(), idle);
    let retry_signal = signal.clone();
    let reopen = Box::new(move |delay| -> BoxFuture<Result<ModelStream, ProviderError>> {
        let (transport, spec, cancel) = (transport.clone(), spec.clone(), cancel.clone());
        let decoder = spec.protected(decoder(retry_signal.clone()));
        Box::pin(async move {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = tokio::time::sleep(delay) => {}
            }
            let response = transport.post_sse(spec, cancel.clone()).await.map_err(|e| e.into_retry_parts().0)?;
            Ok(sse_bytes_to_model_stream_with_idle_timeout(response.stream, decoder, cancel, idle))
        })
    });
    Ok(Box::pin(OpeningStream { inner, signal, policy, attempt: 0, committed: false, reopen, pending: None }))
}

/// 将单个 SSE 事件解码为零个或多个 `ModelEvent` 的状态机接口。
/// Stateful decoder trait converting parsed `SseEvent` frames into `ModelEvent` items.
pub trait SseEventDecoder: Send + 'static {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError>;

    /// 流正常 EOF 时校验终止完整性；提前 EOF 应返回协议错误且不得刷新未确认工具调用（S2）。
    /// Validate stream termination on EOF; premature EOF must fail without flushing unconfirmed calls (S2).
    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        Ok(Vec::new())
    }
}

/// 使用默认空闲读超时（60s）将原始字节流与 `SseEventDecoder` 组合为 `ModelStream`。
/// Combine raw byte chunks and `SseEventDecoder` into a `ModelStream` with default idle timeout.
pub fn sse_bytes_to_model_stream<D: SseEventDecoder + Unpin>(
    chunks: ByteChunkStream,
    decoder: D,
    cancel: CancellationToken,
) -> ModelStream {
    sse_bytes_to_model_stream_with_idle_timeout(
        chunks,
        decoder,
        cancel,
        DEFAULT_STREAM_IDLE_TIMEOUT,
    )
}

/// 使用可配置空闲读超时将原始字节流与 `SseEventDecoder` 组合为 `ModelStream`（S1/SEC2）。
/// Combine raw byte chunks and `SseEventDecoder` into a `ModelStream` with configurable idle timeout (S1/SEC2).
pub fn sse_bytes_to_model_stream_with_idle_timeout<D: SseEventDecoder + Unpin>(
    chunks: ByteChunkStream,
    decoder: D,
    cancel: CancellationToken,
    idle_timeout: Duration,
) -> ModelStream {
    let cancel_fut = Box::pin(cancel.clone().cancelled_owned());
    let idle_sleep = Box::pin(tokio::time::sleep(idle_timeout));
    Box::pin(SseModelStream {
        chunks,
        parser: SseParser::new(),
        decoder,
        cancel,
        cancel_fut,
        idle_timeout,
        idle_sleep,
        pending: VecDeque::new(),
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
    parser: SseParser,
    decoder: D,
    cancel: CancellationToken,
    cancel_fut: Pin<Box<WaitForCancellationFutureOwned>>,
    idle_timeout: Duration,
    idle_sleep: Pin<Box<tokio::time::Sleep>>,
    pending: VecDeque<Result<ModelEvent, ProviderError>>,
    finished: bool,
}

impl<D: SseEventDecoder + Unpin> Stream for SseModelStream<D> {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            if this.finished && this.pending.is_empty() {
                return Poll::Ready(None);
            }

            // 优先轮询 cancel future 以注册 waker，确保静默 Pending 连接在取消时立即唤醒（S1）。
            // Poll cancel future first to register waker so idle pending streams wake immediately (S1).
            if !this.finished && (this.cancel.is_cancelled() || this.cancel_fut.as_mut().poll(cx).is_ready()) {
                this.finished = true;
                this.pending.clear();
                this.chunks = Box::pin(EmptyChunkStream);
                return Poll::Ready(Some(Err(ProviderError::Cancelled)));
            }

            if let Some(item) = this.pending.pop_front() {
                if item.is_err() {
                    this.finished = true;
                }
                return Poll::Ready(Some(item));
            }

            if this.finished {
                return Poll::Ready(None);
            }

            match this.chunks.as_mut().poll_next(cx) {
                Poll::Pending => {
                    if this.idle_sleep.as_mut().poll(cx).is_ready() {
                        this.finished = true;
                        this.pending.clear();
                        return Poll::Ready(Some(Err(ProviderError::Transport {
                            message: format!(
                                "SSE stream read idle timeout after {}ms",
                                this.idle_timeout.as_millis()
                            ),
                            retryable: true,
                        })));
                    }
                    return Poll::Pending;
                }
                Poll::Ready(None) => {
                    this.finished = true;
                    match this.parser.finish() {
                        Ok(events) => {
                            for ev in events {
                                match this.decoder.on_sse_event(ev) {
                                    Ok(items) => {
                                        this.pending.extend(items.into_iter().map(Ok));
                                    }
                                    Err(err) => {
                                        this.pending.push_back(Err(err));
                                        break;
                                    }
                                }
                            }
                            if !this.pending.iter().any(|r| r.is_err()) {
                                match this.decoder.on_eof() {
                                    Ok(items) => this.pending.extend(items.into_iter().map(Ok)),
                                    Err(err) => this.pending.push_back(Err(err)),
                                }
                            }
                        }
                        Err(err) => this.pending.push_back(Err(err)),
                    }
                    if this.pending.is_empty() {
                        return Poll::Ready(None);
                    }
                }
                Poll::Ready(Some(Err(err))) => {
                    this.finished = true;
                    return Poll::Ready(Some(Err(err)));
                }
                Poll::Ready(Some(Ok(bytes))) => {
                    // 收到数据即重置流空闲计时器 / Reset idle timer whenever bytes arrive.
                    this.idle_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + this.idle_timeout);
                    match this.parser.push_bytes(&bytes) {
                        Ok(events) => {
                            for ev in events {
                                match this.decoder.on_sse_event(ev) {
                                    Ok(items) => this.pending.extend(items.into_iter().map(Ok)),
                                    Err(err) => {
                                        this.pending.push_back(Err(err));
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            this.pending.push_back(Err(err));
                        }
                    }
                }
            }
        }
    }
}
