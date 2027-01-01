//! How often a refused request is sent again, how long to wait before that, and who is told.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::transport::{
    HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError, DEFAULT_RESPONSE_HEADER_TIMEOUT,
};

/// Exponential backoff retry policy for 429 / 529 / 5xx.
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

/// Total time budget for retrying response-header timeouts.
pub const MAX_HEADER_TIMEOUT_RETRY_TOTAL: Duration = DEFAULT_RESPONSE_HEADER_TIMEOUT;

/// An accepted Responses stream closed while it had supplied only empty lifecycle frames.
/// This is an opening failure, not a terminal provider rejection. Limit it to one retry.
pub(crate) const RESPONSES_EARLY_EOF: &str =
    "OpenAI Responses connection ended before model output or response.completed";

/// Notification emitted before sleeping for a provider retry attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryNotice {
    /// Number of this retry, starting at 1.
    pub attempt: u32,
    /// Maximum configured retry count.
    pub max_retries: u32,
    /// Backoff delay in milliseconds before the retry fires.
    pub delay_ms: u64,
    /// Compact human-readable reason for the retry.
    pub reason: String,
}

pub type RetryObserver = Arc<dyn Fn(RetryNotice) + Send + Sync>;

tokio::task_local! {
    static RETRY_OBSERVER: RetryObserver;
}

/// Scope a retry observer for provider calls in this task.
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
        let limit = if matches!(&err, ProviderError::Transport { message, .. } if message == RESPONSES_EARLY_EOF) {
            self.policy.max_retries.min(1)
        } else {
            self.policy.max_retries
        };
        if self.attempt >= limit {
            return Err(self.used_up(err));
        }
        let delay = self.policy.delay_for_attempt(self.attempt, retry_after_ms);
        self.attempt += 1;
        let notice = RetryNotice {
            attempt: self.attempt,
            max_retries: limit,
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
pub(super) fn is_header_timeout(err: &ProviderError) -> bool {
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
pub(super) fn retry_reason(err: &ProviderError) -> String {
    let message = match err {
        ProviderError::RateLimited { message, .. } if message.contains("[BUSY]") => {
            return "The local gateway is busy".to_owned()
        }
        ProviderError::RateLimited { .. } => return "Rate limited (429)".to_owned(),
        ProviderError::Transport { message, .. } => message,
        ProviderError::Protocol { .. } => return "The provider sent an unexpected answer".to_owned(),
        _ => return "The provider failed for a moment".to_owned(),
    };
    let lower = message.to_ascii_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if is_header_timeout(err) || says(&["timed out", "timeout"]) {
        return "The provider did not answer in time".to_owned();
    }
    // Only the status itself counts: a request id or a port can contain the same digits.
    match reported_http_status(message) {
        Some(529) => "The provider is overloaded (529)".to_owned(),
        Some(502) => "The gateway of the provider failed (502)".to_owned(),
        Some(503) => "The provider is not available now (503)".to_owned(),
        Some(504) => "The gateway of the provider timed out (504)".to_owned(),
        Some(500) => "The provider has an internal error (500)".to_owned(),
        Some(status) => format!("The provider has an error ({status})"),
        None if says(&["overloaded"]) => "The provider is overloaded".to_owned(),
        None if says(&["unavailable"]) => "The provider is not available now".to_owned(),
        None if says(&["deadline_exceeded"]) => "The gateway of the provider timed out".to_owned(),
        None if says(&["internal"]) => "The provider has an internal error".to_owned(),
        None => "The connection to the provider was cut".to_owned(),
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
