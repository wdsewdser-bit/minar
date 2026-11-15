//! 复用 W07 Responses 编解码；传输入口显式配置，不猜测订阅端点。
//! Reuse W07 Responses codecs; require explicit transport endpoints, never guess subscription endpoints.
use super::auth::{unix_now, AuthError, AuthManager};
use crate::{
    post_sse_with_retry, sse_bytes_to_model_stream_with_idle_timeout, BoxFuture, HttpRequestSpec,
    HttpTransport, ModelStream, RequestProvider, ResponsesConfig, ResponsesProvider,
    ResponsesStreamDecoder,
};
use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, WireRequest};
use std::sync::Arc;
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
            let token = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                result = auth.access_token(unix_now()) => result.map_err(provider_auth)?,
            };
            let spec = HttpRequestSpec {
                url,
                headers: vec![
                    ("content-type".into(), "application/json".into()),
                    ("authorization".into(), format!("Bearer {token}")),
                ],
                body: request.payload,
            };
            let response =
                match post_sse_with_retry(&transport, spec, &config.retry_policy, cancel.clone())
                    .await
                {
                    Ok(r) => r,
                    Err(ProviderError::AuthRequired { .. }) => {
                        auth.reject_credentials().await;
                        return Err(provider_auth(AuthError::Permanent));
                    }
                    Err(e) => return Err(e),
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
