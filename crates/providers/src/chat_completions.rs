//! The Chat Completions API of OpenAI and of the services that speak it, DeepSeek among them.
//!
//! - Two dialects: DeepSeek gets its `reasoning_content` back while a tool loop runs, OpenAI never does.
//! - Thinking levels by model: OpenAI sends `Off` as `"none"` where the model has it; `deepseek-reasoner` has no `Off`.
//! - DeepSeek uses the quota bucket `deepseek:api`, only the listed free models the free one. Unknown cache writes stay
//!   unknown.
//! - A stream without a `finish_reason` was cut off: tool calls that were not confirmed are dropped with an error.

mod decoder;
mod messages;
mod payload;

use std::fmt;
use std::future::ready;

use harness_types::{
    Block, PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities, ThinkingTextAvailability, WireRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::capabilities::{CapabilityTable, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::keeper_http::NativeDecoderSpec;
use crate::native::{bearer_headers, required_key, NativeProtocol, NativeProvider, NativeRequest, PayloadContext};
use crate::optional_part::OptionalPart;
use crate::stream::{ClientOptions, HttpRequestSpec, HttpTimeoutConfig, RetryPolicy};
use crate::{resolve_v1_endpoint, tool_images, BoxFuture};

pub use decoder::ChatCompletionsStreamDecoder;
pub use payload::build_chat_completions_payload_with_options;
use payload::build_payload;

#[cfg(test)]
mod tests;

/// Dialect for OpenAI-compatible Chat Completions adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatCompletionsDialect {
    OpenAi,
    DeepSeek,
}

/// Configuration of the adapter. `Debug` hides `api_key`.
#[derive(Clone)]
pub struct ChatCompletionsConfig {
    pub dialect: ChatCompletionsDialect,
    pub base_url: String,
    pub api_key: Option<String>,
    pub cache_ttl_secs: u64,
    pub strip_historical_thinking: bool,
    pub stream_include_usage: bool,
    pub default_quota_bucket_id: QuotaBucketId,
    pub retry_policy: RetryPolicy,
    pub http_timeouts: HttpTimeoutConfig,
    /// Custom request JSON (channel + per-model), merged last.
    pub extra_body: crate::extra_body::ExtraBody,
}

impl fmt::Debug for ChatCompletionsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self.api_key.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ChatCompletionsConfig")
            .field("dialect", &self.dialect)
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_key)
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .field("strip_historical_thinking", &self.strip_historical_thinking)
            .field("stream_include_usage", &self.stream_include_usage)
            .field("default_quota_bucket_id", &self.default_quota_bucket_id)
            .field("retry_policy", &self.retry_policy)
            .field("http_timeouts", &self.http_timeouts)
            .finish()
    }
}

impl ChatCompletionsConfig {
    pub fn openai() -> Self {
        Self {
            dialect: ChatCompletionsDialect::OpenAi,
            base_url: "https://api.openai.com".to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            strip_historical_thinking: true,
            stream_include_usage: true,
            default_quota_bucket_id: QuotaBucketId::new("openai:api"),
            retry_policy: RetryPolicy::default(),
            http_timeouts: HttpTimeoutConfig::default(),
            extra_body: Default::default(),
        }
    }

    pub fn deepseek() -> Self {
        Self {
            dialect: ChatCompletionsDialect::DeepSeek,
            base_url: "https://api.deepseek.com".to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            strip_historical_thinking: true,
            stream_include_usage: true,
            // The free pool is only for the models in its list, everything else uses deepseek:api.
            default_quota_bucket_id: QuotaBucketId::new("deepseek:api"),
            retry_policy: RetryPolicy::default(),
            http_timeouts: HttpTimeoutConfig::default(),
            extra_body: Default::default(),
        }
    }
}

impl Default for ChatCompletionsConfig {
    fn default() -> Self {
        Self::openai()
    }
}

/// The Chat Completions API of OpenAI, DeepSeek and endpoints that speak it.
pub struct ChatCompletions {
    config: ChatCompletionsConfig,
    /// The pictures of tool results. Whether a model takes them is a guess until it was asked.
    tool_images: OptionalPart,
}

pub type ChatCompletionsProvider = NativeProvider<ChatCompletions>;

impl NativeProtocol for ChatCompletions {
    type Config = ChatCompletionsConfig;

    fn new(config: ChatCompletionsConfig) -> Self {
        let tool_images = OptionalPart::new(|_| false, tool_images::may_refuse_images);
        Self { config, tool_images }
    }

    fn config(&self) -> &ChatCompletionsConfig {
        &self.config
    }

    fn client_options(config: &ChatCompletionsConfig) -> ClientOptions {
        ClientOptions::new(config.http_timeouts.connect_timeout)
    }

    fn capabilities(&self) -> RequestCapabilities {
        let deepseek = self.config.dialect == ChatCompletionsDialect::DeepSeek;
        let mut caps = RequestCapabilities::native_api(self.config.cache_ttl_secs);
        caps.can_strip_thinking_in_window = self.config.strip_historical_thinking;
        caps.can_strip_thinking_mid_tool_loop = self.config.strip_historical_thinking && !deepseek;
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
        caps.lossless_thinking_switch = false;
        if deepseek {
            caps.thinking_text_available = ThinkingTextAvailability::Always;
        }
        caps
    }

    fn default_bucket(&self) -> &QuotaBucketId {
        &self.config.default_quota_bucket_id
    }

    fn payload(&self, request: &PreparedRequest, context: PayloadContext<'_>) -> Result<Value, ProviderError> {
        let write = |pictures| build_payload(request, &self.config, context.table, context.images, pictures);
        let payload = write(true)?;
        if self.tool_images.is_refused(&payload) {
            return write(false);
        }
        Ok(payload)
    }

    fn payload_without_pictures(
        &self,
        request: &PreparedRequest,
        context: PayloadContext<'_>,
        payload: &Value,
    ) -> Result<Option<Value>, ProviderError> {
        let shows = |block: &Block| matches!(block, Block::ToolResult { images, .. } if !images.is_empty());
        if !request.messages.iter().flat_map(|message| &message.blocks).any(shows) {
            return Ok(None);
        }
        let without = build_payload(request, &self.config, context.table, context.images, false)?;
        Ok((without != *payload).then_some(without))
    }

    fn request(
        &self,
        wire: WireRequest,
        bucket: QuotaBucketId,
        _: &CancellationToken,
    ) -> BoxFuture<Result<NativeRequest, ProviderError>> {
        let config = &self.config;
        let channel = match config.dialect {
            ChatCompletionsDialect::OpenAi => "OpenAI Chat Completions",
            ChatCompletionsDialect::DeepSeek => "DeepSeek Chat Completions",
        };
        let request = required_key(&config.api_key, channel).map(|key| {
            let url = resolve_v1_endpoint(&config.base_url, "chat/completions");
            let (body, without_part) = self.tool_images.write_both(&wire.payload, wire.without_pictures);
            let spec = HttpRequestSpec { url, headers: bearer_headers(key), body };
            NativeRequest {
                timeouts: config.http_timeouts,
                retry_policy: config.retry_policy.clone(),
                without_part,
                ..NativeRequest::new(spec, NativeDecoderSpec::ChatCompletions { quota_bucket_id: bucket.0 })
            }
        });
        Box::pin(ready(request))
    }
}

pub fn build_chat_completions_payload(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
) -> Result<Value, ProviderError> {
    build_chat_completions_payload_with_options(req, config, CapabilityTable::shared(), None)
}
