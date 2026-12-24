//! Responses wire adapter for the audited direct subscription endpoint.
//! Keep explicit transport injection for offline contracts.
use super::auth::{unix_now, AuthError, AuthManager};
use crate::stream::{
    open_model_stream_with_opener, post_within_budget, RetryBudget, SharedRetryBudget, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
use crate::{
    build_request_key, compute_wire_hash, BoxFuture, CapabilityTable, HttpRequestSpec, HttpSseResponse, HttpTransport,
    ModelStream, RequestBody, RequestProvider, ResponsesConfig, ResponsesProvider, ResponsesStreamDecoder,
};
use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, WireRequest};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
#[derive(Clone, Debug, Default)]
pub struct ChatGptConfig {
    pub enabled: bool,
    pub responses_url: String,
}
pub struct ChatGptProvider {
    config: ChatGptConfig,
    auth: Arc<AuthManager>,
    transport: Arc<dyn HttpTransport>,
    codec: ResponsesProvider,
    responses: ResponsesConfig,
}
impl ChatGptProvider {
    fn responses_config() -> ResponsesConfig {
        ResponsesConfig {
            default_quota_bucket_id: super::native::QUOTA_BUCKET.into(),
            cache_ttl_secs: 3600,
            strip_historical_thinking: false,
            ..ResponsesConfig::default()
        }
    }

    pub(super) fn subscription_capabilities() -> RequestCapabilities {
        let mut c = Self::responses_config().capabilities();
        // Images reuse the A1 Responses resolver; subscription cache-write accounting stays unknown.
        c.supports_vision = true;
        c.reports_cache_write = false;
        c.can_strip_thinking_in_window = false;
        c.rewind_available = false;
        c.thinking_text_available = harness_types::ThinkingTextAvailability::BestEffort;
        c
    }
    pub fn with_image_resolver(mut self, resolver: Arc<dyn crate::ImageResolver>) -> Self {
        self.codec = self.codec.with_image_resolver(resolver);
        self
    }
    pub fn with_transport(
        config: ChatGptConfig,
        auth: Arc<AuthManager>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, AuthError> {
        if config.enabled {
            if !cfg!(feature = "chatgpt-experimental") {
                return Err(AuthError::Disabled);
            }
            let url = reqwest::Url::parse(&config.responses_url).map_err(|_| AuthError::InvalidConfig)?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(AuthError::InvalidConfig);
            }
        }
        let responses = Self::responses_config();
        let codec = ResponsesProvider::with_transport(responses.clone(), Arc::clone(&transport));
        Ok(Self { config, auth, transport, codec, responses })
    }

    /// The request as this endpoint wants it, without a hash: the session still changes the payload.
    pub(super) fn write(
        &self,
        request: &PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        if !self.config.enabled || !cfg!(feature = "chatgpt-experimental") {
            return Err(AuthError::Disabled.into());
        }
        if request.provider_id.0 != "chatgpt"
            || !matches!(request.quota_bucket_id.0.as_str(), "chatgpt:default" | "chatgpt:subscription" | "prefetch")
        {
            return Err(ProviderError::Protocol {
                message: "ChatGPT requires explicit chatgpt identity and subscription quota bucket".into(),
            });
        }
        // Route every request of a session to the same cache shard, as Codex does;
        // without it most requests land on a cold machine and miss the prefix cache.
        let cache_key = crate::cache_cohort(request.session_id.as_str()).to_owned();
        let mut payload = self.codec.payload_with(request, table)?;
        let fields = payload
            .as_object_mut()
            .ok_or_else(|| ProviderError::Protocol { message: "expected Responses object".into() })?;
        for key in ["max_output_tokens", "temperature", "prompt_cache_retention"] {
            fields.remove(key);
        }
        fields.insert("store".into(), serde_json::json!(false));
        fields.entry("instructions").or_insert(serde_json::json!(""));
        fields.insert("parallel_tool_calls".into(), serde_json::json!(true));
        fields.insert("prompt_cache_key".into(), serde_json::json!(cache_key));
        Ok(WireRequest {
            request_key: build_request_key(request),
            provider_id: request.provider_id.clone(),
            model_id: request.model_id.clone(),
            wire_hash: String::new(),
            payload,
        })
    }

    /// Sends a request that is kept, because another account may have to send it again.
    pub(super) fn send(
        &self,
        request: &WireRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        match self.attempts(request) {
            Ok(attempts) => Box::pin(attempts.open(cancel)),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }

    fn attempts(&self, request: &WireRequest) -> Result<Attempts, ProviderError> {
        if !self.config.enabled || !cfg!(feature = "chatgpt-experimental") {
            return Err(AuthError::Disabled.into());
        }
        if request.provider_id.0 != "chatgpt" {
            return Err(AuthError::IdentityMismatch.into());
        }
        let persistent = super::persistent::is_wire(&request.payload);
        if persistent && self.config.responses_url != super::native::RESPONSES_URL {
            return Err(super::persistent::unavailable());
        }
        let text = |field: &str| request.payload[field].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
        Ok(Attempts {
            auth: Arc::clone(&self.auth),
            transport: Arc::clone(&self.transport),
            config: self.responses.clone(),
            url: self.config.responses_url.clone(),
            model_id: request.model_id.clone(),
            persistent,
            cache_key: text("prompt_cache_key"),
            service_tier: text("service_tier"),
            body: RequestBody::new(&request.payload),
        })
    }
}
impl RequestProvider for ChatGptProvider {
    fn capabilities(&self) -> RequestCapabilities {
        Self::subscription_capabilities()
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, CapabilityTable::shared())
    }

    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        let mut wire = self.write(&request, table)?;
        wire.wire_hash = compute_wire_hash(&wire.payload)?;
        Ok(wire)
    }

    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.send(&request, cancel)
    }
}

/// One request, sent until the endpoint answers it.
#[derive(Clone)]
struct Attempts {
    auth: Arc<AuthManager>,
    transport: Arc<dyn HttpTransport>,
    config: ResponsesConfig,
    url: String,
    model_id: String,
    persistent: bool,
    cache_key: Option<String>,
    service_tier: Option<String>,
    body: RequestBody,
}

impl Attempts {
    async fn open(self, cancel: CancellationToken) -> Result<ModelStream, ProviderError> {
        let mut retry_policy = self.config.retry_policy.clone();
        let mut idle_timeout = self.config.http_timeouts.stream_idle_timeout;
        if self.persistent {
            // A failed connection is not proof that a long inference was never admitted.
            retry_policy.max_retries = 0;
            idle_timeout = Duration::from_secs(86_400);
        }
        let budget = RetryBudget::new(retry_policy, MAX_HEADER_TIMEOUT_RETRY_TOTAL);
        let (bucket, service_tier) = (self.config.default_quota_bucket_id.clone(), self.service_tier.clone());
        let opener = Arc::new(
            move |budget: SharedRetryBudget,
                  cancel: CancellationToken|
                  -> BoxFuture<Result<(HttpSseResponse, HttpRequestSpec), ProviderError>> {
                Box::pin(self.clone().post(budget, cancel))
            },
        );
        open_model_stream_with_opener(opener, budget, cancel, idle_timeout, move || {
            let mut decoder = ResponsesStreamDecoder::new(bucket.clone());
            decoder.set_requested_service_tier(service_tier.clone());
            decoder
        })
        .await
    }

    fn spec(&self, token: &str) -> HttpRequestSpec {
        let mut headers = vec![
            ("content-type".into(), "application/json".into()),
            ("accept".into(), "text/event-stream".into()),
            ("chatgpt-account-id".into(), self.auth.account_id().into()),
            ("originator".into(), "harness".into()),
            ("authorization".into(), format!("Bearer {token}")),
        ];
        if self.persistent {
            headers.push((super::persistent::LITE_HEADER.into(), "true".into()));
        }
        // The Codex affinity headers. Without them requests land on random shards and mostly miss the prefix cache
        // (0 to 20 percent hits in live probes); with them about 99 percent from the second step.
        if let Some(key) = &self.cache_key {
            headers.push((super::persistent::SESSION_HEADER.into(), key.clone()));
            headers.push((super::persistent::CONVERSATION_HEADER.into(), key.clone()));
        }
        HttpRequestSpec { url: self.url.clone(), headers, body: self.body.clone() }
    }

    /// Sends the request, and once more with a new token when the endpoint refuses the current one.
    async fn post(
        self,
        budget: SharedRetryBudget,
        cancel: CancellationToken,
    ) -> Result<(HttpSseResponse, HttpRequestSpec), ProviderError> {
        let mut credential = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            credential = self.auth.access_credential(unix_now()) => credential?,
        };
        let mut refreshed = false;
        loop {
            let spec = self.spec(&credential.token);
            let failure = match post_preserving_auth_status(&self.transport, &spec, &budget, &cancel).await {
                Ok(response) => return Ok((response, spec)),
                Err(RequestFailure::Provider(error)) => return Err(error),
                Err(RequestFailure::Status(failure)) => failure,
            };
            let auth_required = |message: String| ProviderError::AuthRequired { message };
            match failure.status {
                // The model is not for this account; its login is fine.
                403 => {
                    let capability = format!("HTTP 403: permission denied for model {}", self.model_id);
                    return Err(ProviderError::CapabilityUnsupported { capability });
                }
                401 if !refreshed => {
                    let renewed = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        renewed = self.auth.refresh_rejected(credential.generation, credential.authorization_epoch, unix_now()) => renewed?,
                    };
                    credential = renewed.ok_or_else(|| {
                        auth_required("HTTP 401 for superseded credentials; current authorization unchanged".into())
                    })?;
                    refreshed = true;
                }
                status => {
                    return Err(auth_required(format!(
                        "HTTP {status}: request credentials rejected after refresh; no account fallback"
                    )));
                }
            }
        }
    }
}

/// 在 W07 的通用错误映射之前保存结构化状态；不解析错误消息文本。
/// Preserve structured status before W07's generic error mapping; never parse message text.
struct StatusTransport {
    inner: Arc<dyn HttpTransport>,
    auth_failure: Arc<Mutex<Option<crate::HttpStatusFailure>>>,
}
impl HttpTransport for StatusTransport {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, crate::HttpTransportError>> {
        let inner = Arc::clone(&self.inner);
        let failure = Arc::clone(&self.auth_failure);
        Box::pin(async move {
            let result = inner.post_sse(req, cancel).await;
            let result = result.map_err(|e| match e {
                crate::HttpTransportError::Status(mut s) => {
                    s.body = redacted_status_body(&s);
                    crate::HttpTransportError::Status(s)
                }
                other => other,
            });
            if let Err(crate::HttpTransportError::Status(status)) = &result {
                if matches!(status.status, 401 | 403) {
                    *failure.lock().expect("status lock poisoned") = Some(status.clone());
                }
            }
            result
        })
    }
}
pub(super) fn redacted_status_body(status: &crate::HttpStatusFailure) -> String {
    const REDACTED: &str = "ChatGPT upstream request rejected (body redacted)";
    if status.status != 429 {
        return REDACTED.into();
    }
    let parsed = serde_json::from_str::<serde_json::Value>(&status.body).unwrap_or_default();
    let err = &parsed["error"];
    if err["type"] == "overloaded_error" || err["code"] == "overloaded_error" {
        return "overloaded_error".into();
    }
    if err["type"] == "insufficient_quota" || err["code"] == "insufficient_quota" {
        return serde_json::json!({"type":"subscription_reset", "quota_exhausted":true, "resets_at":err["resets_at"].as_i64(), "resets_in_seconds":err["resets_in_seconds"].as_i64()}).to_string();
    }
    let exhausted = ["usage_limit_reached", "quota_exceeded", "billing_hard_limit_reached"]
        .iter()
        .any(|kind| err["type"] == *kind || err["code"] == *kind || parsed["type"] == *kind || parsed["code"] == *kind);
    let resets_at = err
        .get("resets_at")
        .or_else(|| parsed.get("resets_at"))
        .filter(|v| v.is_number() || v.as_str().is_some_and(|s| crate::parse_quota_reset_time(s).is_some()));
    let resets_in = err["resets_in_seconds"].as_i64().filter(|n| *n > 0);
    if exhausted || resets_at.is_some() || resets_in.is_some() {
        // Only allow-list timing metadata for actual subscription quota resets; plain transient 429s
        // (even with Retry-After) stay retryable under bounded HTTP retry.
        return serde_json::json!({"type":"subscription_reset", "quota_exhausted":exhausted, "resets_at":resets_at, "resets_in_seconds":resets_in}).to_string();
    }
    REDACTED.into()
}

#[test]
fn subscription_429_preserves_timing_without_exposing_body_or_retrying() {
    let mut failure = crate::HttpStatusFailure {
        status: 429,
        retry_after_ms: None,
        body: r#"{"error":{"type":"usage_limit_reached","resets_at":1900000000,"message":"secret"}}"#.into(),
    };
    failure.body = redacted_status_body(&failure);
    assert!(!failure.body.contains("secret"));
    let (error, retryable, _) = crate::classify_http_failure(failure);
    assert!(!retryable);
    let ProviderError::RateLimited { message, .. } = error else {
        panic!("not a quota error");
    };
    assert_eq!(crate::quota_reset_from_message(&message, 0), Some(1_900_000_000_000));
    let mut overload = crate::HttpStatusFailure {
        status: 429,
        retry_after_ms: Some(1000),
        body: r#"{"error":{"type":"overloaded_error","message":"secret"}}"#.into(),
    };
    overload.body = redacted_status_body(&overload);
    assert!(matches!(crate::classify_http_failure(overload).0, ProviderError::Transport { .. }));
    // Non-exhausted transient 429 with Retry-After must remain retryable (not marked subscription_reset).
    let mut transient = crate::HttpStatusFailure {
        status: 429,
        retry_after_ms: Some(1500),
        body: r#"{"error":{"type":"rate_limit_exceeded","message":"secret burst"}}"#.into(),
    };
    transient.body = redacted_status_body(&transient);
    assert!(!transient.body.contains("secret"));
    let (_, retryable, delay) = crate::classify_http_failure(transient);
    assert!(retryable);
    assert_eq!(delay, Some(1500));
}

enum RequestFailure {
    Status(crate::HttpStatusFailure),
    Provider(ProviderError),
}
async fn post_preserving_auth_status(
    transport: &Arc<dyn HttpTransport>,
    req: &HttpRequestSpec,
    budget: &Mutex<RetryBudget>,
    cancel: &CancellationToken,
) -> Result<HttpSseResponse, RequestFailure> {
    let auth_failure = Arc::new(Mutex::new(None));
    let scoped: Arc<dyn HttpTransport> =
        Arc::new(StatusTransport { inner: Arc::clone(transport), auth_failure: Arc::clone(&auth_failure) });
    let classify = crate::HttpTransportError::into_retry_parts;
    let result = post_within_budget(&scoped, req, budget, cancel, classify).await;
    let failure = auth_failure.lock().expect("status lock poisoned").take();
    match result {
        Ok(response) => Ok(response),
        Err(ProviderError::Cancelled) => Err(RequestFailure::Provider(ProviderError::Cancelled)),
        Err(e) => Err(match failure {
            Some(f) => RequestFailure::Status(f),
            None => RequestFailure::Provider(e),
        }),
    }
}
/// Live probe (12-17): on the ChatGPT subscription route, a system prompt sent as top-level
/// `instructions` gets ~0% prefix cache for gpt-6.3-astra (max/high alike), while the same text
/// as the leading developer message in `input` hits ~99%. Persistent already does this.
pub(super) fn instructions_as_developer(payload: &mut serde_json::Value) {
    let Some(object) = payload.as_object_mut() else { return };
    let text = match object.get("instructions").and_then(serde_json::Value::as_str) {
        Some(t) if !t.is_empty() => t.to_owned(),
        _ => return,
    };
    let Some(input) = object.get_mut("input").and_then(serde_json::Value::as_array_mut) else { return };
    input.insert(
        0,
        serde_json::json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}]}),
    );
    object.insert("instructions".into(), serde_json::json!(""));
}

#[cfg(test)]
mod instructions_tests {
    use serde_json::json;
    #[test]
    fn system_prompt_moves_to_leading_developer_message() {
        let mut p = json!({"instructions":"sys","input":[{"type":"message","role":"user","content":[]}]});
        super::instructions_as_developer(&mut p);
        assert_eq!(p["instructions"], "");
        assert_eq!(p["input"][0]["role"], "developer");
        assert_eq!(p["input"][0]["content"][0]["text"], "sys");
        assert_eq!(p["input"][1]["role"], "user");
        let mut empty = json!({"instructions":"","input":[]});
        super::instructions_as_developer(&mut empty);
        assert_eq!(empty["input"], json!([]));
    }
}
