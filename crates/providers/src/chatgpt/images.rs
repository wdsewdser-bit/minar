//! Image generation on the ChatGPT subscription, used by h.image_gen.
//!
//! Images are metered separately from chat, so running out here never cools an account down for
//! chat and never moves the active account under a running conversation.
use super::*;
use crate::{HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError, RequestBody};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::HashMap;

const MODEL: &str = "gpt-image-2";
/// One image takes about a minute, and nothing arrives before it is finished.
const TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RESPONSE_BYTES: usize = 96 * 1024 * 1024;
/// Same cap as the Codex client.
pub const MAX_REFERENCES: usize = 5;

#[derive(Clone, Debug)]
pub struct ImageRequest {
    pub prompt: String,
    /// data: URLs of the images to edit; empty generates from the prompt alone.
    pub references: Vec<String>,
}

#[derive(Debug)]
pub struct GeneratedImage {
    /// A PNG.
    pub bytes: Vec<u8>,
    pub size: Option<String>,
    /// 1 means the first account served it; more means exhausted accounts were skipped.
    pub accounts_tried: usize,
}

impl ImageRequest {
    fn body(&self) -> Value {
        // Same as the Codex client. Live probe (12-23): this route ignores size, output_format and
        // output_compression and always returns a PNG; the prompt decides the shape.
        let mut body =
            json!({"model": MODEL, "prompt": self.prompt, "background": "opaque", "quality": "auto", "size": "auto"});
        if !self.references.is_empty() {
            body["images"] = self.references.iter().map(|url| json!({"image_url": url})).collect();
        }
        body
    }
}

enum Failure {
    /// No image quota on this account until then.
    Quota(i64),
    /// This account cannot serve images (login or plan); another one may.
    Account(String),
    /// The request itself failed; another account would not help.
    Request(ProviderError),
}

impl ChatGptSession {
    /// Generate one image, moving on to the next configured account when one has no image quota.
    pub async fn generate_image(
        &self,
        request: &ImageRequest,
        cancel: &CancellationToken,
    ) -> Result<GeneratedImage, ProviderError> {
        {
            let _op = self.operation.lock().await;
            self.load().await?;
        }
        let url =
            format!("{}/{}", native::IMAGES_URL, if request.references.is_empty() { "generations" } else { "edits" });
        let body = RequestBody::new(&request.body());
        let mut failed = HashMap::new();
        let mut tried = Vec::new();
        while let Some(account) = self.next_image_account(&tried) {
            let key = account.record.key.clone();
            tried.push(key.clone());
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                result = timeout(TIMEOUT, self.request_image(&account, &url, &body, cancel)) => result,
            };
            match result {
                Ok(Ok((bytes, size))) => return Ok(GeneratedImage { bytes, size, accounts_tried: tried.len() }),
                Ok(Err(Failure::Quota(until))) => {
                    self.image_cooldowns.lock().unwrap().insert(key, until);
                }
                Ok(Err(Failure::Account(reason))) => {
                    failed.insert(key, reason);
                }
                Ok(Err(Failure::Request(error))) => return Err(error),
                Err(_) => {
                    return Err(ProviderError::Transport {
                        message: format!("no image after {} s", TIMEOUT.as_secs()),
                        retryable: true,
                    })
                }
            }
        }
        Err(self.images_unavailable(&failed))
    }

    /// The active account first, then the configured order; accounts without chat quota last.
    fn next_image_account(&self, tried: &[String]) -> Option<Account> {
        let accounts = self.accounts.lock().unwrap();
        let cooldowns = self.image_cooldowns.lock().unwrap();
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

    fn images_unavailable(&self, failed: &HashMap<String, String>) -> ProviderError {
        let accounts = self.accounts.lock().unwrap();
        if accounts.entries.is_empty() {
            return AuthError::LoginRequired.into();
        }
        let cooldowns = self.image_cooldowns.lock().unwrap();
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
                    format!("no image quota until {}", at.unwrap_or_else(|| "unknown".into()))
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
        let message = format!("no ChatGPT account can generate an image now ({})", states.join("; "));
        match earliest {
            Some(until) => ProviderError::RateLimited { message, retry_after_ms: u64::try_from(until - now).ok() },
            None => ProviderError::AuthRequired { message },
        }
    }

    async fn request_image(
        &self,
        account: &Account,
        url: &str,
        body: &RequestBody,
        cancel: &CancellationToken,
    ) -> Result<(Vec<u8>, Option<String>), Failure> {
        let auth = &account.auth;
        let login = |e: AuthError| Failure::Account(e.to_string());
        let transport = self.image_transport().map_err(login)?;
        let mut credential = auth.access_credential(auth::unix_now()).await.map_err(login)?;
        let mut refreshed = false;
        let response = loop {
            let spec = HttpRequestSpec {
                url: url.into(),
                headers: vec![
                    ("content-type".into(), "application/json".into()),
                    ("accept".into(), "application/json".into()),
                    ("chatgpt-account-id".into(), auth.account_id().into()),
                    ("originator".into(), "harness".into()),
                    ("authorization".into(), format!("Bearer {}", credential.token)),
                ],
                body: body.clone(),
            };
            match transport.post_sse(spec, cancel.clone()).await {
                Ok(response) => break response,
                Err(HttpTransportError::Status(failure)) if failure.status == 401 && !refreshed => {
                    refreshed = true;
                    credential = auth
                        .refresh_rejected(credential.generation, credential.authorization_epoch, auth::unix_now())
                        .await
                        .map_err(login)?
                        .ok_or_else(|| login(AuthError::LoginRequired))?;
                }
                Err(HttpTransportError::Status(failure)) => return Err(status_failure(failure, quota_now_ms())),
                Err(HttpTransportError::Transport { message, retryable }) => {
                    return Err(Failure::Request(ProviderError::Transport { message, retryable }))
                }
                Err(HttpTransportError::Cancelled) => return Err(Failure::Request(ProviderError::Cancelled)),
            }
        };
        read_image(response).await.map_err(Failure::Request)
    }

    // No header observer: these responses may describe the image limit, which must not be recorded as chat quota.
    fn image_transport(&self) -> Result<Arc<dyn HttpTransport>, AuthError> {
        #[cfg(test)]
        if let Some(transport) = &self.transport {
            return Ok(transport.clone());
        }
        Ok(Arc::new(
            crate::ReqwestTransport::with_client(self.stream_client()?.clone())
                .with_response_timeouts(TIMEOUT, Duration::from_secs(30)),
        ))
    }
}

/// Chat quota is gone and the switch for paid credits is off: an image could be billed to them.
fn spends_credits(accounts: &Accounts, account: &Account, now: i64) -> bool {
    !accounts.credits_fallback && !account.eligible(now) && account.credits_ok(now)
}

fn status_failure(mut failure: crate::HttpStatusFailure, now: i64) -> Failure {
    let status = failure.status;
    match status {
        401..=403 => Failure::Account(format!("HTTP {status}, images are not available to it")),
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
                "HTTP {status}: image request rejected{}",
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

async fn read_image(response: HttpSseResponse) -> Result<(Vec<u8>, Option<String>), ProviderError> {
    let mut stream = response.stream;
    let mut raw = Vec::new();
    while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        let chunk = chunk?;
        if raw.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(malformed("image response is too large"));
        }
        raw.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&raw).map_err(|_| malformed("image response is not JSON"))?;
    let bytes = value["data"][0]["b64_json"]
        .as_str()
        .and_then(|data| STANDARD.decode(data).ok())
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| malformed("image response has no image"))?;
    Ok((bytes, value["size"].as_str().map(str::to_owned)))
}

fn malformed(message: &str) -> ProviderError {
    ProviderError::Protocol { message: message.into() }
}
