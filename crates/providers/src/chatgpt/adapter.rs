//! 复用 W07 Responses 编解码；传输入口显式配置，不猜测订阅端点。
//! Reuse W07 Responses codecs; require explicit transport endpoints, never guess subscription endpoints.
use super::auth::{unix_now, AuthError, AuthManager};
use crate::{
    post_sse_with_retry, sse_bytes_to_model_stream_with_idle_timeout, BoxFuture, HttpRequestSpec,
    HttpTransport, ModelStream, RequestProvider, ResponsesConfig, ResponsesProvider,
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
    pub fn with_transport(
        config: ChatGptConfig,
        auth: Arc<AuthManager>,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Self, AuthError> {
        if config.enabled {
            if !cfg!(feature = "chatgpt-experimental") {
                return Err(AuthError::Disabled);
            }
            let url =
                reqwest::Url::parse(&config.responses_url).map_err(|_| AuthError::InvalidConfig)?;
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
        let responses = ResponsesConfig {
            default_quota_bucket_id: "chatgpt:experimental".into(),
            cache_ttl_secs: 0,
            strip_historical_thinking: false,
            ..ResponsesConfig::default()
        };
        let codec = ResponsesProvider::with_transport(responses.clone(), Arc::clone(&transport));
        Ok(Self {
            config,
            auth,
            transport,
            codec,
            responses,
        })
    }
}
impl RequestProvider for ChatGptProvider {
    fn capabilities(&self) -> RequestCapabilities {
        let mut c = self.codec.capabilities();
        // 订阅能力尚未实测，禁止宣称图像与缓存报告支持。
        // Subscription capabilities are unverified: do not claim vision or cache reporting.
        c.supports_vision = false;
        c.reports_cache_write = false;
        c.can_strip_thinking_in_window = false;
        c.rewind_available = false;
        c.thinking_text_available = harness_types::ThinkingTextAvailability::BestEffort;
        c
    }
    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        if !self.config.enabled || !cfg!(feature = "chatgpt-experimental") {
            return Err(provider_auth(AuthError::Disabled));
        }
        if request.provider_id.0 != "chatgpt" || request.quota_bucket_id.0 != "chatgpt:experimental"
        {
            return Err(ProviderError::Protocol {
                message: "ChatGPT requires explicit chatgpt identity and subscription quota bucket"
                    .into(),
            });
        }
        if request
            .messages
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|b| matches!(b, harness_types::Block::Image { .. }))
        {
            return Err(ProviderError::CapabilityUnsupported {
                capability: "experimental ChatGPT vision is unverified".into(),
            });
        }
        self.codec.prepare(request)
    }
    fn start(
        &self,
        request: WireRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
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
            let mut credential = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                result = auth.access_credential(unix_now()) => result.map_err(provider_auth)?,
            };
            let mut refreshed = false;
            let response = loop {
                let spec = HttpRequestSpec {
                    url: url.clone(),
                    headers: vec![
                        ("content-type".into(), "application/json".into()),
                        (
                            "authorization".into(),
                            format!("Bearer {}", credential.token),
                        ),
                    ],
                    body: request.payload.clone(),
                };
                match post_preserving_auth_status(&transport, spec, &config.retry_policy, cancel.clone()).await {
                    Ok(r) => break r,
                    Err(RequestFailure::Status(failure)) if failure.status == 403 => {
                        // 模型权限不足只拒绝本次请求，不使账号凭据失效。
                        // Model permission denial rejects only this request, never the account credentials.
                        return Err(ProviderError::CapabilityUnsupported { capability: format!("HTTP 403: permission denied for model {}", request.model_id) });
                    }
                    Err(RequestFailure::Status(failure)) if failure.status == 401 && !refreshed => {
                        let result = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                            result = auth.refresh_rejected(credential.generation, credential.authorization_epoch, unix_now()) => result.map_err(provider_auth)?,
                        };
                        match result {
                            Some(next) => { credential = next; refreshed = true; }
                            None => return Err(ProviderError::AuthRequired { message: "HTTP 401 for superseded credentials; current authorization unchanged".into() }),
                        }
                    }
                    Err(RequestFailure::Status(failure)) => return Err(ProviderError::AuthRequired {
                        message: format!("HTTP {}: request credentials rejected after refresh; no account fallback", failure.status),
                    }),
                    Err(RequestFailure::Provider(e)) => return Err(e),
                }
            };
            Ok(sse_bytes_to_model_stream_with_idle_timeout(
                response.stream,
                ResponsesStreamDecoder::new(config.default_quota_bucket_id),
                cancel,
                config.http_timeouts.stream_idle_timeout,
            ))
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
            if let Err(crate::HttpTransportError::Status(status)) = &result {
                if matches!(status.status, 401 | 403) {
                    *failure.lock().expect("status lock poisoned") = Some(status.clone());
                }
            }
            result
        })
    }
}
enum RequestFailure {
    Status(crate::HttpStatusFailure),
    Provider(ProviderError),
}
async fn post_preserving_auth_status(
    transport: &Arc<dyn HttpTransport>,
    req: HttpRequestSpec,
    policy: &crate::RetryPolicy,
    cancel: CancellationToken,
) -> Result<crate::HttpSseResponse, RequestFailure> {
    let auth_failure = Arc::new(Mutex::new(None));
    let scoped: Arc<dyn HttpTransport> = Arc::new(StatusTransport {
        inner: Arc::clone(transport),
        auth_failure: Arc::clone(&auth_failure),
    });
    let result = post_sse_with_retry(&scoped, req, policy, cancel).await;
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
        ProviderError::Transport {
            message: e.to_string(),
            retryable: true,
        }
    } else {
        ProviderError::AuthRequired {
            message: e.to_string(),
        }
    }
}
