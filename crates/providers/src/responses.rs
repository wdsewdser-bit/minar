//! The Responses API of OpenAI and of endpoints that speak it.

mod decoder;
pub(crate) mod freeform;
mod input;
mod payload;

use std::fmt;
use std::future::ready;

use harness_types::{PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities, WireRequest};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::capabilities::{CapabilityTable, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::endpoint::is_openai_api;
use crate::keeper_http::NativeDecoderSpec;
use crate::native::{bearer_headers, required_key, NativeProtocol, NativeProvider, NativeRequest, PayloadContext};
use crate::optional_part::OptionalPart;
use crate::stream::{ClientOptions, HttpRequestSpec, HttpTimeoutConfig, RetryPolicy};
use crate::{resolve_v1_endpoint, BoxFuture, ImageResolver};
use input::{refuses_reasoning, remove_reasoning};
use payload::build_responses_payload_inner;

pub use decoder::ResponsesStreamDecoder;

/// Configuration of the adapter. `Debug` hides `api_key`.
#[derive(Clone)]
pub struct ResponsesConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub cache_ttl_secs: u64,
    pub stable_developer_prefix: bool,
    pub strip_historical_thinking: bool,
    pub reasoning_summary: Option<String>,
    pub default_quota_bucket_id: QuotaBucketId,
    pub retry_policy: RetryPolicy,
    pub http_timeouts: HttpTimeoutConfig,
    /// Custom request JSON (channel + per-model), merged last.
    pub extra_body: crate::extra_body::ExtraBody,
}

impl fmt::Debug for ResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self.api_key.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ResponsesConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_key)
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .field("stable_developer_prefix", &self.stable_developer_prefix)
            .field("strip_historical_thinking", &self.strip_historical_thinking)
            .field("reasoning_summary", &self.reasoning_summary)
            .field("default_quota_bucket_id", &self.default_quota_bucket_id)
            .field("retry_policy", &self.retry_policy)
            .field("http_timeouts", &self.http_timeouts)
            .finish()
    }
}

impl Default for ResponsesConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com".to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            stable_developer_prefix: false,
            strip_historical_thinking: true,
            reasoning_summary: Some("auto".to_owned()),
            default_quota_bucket_id: QuotaBucketId::new("openai:api"),
            retry_policy: RetryPolicy::default(),
            http_timeouts: HttpTimeoutConfig::default(),
            extra_body: Default::default(),
        }
    }
}

impl ResponsesConfig {
    pub(crate) fn capabilities(&self) -> RequestCapabilities {
        let mut caps = RequestCapabilities::native_api(self.cache_ttl_secs);
        caps.can_strip_thinking_in_window = self.strip_historical_thinking;
        // The encrypted reasoning of the running turn is what lets the model go on after a tool call.
        caps.can_strip_thinking_mid_tool_loop = false;
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
        caps.lossless_thinking_switch = false;
        caps
    }

    fn stable_prefix_enabled(&self) -> bool {
        self.stable_developer_prefix && is_openai_api(&self.base_url)
    }

    /// An opted-in first-party payload must not leave this endpoint via a redirect.
    fn follow_redirects(&self) -> bool {
        !self.stable_prefix_enabled()
    }
}

/// The Responses API of OpenAI and of endpoints that speak it.
pub struct OpenAiResponses {
    config: ResponsesConfig,
    /// The encrypted reasoning of the running turn. An endpoint cannot read what another account issued.
    reasoning: OptionalPart,
}

pub type ResponsesProvider = NativeProvider<OpenAiResponses>;

impl NativeProtocol for OpenAiResponses {
    type Config = ResponsesConfig;

    fn new(config: ResponsesConfig) -> Self {
        Self { config, reasoning: OptionalPart::new(remove_reasoning, refuses_reasoning) }
    }

    fn config(&self) -> &ResponsesConfig {
        &self.config
    }

    fn client_options(config: &ResponsesConfig) -> ClientOptions {
        ClientOptions {
            follow_redirects: config.follow_redirects(),
            ..ClientOptions::new(config.http_timeouts.connect_timeout)
        }
    }

    fn capabilities(&self) -> RequestCapabilities {
        self.config.capabilities()
    }

    fn default_bucket(&self) -> &QuotaBucketId {
        &self.config.default_quota_bucket_id
    }

    fn payload(&self, request: &PreparedRequest, context: PayloadContext<'_>) -> Result<Value, ProviderError> {
        let PayloadContext { table, images, stable_prefix } = context;
        let mut payload = build_responses_payload_inner(request, &self.config, table, images, stable_prefix)?;
        self.reasoning.leave_out_if_refused(&mut payload);
        Ok(payload)
    }

    fn request(
        &self,
        wire: WireRequest,
        bucket: QuotaBucketId,
        _: &CancellationToken,
    ) -> BoxFuture<Result<NativeRequest, ProviderError>> {
        let config = &self.config;
        let request = required_key(&config.api_key, "OpenAI Responses").map(|key| {
            let url = resolve_v1_endpoint(&config.base_url, "responses");
            let mut retry_policy = config.retry_policy.clone();
            // Same no-replay contract as the native subscription transport for Persistent.
            if wire.payload["reasoning"]["effort"] == "persistent" {
                retry_policy.max_retries = 0;
            }
            let (body, without_part) = self.reasoning.write(wire.payload);
            let spec = HttpRequestSpec { url, headers: bearer_headers(key), body };
            let decoder = NativeDecoderSpec::Responses {
                quota_bucket_id: bucket.0,
                read_openai_cache_writes: is_openai_api(&config.base_url),
            };
            NativeRequest {
                timeouts: config.http_timeouts,
                retry_policy,
                follow_redirects: config.follow_redirects(),
                without_part,
                ..NativeRequest::new(spec, decoder)
            }
        });
        Box::pin(ready(request))
    }
}

pub fn build_responses_payload(req: &PreparedRequest, config: &ResponsesConfig) -> Result<Value, ProviderError> {
    build_responses_payload_with_options(req, config, CapabilityTable::shared(), None)
}

pub fn build_responses_payload_with_options(
    req: &PreparedRequest,
    config: &ResponsesConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    build_responses_payload_inner(req, config, table, image_resolver, None)
}

#[cfg(test)]
mod tests;
