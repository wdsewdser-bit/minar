//! Native Gemini protocol, for sidecars/agy-gateway and the v1beta API (generateContent, streamGenerateContent).
//! Native Google Gemini v1beta adapter for the local AGY gateway sidecar (`:streamGenerateContent?alt=sse`).

mod decoder;
mod errors;
mod history;

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::{
    PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities, SquashStrategy, ThinkingLevel,
    ThinkingTextAvailability, WireRequest,
};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::agy_accounts::{AfterRefusal, AgyAccountSession, AgyRotation};
use crate::agy_gateway_sidecar::AgyGatewaySidecar;
use crate::capabilities::DEFAULT_NATIVE_CACHE_TTL_SECS;
use crate::keeper_http::{is_loopback_url, NativeDecoderSpec};
use crate::native::{NativeProtocol, NativeProvider, NativeRequest, PayloadContext};
use crate::stream::{
    open_model_stream_with_opener, post_within_budget, ClientOptions, HttpRequestSpec, HttpSseResponse,
    HttpTimeoutConfig, HttpTransport, RetryBudget, RetryPolicy, SharedRetryBudget, DEFAULT_CONNECT_TIMEOUT,
};
use crate::{extract_tool_definitions, BoxFuture, ImageResolver, ModelStream, RequestBody};
use errors::{classify_account_refusal, classify_gemini_refusal};
use history::{convert_gemini_messages, maybe_log_route_switch_once, ForeignItemLimits};

pub use decoder::{parse_gemini_usage, GeminiNativeStreamDecoder};
pub use errors::{classify_gemini_http_failure, extract_gemini_error_info, GeminiErrorInfo};

/// Default loopback base URL for `sidecars/agy-gateway`.
pub const DEFAULT_AGY_GATEWAY_BASE_URL: &str = "http://127.0.0.1:8790";

/// Default idle limit of a stream: the longest wait between two reads. The gateway has no limit for a whole turn.
/// Default SSE idle timeout between chunks; the gateway itself no longer enforces a total deadline.
pub const DEFAULT_AGY_GATEWAY_IDLE_TIMEOUT: Duration = Duration::from_secs(330);

/// Backend tag for Gemini native items.
pub const GEMINI_NATIVE_BACKEND: &str = "gemini_native";

/// Kind of a single candidate `Part` in `Message.native_items` (with `thoughtSignature`, `thought` or `functionCall`).
/// NativeItem kind storing an opaque Gemini candidate `Part` verbatim for history replay.
pub const GEMINI_CONTENT_PART_KIND: &str = "content_part";

/// Address of the AGY gateway: `HARNESS_AGY_GATEWAY_URL`, then `AGY_GW_PORT`, then `http://127.0.0.1:8790`.
/// Resolve the AGY gateway base URL from `HARNESS_AGY_GATEWAY_URL`, `AGY_GW_PORT`, or default `127.0.0.1:8790`.
pub fn resolve_agy_gateway_base_url_from_env() -> String {
    if let Ok(url) = std::env::var("HARNESS_AGY_GATEWAY_URL") {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            return trimmed.trim_end_matches('/').to_owned();
        }
    }
    if let Ok(port_raw) = std::env::var("AGY_GW_PORT") {
        if let Ok(port) = port_raw.trim().parse::<u16>() {
            if port >= 1024 {
                return format!("http://127.0.0.1:{port}");
            }
        }
    }
    DEFAULT_AGY_GATEWAY_BASE_URL.to_owned()
}

/// Configuration of the adapter. `Debug` hides `api_key`.
/// Configuration for `GeminiNativeProvider` (custom `Debug` redacts `api_key`).
#[derive(Clone)]
pub struct GeminiNativeConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub cache_ttl_secs: u64,
    pub include_thoughts: bool,
    pub default_quota_bucket_id: QuotaBucketId,
    pub retry_policy: RetryPolicy,
    pub http_timeouts: HttpTimeoutConfig,
}

impl fmt::Debug for GeminiNativeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self.api_key.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("GeminiNativeConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_key)
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .field("include_thoughts", &self.include_thoughts)
            .field("default_quota_bucket_id", &self.default_quota_bucket_id)
            .field("retry_policy", &self.retry_policy)
            .field("http_timeouts", &self.http_timeouts)
            .finish()
    }
}

impl GeminiNativeConfig {
    /// Defaults for the local AGY gateway (`127.0.0.1:8790`, no API key). An occasional 502 or EOF from upstream is retried up
    /// to 5 times before any output; waits for response headers (300 s) still count against their total.
    /// Deterministic configuration for the local AGY gateway sidecar.
    pub fn agy_gateway() -> Self {
        Self {
            base_url: DEFAULT_AGY_GATEWAY_BASE_URL.to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            include_thoughts: true,
            default_quota_bucket_id: QuotaBucketId::new("agy:gemini"),
            retry_policy: RetryPolicy {
                // Transient upstream 502/EOF bursts (e.g. proxy/edge drops after 25-65s)
                // benefit from up to 5 retries with gentle backoff; 300s header timeouts
                // remain capped by MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL.
                max_retries: 5,
                initial_backoff_ms: 500,
                max_backoff_ms: 3_000,
                ..RetryPolicy::default()
            },
            http_timeouts: HttpTimeoutConfig {
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                stream_idle_timeout: DEFAULT_AGY_GATEWAY_IDLE_TIMEOUT,
            },
        }
    }

    /// The same, with the address from `HARNESS_AGY_GATEWAY_URL` or `AGY_GW_PORT`.
    /// Construct AGY gateway configuration honoring environment overrides.
    pub fn agy_gateway_from_env() -> Self {
        let mut cfg = Self::agy_gateway();
        cfg.base_url = resolve_agy_gateway_base_url_from_env();
        cfg
    }
}

impl Default for GeminiNativeConfig {
    fn default() -> Self {
        Self::agy_gateway()
    }
}

/// Gemini's own API, as the AGY gateway on this machine speaks it.
pub struct GeminiNative {
    config: GeminiNativeConfig,
    gateway: Option<Arc<AgyGatewaySidecar>>,
    accounts: Option<Arc<AgyAccountSession>>,
}

pub type GeminiNativeProvider = NativeProvider<GeminiNative>;

impl GeminiNativeProvider {
    pub fn with_agy_gateway_sidecar(mut self, sidecar: Arc<AgyGatewaySidecar>) -> Self {
        self.protocol.gateway = Some(sidecar);
        self
    }

    pub fn with_agy_accounts(mut self, accounts: Arc<AgyAccountSession>) -> Self {
        self.protocol.accounts = Some(accounts);
        self
    }
}

impl NativeProtocol for GeminiNative {
    type Config = GeminiNativeConfig;

    fn new(config: GeminiNativeConfig) -> Self {
        Self { config, gateway: None, accounts: None }
    }

    fn config(&self) -> &GeminiNativeConfig {
        &self.config
    }

    fn client_options(config: &GeminiNativeConfig) -> ClientOptions {
        ClientOptions {
            loopback: is_loopback_url(&config.base_url),
            ..ClientOptions::new(config.http_timeouts.connect_timeout)
        }
    }

    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities {
            supports_vision: true,
            supports_explicit_cache_breakpoints: false,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::NativeArrayRewind,
            // Earlier answers go back with their thoughts and signatures: without them the prefix cache is lost and
            // the model refuses its own tool calls.
            can_strip_thinking_in_window: false,
            can_strip_thinking_mid_tool_loop: false,
            can_tail_strip_thinking: false,
            rewind_available: true,
            cache_ttl_secs: self.config.cache_ttl_secs,
            thinking_text_available: ThinkingTextAvailability::Always,
            thinking_counts_in_later_input: true,
            reports_cache_write: false,
            min_cacheable_prefix_tokens: Some(1024),
        }
    }

    fn default_bucket(&self) -> &QuotaBucketId {
        &self.config.default_quota_bucket_id
    }

    fn wire_model(&self, model_id: &str) -> String {
        normalize_gemini_model_id(model_id)
    }

    fn payload(&self, request: &PreparedRequest, context: PayloadContext<'_>) -> Result<Value, ProviderError> {
        let context_window = context.table.context_window_for(request.provider_id.as_str(), "agy", &request.model_id);
        build_payload(request, &self.config, context.images, context_window)
    }

    fn request(
        &self,
        wire: WireRequest,
        bucket: QuotaBucketId,
        cancel: &CancellationToken,
    ) -> BoxFuture<Result<NativeRequest, ProviderError>> {
        let (config, cancel) = (self.config.clone(), cancel.clone());
        let (gateway, agy_accounts) = (self.gateway.clone(), self.accounts.clone());
        Box::pin(async move {
            let (base_url, agy_gen_id) = match gateway {
                Some(gateway) => gateway.ensure_ready_resolved(&config.base_url, &cancel).await?,
                None => (config.base_url, None),
            };
            let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
            if let Some(key) = config.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
                headers.push(("x-goog-api-key".to_owned(), key.to_owned()));
            }
            let url = resolve_gemini_stream_endpoint(&base_url, &wire.model_id);
            let spec = HttpRequestSpec { url, headers, body: RequestBody::new(&wire.payload) };
            Ok(NativeRequest {
                timeouts: config.http_timeouts,
                retry_policy: config.retry_policy,
                max_header_wait: MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL,
                agy_accounts,
                agy_gen_id,
                ..NativeRequest::new(spec, NativeDecoderSpec::GeminiNative { quota_bucket_id: bucket.0 })
            })
        })
    }
}

/// The name in the URL: AGY names without the level at their end, `gemini-4-neon` for `gemini-4-neon-high`.
pub fn normalize_gemini_model_id(model_id: &str) -> String {
    let trimmed = model_id.trim();
    let without_prefix = trimmed.strip_prefix("agy/").unwrap_or(trimmed);
    if crate::catalog::is_agy_family_model(without_prefix) {
        if let Some((base, _effort)) = without_prefix.rsplit_once('-') {
            return base.to_owned();
        }
    }
    without_prefix.to_owned()
}

/// `generationConfig.thinkingConfig.thinkingLevel` of a `ThinkingLevel`.
/// Map Harness `ThinkingLevel` to official Gemini `thinkingConfig.thinkingLevel`.
pub fn map_gemini_thinking_level(thinking: ThinkingLevel) -> &'static str {
    match thinking {
        ThinkingLevel::Off => "MINIMAL",
        ThinkingLevel::Low => "LOW",
        ThinkingLevel::Medium => "MEDIUM",
        ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => "HIGH",
        ThinkingLevel::Persistent => "MINIMAL",
    }
}

/// Resolve Gemini streaming endpoint URL.
pub fn resolve_gemini_stream_endpoint(base_url: &str, model_id: &str) -> String {
    let root = base_url.trim().trim_end_matches('/').trim_end_matches("/v1beta");
    format!("{root}/v1beta/models/{model_id}:streamGenerateContent?alt=sse")
}

/// The request body. It has no output limit (`maxOutputTokens`) on purpose.
/// Build Gemini `GenerateContentRequest` payload without any output token cap.
pub fn build_gemini_native_payload(req: &PreparedRequest, config: &GeminiNativeConfig) -> Result<Value, ProviderError> {
    build_payload(req, config, None, None)
}

/// `context_window` decides how much of what another backend produced is kept (tokens).
fn build_payload(
    req: &PreparedRequest,
    config: &GeminiNativeConfig,
    image_resolver: Option<&dyn ImageResolver>,
    context_window: Option<u64>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();

    let (system_parts, contents, conv_stats) = convert_gemini_messages(
        &req.system_layers,
        &req.messages,
        image_resolver,
        ForeignItemLimits::for_window(context_window),
    )?;

    if conv_stats.converted_legacy_messages > 0 || conv_stats.unmatched_tool_results > 0 {
        maybe_log_route_switch_once(req.session_id.as_str(), &conv_stats);
    }

    if !system_parts.is_empty() {
        payload.insert("systemInstruction".to_owned(), json!({ "parts": system_parts }));
    }

    payload.insert("contents".to_owned(), Value::Array(contents));

    let declarations: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            let mut decl = Map::new();
            decl.insert("name".to_owned(), json!(tool.name));
            decl.insert("description".to_owned(), json!(tool.description));
            decl.insert("parametersJsonSchema".to_owned(), tool.parameters);
            Value::Object(decl)
        })
        .collect();

    if !declarations.is_empty() {
        payload.insert("tools".to_owned(), json!([{ "functionDeclarations": declarations }]));
        payload.insert("toolConfig".to_owned(), json!({ "functionCallingConfig": { "mode": "AUTO" } }));
    }

    let mut thinking_cfg = Map::new();
    thinking_cfg.insert("thinkingLevel".to_owned(), json!(map_gemini_thinking_level(req.thinking)));
    if config.include_thoughts {
        thinking_cfg.insert("includeThoughts".to_owned(), json!(true));
    }
    payload.insert("generationConfig".to_owned(), json!({ "thinkingConfig": Value::Object(thinking_cfg) }));

    Ok(Value::Object(payload))
}

/// How long all waits for response headers of the local gateway may take together. One wait is 300 s: this allows one
/// retry, not 15 minutes of silence.
/// Cumulative retry budget for upstream response-header timeouts via local AGY gateway (300s per attempt => at most 1 retry / 2 attempts).
pub(crate) const MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL: Duration = Duration::from_secs(420);

pub(crate) async fn open_gemini_stream(
    transport: Arc<dyn HttpTransport>,
    request: NativeRequest,
    cancel: CancellationToken,
) -> Result<ModelStream, ProviderError> {
    let NativeRequest { spec, decoder, agy_accounts, .. } = request;
    let opener = Arc::new(
        move |budget: SharedRetryBudget,
              cancel: CancellationToken|
              -> BoxFuture<Result<(HttpSseResponse, HttpRequestSpec), ProviderError>> {
            let (transport, spec, accounts) = (Arc::clone(&transport), spec.clone(), agy_accounts.clone());
            Box::pin(async move { post_gemini_sse(&transport, spec, &budget, accounts.as_ref(), cancel).await })
        },
    );
    let budget = RetryBudget::new(request.retry_policy, request.max_header_wait);
    let idle_timeout = request.timeouts.stream_idle_timeout;
    open_model_stream_with_opener(opener, budget, cancel, idle_timeout, move || decoder.build()).await
}

/// Sends the request, with one account after the other where there are several.
async fn post_gemini_sse(
    transport: &Arc<dyn HttpTransport>,
    mut spec: HttpRequestSpec,
    budget: &Mutex<RetryBudget>,
    accounts: Option<&Arc<AgyAccountSession>>,
    cancel: CancellationToken,
) -> Result<(HttpSseResponse, HttpRequestSpec), ProviderError> {
    let Some(mut rotation) = AgyRotation::start(accounts)? else {
        let resp = post_within_budget(transport, &spec, budget, &cancel, classify_gemini_refusal).await?;
        return Ok((resp, spec));
    };
    loop {
        rotation.set_account_header(&mut spec.headers);
        let err = match post_within_budget(transport, &spec, budget, &cancel, classify_account_refusal).await {
            Ok(resp) => {
                rotation.served();
                return Ok((resp, spec));
            }
            Err(err) => err,
        };
        match rotation.refused(err) {
            // It has retries of its own.
            AfterRefusal::NextAccount => budget.lock().unwrap().reset(),
            AfterRefusal::GiveUp(err) | AfterRefusal::SameAccount(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests;
