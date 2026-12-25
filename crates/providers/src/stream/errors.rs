//! What a refusal or an error inside an answer means, and whether another attempt can help.

use harness_types::text::clip_chars;
use harness_types::ProviderError;
use serde_json::Value;

use super::transport::HttpStatusFailure;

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
        message: format!("The conversation is longer than the context window of the model. Open a new window or a new session and try again. The provider said: {upstream}"),
    }
}

/// Whether a 4xx body complains that the requested max_tokens is too large.
fn is_max_tokens_rejection(body: &str) -> bool {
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

/// What an HTTP status other than 2xx means: (error, retryable, retry_after_ms).
pub fn classify_http_failure(failure: HttpStatusFailure) -> (ProviderError, bool, Option<u64>) {
    let summary = clip_chars(failure.body.trim(), 400, "...");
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
                    "The provider refused the output limit of the request (max_tokens too large, HTTP {}). Set a smaller output limit for this model under Settings > Available models, or lower the general one. The provider said: {summary}",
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
