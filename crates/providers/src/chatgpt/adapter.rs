//! Responses wire adapter for the audited direct subscription endpoint.
//! Keep explicit transport injection for offline contracts.
use super::auth::{unix_now, AuthError, AuthManager};
use crate::stream::{
    open_model_stream_with_opener, post_within_budget, RetryBudget, SharedRetryBudget, MAX_HEADER_TIMEOUT_RETRY_TOTAL,
};
use crate::{
    BoxFuture, HttpRequestSpec, HttpTransport, ModelStream, RequestProvider, ResponsesConfig, ResponsesProvider,
    ResponsesStreamDecoder,
};
use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, WireRequest};
use std::sync::{Arc, Mutex};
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
}
impl RequestProvider for ChatGptProvider {
    fn capabilities(&self) -> RequestCapabilities {
        Self::subscription_capabilities()
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, &crate::CapabilityTable::default())
    }

    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        table: &crate::CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        if !self.config.enabled || !cfg!(feature = "chatgpt-experimental") {
            return Err(provider_auth(AuthError::Disabled));
        }
        if request.provider_id.0 != "chatgpt"
            || !matches!(
                request.quota_bucket_id.0.as_str(),
                "chatgpt:experimental" | "chatgpt:default" | "chatgpt:subscription" | "prefetch"
            )
        {
            return Err(ProviderError::Protocol {
                message: "ChatGPT requires explicit chatgpt identity and subscription quota bucket".into(),
            });
        }
        // Route every request of a session to the same cache shard, as Codex does;
        // without it most requests land on a cold machine and miss the prefix cache.
        let cache_key = crate::cache_cohort(request.session_id.as_str()).to_owned();
        let mut wire = self.codec.prepare_with_capability_table(request, table)?;
        let payload = wire
            .payload
            .as_object_mut()
            .ok_or_else(|| ProviderError::Protocol { message: "expected Responses object".into() })?;
        for key in ["max_output_tokens", "temperature", "prompt_cache_retention"] {
            payload.remove(key);
        }
        payload.insert("store".into(), serde_json::json!(false));
        payload.entry("instructions").or_insert(serde_json::json!(""));
        payload.insert("parallel_tool_calls".into(), serde_json::json!(true));
        payload.insert("prompt_cache_key".into(), serde_json::json!(cache_key));
        wire.wire_hash = crate::compute_wire_hash(&wire.payload)?;
        Ok(wire)
    }
    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let enabled = self.config.enabled && cfg!(feature = "chatgpt-experimental");
        let auth = Arc::clone(&self.auth);
        let transport = Arc::clone(&self.transport);
        let url = self.config.responses_url.clone();
        let config = self.responses.clone();
        Box::pin(async move {
            if !enabled {
                return Err(provider_auth(AuthError::Disabled));
            }
            if request.provider_id.0 != "chatgpt" {
                return Err(provider_auth(AuthError::IdentityMismatch));
            }
            let persistent = super::persistent::is_wire(&request.payload);
            if persistent && url != super::native::RESPONSES_URL {
                return Err(super::persistent::unavailable());
            }
            let mut retry_policy = config.retry_policy.clone();
            if persistent {
                // A failed connection is not proof that a long inference was never admitted.
                retry_policy.max_retries = 0;
            }
            let idle_timeout = if persistent {
                std::time::Duration::from_secs(86_400)
            } else {
                config.http_timeouts.stream_idle_timeout
            };
            let requested = request.payload["service_tier"].as_str().map(str::to_owned);
            let bucket = config.default_quota_bucket_id;
            let model_id = request.model_id.clone();
            let payload = request.payload.clone();
            let opener = Arc::new(
                move |budget: SharedRetryBudget,
                      cancel: CancellationToken|
                      -> BoxFuture<Result<(crate::HttpSseResponse, HttpRequestSpec), ProviderError>> {
                    let auth = Arc::clone(&auth);
                    let transport = Arc::clone(&transport);
                    let url = url.clone();
                    let payload = payload.clone();
                    let model_id = model_id.clone();
                    Box::pin(async move {
                        let mut credential = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                            result = auth.access_credential(unix_now()) => result.map_err(provider_auth)?,
                        };
                        let mut refreshed = false;
                        loop {
                            let mut spec = HttpRequestSpec {
                                url: url.clone(),
                                headers: vec![
                                    ("content-type".into(), "application/json".into()),
                                    ("accept".into(), "text/event-stream".into()),
                                    ("chatgpt-account-id".into(), auth.account_id().into()),
                                    ("originator".into(), "harness".into()),
                                    ("authorization".into(), format!("Bearer {}", credential.token)),
                                ],
                                body: payload.clone(),
                            };
                            if persistent {
                                spec.headers.push((super::persistent::LITE_HEADER.into(), "true".into()));
                            }
                            // Live probes (12-16 Persistent, 12-17 max): without the Codex affinity headers
                            // carrying the cache key, requests land on random shards and mostly miss the
                            // prefix cache (0% in probes, ~20% live); with them ~99% from the second step.
                            if let Some(key) = payload["prompt_cache_key"].as_str().filter(|k| !k.is_empty()) {
                                spec.headers.push((super::persistent::SESSION_HEADER.into(), key.into()));
                                spec.headers.push((super::persistent::CONVERSATION_HEADER.into(), key.into()));
                            }
                            match post_preserving_auth_status(&transport, &spec, &budget, &cancel).await {
                                Ok(r) => return Ok((r, spec)),
                                Err(RequestFailure::Status(failure)) if failure.status == 403 => {
                                    // 模型权限不足只拒绝本次请求，不使账号凭据失效。
                                    // Model permission denial rejects only this request, never the account credentials.
                                    return Err(ProviderError::CapabilityUnsupported {
                                        capability: format!("HTTP 403: permission denied for model {model_id}"),
                                    });
                                }
                                Err(RequestFailure::Status(failure)) if failure.status == 401 && !refreshed => {
                                    let result = tokio::select! {
                                        biased;
                                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                                        result = auth.refresh_rejected(credential.generation, credential.authorization_epoch, unix_now()) => result.map_err(provider_auth)?,
                                    };
                                    match result {
                                        Some(next) => {
                                            credential = next;
                                            refreshed = true;
                                        }
                                        None => return Err(ProviderError::AuthRequired {
                                            message:
                                                "HTTP 401 for superseded credentials; current authorization unchanged"
                                                    .into(),
                                        }),
                                    }
                                }
                                Err(RequestFailure::Status(failure)) => {
                                    return Err(ProviderError::AuthRequired {
                                        message: format!(
                                            "HTTP {}: request credentials rejected after refresh; no account fallback",
                                            failure.status
                                        ),
                                    })
                                }
                                Err(RequestFailure::Provider(e)) => return Err(e),
                            }
                        }
                    })
                },
            );
            let budget = RetryBudget::new(retry_policy, MAX_HEADER_TIMEOUT_RETRY_TOTAL);
            open_model_stream_with_opener(opener, budget, cancel, idle_timeout, move || {
                let mut decoder = ResponsesStreamDecoder::new(bucket.clone());
                decoder.set_requested_service_tier(requested.clone());
                decoder
            })
            .await
        })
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
    ) -> BoxFuture<Result<crate::HttpSseResponse, crate::HttpTransportError>> {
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
) -> Result<crate::HttpSseResponse, RequestFailure> {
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
fn provider_auth(e: AuthError) -> ProviderError {
    if e == AuthError::Temporary {
        ProviderError::Transport { message: e.to_string(), retryable: true }
    } else {
        ProviderError::AuthRequired { message: e.to_string() }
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
