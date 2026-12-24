//! What a refusal means: retry, another account, or the end of the turn.

use harness_types::ProviderError;
use serde_json::Value;

use crate::stream::{HttpStatusFailure, HttpTransportError};

/// 解析 Google / AGY-Gateway JSON 错误对象，保留 HTTP 状态码、Google status、details[].reason 与 message。
/// Parse Google / AGY-gateway JSON error envelopes preserving HTTP status, status code, details[].reason, and message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiErrorInfo {
    pub http_status: Option<u16>,
    pub google_code: Option<u16>,
    pub google_status: Option<String>,
    pub reasons: Vec<String>,
    pub domain: Option<String>,
    pub message: String,
}

pub fn extract_gemini_error_info(http_status: Option<u16>, err_obj: &Value) -> GeminiErrorInfo {
    let target = err_obj.get("error").unwrap_or(err_obj);
    let google_code = target.get("code").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok());
    let google_status = target.get("status").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let message = target
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Gemini request failed")
        .to_owned();

    let mut reasons = Vec::new();
    let mut domain = None;
    if let Some(details) = target.get("details").and_then(Value::as_array) {
        for d in details {
            if let Some(r) = d.get("reason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if !reasons.iter().any(|existing| existing == r) {
                    reasons.push(r.to_owned());
                }
            }
            if domain.is_none() {
                domain = d.get("domain").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            }
        }
    }

    GeminiErrorInfo { http_status, google_code, google_status, reasons, domain, message }
}

impl GeminiErrorInfo {
    pub fn format_summary(&self, prefix: &str) -> String {
        let code_part = match (self.http_status, self.google_code) {
            (Some(http), Some(gc)) if http != gc => format!("HTTP {http} (code={gc})"),
            (Some(http), _) => format!("HTTP {http}"),
            (None, Some(gc)) => format!("code {gc}"),
            (None, None) => "error".to_owned(),
        };
        let status_part = self.google_status.as_deref().map(|s| format!(" {s}")).unwrap_or_default();
        let reason_part =
            if self.reasons.is_empty() { String::new() } else { format!(" [{}]", self.reasons.join(",")) };
        format!("{prefix} {code_part}{status_part}{reason_part}: {}", self.message)
    }

    fn has_reason(&self, expected: &str) -> bool {
        self.reasons.iter().any(|r| r == expected)
    }
}

/// 将流开始前的 HTTP 非 2xx 失败分类为 `ProviderError`，完整保留 HTTP 状态与 Google JSON 错误原因。
/// Classify pre-stream HTTP failures while retaining HTTP status and Google `error.details[].reason`.
pub fn classify_gemini_http_failure(failure: HttpStatusFailure) -> (ProviderError, bool, Option<u64>) {
    let inferred_retry_after = failure.retry_after_ms.or_else(|| {
        let now = chrono::Utc::now().timestamp_millis();
        crate::quota_reset::quota_reset_from_message(&failure.body, now)
            .and_then(|at| at.checked_sub(now))
            .filter(|d| *d > 0)
            .map(|d| d as u64)
    });
    if let Ok(parsed) = serde_json::from_str::<Value>(&failure.body) {
        if parsed.get("error").is_some() {
            let info = extract_gemini_error_info(Some(failure.status), &parsed);
            let formatted = info.format_summary("Gemini gateway");
            return classify_parsed_gemini_error(failure.status, &info, formatted, inferred_retry_after);
        }
    }

    let trimmed = failure.body.trim();
    let snippet: String = if trimmed.chars().count() <= 400 {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(400).collect();
        format!("{head}...")
    };
    let msg = format!("Gemini gateway HTTP {}: {snippet}", failure.status);
    match failure.status {
        401 | 403 => (ProviderError::AuthRequired { message: msg }, false, None),
        429 => (
            ProviderError::RateLimited { message: msg, retry_after_ms: inferred_retry_after },
            true,
            inferred_retry_after,
        ),
        s if s >= 500 => (ProviderError::Transport { message: msg, retryable: true }, true, failure.retry_after_ms),
        _ => (ProviderError::Protocol { message: msg }, false, None),
    }
}

pub(super) fn classify_parsed_gemini_error(
    effective_status: u16,
    info: &GeminiErrorInfo,
    formatted: String,
    retry_after_ms: Option<u64>,
) -> (ProviderError, bool, Option<u64>) {
    let gstatus = info.google_status.as_deref().unwrap_or_default();
    if matches!(effective_status, 401 | 403) || matches!(gstatus, "UNAUTHENTICATED" | "PERMISSION_DENIED") {
        return (ProviderError::AuthRequired { message: formatted }, false, None);
    }
    if effective_status == 429 || gstatus == "RESOURCE_EXHAUSTED" || info.has_reason("BUSY") {
        return (ProviderError::RateLimited { message: formatted, retry_after_ms }, true, retry_after_ms);
    }
    if effective_status >= 500
        || matches!(gstatus, "UNAVAILABLE" | "DEADLINE_EXCEEDED" | "INTERNAL")
        || info.has_reason("AGY_NO_REQUEST")
        || info.has_reason("AGY_TIMEOUT")
        || info.has_reason("AGY_SPAWN_FAILED")
        || info.has_reason("UPSTREAM_CONNECTION_ERROR")
        || info.has_reason("UPSTREAM_STREAM_ERROR")
        || info.has_reason("UPSTREAM_EMPTY")
        || info.has_reason("UPSTREAM_REJECTED")
    {
        let retryable = !info.has_reason("AGY_SPAWN_FAILED");
        return (ProviderError::Transport { message: formatted, retryable }, retryable, retry_after_ms);
    }
    (ProviderError::Protocol { message: formatted }, false, None)
}

pub(super) fn classify_gemini_refusal(refusal: HttpTransportError) -> (ProviderError, bool, Option<u64>) {
    match refusal {
        HttpTransportError::Status(failure) => classify_gemini_http_failure(failure),
        HttpTransportError::Transport { message, retryable } => {
            let message = format!("Gemini gateway transport error: {message}");
            (ProviderError::Transport { message, retryable }, retryable, None)
        }
        HttpTransportError::Cancelled => (ProviderError::Cancelled, false, None),
    }
}

/// An account without quota is not asked again, the next one takes over. The gateway being busy says nothing about the
/// account.
pub(super) fn classify_account_refusal(refusal: HttpTransportError) -> (ProviderError, bool, Option<u64>) {
    let (err, retryable, retry_after_ms) = classify_gemini_refusal(refusal);
    let no_quota = matches!(&err, ProviderError::RateLimited { message, .. } if !message.contains("[BUSY]"));
    (err, retryable && !no_quota, retry_after_ms)
}
