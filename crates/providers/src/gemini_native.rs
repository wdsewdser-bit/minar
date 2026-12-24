//! Gemini 官方原生协议适配器（面向本地 sidecars/agy-gateway 及 Gemini v1beta generateContent/streamGenerateContent）。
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

use crate::agy_accounts::{AgyAccountSession, AgyRotateOutcome};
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

/// 本地 AGY Gemini 网关默认基础地址 / Default loopback base URL for `sidecars/agy-gateway`.
pub const DEFAULT_AGY_GATEWAY_BASE_URL: &str = "http://127.0.0.1:8790";

/// 默认流空闲读超时（两次收到字节之间的最大等待；网关本身不再有整回合硬截止）。
/// Default SSE idle timeout between chunks; the gateway itself no longer enforces a total deadline.
pub const DEFAULT_AGY_GATEWAY_IDLE_TIMEOUT: Duration = Duration::from_secs(330);

/// `Message.native_items` 中标记 Gemini 原生项的 backend 名称 / Backend tag for Gemini native items.
pub const GEMINI_NATIVE_BACKEND: &str = "gemini_native";

/// `Message.native_items` 中保存单个候选 `Part`（含 `thoughtSignature` / `thought` / `functionCall`）的 kind。
/// NativeItem kind storing an opaque Gemini candidate `Part` verbatim for history replay.
pub const GEMINI_CONTENT_PART_KIND: &str = "content_part";

/// 从环境变量解析默认 AGY 网关地址：`HARNESS_AGY_GATEWAY_URL` > `AGY_GW_PORT` > `http://127.0.0.1:8790`。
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

/// Gemini 原生适配器配置（自定义 `Debug` 脱敏 `api_key`）。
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
    /// 本地 AGY 网关默认配置（默认 `127.0.0.1:8790`，无需 API Key）。上游偶发 502/EOF 在发出任何输出前最多重试 5 次，300s 响应头超时仍受累计预算约束。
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

    /// 读取环境变量（`HARNESS_AGY_GATEWAY_URL` / `AGY_GW_PORT`）构造本地网关配置。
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

/// 折叠 AGY 档位后缀，得到 Gemini URL 基础模型名（如 `gemini-4-hydrogen` / `gemini-4-carbon` / `gemini-4-neon`）。
/// Normalize AGY model IDs by stripping CLI effort suffixes so the base model name is placed in the URL.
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

/// 将 Harness `ThinkingLevel` 映射为 Gemini 官方 `generationConfig.thinkingConfig.thinkingLevel`。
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

/// 构造 `:streamGenerateContent?alt=sse` 完整端点 URL / Resolve Gemini streaming endpoint URL.
pub fn resolve_gemini_stream_endpoint(base_url: &str, model_id: &str) -> String {
    let root = base_url.trim().trim_end_matches('/').trim_end_matches("/v1beta");
    format!("{root}/v1beta/models/{model_id}:streamGenerateContent?alt=sse")
}

/// 构造 Gemini `GenerateContentRequest` JSON 负载（严禁注入 `maxOutputTokens` 等输出上限）。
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

/// 本地 AGY 网关上游响应头超时跨重试累计时间预算：单次网关超时为 300s，允许至多重试 1 次（总计至多 2 次尝试），避免连续 3 次 300s 空等 15 分钟。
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

/// Sends the request, with one account of the pool after the other where there is a pool.
async fn post_gemini_sse(
    transport: &Arc<dyn HttpTransport>,
    base_spec: HttpRequestSpec,
    budget: &Mutex<RetryBudget>,
    accounts: Option<&Arc<AgyAccountSession>>,
    cancel: CancellationToken,
) -> Result<(HttpSseResponse, HttpRequestSpec), ProviderError> {
    let first = match accounts {
        Some(accounts) => accounts.select_account()?.map(|account| (accounts, account)),
        None => None,
    };
    let Some((accounts, mut account)) = first else {
        let resp = post_within_budget(transport, &base_spec, budget, &cancel, classify_gemini_refusal).await?;
        return Ok((resp, base_spec));
    };

    let mut attempted = std::collections::HashSet::new();
    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        attempted.insert(account.key.clone());
        let mut spec = base_spec.clone();
        spec.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("x-harness-agy-account"));
        spec.headers.push(("x-harness-agy-account".to_owned(), account.slot.clone()));

        budget.lock().unwrap().reset();
        match post_within_budget(transport, &spec, budget, &cancel, classify_account_refusal).await {
            Ok(resp) => {
                accounts.record_success(&account.key);
                return Ok((resp, spec));
            }
            Err(ProviderError::RateLimited { message, retry_after_ms }) if message.contains("[BUSY]") => {
                // Local gateway BUSY is not an upstream account quota error; never poison account cooldowns.
                return Err(ProviderError::RateLimited { message, retry_after_ms });
            }
            Err(ProviderError::RateLimited { message, retry_after_ms }) => {
                let now = chrono::Utc::now().timestamp_millis();
                let reset_at_ms = crate::quota_reset::quota_reset_from_message(&message, now)
                    .or_else(|| retry_after_ms.map(|ms| now.saturating_add(ms.min(i64::MAX as u64) as i64)));
                match accounts.handle_rate_limit(&account.key, reset_at_ms, &message) {
                    AgyRotateOutcome::Rotated(next) if !attempted.contains(&next.key) => {
                        account = next;
                        continue;
                    }
                    AgyRotateOutcome::Rotated(_) => {
                        return Err(ProviderError::RateLimited { message, retry_after_ms });
                    }
                    AgyRotateOutcome::NoAlternate(err) => {
                        return Err(err);
                    }
                }
            }
            Err(ProviderError::AuthRequired { message }) => {
                match accounts.handle_auth_failure(&account.key, &message) {
                    AgyRotateOutcome::Rotated(next) if !attempted.contains(&next.key) => {
                        account = next;
                        continue;
                    }
                    AgyRotateOutcome::Rotated(_) => {
                        return Err(ProviderError::AuthRequired { message });
                    }
                    AgyRotateOutcome::NoAlternate(err) => {
                        return Err(err);
                    }
                }
            }
            Err(other) => return Err(other),
        }
    }
}

#[cfg(test)]
mod tests;
