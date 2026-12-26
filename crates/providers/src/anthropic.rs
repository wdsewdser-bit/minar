//! The Anthropic Messages API.
//!
//! - Adaptive thinking (`thinking: {type: adaptive}` with `output_config.effort`) or a budget. A level the model lacks
//!   becomes the closest one it has.
//! - Keeps all earlier thinking: clearing a block ends the cache from there on. `clear_thinking_20251015` is only sent
//!   when stripping is asked for.
//! - Replays `signature_delta` and `redacted_thinking` as captured and never makes up thinking. What a server left
//!   unsigned only goes back to the model that wrote it.
//! - Models that send no summary while they think are asked for titles, or for summaries where titles are refused.
//! - Names each beta that the request needs once in the header `anthropic-beta`.
//! - At most 4 `cache_control` breakpoints: at the borders of the stable layers and at the end of the request, never on
//!   a thinking block.
//! - An early end of the stream is an error. 5m and 1h cache writes are reported apart.

mod cache;
mod decoder;
mod messages;
mod payload;

use std::fmt;
use std::future::ready;

use harness_types::{PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities, WireRequest};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::capabilities::{CapabilityTable, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::keeper_http::NativeDecoderSpec;
use crate::native::{required_key, NativeProtocol, NativeProvider, NativeRequest, PayloadContext};
use crate::optional_part::{Headers, OptionalPart};
use crate::stream::{ClientOptions, HttpRequestSpec, HttpTimeoutConfig, RetryPolicy};
use crate::{resolve_v1_endpoint, BoxFuture};

pub use cache::MAX_ANTHROPIC_CACHE_BREAKPOINTS;
pub use decoder::AnthropicStreamDecoder;
pub use payload::build_anthropic_payload_with_options;

#[cfg(test)]
mod tests;

/// Required `anthropic-beta` header for `context_management`.
pub const ANTHROPIC_CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
/// Needed to ask for titles, and to be told how much was thought so far.
const THINKING_TITLES_BETAS: [&str; 2] = ["thinking-display-titles-2026-12-01", "thinking-token-count-2026-05-13"];

/// Configuration of the adapter. `Debug` hides `api_key`.
#[derive(Clone)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub anthropic_version: String,
    pub beta_headers: Vec<String>,
    pub cache_ttl_secs: u64,
    pub strip_historical_thinking: bool,
    pub emit_clear_thinking_edit: bool,
    pub max_cache_breakpoints: usize,
    pub default_quota_bucket_id: QuotaBucketId,
    pub retry_policy: RetryPolicy,
    pub http_timeouts: HttpTimeoutConfig,
    /// Custom request JSON (channel + per-model), merged last.
    pub extra_body: crate::extra_body::ExtraBody,
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self.api_key.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_key)
            .field("anthropic_version", &self.anthropic_version)
            .field("beta_headers", &self.beta_headers)
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .field("strip_historical_thinking", &self.strip_historical_thinking)
            .field("emit_clear_thinking_edit", &self.emit_clear_thinking_edit)
            .field("max_cache_breakpoints", &self.max_cache_breakpoints)
            .field("default_quota_bucket_id", &self.default_quota_bucket_id)
            .field("retry_policy", &self.retry_policy)
            .field("http_timeouts", &self.http_timeouts)
            .finish()
    }
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com".to_owned(),
            api_key: None,
            anthropic_version: "2023-06-01".to_owned(),
            beta_headers: Vec::new(),
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            // Clearing a thinking block misses the cache from that block on, and current models keep
            // earlier thinking by default, so stripping is opt-in.
            strip_historical_thinking: false,
            emit_clear_thinking_edit: true,
            max_cache_breakpoints: MAX_ANTHROPIC_CACHE_BREAKPOINTS,
            default_quota_bucket_id: QuotaBucketId::new("anthropic:api"),
            retry_policy: RetryPolicy::default(),
            http_timeouts: HttpTimeoutConfig::default(),
            extra_body: Default::default(),
        }
    }
}

/// The Messages API of Anthropic and of endpoints that speak it.
pub struct AnthropicMessages {
    config: AnthropicConfig,
    titles: OptionalPart,
}

pub type AnthropicProvider = NativeProvider<AnthropicMessages>;

impl NativeProtocol for AnthropicMessages {
    type Config = AnthropicConfig;

    fn new(config: AnthropicConfig) -> Self {
        Self { config, titles: OptionalPart::new(payload::ask_for_summaries, payload::may_refuse_titles) }
    }

    fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    fn client_options(config: &AnthropicConfig) -> ClientOptions {
        ClientOptions::new(config.http_timeouts.connect_timeout)
    }

    fn capabilities(&self) -> RequestCapabilities {
        let mut caps = RequestCapabilities::native_api(self.config.cache_ttl_secs);
        caps.lossless_thinking_switch = false;
        caps.can_strip_thinking_in_window = self.config.strip_historical_thinking;
        caps.thinking_counts_in_later_input = !self.config.strip_historical_thinking;
        caps
    }

    fn default_bucket(&self) -> &QuotaBucketId {
        &self.config.default_quota_bucket_id
    }

    fn payload(&self, request: &PreparedRequest, context: PayloadContext<'_>) -> Result<Value, ProviderError> {
        build_anthropic_payload_with_options(request, &self.config, context.table, context.images)
    }

    fn request(
        &self,
        wire: WireRequest,
        bucket: QuotaBucketId,
        _: &CancellationToken,
    ) -> BoxFuture<Result<NativeRequest, ProviderError>> {
        let config = &self.config;
        let request = required_key(&config.api_key, "Anthropic").map(|api_key| {
            let headers_of = |payload: &Value| config.headers(api_key, payload);
            let mut payload = wire.payload;
            self.titles.leave_out_if_refused(&mut payload);
            let headers = headers_of(&payload);
            let (body, without_titles) = self.titles.write(payload);
            let spec = HttpRequestSpec { url: resolve_v1_endpoint(&config.base_url, "messages"), headers, body };
            NativeRequest {
                timeouts: config.http_timeouts,
                retry_policy: config.retry_policy.clone(),
                without_part: without_titles.map(|without| without.with_headers(headers_of)),
                ..NativeRequest::new(spec, NativeDecoderSpec::Anthropic { quota_bucket_id: bucket.0 })
            }
        });
        Box::pin(ready(request))
    }
}

impl AnthropicConfig {
    /// With the betas that the payload needs, each of them named once.
    fn headers(&self, api_key: &str, payload: &Value) -> Headers {
        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-api-key".to_owned(), api_key.to_owned()),
            ("anthropic-version".to_owned(), self.anthropic_version.clone()),
        ];
        let edits = payload.get("context_management").map(|_| ANTHROPIC_CONTEXT_MANAGEMENT_BETA);
        let titles = payload::asks_for_titles(payload).then_some(THINKING_TITLES_BETAS);
        let configured = self.beta_headers.iter().flat_map(|names| names.split(',')).map(str::trim);
        let mut betas = Vec::new();
        for beta in configured.chain(edits).chain(titles.into_iter().flatten()) {
            if !beta.is_empty() && !betas.contains(&beta) {
                betas.push(beta);
            }
        }
        if !betas.is_empty() {
            headers.push(("anthropic-beta".to_owned(), betas.join(",")));
        }
        headers
    }
}

/// Builds a request that has no images.
pub fn build_anthropic_payload(req: &PreparedRequest, config: &AnthropicConfig) -> Result<Value, ProviderError> {
    build_anthropic_payload_with_options(req, config, CapabilityTable::shared(), None)
}
