//! SSE 字节流解析、429/529 指数退避重试与异步 HTTP 传输层（W07）。
//! Byte-level SSE parser, 429/529 exponential backoff with retry-after, and async HTTP transport (W07).

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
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
        !self.byte_buf.is_empty() || !self.state.data_lines.is_empty() || self.state.event_type.is_some()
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

    /// 到达流 EOF 时收尾：刷新已完整接收但缺末尾空行的尾帧；截断的非法 UTF-8 尾部安全忽略。
    /// Finalize at stream EOF: flush a complete trailing frame missing its final blank line, while
    /// safely discarding truncated invalid UTF-8 bytes without panicking.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, ProviderError> {
        let mut out = Vec::new();
        if !self.byte_buf.is_empty() {
            let mut line_bytes = self.byte_buf.as_slice();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            if let Ok(line) = std::str::from_utf8(line_bytes) {
                if let Some(ev) = self.state.process_line(line) {
                    out.push(ev);
                }
            }
        }
        if let Some(ev) = self.state.dispatch_event() {
            out.push(ev);
        }
        self.byte_buf.clear();
        self.scanned = 0;
        self.state.data_lines.clear();
        self.state.event_type = None;
        Ok(out)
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
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                if let Ok(ms) = value.parse::<u64>() {
                    self.retry_ms = Some(ms);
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
        Some(SseEvent { event, data, id: self.last_event_id.clone(), retry_ms: self.retry_ms })
    }
}

/// 429 / 529 / 5xx 指数退避重试策略 / Exponential backoff retry policy for 429 / 529 / 5xx.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    #[serde(default = "RetryPolicy::default_multiplier")]
    pub multiplier: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { max_retries: 4, initial_backoff_ms: 500, max_backoff_ms: 30_000, multiplier: 2.0 }
    }
}

impl RetryPolicy {
    fn default_multiplier() -> f64 {
        Self::default().multiplier
    }

    /// Compute delay for zero-based retry `attempt`, clamping `retry_after_ms` to max backoff with bounded jitter.
    pub fn delay_for_attempt(&self, attempt: u32, retry_after_ms: Option<u64>) -> Duration {
        let cap_ms = self.max_backoff_ms.max(self.initial_backoff_ms);
        let exp_f = (self.initial_backoff_ms as f64) * self.multiplier.max(1.0).powi(attempt.min(30) as i32);
        let exp_ms = if exp_f.is_finite() { (exp_f as u64).min(cap_ms) } else { cap_ms };
        let base_ms = match retry_after_ms {
            Some(ra) => ra.min(cap_ms).max(exp_ms),
            None => exp_ms,
        };
        let jitter_span = (base_ms / 4).min(cap_ms.saturating_sub(base_ms));
        let jitter_ms = if jitter_span > 0 {
            let mut buf = [0u8; 8];
            if getrandom::getrandom(&mut buf).is_ok() {
                u64::from_le_bytes(buf) % (jitter_span + 1)
            } else {
                0
            }
        } else {
            0
        };
        Duration::from_millis(base_ms.saturating_add(jitter_ms).min(cap_ms))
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
        Self { connect_timeout: DEFAULT_CONNECT_TIMEOUT, stream_idle_timeout: DEFAULT_STREAM_IDLE_TIMEOUT }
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
        let now_secs = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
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

/// Whether an upstream says that the conversation no longer fits into the context window of the model. Some name the
/// output cap in the same sentence, so ask this before `is_max_tokens_rejection`.
fn is_context_overflow(text: &str) -> bool {
    const PHRASES: [&str; 6] = [
        "context_length_exceeded",
        "context limit",
        "context length",
        "context window",
        "prompt is too long",
        "input token count",
    ];
    let lower = text.to_ascii_lowercase();
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

fn context_overflow(upstream: &str) -> ProviderError {
    ProviderError::Protocol {
        message: format!("对话内容超出了模型的上下文窗口。请换到新的上下文窗口或新建会话后再试。上游返回：{upstream}"),
    }
}

/// 判断 4xx 响应体是否在抱怨 max_tokens 过大 / Whether a 4xx body complains that the requested max_tokens is too large.
pub(crate) fn is_max_tokens_rejection(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    let names_field = lower.contains("max_tokens")
        || lower.contains("max_completion_tokens")
        || lower.contains("max_output_tokens")
        || lower.contains("max tokens")
        || lower.contains("maxoutputtokens");
    let too_large = [
        "too large",
        "too high",
        "exceed",
        "greater than",
        "larger than",
        "maximum",
        "at most",
        "less than or equal",
        "must be <=",
        "out of range",
        "invalid",
    ]
    .iter()
    .any(|w| lower.contains(w));
    names_field && too_large
}

/// 将 HTTP 非 2xx 状态码映射为 `(ProviderError, retryable, retry_after_ms)`。
/// Classify a non-2xx HTTP status into `(ProviderError, retryable, retry_after_ms)`.
pub fn classify_http_failure(failure: HttpStatusFailure) -> (ProviderError, bool, Option<u64>) {
    let summary = truncate_error_body(&failure.body, 400);
    match failure.status {
        403 if serde_json::from_str::<Value>(&failure.body).is_ok_and(|body| {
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
        status
            if status == 529
                || (status >= 500 && failure.body.to_ascii_lowercase().contains("overloaded_error"))
                || (status == 429 && is_structured_overloaded_error(&failure.body)) => (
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
        429 if serde_json::from_str::<Value>(&failure.body)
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
        400 | 413 | 422 if is_context_overflow(&failure.body) => {
            (context_overflow(&format!("HTTP {}: {summary}", failure.status)), false, None)
        }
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
fn a_full_context_is_not_blamed_on_the_output_cap() {
    for upstream in [
        "input length and `max_tokens` exceed context limit: 188240 + 21333 > 200000, decrease input length or `max_tokens` and try again",
        "prompt is too long: 208310 tokens > 200000 maximum",
        "This model's maximum context length is 128000 tokens. However, you requested 140000 tokens (120000 in the messages, 20000 in the completion).",
        "Your input exceeds the context window of this model. Please adjust your input and try again.",
        "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
    ] {
        let body = serde_json::json!({"error": {"message": upstream}}).to_string();
        let (rejected, retryable, _) =
            classify_http_failure(HttpStatusFailure { status: 400, retry_after_ms: None, body });
        assert!(!retryable);
        for error in [rejected, classify_inband_error(&Value::Null, upstream.into())] {
            let ProviderError::Protocol { message } = error else { panic!("{error:?}") };
            assert!(message.contains("上下文窗口") && !message.contains("输出上限"), "{message}");
            assert!(message.contains(&upstream[..40]), "{message}");
        }
    }
}

#[test]
fn oversized_max_tokens_400_gets_a_clear_message() {
    let (error, retryable, _) = classify_http_failure(HttpStatusFailure {
        status: 400,
        retry_after_ms: None,
        body: r#"{"error":{"message":"max_tokens: 131072 > 65536, which is the maximum allowed"}}"#.into(),
    });
    assert!(!retryable);
    assert!(
        matches!(error, ProviderError::Protocol { message } if message.contains("输出上限") && message.contains("131072"))
    );
    let (plain, _, _) =
        classify_http_failure(HttpStatusFailure { status: 400, retry_after_ms: None, body: "bad tools".into() });
    assert!(matches!(plain, ProviderError::Protocol { message } if message.contains("client error")));
}

#[test]
fn native_http_429_keeps_quota_reset_detail() {
    let detail = "Quota exceeded; resets at 16:30 UTC";
    let (error, retryable, delay) =
        classify_http_failure(HttpStatusFailure { status: 429, retry_after_ms: Some(1000), body: detail.into() });
    assert!(retryable);
    assert_eq!(delay, Some(1000));
    assert!(matches!(error, ProviderError::RateLimited { message, .. } if message.contains(detail)));
}

#[test]
fn native_403_insufficient_user_quota_is_not_a_credential_error() {
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 403,
        retry_after_ms: Some(1200),
        body: r#"{"error":{"code":"insufficient_user_quota","message":"account balance insufficient"}}"#.into(),
    });
    assert!(!retryable);
    assert_eq!(delay, None);
    assert!(
        matches!(error, ProviderError::RateLimited { message, retry_after_ms: None } if message.contains("account balance exhausted"))
    );
    let (error, _, _) = classify_http_failure(HttpStatusFailure {
        status: 401,
        retry_after_ms: None,
        body: r#"{"error":{"code":"invalid_api_key"}}"#.into(),
    });
    assert!(matches!(error, ProviderError::AuthRequired { .. }));
}

#[test]
fn native_overload_and_billing_errors_are_not_generic_429s() {
    for status in [429, 503, 529] {
        let body = format!(r#"{{"error":{{"message":"{}","type":"overloaded_error"}}}}"#, "x".repeat(450));
        let (error, retryable, delay) =
            classify_http_failure(HttpStatusFailure { status, retry_after_ms: Some(1200), body });
        assert!(retryable);
        assert_eq!(delay, Some(1200));
        assert!(
            matches!(error, ProviderError::Transport { message, retryable: true } if message.contains("overloaded_error"))
        );
    }
    let (error, retryable, delay) = classify_http_failure(HttpStatusFailure {
        status: 429,
        retry_after_ms: Some(1200),
        body: r#"{"error":{"code":"insufficient_quota"}}"#.into(),
    });
    assert!(!retryable);
    assert_eq!(delay, None);
    assert!(
        matches!(error, ProviderError::RateLimited { message, retry_after_ms: None } if message.contains("insufficient_quota"))
    );
}

/// Names for an account that has nothing left. They count as rate limits, but no backoff outlasts them.
const EXHAUSTED_QUOTA: [&str; 3] = ["insufficient_quota", "insufficient_user_quota", "usage_limit_reached"];

/// Classify an error event inside a 200 stream the way `classify_http_failure` classifies a status code.
/// `error` is the object with the upstream's `type` and `code`; either may be missing, and some gateways send a
/// status code as a number.
pub(crate) fn classify_inband_error(error: &Value, message: String) -> ProviderError {
    let labels: Vec<String> = ["type", "code"]
        .iter()
        .filter_map(|field| match &error[*field] {
            Value::String(text) => Some(text.to_ascii_lowercase()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
        .collect();
    let named = |names: &[&str]| labels.iter().any(|label| names.contains(&label.as_str()));
    if named(&["authentication_error", "permission_error", "invalid_api_key", "401", "403"]) {
        ProviderError::AuthRequired { message }
    } else if named(&EXHAUSTED_QUOTA) || named(&["rate_limit_error", "rate_limit_exceeded", "429"]) {
        ProviderError::RateLimited { message, retry_after_ms: None }
    } else if named(&[
        "overloaded_error",
        "overloaded",
        "server_is_overloaded",
        "slow_down",
        "api_error",
        "server_error",
        "internal_server_error",
        "service_unavailable",
        "timeout",
        "timeout_error",
        "500",
        "502",
        "503",
        "504",
        "529",
    ]) {
        ProviderError::Transport { message, retryable: true }
    } else if named(&["context_length_exceeded"]) || is_context_overflow(&message) {
        context_overflow(&message)
    } else {
        ProviderError::Protocol { message }
    }
}

/// Upstream text plus the machine-readable name of the error, unless the text already has it.
pub(crate) fn labelled_error_message(message: &str, label: Option<&str>) -> String {
    match label.filter(|label| !label.is_empty() && !message.contains(label)) {
        Some(label) => format!("{message} ({label})"),
        None => message.to_owned(),
    }
}

/// Whether sending the same request again can help. Only ask while nothing of the answer was used.
pub(crate) fn is_retryable(err: &ProviderError) -> bool {
    match err {
        ProviderError::Transport { retryable, .. } => *retryable,
        ProviderError::RateLimited { message, .. } => !EXHAUSTED_QUOTA.iter().any(|name| message.contains(name)),
        _ => false,
    }
}

fn is_structured_overloaded_error(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.eq_ignore_ascii_case("overloaded_error") {
        return true;
    }
    serde_json::from_str::<Value>(trimmed).is_ok_and(|v| {
        v["error"]["type"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("overloaded_error"))
            || v["error"]["code"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("overloaded_error"))
            || v["type"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("overloaded_error"))
    })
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
pub(crate) struct ClientOptions {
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

/// 基于 `reqwest`（`rustls-tls`）的默认生产 HTTP SSE 传输实现（含连接超时配置）。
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
    /// 使用默认连接超时（10s）构建 `rustls` 客户端 / Construct using default connect timeout (10s).
    pub fn new() -> Self {
        Self::with_timeouts(HttpTimeoutConfig::default())
    }

    /// 使用指定超时配置构建 `rustls` 客户端 / Construct with explicit `HttpTimeoutConfig`.
    pub fn with_timeouts(timeouts: HttpTimeoutConfig) -> Self {
        Self::with_options(ClientOptions::new(timeouts.connect_timeout))
    }

    pub(crate) fn with_options(options: ClientOptions) -> Self {
        Self::with_client(options.build())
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

            let body_bytes = serde_json::to_vec(&req.body).map_err(|err| HttpTransportError::Transport {
                message: format!("failed to serialize request JSON: {err}"),
                retryable: false,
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

/// 响应头超时跨重试的累计时间上限 / Total time budget for retrying response-header timeouts.
pub const MAX_HEADER_TIMEOUT_RETRY_TOTAL: Duration = DEFAULT_RESPONSE_HEADER_TIMEOUT;

/// 供应商请求重试通知 / Notification emitted before sleeping for a provider retry attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryNotice {
    /// 第几次重试（从 1 开始）/ 1-based retry attempt index.
    pub attempt: u32,
    /// 本步骤最多重试次数 / Maximum configured retry count.
    pub max_retries: u32,
    /// 退避等待毫秒数 / Backoff delay in milliseconds before the retry fires.
    pub delay_ms: u64,
    /// 简短可读失败原因 / Compact human-readable reason for the retry.
    pub reason: String,
}

pub type RetryObserver = Arc<dyn Fn(RetryNotice) + Send + Sync>;

tokio::task_local! {
    static RETRY_OBSERVER: RetryObserver;
}

/// 在给定异步任务作用域内注册重试观察回调 / Scope a retry observer for provider calls in this task.
pub fn with_retry_observer<F: Future>(observer: RetryObserver, fut: F) -> impl Future<Output = F::Output> {
    RETRY_OBSERVER.scope(observer, fut)
}

pub(crate) fn current_retry_observer() -> Option<RetryObserver> {
    RETRY_OBSERVER.try_with(Arc::clone).ok()
}

pub(crate) fn notify_retry(notice: RetryNotice) {
    let _ = RETRY_OBSERVER.try_with(|obs| obs(notice));
}

/// The retries of one request. A refused request and an answer that broke off before any output use the same budget.
/// A hot deploy hands it over, so the names of its fields must stay.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetryBudget {
    #[serde(flatten)]
    policy: RetryPolicy,
    /// Retries used so far.
    attempt: u32,
    header_timeout_elapsed_ms: u64,
    max_header_timeout_retry_total_ms: u64,
}

pub(crate) type SharedRetryBudget = Arc<Mutex<RetryBudget>>;

impl RetryBudget {
    /// `max_header_timeout_total` limits the sum of all waits for response headers.
    pub(crate) fn new(policy: RetryPolicy, max_header_timeout_total: Duration) -> Self {
        Self {
            policy,
            attempt: 0,
            header_timeout_elapsed_ms: 0,
            max_header_timeout_retry_total_ms: whole_millis(max_header_timeout_total),
        }
    }

    /// Another account takes over; the failures were those of the one before.
    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
        self.header_timeout_elapsed_ms = 0;
    }

    /// The wait before the next attempt, or the error to report when there is none. `waited` is how long the failed
    /// attempt took, if it failed before its answer began.
    pub(crate) fn next(
        &mut self,
        err: ProviderError,
        retryable: bool,
        retry_after_ms: Option<u64>,
        waited: Option<Duration>,
    ) -> Result<(RetryNotice, Duration), ProviderError> {
        if is_header_timeout(&err) {
            let waited = waited.map_or(0, |waited| whole_millis(waited).max(1));
            self.header_timeout_elapsed_ms = self.header_timeout_elapsed_ms.saturating_add(waited);
            if self.header_timeout_elapsed_ms >= self.max_header_timeout_retry_total_ms {
                return Err(self.used_up(err));
            }
        }
        if !retryable {
            return Err(err);
        }
        if self.attempt >= self.policy.max_retries {
            return Err(self.used_up(err));
        }
        let delay = self.policy.delay_for_attempt(self.attempt, retry_after_ms);
        self.attempt += 1;
        let notice = RetryNotice {
            attempt: self.attempt,
            max_retries: self.policy.max_retries,
            delay_ms: whole_millis(delay),
            reason: retry_reason(&err),
        };
        Ok((notice, delay))
    }

    /// The last error says that nothing is tried any more. Without that it looks like the first one.
    fn used_up(&self, mut err: ProviderError) -> ProviderError {
        if let ProviderError::Transport { message, .. } | ProviderError::RateLimited { message, .. } = &mut err {
            match self.attempt {
                0 => {}
                1 => message.push_str(" (gave up after 1 retry)"),
                retries => message.push_str(&format!(" (gave up after {retries} retries)")),
            }
        }
        err
    }
}

fn whole_millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// The upstream took the request and sent no headers for the whole time limit. Every further attempt can take as long,
/// so the sum is limited. The other texts are those of the AGY gateway, which has its own limit.
pub(crate) fn is_header_timeout(err: &ProviderError) -> bool {
    const TEXTS: [&str; 4] = [
        "no response headers after ",
        "timeout awaiting response headers",
        "agy_timeout",
        "timed out waiting for gemini",
    ];
    let ProviderError::Transport { message, .. } = err else { return false };
    let message = message.to_ascii_lowercase();
    TEXTS.iter().any(|text| message.contains(text))
}

/// The status in `HTTP 503 ...`, the form in which every refused request is reported.
fn reported_http_status(message: &str) -> Option<u16> {
    let (_, rest) = message.split_once("HTTP ")?;
    rest.get(..3)?.parse().ok()
}

/// Why the request is sent again, in a few words for the page.
pub(crate) fn retry_reason(err: &ProviderError) -> String {
    let message = match err {
        ProviderError::RateLimited { message, .. } if message.contains("[BUSY]") => return "本地网关繁忙".to_owned(),
        ProviderError::RateLimited { .. } => return "触发限流 (429)".to_owned(),
        ProviderError::Transport { message, .. } => message,
        ProviderError::Protocol { .. } => return "上游返回异常".to_owned(),
        _ => return "上游暂时失败".to_owned(),
    };
    let lower = message.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if is_header_timeout(err) || says(&["timed out", "timeout"]) {
        return "上游响应超时".to_owned();
    }
    // Only the status itself counts: a request id or a port can contain the same digits.
    match reported_http_status(message) {
        Some(529) => "上游过载 (529)".to_owned(),
        Some(502) => "上游网关 502".to_owned(),
        Some(503) => "上游暂不可用 (503)".to_owned(),
        Some(504) => "上游网关超时 (504)".to_owned(),
        Some(500) => "上游内部错误 (500)".to_owned(),
        Some(status) => format!("上游错误 ({status})"),
        None if says(&["overloaded"]) => "上游过载".to_owned(),
        None if says(&["unavailable"]) => "上游暂不可用".to_owned(),
        None if says(&["deadline_exceeded"]) => "上游网关超时".to_owned(),
        None if says(&["internal"]) => "上游内部错误".to_owned(),
        None => "上游连接中断".to_owned(),
    }
}

/// Sends the request until it is answered or `budget` is used up. `classify` says what a refusal means and whether
/// another attempt can help.
pub(crate) async fn post_within_budget(
    transport: &Arc<dyn HttpTransport>,
    req: &HttpRequestSpec,
    budget: &Mutex<RetryBudget>,
    cancel: &CancellationToken,
    classify: fn(HttpTransportError) -> (ProviderError, bool, Option<u64>),
) -> Result<HttpSseResponse, ProviderError> {
    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let started = tokio::time::Instant::now();
        let refusal = match transport.post_sse(req.clone(), cancel.clone()).await {
            Ok(response) => return Ok(response),
            Err(refusal) => refusal,
        };
        let (err, retryable, retry_after_ms) = classify(refusal);
        let next = budget.lock().unwrap().next(err, retryable, retry_after_ms, Some(started.elapsed()));
        let (notice, delay) = next?;
        notify_retry(notice);
        tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// 上下文快照和服务档位只是元数据，之后仍可重放 / The context snapshot and service tier are metadata; a replay is still safe after them.
pub(crate) fn commits_output(event: &ModelEvent) -> bool {
    match event {
        ModelEvent::ContextSnapshot { .. } => false,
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

impl SseEventDecoder for Box<dyn SseEventDecoder> {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        (**self).on_sse_event(event)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        (**self).on_eof()
    }
}

/// How much of a body without any SSE event the error quotes.
const QUOTED_BODY_CHARS: usize = 200;
/// How much of it is kept until the first event. More than the quote, so that a credential is redacted as a whole.
const KEPT_BODY_BYTES: usize = 4096;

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
                return Err(ProviderError::Protocol {
                    message: "Upstream echoed a credential; response suppressed".into(),
                });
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
            let quote = truncate_error_body(&body, QUOTED_BODY_CHARS);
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
pub(crate) fn decode_response<D: SseEventDecoder + Unpin>(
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
    finished: bool,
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

#[cfg(test)]
mod stream_hardening_tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn retry_after_is_clamped_to_max_backoff_with_bounded_jitter() {
        let policy = RetryPolicy { max_retries: 4, initial_backoff_ms: 500, max_backoff_ms: 30_000, multiplier: 2.0 };
        for _ in 0..32 {
            let clamped = policy.delay_for_attempt(0, Some(86_400_000));
            assert_eq!(clamped, Duration::from_millis(30_000));

            let huge = policy.delay_for_attempt(2, Some(u64::MAX));
            assert_eq!(huge, Duration::from_millis(30_000));

            let bounded = policy.delay_for_attempt(0, Some(4_000));
            assert!(bounded >= Duration::from_millis(4_000));
            assert!(bounded <= Duration::from_millis(5_000));
        }
    }

    #[test]
    fn sse_parser_finish_flushes_trailing_frame_missing_blank_line() {
        let mut parser = SseParser::new();
        assert!(parser.push_bytes(b"event: done\ndata: {\"ok\":true}\n").unwrap().is_empty());
        let flushed = parser.finish().unwrap();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].event.as_deref(), Some("done"));
        assert_eq!(flushed[0].data, "{\"ok\":true}");

        let mut parser2 = SseParser::new();
        assert!(parser2.push_bytes(b"data: {\"tail\":1}").unwrap().is_empty());
        let flushed2 = parser2.finish().unwrap();
        assert_eq!(flushed2.len(), 1);
        assert_eq!(flushed2[0].data, "{\"tail\":1}");
    }

    #[test]
    fn overloaded_error_does_not_match_http_400_client_errors() {
        let (err, retryable, _) = classify_http_failure(HttpStatusFailure {
            status: 400,
            retry_after_ms: Some(1000),
            body: r#"{"error":{"message":"echoed overloaded_error in prompt"}}"#.into(),
        });
        assert!(!retryable);
        assert!(matches!(err, ProviderError::Protocol { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_drops_underlying_chunk_stream_immediately() {
        struct DropTrackStream(Arc<AtomicBool>);
        impl Drop for DropTrackStream {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        impl Stream for DropTrackStream {
            type Item = Result<Bytes, ProviderError>;
            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }
        struct NoopDecoder;
        impl SseEventDecoder for NoopDecoder {
            fn on_sse_event(&mut self, _event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
                Ok(Vec::new())
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let mut stream = sse_bytes_to_model_stream_with_idle_timeout(
            Box::pin(DropTrackStream(Arc::clone(&dropped))),
            NoopDecoder,
            CancellationToken::new(),
            Duration::from_millis(50),
        );
        let item = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await;
        assert!(matches!(item, Some(Err(ProviderError::Transport { retryable: true, .. }))));
        assert!(dropped.load(Ordering::SeqCst), "underlying byte stream must be replaced/dropped on idle timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn header_timeout_retry_is_capped_by_total_budget() {
        struct HangingHeaderTransport(Arc<AtomicUsize>);
        impl HttpTransport for HangingHeaderTransport {
            fn post_sse(
                &self,
                _req: HttpRequestSpec,
                _cancel: CancellationToken,
            ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
                let hits = Arc::clone(&self.0);
                Box::pin(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(600)).await;
                    Err(HttpTransportError::Transport {
                        message: "no response headers after 600000ms".into(),
                        retryable: true,
                    })
                })
            }
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let transport: Arc<dyn HttpTransport> = Arc::new(HangingHeaderTransport(Arc::clone(&hits)));
        let spec = HttpRequestSpec { url: "http://127.0.0.1/sse".into(), headers: vec![], body: Value::Null };
        let budget = Mutex::new(RetryBudget::new(RetryPolicy::default(), MAX_HEADER_TIMEOUT_RETRY_TOTAL));
        let classify = HttpTransportError::into_retry_parts;
        let res = post_within_budget(&transport, &spec, &budget, &CancellationToken::new(), classify).await;
        assert!(res.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1, "600s header timeout must not multiply by max_retries");
    }

    #[test]
    fn errors_inside_a_stream_are_classified_like_status_codes() {
        let class = |error: Value| classify_inband_error(&error, "text".into());
        for error in [
            json!({"type": "overloaded_error"}),
            json!({"type": "api_error"}),
            json!({"code": "server_error"}),
            json!({"code": "server_is_overloaded"}),
            json!({"code": 502}),
            json!({"type": "error", "code": "503"}),
        ] {
            assert_eq!(class(error), ProviderError::Transport { message: "text".into(), retryable: true });
        }
        for error in [json!({"type": "rate_limit_error"}), json!({"code": "rate_limit_exceeded"}), json!({"code": 429})]
        {
            assert_eq!(class(error), ProviderError::RateLimited { message: "text".into(), retry_after_ms: None });
        }
        assert!(matches!(class(json!({"type": "authentication_error"})), ProviderError::AuthRequired { .. }));
        assert!(matches!(class(json!({"code": "invalid_prompt"})), ProviderError::Protocol { .. }));
        assert!(matches!(class(json!("bare text")), ProviderError::Protocol { .. }));

        let quota = classify_inband_error(
            &json!({"code": "insufficient_quota"}),
            labelled_error_message("You have no credit left", Some("insufficient_quota")),
        );
        assert!(matches!(quota, ProviderError::RateLimited { .. }));
        assert!(!is_retryable(&quota), "no backoff outlasts an exhausted quota");
    }

    struct VecStream(VecDeque<Result<Bytes, ProviderError>>);
    impl Stream for VecStream {
        type Item = Result<Bytes, ProviderError>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    fn transport_error(message: &str) -> ProviderError {
        ProviderError::Transport { message: message.into(), retryable: true }
    }

    #[tokio::test]
    async fn a_transport_error_names_its_cause_and_hides_the_query() {
        let refused = crate::free_port::free_port();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let breaks_off = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut peer, _) = listener.accept().await.unwrap();
            let _ = peer.read(&mut [0u8; 4096]).await;
            peer.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npart").await.unwrap();
        });
        let transport = ReqwestTransport::with_options(ClientOptions {
            loopback: true,
            ..ClientOptions::new(Duration::from_secs(10))
        });
        let post = |port: u16| {
            let url = format!("http://127.0.0.1:{port}/v1/messages?key=secret-in-query");
            transport.post_sse(HttpRequestSpec { url, headers: vec![], body: json!({}) }, CancellationToken::new())
        };

        let Err(HttpTransportError::Transport { message, retryable: true }) = post(refused).await else {
            panic!("nobody listens there")
        };
        assert!(message.contains("os error"), "the system's own reason is missing: {message}");
        assert!(message.contains(&format!("127.0.0.1:{refused}/v1/messages")), "{message}");
        assert!(!message.contains("secret-in-query"), "{message}");

        let mut body = post(breaks_off).await.expect("status 200").stream;
        let err = loop {
            match std::future::poll_fn(|cx| body.as_mut().poll_next(cx)).await.expect("the body is incomplete") {
                Ok(_) => {}
                Err(err) => break err,
            }
        };
        server.await.unwrap();
        let ProviderError::Transport { message, retryable: true } = err else { panic!("{err:?}") };
        let layers = message.split(": ").count();
        assert!(layers > 2, "only the outermost layer is there: {message}");
    }

    /// A 503 and an answer that breaks off take turns.
    struct RefusesThenBreaksOff(Arc<AtomicUsize>);
    impl HttpTransport for RefusesThenBreaksOff {
        fn post_sse(
            &self,
            _req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            let refused = self.0.fetch_add(1, Ordering::SeqCst).is_multiple_of(2);
            Box::pin(async move {
                if refused {
                    let busy = HttpStatusFailure { status: 503, body: "busy".into(), retry_after_ms: None };
                    return Err(HttpTransportError::Status(busy));
                }
                let stream = VecStream(VecDeque::from([Err(transport_error("connection reset"))]));
                Ok(HttpSseResponse { status: 200, stream: Box::pin(stream) })
            })
        }
    }

    struct NoDecoder;
    impl SseEventDecoder for NoDecoder {
        fn on_sse_event(&mut self, _event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refusals_and_broken_answers_share_the_retries_and_the_last_error_says_so() {
        for (max_retries, last_error) in [
            (0, "HTTP 503 upstream error: busy"),
            (1, "connection reset (gave up after 1 retry)"),
            (2, "HTTP 503 upstream error: busy (gave up after 2 retries)"),
            (5, "connection reset (gave up after 5 retries)"),
        ] {
            let requests = Arc::new(AtomicUsize::new(0));
            let notices = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&notices);
            let observer: RetryObserver = Arc::new(move |notice| observed.lock().unwrap().push(notice.attempt));
            let spec = HttpRequestSpec { url: "http://127.0.0.1/sse".into(), headers: vec![], body: Value::Null };
            let opened = with_retry_observer(
                observer,
                open_model_stream(
                    Arc::new(RefusesThenBreaksOff(Arc::clone(&requests))),
                    spec,
                    RetryPolicy { max_retries, ..RetryPolicy::default() },
                    CancellationToken::new(),
                    Duration::from_secs(5),
                    || NoDecoder,
                ),
            )
            .await;
            let err = match opened {
                Ok(mut stream) => std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.unwrap().unwrap_err(),
                Err(err) => err,
            };
            assert_eq!(err, transport_error(last_error));
            assert_eq!(requests.load(Ordering::SeqCst), max_retries as usize + 1);
            assert_eq!(*notices.lock().unwrap(), (1..=max_retries).collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_retry_notice_names_the_status_and_not_digits_from_elsewhere() {
        for (message, reason) in [
            ("HTTP 529 overloaded_error: busy", "上游过载 (529)"),
            ("HTTP 502 upstream error: bad gateway", "上游网关 502"),
            ("HTTP 500 upstream error: request req_503502 failed", "上游内部错误 (500)"),
            ("HTTP 520 upstream error: unknown", "上游错误 (520)"),
            ("Gemini gateway HTTP 503 UNAVAILABLE: try later", "上游暂不可用 (503)"),
            ("Gemini gateway HTTP 504 [AGY_TIMEOUT]: Timed out waiting for Gemini", "上游响应超时"),
            ("Overloaded (overloaded_error)", "上游过载"),
            ("error sending request for url (http://127.0.0.1:50234/v1): connection reset", "上游连接中断"),
        ] {
            assert_eq!(retry_reason(&transport_error(message)), reason, "{message}");
        }
    }

    /// The server before a hot deploy and the one after it can be different versions.
    #[test]
    fn a_handed_over_retry_budget_keeps_its_wire_format() {
        let sent = json!({
            "max_retries": 5, "initial_backoff_ms": 500, "max_backoff_ms": 30_000, "multiplier": 2.0,
            "attempt": 3, "header_timeout_elapsed_ms": 7, "max_header_timeout_retry_total_ms": 420_000,
        });
        let budget: RetryBudget = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!((budget.attempt, budget.policy.max_retries), (3, 5));
        assert_eq!(serde_json::to_value(&budget).unwrap(), sent);

        let mut without_multiplier = sent;
        without_multiplier.as_object_mut().unwrap().remove("multiplier");
        let budget: RetryBudget = serde_json::from_value(without_multiplier).unwrap();
        assert_eq!(budget.policy.multiplier, 2.0);
    }

    #[tokio::test(start_paused = true)]
    async fn opening_stream_retries_pre_output_transport_decode_error_unless_max_retries_zero() {
        struct DecodeErrorThenOkTransport {
            hits: Arc<AtomicUsize>,
        }
        impl HttpTransport for DecodeErrorThenOkTransport {
            fn post_sse(
                &self,
                _req: HttpRequestSpec,
                _cancel: CancellationToken,
            ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
                let n = self.hits.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 {
                        let stream = VecStream(VecDeque::from([Err(ProviderError::Transport {
                            message: "error decoding response body".into(),
                            retryable: true,
                        })]));
                        Ok(HttpSseResponse { status: 200, stream: Box::pin(stream) })
                    } else {
                        let stream = VecStream(VecDeque::from([Ok(Bytes::from_static(b"data: ok\n\n"))]));
                        Ok(HttpSseResponse { status: 200, stream: Box::pin(stream) })
                    }
                })
            }
        }
        struct OkDecoder;
        impl SseEventDecoder for OkDecoder {
            fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
                Ok(vec![
                    ModelEvent::TextDelta { text: event.data },
                    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
                ])
            }
        }

        // Standard API / ChatGPT policy retries pre-output body decode errors transparently.
        let hits = Arc::new(AtomicUsize::new(0));
        let transport: Arc<dyn HttpTransport> = Arc::new(DecodeErrorThenOkTransport { hits: Arc::clone(&hits) });
        let spec = HttpRequestSpec { url: "http://127.0.0.1/sse".into(), headers: vec![], body: Value::Null };
        let mut stream = open_model_stream(
            Arc::clone(&transport),
            spec.clone(),
            RetryPolicy { max_retries: 2, initial_backoff_ms: 10, max_backoff_ms: 50, multiplier: 2.0 },
            CancellationToken::new(),
            Duration::from_secs(5),
            || OkDecoder,
        )
        .await
        .unwrap();
        let first = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await.unwrap().unwrap();
        assert!(matches!(first, ModelEvent::TextDelta { text } if text == "ok"));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "must reopen once after pre-output decode error");

        // Persistent (max_retries == 0) must never replay on transport error.
        let hits_zero = Arc::new(AtomicUsize::new(0));
        let transport_zero: Arc<dyn HttpTransport> =
            Arc::new(DecodeErrorThenOkTransport { hits: Arc::clone(&hits_zero) });
        let mut stream_zero = open_model_stream(
            transport_zero,
            spec,
            RetryPolicy { max_retries: 0, initial_backoff_ms: 10, max_backoff_ms: 50, multiplier: 2.0 },
            CancellationToken::new(),
            Duration::from_secs(5),
            || OkDecoder,
        )
        .await
        .unwrap();
        let err = std::future::poll_fn(|cx| stream_zero.as_mut().poll_next(cx)).await.unwrap();
        assert!(matches!(err, Err(ProviderError::Transport { retryable: true, .. })));
        assert_eq!(hits_zero.load(Ordering::SeqCst), 1);
    }
}
