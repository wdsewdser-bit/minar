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

use crate::capabilities::{CapabilityTable, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::keeper_http::{
    current_native_stream_context, is_loopback_url, open_keeper_model_stream, KeeperModelRequest, NativeDecoderSpec,
};
use crate::stream::{
    post_within_budget, ClientOptions, HttpRequestSpec, HttpTimeoutConfig, HttpTransport, ReqwestTransport,
    RetryBudget, RetryPolicy, SharedRetryBudget, DEFAULT_CONNECT_TIMEOUT,
};
use crate::{
    build_request_key, compute_wire_hash, extract_tool_definitions, resolve_quota_bucket, BoxFuture, ImageResolver,
    ModelStream, PreparedBucketStore, RequestProvider,
};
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

/// Gemini 官方原生协议适配器 / Native Gemini v1beta provider adapter.
pub struct GeminiNativeProvider {
    config: GeminiNativeConfig,
    transport: Arc<dyn HttpTransport>,
    image_resolver: Option<Arc<dyn ImageResolver>>,
    capabilities_table: CapabilityTable,
    buckets: PreparedBucketStore,
    gateway_sidecar: Option<Arc<crate::agy_gateway_sidecar::AgyGatewaySidecar>>,
    agy_accounts: Option<Arc<crate::agy_accounts::AgyAccountSession>>,
}

impl GeminiNativeProvider {
    pub fn new(config: GeminiNativeConfig) -> Self {
        let transport = ReqwestTransport::with_options(ClientOptions {
            loopback: is_loopback_url(&config.base_url),
            ..ClientOptions::new(config.http_timeouts.connect_timeout)
        });
        Self::with_transport(config, Arc::new(transport))
    }

    pub fn with_transport(config: GeminiNativeConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            config,
            transport,
            image_resolver: None,
            capabilities_table: CapabilityTable::default(),
            buckets: PreparedBucketStore::default(),
            gateway_sidecar: None,
            agy_accounts: None,
        }
    }

    pub fn with_image_resolver(mut self, resolver: Arc<dyn ImageResolver>) -> Self {
        self.image_resolver = Some(resolver);
        self
    }

    pub fn with_capability_table(mut self, table: CapabilityTable) -> Self {
        self.capabilities_table = table;
        self
    }

    pub fn with_agy_gateway_sidecar(mut self, sidecar: Arc<crate::agy_gateway_sidecar::AgyGatewaySidecar>) -> Self {
        self.gateway_sidecar = Some(sidecar);
        self
    }

    pub fn with_agy_accounts(mut self, accounts: Arc<crate::agy_accounts::AgyAccountSession>) -> Self {
        self.agy_accounts = Some(accounts);
        self
    }

    pub fn config(&self) -> &GeminiNativeConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        self.payload_for(req, &self.capabilities_table)
    }

    fn payload_for(&self, req: &PreparedRequest, table: &CapabilityTable) -> Result<Value, ProviderError> {
        let context_window = table.context_window_for(req.provider_id.as_str(), "agy", &req.model_id);
        build_payload(req, &self.config, self.image_resolver.as_deref(), context_window)
    }
}

impl RequestProvider for GeminiNativeProvider {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities {
            supports_vision: true,
            supports_explicit_cache_breakpoints: false,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::NativeArrayRewind,
            // 关键：必须保留历史 model content（含 thought 与 thoughtSignature），严禁窗口内剥离思考破坏签名与前缀缓存。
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

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, &self.capabilities_table)
    }

    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        let payload = self.payload_for(&request, table)?;
        let url_model = normalize_gemini_model_id(&request.model_id);
        let request_key = build_request_key(&request);
        let wire_hash = compute_wire_hash(&payload)?;
        let bucket = resolve_quota_bucket(
            &request.provider_id,
            &url_model,
            Some(&request.quota_bucket_id),
            Some(&self.config.default_quota_bucket_id),
        );
        self.buckets.insert(&request_key, &wire_hash, bucket);
        Ok(WireRequest { request_key, provider_id: request.provider_id, model_id: url_model, wire_hash, payload })
    }

    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let transport = Arc::clone(&self.transport);
        let retry_policy = self.config.retry_policy.clone();
        let http_timeouts = self.config.http_timeouts;
        let idle_timeout = http_timeouts.stream_idle_timeout;
        let model_id = normalize_gemini_model_id(&request.model_id);
        let api_key = self.config.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let bucket = self.buckets.lookup(&request.request_key, &request.wire_hash).unwrap_or_else(|| {
            resolve_quota_bucket(&request.provider_id, &model_id, None, Some(&self.config.default_quota_bucket_id))
        });
        let body = request.payload;
        let sidecar = self.gateway_sidecar.clone();
        let base_url = self.config.base_url.clone();
        let agy_accounts = self.agy_accounts.clone();

        Box::pin(async move {
            let (resolved_base_url, agy_gen_id) = if let Some(sidecar) = sidecar {
                sidecar.ensure_ready_resolved(&base_url, &cancel).await?
            } else {
                (base_url, None)
            };
            let url = resolve_gemini_stream_endpoint(&resolved_base_url, &model_id);
            let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
            if let Some(key) = api_key {
                headers.push(("x-goog-api-key".to_owned(), key));
            }
            let base_spec = HttpRequestSpec { url, headers, body };
            if let Some(mut ctx) = current_native_stream_context() {
                ctx.agy_gen_id = agy_gen_id;
                let decoder = NativeDecoderSpec::GeminiNative { quota_bucket_id: bucket.0 };
                let request = KeeperModelRequest {
                    timeouts: http_timeouts,
                    retry_policy,
                    max_header_wait: MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL,
                    agy_accounts,
                    retry_observer: crate::stream::current_retry_observer(),
                    ..KeeperModelRequest::new(base_spec, decoder)
                };
                return open_keeper_model_stream(ctx, request, cancel).await;
            }
            let opener = Arc::new(move |budget: SharedRetryBudget, cancel: CancellationToken| -> BoxFuture<Result<(crate::stream::HttpSseResponse, HttpRequestSpec), ProviderError>> {
                let (transport, spec, accounts) = (Arc::clone(&transport), base_spec.clone(), agy_accounts.clone());
                Box::pin(async move { post_gemini_sse(&transport, spec, &budget, accounts.as_ref(), cancel).await })
            });
            crate::stream::open_model_stream_with_opener(
                opener,
                gemini_retry_budget(retry_policy),
                cancel,
                idle_timeout,
                move || GeminiNativeStreamDecoder::new(bucket.clone()),
            )
            .await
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

/// 构造 `:generateContent` 非流式端点 URL / Resolve Gemini non-streaming endpoint URL.
pub fn resolve_gemini_generate_endpoint(base_url: &str, model_id: &str) -> String {
    let root = base_url.trim().trim_end_matches('/').trim_end_matches("/v1beta");
    format!("{root}/v1beta/models/{model_id}:generateContent")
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

fn gemini_retry_budget(policy: RetryPolicy) -> RetryBudget {
    RetryBudget::new(policy, MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL)
}

/// Sends the request, with one account of the pool after the other where there is a pool.
async fn post_gemini_sse(
    transport: &Arc<dyn HttpTransport>,
    base_spec: HttpRequestSpec,
    budget: &Mutex<RetryBudget>,
    accounts: Option<&Arc<crate::agy_accounts::AgyAccountSession>>,
    cancel: CancellationToken,
) -> Result<(crate::stream::HttpSseResponse, HttpRequestSpec), ProviderError> {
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
                    crate::agy_accounts::AgyRotateOutcome::Rotated(next) if !attempted.contains(&next.key) => {
                        account = next;
                        continue;
                    }
                    crate::agy_accounts::AgyRotateOutcome::Rotated(_) => {
                        return Err(ProviderError::RateLimited { message, retry_after_ms });
                    }
                    crate::agy_accounts::AgyRotateOutcome::NoAlternate(err) => {
                        return Err(err);
                    }
                }
            }
            Err(ProviderError::AuthRequired { message }) => {
                match accounts.handle_auth_failure(&account.key, &message) {
                    crate::agy_accounts::AgyRotateOutcome::Rotated(next) if !attempted.contains(&next.key) => {
                        account = next;
                        continue;
                    }
                    crate::agy_accounts::AgyRotateOutcome::Rotated(_) => {
                        return Err(ProviderError::AuthRequired { message });
                    }
                    crate::agy_accounts::AgyRotateOutcome::NoAlternate(err) => {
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
