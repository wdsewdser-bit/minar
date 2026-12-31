//! What a signed-in account serves beside chat: images and web search.
//!
//! These requests are metered separately from chat, so running out here never cools an account down for
//! chat and never moves the active account under a running conversation.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use serde_json::Value;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::accounts::quota_now_ms;
use super::{Account, Accounts, ChatGptSession};
use crate::chatgpt::{adapter, AuthError};
use crate::{HttpRequestSpec, HttpStatusFailure, HttpTransport, HttpTransportError, RequestBody};

/// One kind of request beside chat.
pub(super) struct Side<'a> {
    /// Its name in messages.
    pub what: &'static str,
    /// What an account does with it, after "can".
    pub purpose: &'static str,
    /// How long one request may take, all of its answer included.
    pub timeout: Duration,
    pub max_response_bytes: usize,
    /// Accounts whose quota for this kind is gone, and until when.
    pub cooldowns: &'a Mutex<HashMap<String, i64>>,
}

pub(super) enum Failure {
    /// No image quota on this account until then.
    Quota(i64),
    /// This account cannot serve images (login or plan); another one may.
    Account(String),
    /// The request itself failed; another account would not help.
    Request(ProviderError),
}

impl ChatGptSession {
    /// Runs `serve` on one account after the other until one serves it. Also returns how many were asked.
    pub(super) async fn on_some_account<T, F>(
        &self,
        side: &Side<'_>,
        cancel: &CancellationToken,
        serve: impl Fn(Account) -> F,
    ) -> Result<(T, usize), ProviderError>
    where
        F: Future<Output = Result<T, Failure>>,
    {
        {
            let _op = self.operation.lock().await;
            self.load().await?;
        }
        let mut failed = HashMap::new();
        let mut tried = Vec::new();
        while let Some(account) = self.next_account(side, &tried) {
            let key = account.record.key.clone();
            tried.push(key.clone());
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                result = timeout(side.timeout, serve(account)) => result,
            };
            match result {
                Ok(Ok(served)) => return Ok((served, tried.len())),
                Ok(Err(Failure::Quota(until))) => {
                    side.cooldowns.lock().unwrap().insert(key, until);
                }
                Ok(Err(Failure::Account(reason))) => {
                    failed.insert(key, reason);
                }
                Ok(Err(Failure::Request(error))) => return Err(error),
                Err(_) => {
                    return Err(ProviderError::Transport {
                        message: format!("no {} after {} s", side.what, side.timeout.as_secs()),
                        retryable: true,
                    })
                }
            }
        }
        Err(self.unavailable(side, &failed))
    }

    /// The active account first, then the configured order; accounts without chat quota last.
    fn next_account(&self, side: &Side, tried: &[String]) -> Option<Account> {
        let accounts = self.accounts.lock().unwrap();
        let cooldowns = side.cooldowns.lock().unwrap();
        let now = quota_now_ms();
        let active = accounts.active();
        let others = accounts
            .entries
            .iter()
            .filter(|a| accounts.auto_rotate && active.is_none_or(|active| active.record.key != a.record.key));
        active
            .into_iter()
            .chain(others)
            .filter(|a| !tried.contains(&a.record.key) && !a.needs_login.load(Ordering::Acquire))
            .filter(|a| {
                cooldowns.get(&a.record.key).is_none_or(|until| *until <= now) && !spends_credits(&accounts, a, now)
            })
            .min_by_key(|a| !a.eligible(now))
            .cloned()
    }

    fn unavailable(&self, side: &Side, failed: &HashMap<String, String>) -> ProviderError {
        let accounts = self.accounts.lock().unwrap();
        if accounts.entries.is_empty() {
            return AuthError::LoginRequired.into();
        }
        let cooldowns = side.cooldowns.lock().unwrap();
        let now = quota_now_ms();
        let mut earliest = None;
        // Accounts are numbered as in settings; never name them, this text reaches the model.
        let states: Vec<String> = accounts
            .entries
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let key = &a.record.key;
                let state = if let Some(until) = cooldowns.get(key).filter(|until| **until > now) {
                    earliest = Some(earliest.map_or(*until, |at: i64| at.min(*until)));
                    let at = chrono::DateTime::from_timestamp_millis(*until)
                        .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string());
                    format!("no {} quota until {}", side.what, at.unwrap_or_else(|| "unknown".into()))
                } else if let Some(reason) = failed.get(key) {
                    reason.clone()
                } else if a.needs_login.load(Ordering::Acquire) {
                    "needs to sign in again".into()
                } else if spends_credits(&accounts, a, now) {
                    "only paid credits left, and spending credits is off".into()
                } else {
                    "not used, automatic account switching is off".into()
                };
                format!("account {}: {state}", i + 1)
            })
            .collect();
        let message = format!("no ChatGPT account can {} now ({})", side.purpose, states.join("; "));
        match earliest {
            Some(until) => ProviderError::RateLimited { message, retry_after_ms: u64::try_from(until - now).ok() },
            None => ProviderError::AuthRequired { message },
        }
    }

    /// Posts to the backend as `account` and returns its JSON answer.
    pub(super) async fn post_beside_chat(
        &self,
        side: &Side<'_>,
        account: &Account,
        url: &str,
        body: &RequestBody,
        cancel: &CancellationToken,
    ) -> Result<Value, Failure> {
        let auth = &account.auth;
        let login = |e: AuthError| Failure::Account(e.to_string());
        let transport = self.side_transport(side).map_err(login)?;
        let send = |token: String| {
            let headers = vec![
                ("content-type".into(), "application/json".into()),
                ("accept".into(), "application/json".into()),
                ("chatgpt-account-id".into(), auth.account_id().into()),
                ("originator".into(), "harness".into()),
                ("authorization".into(), format!("Bearer {token}")),
            ];
            transport.post_sse(HttpRequestSpec { url: url.into(), headers, body: body.clone() }, cancel.clone())
        };
        let refused = |answer: &Result<_, HttpTransportError>| matches!(answer, Err(HttpTransportError::Status(failure)) if failure.status == 401);
        let answer = auth.with_token(send, refused).await.map_err(login)?;
        let response = answer.map_err(|error| match error {
            HttpTransportError::Status(failure) => status_failure(side, failure, quota_now_ms()),
            HttpTransportError::Transport { message, retryable } => {
                Failure::Request(ProviderError::Transport { message, retryable })
            }
            HttpTransportError::Cancelled => Failure::Request(ProviderError::Cancelled),
        })?;
        let mut stream = response.stream;
        let mut raw = Vec::new();
        while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            let chunk = chunk.map_err(Failure::Request)?;
            if raw.len() + chunk.len() > side.max_response_bytes {
                return Err(malformed(side, "is too large"));
            }
            raw.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&raw).map_err(|_| malformed(side, "is not JSON"))
    }

    // No header observer: these responses may describe a limit of their own, which must not be recorded as chat quota.
    fn side_transport(&self, side: &Side) -> Result<Arc<dyn HttpTransport>, AuthError> {
        #[cfg(test)]
        if let Some(transport) = &self.transport {
            return Ok(transport.clone());
        }
        Ok(Arc::new(
            crate::ReqwestTransport::with_client(self.stream_client()?.clone())
                .with_response_timeouts(side.timeout, Duration::from_secs(30)),
        ))
    }
}

/// Chat quota is gone and the switch for paid credits is off: the request could be billed to them.
fn spends_credits(accounts: &Accounts, account: &Account, now: i64) -> bool {
    !accounts.credits_fallback && !account.eligible(now) && account.credits_ok(now)
}

fn status_failure(side: &Side, mut failure: HttpStatusFailure, now: i64) -> Failure {
    let status = failure.status;
    match status {
        401..=403 => Failure::Account(format!("HTTP {status}, no {} for it", side.what)),
        429 => {
            let wait = failure.retry_after_ms.and_then(|ms| i64::try_from(ms).ok());
            failure.body = adapter::redacted_status_body(&failure);
            let message = match crate::classify_http_failure(failure).0 {
                ProviderError::RateLimited { message, .. } => message,
                overloaded => return Failure::Request(overloaded),
            };
            let backoff =
                if message.contains(r#""quota_exhausted":true"#) { crate::quota_backoff_ms(1) } else { 30_000 };
            Failure::Quota(
                crate::quota_reset_from_message(&message, now).unwrap_or(now.saturating_add(wait.unwrap_or(backoff))),
            )
        }
        _ => {
            // Only the machine code leaves here; the rest of the body stays private like on the chat route.
            let body: Value = serde_json::from_str(&failure.body).unwrap_or_default();
            let code = body["error"]["code"]
                .as_str()
                .or_else(|| body["error"]["type"].as_str())
                .filter(|code| code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
            let message = format!(
                "HTTP {status}: {} request rejected{}",
                side.what,
                code.map(|code| format!(" ({code})")).unwrap_or_default()
            );
            Failure::Request(if status >= 500 {
                ProviderError::Transport { message, retryable: true }
            } else {
                ProviderError::Protocol { message }
            })
        }
    }
}

pub(super) fn malformed(side: &Side, problem: &str) -> Failure {
    Failure::Request(ProviderError::Protocol { message: format!("{} response {problem}", side.what) })
}
