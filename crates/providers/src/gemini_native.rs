//! Gemini 官方原生协议适配器（面向本地 sidecars/agy-gateway 及 Gemini v1beta generateContent/streamGenerateContent）。
//! Native Google Gemini v1beta adapter for the local AGY gateway sidecar (`:streamGenerateContent?alt=sse`).

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use harness_types::{
    Block, CallId, Message, ModelEvent, NativeItem, PreparedRequest, Provenance, ProviderError, QuotaBucketId,
    RequestCapabilities, Role, SquashStrategy, ThinkingLevel, ThinkingTextAvailability, TokenUsage,
    WireRequest,
};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::capabilities::{CapabilityTable, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::stream::{
    HttpRequestSpec, HttpStatusFailure,
    HttpTimeoutConfig, HttpTransport, HttpTransportError, ReqwestTransport, RetryPolicy, SseEvent,
    SseEventDecoder, DEFAULT_CONNECT_TIMEOUT,
};
use crate::{
    build_request_key, compute_wire_hash, extract_tool_definitions, resolve_image_base64,
    resolve_quota_bucket, BoxFuture, ImageResolver, ModelStream, PreparedBucketStore,
    RequestProvider,
};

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
        let transport = if crate::keeper_http::is_loopback_url(&config.base_url) {
            Arc::new(ReqwestTransport::with_timeouts_no_proxy(config.http_timeouts))
        } else {
            Arc::new(ReqwestTransport::with_timeouts(config.http_timeouts))
        };
        Self::with_transport(config, transport)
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

    pub fn with_agy_gateway_sidecar(
        mut self,
        sidecar: Arc<crate::agy_gateway_sidecar::AgyGatewaySidecar>,
    ) -> Self {
        self.gateway_sidecar = Some(sidecar);
        self
    }

    pub fn with_agy_accounts(
        mut self,
        accounts: Arc<crate::agy_accounts::AgyAccountSession>,
    ) -> Self {
        self.agy_accounts = Some(accounts);
        self
    }

    pub fn config(&self) -> &GeminiNativeConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_gemini_native_payload_with_options(
            req,
            &self.config,
            self.image_resolver.as_deref(),
        )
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
        _table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        let payload = build_gemini_native_payload_with_options(
            &request,
            &self.config,
            self.image_resolver.as_deref(),
        )?;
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
        Ok(WireRequest {
            request_key,
            provider_id: request.provider_id,
            model_id: url_model,
            wire_hash,
            payload,
        })
    }

    fn start(
        &self,
        request: WireRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let transport = Arc::clone(&self.transport);
        let retry_policy = self.config.retry_policy.clone();
        let http_timeouts = self.config.http_timeouts;
        let idle_timeout = http_timeouts.stream_idle_timeout;
        let model_id = normalize_gemini_model_id(&request.model_id);
        let api_key = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let bucket = self
            .buckets
            .lookup(&request.request_key, &request.wire_hash)
            .unwrap_or_else(|| {
                resolve_quota_bucket(
                    &request.provider_id,
                    &model_id,
                    None,
                    Some(&self.config.default_quota_bucket_id),
                )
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
            if let Some(mut ctx) = crate::keeper_http::current_native_stream_context() {
                ctx.agy_gen_id = agy_gen_id;
                return crate::keeper_http::open_keeper_model_stream_with_agy_accounts(
                    ctx,
                    base_spec,
                    http_timeouts,
                    idle_timeout,
                    retry_policy,
                    MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL,
                    crate::keeper_http::NativeDecoderSpec::GeminiNative {
                        quota_bucket_id: bucket.0,
                    },
                    agy_accounts,
                    crate::stream::current_retry_observer(),
                    cancel,
                )
                .await;
            }
            let opener_transport = Arc::clone(&transport);
            let opener_policy = retry_policy.clone();
            let opener_accounts = agy_accounts.clone();
            let opener = Arc::new(move |cancel: CancellationToken| -> BoxFuture<Result<(crate::stream::HttpSseResponse, HttpRequestSpec), ProviderError>> {
                let transport = Arc::clone(&opener_transport);
                let base_spec = base_spec.clone();
                let policy = opener_policy.clone();
                let accounts = opener_accounts.clone();
                Box::pin(async move {
                    if let Some(accounts) = accounts {
                        post_gemini_sse_with_agy_accounts(&transport, base_spec, &policy, &accounts, cancel).await
                    } else {
                        let resp = post_gemini_sse_with_retry(&transport, base_spec.clone(), &policy, cancel).await?;
                        Ok((resp, base_spec))
                    }
                })
            });
            crate::stream::open_model_stream_with_opener(
                opener,
                retry_policy,
                cancel,
                idle_timeout,
                move |_signal| GeminiNativeStreamDecoder::new(bucket.clone()),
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
    let root = base_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/v1beta");
    format!("{root}/v1beta/models/{model_id}:streamGenerateContent?alt=sse")
}

/// 构造 `:generateContent` 非流式端点 URL / Resolve Gemini non-streaming endpoint URL.
pub fn resolve_gemini_generate_endpoint(base_url: &str, model_id: &str) -> String {
    let root = base_url
        .trim()
        .trim_end_matches('/')
        .trim_end_matches("/v1beta");
    format!("{root}/v1beta/models/{model_id}:generateContent")
}

/// 构造 Gemini `GenerateContentRequest` JSON 负载（严禁注入 `maxOutputTokens` 等输出上限）。
/// Build Gemini `GenerateContentRequest` payload without any output token cap.
pub fn build_gemini_native_payload(
    req: &PreparedRequest,
    config: &GeminiNativeConfig,
) -> Result<Value, ProviderError> {
    build_gemini_native_payload_with_options(req, config, None)
}

pub fn build_gemini_native_payload_with_options(
    req: &PreparedRequest,
    config: &GeminiNativeConfig,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();

    let (system_parts, contents, conv_stats) =
        convert_gemini_messages(&req.system_layers, &req.messages, image_resolver)?;

    if conv_stats.converted_legacy_messages > 0 || conv_stats.unmatched_tool_results > 0 {
        maybe_log_route_switch_once(req.session_id.as_str(), &conv_stats);
    }

    if !system_parts.is_empty() {
        payload.insert(
            "systemInstruction".to_owned(),
            json!({ "parts": system_parts }),
        );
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
        payload.insert(
            "tools".to_owned(),
            json!([{ "functionDeclarations": declarations }]),
        );
        payload.insert(
            "toolConfig".to_owned(),
            json!({ "functionCallingConfig": { "mode": "AUTO" } }),
        );
    }

    let mut thinking_cfg = Map::new();
    thinking_cfg.insert(
        "thinkingLevel".to_owned(),
        json!(map_gemini_thinking_level(req.thinking)),
    );
    if config.include_thoughts {
        thinking_cfg.insert("includeThoughts".to_owned(), json!(true));
    }
    payload.insert(
        "generationConfig".to_owned(),
        json!({ "thinkingConfig": Value::Object(thinking_cfg) }),
    );

    Ok(Value::Object(payload))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct HistoryConversionStats {
    boundary_seq: u64,
    converted_legacy_messages: usize,
    converted_legacy_tool_calls: usize,
    unmatched_tool_results: usize,
}

fn maybe_log_route_switch_once(session_id: &str, stats: &HistoryConversionStats) {
    static SEEN: OnceLock<Mutex<VecDeque<(String, u64, usize)>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(VecDeque::new()));
    let key = (
        session_id.to_owned(),
        stats.boundary_seq,
        stats.unmatched_tool_results,
    );
    {
        let mut guard = seen.lock().expect("route_switch log cache");
        if guard.iter().any(|k| k == &key) {
            return;
        }
        if guard.len() >= 256 {
            guard.pop_front();
        }
        guard.push_back(key);
    }
    eprintln!(
        "warning: [agy_gateway] route_switch session={} boundary_seq={} converted_legacy_messages={} converted_legacy_tool_calls={} unmatched_tool_results={}",
        session_id,
        stats.boundary_seq,
        stats.converted_legacy_messages,
        stats.converted_legacy_tool_calls,
        stats.unmatched_tool_results
    );
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}...")
    }
}

fn try_coalesce_gemini_part(prev: &mut Value, next: &Value) -> bool {
    let (Some(prev_obj), Some(next_obj)) = (prev.as_object_mut(), next.as_object()) else {
        return false;
    };
    let (Some(prev_text), Some(next_text)) = (
        prev_obj.get("text").and_then(Value::as_str),
        next_obj.get("text").and_then(Value::as_str),
    ) else {
        return false;
    };
    // Plain text: both objects have only {"text": String}.
    if prev_obj.len() == 1 && next_obj.len() == 1 {
        let mut merged = String::with_capacity(prev_text.len() + next_text.len());
        merged.push_str(prev_text);
        merged.push_str(next_text);
        prev_obj.insert("text".to_owned(), Value::String(merged));
        return true;
    }
    // Unsigned thought text: prev is {"text": ..., "thought": true} (no thoughtSignature yet),
    // and next is {"text": ..., "thought": true} optionally carrying the closing thoughtSignature.
    let prev_is_unsigned_thought = prev_obj.len() == 2
        && prev_obj.get("thought").and_then(Value::as_bool) == Some(true);
    if prev_is_unsigned_thought
        && next_obj.get("thought").and_then(Value::as_bool) == Some(true)
        && next_obj
            .keys()
            .all(|k| matches!(k.as_str(), "text" | "thought" | "thoughtSignature"))
    {
        let mut merged = String::with_capacity(prev_text.len() + next_text.len());
        merged.push_str(prev_text);
        merged.push_str(next_text);
        prev_obj.insert("text".to_owned(), Value::String(merged));
        if let Some(sig) = next_obj.get("thoughtSignature") {
            prev_obj.insert("thoughtSignature".to_owned(), sig.clone());
        }
        return true;
    }
    false
}

fn push_coalesced_part(out: &mut Vec<Value>, part: Value) {
    if let Some(prev) = out.last_mut() {
        if try_coalesce_gemini_part(prev, &part) {
            return;
        }
    }
    out.push(part);
}

fn coalesce_gemini_parts(parts: Vec<Value>) -> Vec<Value> {
    let mut coalesced = Vec::with_capacity(parts.len());
    for part in parts {
        push_coalesced_part(&mut coalesced, part);
    }
    coalesced
}

fn is_function_response_part(part: &Value) -> bool {
    part.get("functionResponse").is_some()
}

fn content_is_function_response(content: &Value) -> bool {
    content
        .get("parts")
        .and_then(Value::as_array)
        .is_some_and(|parts| !parts.is_empty() && parts.iter().all(is_function_response_part))
}

fn push_or_merge_single_run(
    contents: &mut Vec<Value>,
    role: &str,
    mut parts: Vec<Value>,
    is_function_response_run: bool,
) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        let compatible_kind =
            role != "user" || content_is_function_response(last) == is_function_response_run;
        if same_role && compatible_kind {
            if let Some(existing_parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
                existing_parts.append(&mut parts);
                return;
            }
        }
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn push_or_merge_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if role == "user" {
        // Gemini 4 / CloudCode rejects a `user` Content that mixes `functionResponse`
        // with trailing non-`functionResponse` parts (`text`, `inlineData`, etc.),
        // returning HTTP 400 "Requests ending with a model turn are not supported."
        // Keep pure `functionResponse` turns isolated from plain `user` parts (such as
        // `HarnessNote` or mid-turn queued user messages) while still merging adjacent
        // tool results with each other and adjacent plain user messages with each other.
        let mut run: Vec<Value> = Vec::new();
        let mut run_is_fr: Option<bool> = None;
        for part in parts {
            let is_fr = is_function_response_part(&part);
            if let Some(prev_is_fr) = run_is_fr {
                if prev_is_fr != is_fr {
                    push_or_merge_single_run(contents, "user", std::mem::take(&mut run), prev_is_fr);
                }
            }
            run_is_fr = Some(is_fr);
            run.push(part);
        }
        if let Some(is_fr) = run_is_fr {
            push_or_merge_single_run(contents, "user", run, is_fr);
        }
        return;
    }
    push_or_merge_single_run(contents, role, parts, false);
}

fn format_function_response_object(text: &str, is_error: bool) -> Value {
    if is_error {
        return json!({ "error": text });
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        if parsed.is_object() {
            return parsed;
        }
        return json!({ "output": parsed });
    }
    json!({ "output": text })
}

#[derive(Clone, Debug)]
struct PendingNativeGeminiCall {
    tool_name: String,
    /// Some(wire_id) if the original Gemini functionCall Part carried `id`; None if it had no `id`.
    wire_id: Option<String>,
    remaining_responses: usize,
}

fn build_native_tool_result_parts(
    tool_name: &str,
    wire_id: Option<&str>,
    content: &str,
    is_error: bool,
    images: &[harness_types::ToolImage],
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let text_with_fallback = if images.is_empty() || image_resolver.is_some() {
        content.to_owned()
    } else {
        crate::tool_images::fallback(content, images)
    };
    let mut fr = Map::new();
    if let Some(id) = wire_id {
        fr.insert("id".to_owned(), json!(id));
    }
    fr.insert("name".to_owned(), json!(tool_name));
    fr.insert(
        "response".to_owned(),
        format_function_response_object(&text_with_fallback, is_error),
    );
    if let Some(resolver) = image_resolver {
        // Embed multimodal tool outputs inside `functionResponse.parts` instead of as
        // sibling `inlineData` parts in the `user` turn; Gemini 4 rejects sibling
        // non-`functionResponse` parts following `functionResponse` with HTTP 400.
        let mut nested_parts = Vec::with_capacity(images.len());
        for image in images {
            let b64 = resolve_image_base64(Some(resolver), &image.blob)?;
            nested_parts.push(json!({
                "inlineData": {
                    "mimeType": image.blob.media_type,
                    "data": b64,
                }
            }));
        }
        if !nested_parts.is_empty() {
            fr.insert("parts".to_owned(), Value::Array(nested_parts));
        }
    }
    Ok(vec![json!({ "functionResponse": Value::Object(fr) })])
}

fn build_plain_text_tool_result_parts(
    label: &str,
    content: &str,
    is_error: bool,
    images: &[harness_types::ToolImage],
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let text_with_fallback = if images.is_empty() || image_resolver.is_some() {
        content.to_owned()
    } else {
        crate::tool_images::fallback(content, images)
    };
    let status = if is_error { "error" } else { "ok" };
    let preview = truncate_preview(&text_with_fallback, 2000);
    let mut out = vec![json!({
        "text": format!("[earlier tool result {label} ({status}): {preview}]")
    })];
    if let Some(resolver) = image_resolver {
        for image in images {
            let b64 = resolve_image_base64(Some(resolver), &image.blob)?;
            out.push(json!({
                "inlineData": {
                    "mimeType": image.blob.media_type,
                    "data": b64,
                }
            }));
        }
    }
    Ok(out)
}

fn has_gemini_native_content_parts(msg: &Message) -> bool {
    msg.native_items.iter().any(|item| {
        item.backend == GEMINI_NATIVE_BACKEND && item.kind == GEMINI_CONTENT_PART_KIND
    })
}

fn encode_legacy_assistant_as_text_parts(
    msg: &Message,
    legacy_tool_names: &mut HashMap<String, String>,
    stats: &mut HistoryConversionStats,
) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::new();
    let mut converted_non_text = false;
    for block in &msg.blocks {
        match block {
            Block::Reasoning { text, .. } => {
                // 严禁把非 Gemini 或切通道前的思考伪装成 thought:true 或塞入异源 signature。
                converted_non_text = true;
                if !text.trim().is_empty() {
                    parts.push(json!({
                        "text": format!("[earlier reasoning: {}]", truncate_preview(text, 600))
                    }));
                }
            }
            Block::Text { text } if !text.is_empty() => {
                parts.push(json!({ "text": text }));
            }
            Block::ToolUse {
                call_id,
                name,
                input,
                ..
            } => {
                converted_non_text = true;
                stats.converted_legacy_tool_calls += 1;
                legacy_tool_names.insert(call_id.as_str().to_owned(), name.clone());
                let args_compact = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
                let args_preview = truncate_preview(&args_compact, 600);
                parts.push(json!({
                    "text": format!("[earlier tool call {name}({args_preview})]")
                }));
            }
            _ => {}
        }
    }
    if msg.source != Provenance::CoreSynthetic && (converted_non_text || !msg.blocks.is_empty()) {
        stats.converted_legacy_messages += 1;
        stats.boundary_seq = stats.boundary_seq.max(msg.seq);
    }
    parts
}

fn convert_gemini_messages(
    system_layers: &[String],
    messages: &[Message],
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<(Vec<Value>, Vec<Value>, HistoryConversionStats), ProviderError> {
    let mut system_parts: Vec<Value> = system_layers
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| json!({ "text": s }))
        .collect();

    let mut contents: Vec<Value> = Vec::new();
    let mut stats = HistoryConversionStats::default();

    // 定位最近一次从非 Gemini 原生路径切入网关的边界：最后一个不含原生 parts、且非合成的 Assistant 消息。
    // 该边界及之前的历史全部走纯文本降级，边界之后的当前网关区间必须 100% 原样重放。
    let last_non_gateway_assistant_idx: Option<usize> = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| m.role == Role::Assistant
            && m.complete
            && m.source != Provenance::CoreSynthetic
            && !has_gemini_native_content_parts(m))
        .map(|(idx, _)| idx);

    let mut pending_gemini_calls: HashMap<String, PendingNativeGeminiCall> = HashMap::new();
    let mut legacy_tool_names: HashMap<String, String> = HashMap::new();

    for (idx, msg) in messages.iter().enumerate() {
        let before_switch_boundary =
            last_non_gateway_assistant_idx.is_some_and(|boundary| idx <= boundary);

        match msg.role {
            Role::System => {
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } if !text.is_empty() => {
                            system_parts.push(json!({ "text": text }));
                        }
                        Block::SystemSquash { summary, .. } if !summary.is_empty() => {
                            system_parts.push(json!({ "text": summary }));
                        }
                        _ => {}
                    }
                }
            }
            Role::User => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            parts.push(json!({ "text": text }));
                        }
                        Block::Image { blob, .. } => {
                            let b64 = resolve_image_base64(image_resolver, blob)?;
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": blob.media_type,
                                    "data": b64,
                                }
                            }));
                        }
                        Block::PrefetchedContext { slices } => {
                            for slice in slices {
                                parts.push(json!({
                                    "text": format!(
                                        "[prefetch {}:{}..{} @ {}]\n{}",
                                        slice.path,
                                        slice.start_line,
                                        slice.end_line,
                                        slice.rev_short,
                                        slice.verbatim_lines
                                    ),
                                }));
                            }
                        }
                        Block::SystemSquash { summary, .. } => {
                            parts.push(json!({ "text": summary }));
                        }
                        Block::HarnessNote { source, text } => {
                            parts.push(json!({
                                "text": harness_types::format_harness_note(source, text),
                            }));
                        }
                        Block::ToolResult {
                            call_id,
                            content,
                            is_error,
                            images,
                            ..
                        } => {
                            parts.extend(encode_tool_result_block(
                                call_id,
                                content,
                                *is_error,
                                images,
                                image_resolver,
                                &mut pending_gemini_calls,
                                &legacy_tool_names,
                                &mut stats,
                                msg.seq,
                            )?);
                        }
                        Block::Reasoning { .. } | Block::ToolUse { .. } => {}
                    }
                }
                push_or_merge_content(&mut contents, "user", parts);
            }
            Role::Tool => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    if let Block::ToolResult {
                        call_id,
                        content,
                        is_error,
                        images,
                        ..
                    } = block
                    {
                        parts.extend(encode_tool_result_block(
                            call_id,
                            content,
                            *is_error,
                            images,
                            image_resolver,
                            &mut pending_gemini_calls,
                            &legacy_tool_names,
                            &mut stats,
                            msg.seq,
                        )?);
                    }
                }
                push_or_merge_content(&mut contents, "user", parts);
            }
            Role::Assistant => {
                if before_switch_boundary || !has_gemini_native_content_parts(msg) {
                    let text_parts =
                        encode_legacy_assistant_as_text_parts(msg, &mut legacy_tool_names, &mut stats);
                    push_or_merge_content(&mut contents, "model", text_parts);
                    continue;
                }

                // 网关区间内：100% 原样重放捕获的 Gemini 原生 candidate parts（含 thought、functionCall、thoughtSignature 等）。
                let block_tool_ids: Vec<(String, String)> = msg
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolUse { call_id, name, .. } => {
                            Some((call_id.as_str().to_owned(), name.clone()))
                        }
                        _ => None,
                    })
                    .collect();

                let native_parts: Vec<Value> = msg
                    .native_items
                    .iter()
                    .filter(|item| {
                        item.backend == GEMINI_NATIVE_BACKEND
                            && item.kind == GEMINI_CONTENT_PART_KIND
                    })
                    .map(|item| item.payload.clone())
                    .collect();

                let mut fc_idx = 0usize;
                for part in &native_parts {
                    if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if let Some(id) = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            pending_gemini_calls
                                .entry(id.to_owned())
                                .and_modify(|e| e.remaining_responses += 1)
                                .or_insert(PendingNativeGeminiCall {
                                    tool_name: name,
                                    wire_id: Some(id.to_owned()),
                                    remaining_responses: 1,
                                });
                        } else if let Some((synthetic_id, _)) = block_tool_ids.get(fc_idx) {
                            // 原 Part 无 id：线上 functionCall 保持无 id，配对的 functionResponse 也保持无 id。
                            pending_gemini_calls
                                .entry(synthetic_id.clone())
                                .and_modify(|e| e.remaining_responses += 1)
                                .or_insert(PendingNativeGeminiCall {
                                    tool_name: name,
                                    wire_id: None,
                                    remaining_responses: 1,
                                });
                        }
                        fc_idx += 1;
                    }
                }
                let native_parts = coalesce_gemini_parts(native_parts);
                push_or_merge_content(&mut contents, "model", native_parts);
            }
        }
    }

    Ok((system_parts, contents, stats))
}

#[allow(clippy::too_many_arguments)]
fn encode_tool_result_block(
    call_id: &CallId,
    content: &str,
    is_error: bool,
    images: &[harness_types::ToolImage],
    image_resolver: Option<&dyn ImageResolver>,
    pending_gemini_calls: &mut HashMap<String, PendingNativeGeminiCall>,
    legacy_tool_names: &HashMap<String, String>,
    stats: &mut HistoryConversionStats,
    msg_seq: u64,
) -> Result<Vec<Value>, ProviderError> {
    if let Some(entry) = pending_gemini_calls.get_mut(call_id.as_str()) {
        if entry.remaining_responses > 0 {
            entry.remaining_responses -= 1;
            let tool_name = entry.tool_name.clone();
            let wire_id = entry.wire_id.clone();
            return build_native_tool_result_parts(
                &tool_name,
                wire_id.as_deref(),
                content,
                is_error,
                images,
                image_resolver,
            );
        }
    }

    // 若属于切通道前的旧工具调用结果，成对转为普通文本；若是找不到对应 functionCall 的孤儿结果，也降级为文本避免上游 400。
    if let Some(legacy_name) = legacy_tool_names.get(call_id.as_str()) {
        build_plain_text_tool_result_parts(legacy_name, content, is_error, images, image_resolver)
    } else {
        stats.unmatched_tool_results += 1;
        stats.boundary_seq = stats.boundary_seq.max(msg_seq);
        build_plain_text_tool_result_parts(
            call_id.as_str(),
            content,
            is_error,
            images,
            image_resolver,
        )
    }
}

/// 解析 Google / AGY-Gateway JSON 错误对象，保留 HTTP 状态码、Google status、details[].reason 与 message。
/// Parse Google / AGY-gateway JSON error envelopes preserving HTTP status, status code, details[].reason, and message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiErrorInfo {
    pub http_status: Option<u16>,
    pub google_code: Option<u16>,
    pub google_status: Option<String>,
    pub reasons: Vec<String>,
    pub domain: Option<String>,
    pub message: String,
}

pub fn extract_gemini_error_info(http_status: Option<u16>, err_obj: &Value) -> GeminiErrorInfo {
    let target = err_obj.get("error").unwrap_or(err_obj);
    let google_code = target
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|n| u16::try_from(n).ok());
    let google_status = target
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let message = target
        .get("message")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Gemini request failed")
        .to_owned();

    let mut reasons = Vec::new();
    let mut domain = None;
    if let Some(details) = target.get("details").and_then(Value::as_array) {
        for d in details {
            if let Some(r) = d
                .get("reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !reasons.iter().any(|existing| existing == r) {
                    reasons.push(r.to_owned());
                }
            }
            if domain.is_none() {
                domain = d
                    .get("domain")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        }
    }

    GeminiErrorInfo {
        http_status,
        google_code,
        google_status,
        reasons,
        domain,
        message,
    }
}

impl GeminiErrorInfo {
    pub fn format_summary(&self, prefix: &str) -> String {
        let code_part = match (self.http_status, self.google_code) {
            (Some(http), Some(gc)) if http != gc => format!("HTTP {http} (code={gc})"),
            (Some(http), _) => format!("HTTP {http}"),
            (None, Some(gc)) => format!("code {gc}"),
            (None, None) => "error".to_owned(),
        };
        let status_part = self
            .google_status
            .as_deref()
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        let reason_part = if self.reasons.is_empty() {
            String::new()
        } else {
            format!(" [{}]", self.reasons.join(","))
        };
        format!("{prefix} {code_part}{status_part}{reason_part}: {}", self.message)
    }

    fn has_reason(&self, expected: &str) -> bool {
        self.reasons.iter().any(|r| r == expected)
    }
}

/// 将流开始前的 HTTP 非 2xx 失败分类为 `ProviderError`，完整保留 HTTP 状态与 Google JSON 错误原因。
/// Classify pre-stream HTTP failures while retaining HTTP status and Google `error.details[].reason`.
pub fn classify_gemini_http_failure(
    failure: HttpStatusFailure,
) -> (ProviderError, bool, Option<u64>) {
    let inferred_retry_after = failure.retry_after_ms.or_else(|| {
        let now = chrono::Utc::now().timestamp_millis();
        crate::quota_reset::quota_reset_from_message(&failure.body, now)
            .and_then(|at| at.checked_sub(now))
            .filter(|d| *d > 0)
            .map(|d| d as u64)
    });
    if let Ok(parsed) = serde_json::from_str::<Value>(&failure.body) {
        if parsed.get("error").is_some() {
            let info = extract_gemini_error_info(Some(failure.status), &parsed);
            let formatted = info.format_summary("Gemini gateway");
            return classify_parsed_gemini_error(failure.status, &info, formatted, inferred_retry_after);
        }
    }

    let trimmed = failure.body.trim();
    let snippet: String = if trimmed.chars().count() <= 400 {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(400).collect();
        format!("{head}...")
    };
    let msg = format!("Gemini gateway HTTP {}: {snippet}", failure.status);
    match failure.status {
        401 | 403 => (ProviderError::AuthRequired { message: msg }, false, None),
        429 => (
            ProviderError::RateLimited {
                message: msg,
                retry_after_ms: inferred_retry_after,
            },
            true,
            inferred_retry_after,
        ),
        s if s >= 500 => (
            ProviderError::Transport {
                message: msg,
                retryable: true,
            },
            true,
            failure.retry_after_ms,
        ),
        _ => (ProviderError::Protocol { message: msg }, false, None),
    }
}

fn classify_parsed_gemini_error(
    effective_status: u16,
    info: &GeminiErrorInfo,
    formatted: String,
    retry_after_ms: Option<u64>,
) -> (ProviderError, bool, Option<u64>) {
    let gstatus = info.google_status.as_deref().unwrap_or_default();
    if matches!(effective_status, 401 | 403)
        || matches!(gstatus, "UNAUTHENTICATED" | "PERMISSION_DENIED")
    {
        return (
            ProviderError::AuthRequired { message: formatted },
            false,
            None,
        );
    }
    if effective_status == 429 || gstatus == "RESOURCE_EXHAUSTED" || info.has_reason("BUSY") {
        return (
            ProviderError::RateLimited {
                message: formatted,
                retry_after_ms,
            },
            true,
            retry_after_ms,
        );
    }
    if effective_status >= 500
        || matches!(gstatus, "UNAVAILABLE" | "DEADLINE_EXCEEDED" | "INTERNAL")
        || info.has_reason("AGY_NO_REQUEST")
        || info.has_reason("AGY_TIMEOUT")
        || info.has_reason("AGY_SPAWN_FAILED")
        || info.has_reason("UPSTREAM_CONNECTION_ERROR")
        || info.has_reason("UPSTREAM_STREAM_ERROR")
        || info.has_reason("UPSTREAM_EMPTY")
        || info.has_reason("UPSTREAM_REJECTED")
    {
        let retryable = !info.has_reason("AGY_SPAWN_FAILED");
        return (
            ProviderError::Transport {
                message: formatted,
                retryable,
            },
            retryable,
            retry_after_ms,
        );
    }
    (
        ProviderError::Protocol { message: formatted },
        false,
        None,
    )
}

async fn post_gemini_sse_with_retry(
    transport: &Arc<dyn HttpTransport>,
    req: HttpRequestSpec,
    policy: &RetryPolicy,
    cancel: CancellationToken,
) -> Result<crate::stream::HttpSseResponse, ProviderError> {
    post_gemini_sse_with_retry_inner(transport, req, policy, cancel, true).await
}

/// 本地 AGY 网关上游响应头超时跨重试累计时间预算：单次网关超时为 300s，允许至多重试 1 次（总计至多 2 次尝试），避免连续 3 次 300s 空等 15 分钟。
/// Cumulative retry budget for upstream response-header timeouts via local AGY gateway (300s per attempt => at most 1 retry / 2 attempts).
const MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL: Duration = Duration::from_secs(420);

fn is_upstream_header_timeout(err: &ProviderError) -> bool {
    match err {
        ProviderError::Transport { message, .. } => {
            let lower = message.to_ascii_lowercase();
            lower.contains("timeout awaiting response headers")
                || lower.contains("no response headers after ")
                || lower.contains("agy_timeout")
                || lower.contains("timed out waiting for gemini")
        }
        _ => false,
    }
}

async fn post_gemini_sse_with_retry_inner(
    transport: &Arc<dyn HttpTransport>,
    req: HttpRequestSpec,
    policy: &RetryPolicy,
    cancel: CancellationToken,
    retry_rate_limit: bool,
) -> Result<crate::stream::HttpSseResponse, ProviderError> {
    let mut attempt: u32 = 0;
    let mut header_timeout_elapsed = Duration::ZERO;
    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let attempt_started = tokio::time::Instant::now();
        match transport.post_sse(req.clone(), cancel.clone()).await {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                let (mapped, mut retryable, retry_after_ms) = match err {
                    HttpTransportError::Status(failure) => classify_gemini_http_failure(failure),
                    HttpTransportError::Transport { message, retryable } => (
                        ProviderError::Transport {
                            message: format!("Gemini gateway transport error: {message}"),
                            retryable,
                        },
                        retryable,
                        None,
                    ),
                    HttpTransportError::Cancelled => (ProviderError::Cancelled, false, None),
                };
                if !retry_rate_limit
                    && matches!(mapped, ProviderError::RateLimited { ref message, .. } if !message.contains("[BUSY]"))
                {
                    retryable = false;
                }
                if is_upstream_header_timeout(&mapped) {
                    header_timeout_elapsed = header_timeout_elapsed
                        .saturating_add(attempt_started.elapsed());
                    if header_timeout_elapsed >= MAX_AGY_HEADER_TIMEOUT_RETRY_TOTAL {
                        return Err(mapped);
                    }
                }
                if !retryable || attempt >= policy.max_retries {
                    return Err(mapped);
                }
                let delay = policy.delay_for_attempt(attempt, retry_after_ms);
                attempt += 1;
                crate::stream::notify_retry(crate::stream::RetryNotice {
                    attempt,
                    max_retries: policy.max_retries,
                    delay_ms: delay.as_millis().min(u64::MAX as u128) as u64,
                    reason: crate::stream::compact_retry_reason(&mapped),
                });
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

async fn post_gemini_sse_with_agy_accounts(
    transport: &Arc<dyn HttpTransport>,
    base_spec: HttpRequestSpec,
    policy: &RetryPolicy,
    accounts: &Arc<crate::agy_accounts::AgyAccountSession>,
    cancel: CancellationToken,
) -> Result<(crate::stream::HttpSseResponse, HttpRequestSpec), ProviderError> {
    let Some(mut account) = accounts.select_account()? else {
        let resp = post_gemini_sse_with_retry(transport, base_spec.clone(), policy, cancel).await?;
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
        spec.headers
            .push(("x-harness-agy-account".to_owned(), account.slot.clone()));

        match post_gemini_sse_with_retry_inner(transport, spec.clone(), policy, cancel.clone(), false).await {
            Ok(resp) => {
                accounts.record_success(&account.key);
                return Ok((resp, spec));
            }
            Err(ProviderError::RateLimited { message, retry_after_ms })
                if message.contains("[BUSY]") =>
            {
                // Local gateway BUSY is not an upstream account quota error; never poison account cooldowns.
                return Err(ProviderError::RateLimited {
                    message,
                    retry_after_ms,
                });
            }
            Err(ProviderError::RateLimited { message, retry_after_ms }) => {
                let now = chrono::Utc::now().timestamp_millis();
                let reset_at_ms = crate::quota_reset::quota_reset_from_message(&message, now)
                    .or_else(|| retry_after_ms.map(|ms| now.saturating_add(ms.min(i64::MAX as u64) as i64)));
                match accounts.handle_rate_limit(&account.key, reset_at_ms, &message) {
                    crate::agy_accounts::AgyRotateOutcome::Rotated(next)
                        if !attempted.contains(&next.key) =>
                    {
                        account = next;
                        continue;
                    }
                    crate::agy_accounts::AgyRotateOutcome::Rotated(_) => {
                        return Err(ProviderError::RateLimited {
                            message,
                            retry_after_ms,
                        });
                    }
                    crate::agy_accounts::AgyRotateOutcome::NoAlternate(err) => {
                        return Err(err);
                    }
                }
            }
            Err(ProviderError::AuthRequired { message }) => {
                match accounts.handle_auth_failure(&account.key, &message) {
                    crate::agy_accounts::AgyRotateOutcome::Rotated(next)
                        if !attempted.contains(&next.key) =>
                    {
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

/// 将 Gemini `usageMetadata` 换算为 Harness `TokenUsage`。
/// Convert Gemini `usageMetadata` into `TokenUsage`:
/// - `input_tokens = promptTokenCount - cachedContentTokenCount` (saturating)
/// - `cache_read_tokens = cachedContentTokenCount`
/// - `output_tokens = candidatesTokenCount + thoughtsTokenCount`
/// - `reasoning_tokens = thoughtsTokenCount` (subset of `output_tokens`, not double-counted)
pub fn parse_gemini_usage(usage_meta: &Value, quota_bucket_id: &QuotaBucketId) -> TokenUsage {
    let prompt_tokens = usage_meta
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = usage_meta
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let uncached_input = prompt_tokens.saturating_sub(cache_read_tokens);
    let candidates_tokens = usage_meta
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let thoughts_tokens = usage_meta.get("thoughtsTokenCount").and_then(Value::as_u64);
    let output_tokens = candidates_tokens.saturating_add(thoughts_tokens.unwrap_or(0));

    TokenUsage {
        input_tokens: uncached_input,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens: 0,
        reasoning_tokens: thoughts_tokens,
        cache_write_known: false,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: Some(quota_bucket_id.clone()),
    }
}

#[derive(Clone, Debug)]
struct PendingGeminiToolCall {
    call_id: CallId,
    name: String,
    input: Value,
}

/// Gemini 原生 SSE 流解码器（无 `[DONE]`，以 `finishReason` + 正常 EOF 收尾；流中错误事件立即判败）。
/// Stateful decoder for Gemini `:streamGenerateContent?alt=sse` streams.
fn next_stream_call_nonce() -> String {
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut rnd = [0u8; 4];
    if getrandom::getrandom(&mut rnd).is_ok() {
        format!("{:08x}{:04x}", u32::from_be_bytes(rnd), (seq & 0xFFFF) as u16)
    } else {
        format!("{seq:012x}")
    }
}

pub struct GeminiNativeStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    call_nonce: String,
    saw_any_event: bool,
    emitted_actual_model: bool,
    captured_parts: Vec<Value>,
    pending_tool_calls: Vec<PendingGeminiToolCall>,
    next_synthetic_call_index: usize,
    finish_reason: Option<String>,
    latest_usage: Option<TokenUsage>,
}

impl GeminiNativeStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self::with_call_nonce(quota_bucket_id, next_stream_call_nonce())
    }

    pub fn with_call_nonce(quota_bucket_id: QuotaBucketId, call_nonce: impl Into<String>) -> Self {
        Self {
            quota_bucket_id,
            call_nonce: call_nonce.into(),
            saw_any_event: false,
            emitted_actual_model: false,
            captured_parts: Vec::new(),
            pending_tool_calls: Vec::new(),
            next_synthetic_call_index: 0,
            finish_reason: None,
            latest_usage: None,
        }
    }
}

fn map_gemini_finish_reason(native: Option<&str>, has_tool_calls: bool) -> String {
    if has_tool_calls && matches!(native, Some("STOP") | None) {
        return "tool_calls".to_owned();
    }
    match native {
        Some("STOP") => "stop".to_owned(),
        Some("MAX_TOKENS") => "length".to_owned(),
        Some(other) if !other.is_empty() => other.to_ascii_lowercase(),
        _ => "stop".to_owned(),
    }
}

impl SseEventDecoder for GeminiNativeStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(trimmed).map_err(|err| ProviderError::Protocol {
            message: format!("invalid Gemini SSE JSON: {err}"),
        })?;
        self.saw_any_event = true;

        if let Some(err_obj) = val.get("error") {
            if !err_obj.is_null() {
                let info = extract_gemini_error_info(None, &val);
                let status = info.google_code.unwrap_or(502);
                let formatted = info.format_summary("Gemini SSE");
                let (mapped, _, _) = classify_parsed_gemini_error(status, &info, formatted, None);
                return Err(mapped);
            }
        }

        if let Some(block_reason) = val
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(ProviderError::Protocol {
                message: format!("Gemini prompt blocked: {block_reason}"),
            });
        }

        let mut out = Vec::new();

        if !self.emitted_actual_model {
            if let Some(model_ver) = val
                .get("modelVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.emitted_actual_model = true;
                out.push(ModelEvent::NativeItemCaptured {
                    item: NativeItem {
                        backend: GEMINI_NATIVE_BACKEND.to_owned(),
                        kind: "actual_model".to_owned(),
                        payload: json!({ "model": model_ver }),
                    },
                });
            }
        }

        if let Some(usage_meta) = val.get("usageMetadata") {
            if usage_meta.is_object() {
                self.latest_usage = Some(parse_gemini_usage(usage_meta, &self.quota_bucket_id));
            }
        }

        if let Some(candidates) = val.get("candidates").and_then(Value::as_array) {
            let primary = candidates
                .iter()
                .find(|c| c.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
                .or_else(|| candidates.first());

            if let Some(cand) = primary {
                if let Some(fr) = cand
                    .get("finishReason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.finish_reason = Some(fr.to_owned());
                }

                if let Some(parts) = cand
                    .pointer("/content/parts")
                    .and_then(Value::as_array)
                {
                    for part in parts {
                        // 原样保存完整 Part（含 thoughtSignature、thought、functionCall、inlineData 等未知字段），
                        // 同时合并相邻同类无签名文本/思考块以减少历史与存储膨胀。
                        push_coalesced_part(&mut self.captured_parts, part.clone());

                        let is_thought = part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);

                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                if is_thought {
                                    out.push(ModelEvent::ReasoningDelta {
                                        text: text.to_owned(),
                                    });
                                } else {
                                    out.push(ModelEvent::TextDelta {
                                        text: text.to_owned(),
                                    });
                                }
                            }
                        }

                        if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                            let name = fc
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| ProviderError::Protocol {
                                    message: "Gemini functionCall missing tool name".to_owned(),
                                })?
                                .to_owned();
                            let call_id = match fc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                Some(id) => CallId::new(id),
                                None => {
                                    let idx = self.next_synthetic_call_index;
                                    self.next_synthetic_call_index += 1;
                                    CallId::new(format!("gemini_call_{}_{idx}", self.call_nonce))
                                }
                            };
                            let args = fc
                                .get("args")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            self.pending_tool_calls.push(PendingGeminiToolCall {
                                call_id,
                                name,
                                input: args,
                            });
                        }
                    }
                }
            }
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if !self.saw_any_event {
            return Err(ProviderError::Transport {
                message: "Gemini SSE stream ended with no events".to_owned(),
                retryable: true,
            });
        }
        let Some(native_finish) = self.finish_reason.clone() else {
            // S2: 未收到 finishReason 即断流视为提前截断，严禁刷新未确认工具调用。
            // 若存在未确认工具调用则按协议错误拒绝；纯文本/思考半途断流归类为可重试传输中断。
            self.captured_parts.clear();
            let had_pending_calls = !self.pending_tool_calls.is_empty();
            self.pending_tool_calls.clear();
            if had_pending_calls {
                return Err(ProviderError::Protocol {
                    message: "premature Gemini SSE EOF before candidate finishReason".to_owned(),
                });
            }
            return Err(ProviderError::Transport {
                message: "premature Gemini SSE EOF before candidate finishReason".to_owned(),
                retryable: true,
            });
        };

        if native_finish == "MALFORMED_FUNCTION_CALL" {
            self.captured_parts.clear();
            self.pending_tool_calls.clear();
            return Err(ProviderError::Protocol {
                message: "Gemini finished with MALFORMED_FUNCTION_CALL".to_owned(),
            });
        }

        let mut out = Vec::new();
        for part in std::mem::take(&mut self.captured_parts) {
            out.push(ModelEvent::NativeItemCaptured {
                item: NativeItem {
                    backend: GEMINI_NATIVE_BACKEND.to_owned(),
                    kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                    payload: part,
                },
            });
        }

        let calls = std::mem::take(&mut self.pending_tool_calls);
        let has_tool_calls = !calls.is_empty();
        for tc in calls {
            out.push(ModelEvent::ToolCall {
                call_id: tc.call_id,
                name: tc.name,
                input: tc.input,
            });
        }

        if let Some(usage) = self.latest_usage.take() {
            out.push(ModelEvent::Usage { usage });
        }

        out.push(ModelEvent::Finished {
            finish_reason: map_gemini_finish_reason(Some(&native_finish), has_tool_calls),
            native_finish_reason: Some(native_finish),
        });

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::sse_bytes_to_model_stream_with_idle_timeout;
    use bytes::Bytes;
    use harness_types::{
        DeviceId, MessageId, Provenance, ProviderId, RunId, SessionId, StepId, Tier,
    };
    use std::collections::VecDeque;
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;
    use std::task::{Context, Poll};

    struct VecChunkStream(VecDeque<Result<Bytes, ProviderError>>);
    impl futures_core::Stream for VecChunkStream {
        type Item = Result<Bytes, ProviderError>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    async fn next_event(stream: &mut ModelStream) -> Option<Result<ModelEvent, ProviderError>> {
        poll_fn(|cx| stream.as_mut().poll_next(cx)).await
    }

    fn sample_message(
        id: &str,
        seq: u64,
        role: Role,
        blocks: Vec<Block>,
        native_items: Vec<NativeItem>,
    ) -> Message {
        Message {
            id: MessageId::new(id),
            seq,
            role,
            blocks,
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: match role {
                Role::Assistant => Provenance::Model {
                    provider_id: ProviderId::new("agy"),
                    model_id: "gemini-4-hydrogen".to_owned(),
                    tier: Tier::Med,
                },
                _ => Provenance::User {
                    device_id: DeviceId::new("dev-1"),
                },
            },
            is_pinned: false,
            complete: true,
            native_items,
        }
    }

    fn sample_prepared(
        model_id: &str,
        thinking: ThinkingLevel,
        messages: Vec<Message>,
        tools_schema: Value,
    ) -> PreparedRequest {
        PreparedRequest {
            session_id: SessionId::new("sess-1"),
            run_id: RunId::new("run-1"),
            step_id: StepId::new("step-1"),
            provider_id: ProviderId::new("agy"),
            model_id: model_id.to_owned(),
            tier: Tier::Med,
            thinking,
            quota_bucket_id: QuotaBucketId::new("agy:gemini"),
            system_layers: vec![
                "Layer 1 instructions".to_owned(),
                "Layer 2 rules".to_owned(),
            ],
            messages,
            tools_schema,
            max_output_tokens: 16_384,
        }
    }

    #[test]
    fn model_and_thinking_mapping_and_no_output_cap() {
        assert_eq!(
            normalize_gemini_model_id("gemini-4-hydrogen-low"),
            "gemini-4-hydrogen"
        );
        assert_eq!(
            normalize_gemini_model_id("gemini-4-carbon-high"),
            "gemini-4-carbon"
        );
        assert_eq!(
            normalize_gemini_model_id("gemini-4-neon-medium"),
            "gemini-4-neon"
        );
        assert_eq!(
            normalize_gemini_model_id("gemini-4-neon"),
            "gemini-4-neon"
        );
        assert_eq!(normalize_gemini_model_id("gemini-helium-xhigh"), "gemini-helium");
        assert_eq!(
            normalize_gemini_model_id("gemini-pro-orchestrator-neon"),
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            resolve_gemini_stream_endpoint("http://127.0.0.1:8790/", "gemini-4-carbon"),
            "http://127.0.0.1:8790/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
        );

        let cfg = GeminiNativeConfig::agy_gateway();
        let provider = GeminiNativeProvider::new(cfg.clone());
        assert!(!provider.capabilities().can_strip_thinking_in_window);
        assert!(!provider.capabilities().can_strip_thinking_mid_tool_loop);
        assert!(!provider.capabilities().reports_cache_write);

        for (level, expected) in [
            (ThinkingLevel::Off, "MINIMAL"),
            (ThinkingLevel::Low, "LOW"),
            (ThinkingLevel::Medium, "MEDIUM"),
            (ThinkingLevel::High, "HIGH"),
            (ThinkingLevel::XHigh, "HIGH"),
            (ThinkingLevel::Max, "HIGH"),
        ] {
            let req = sample_prepared(
                "gemini-4-carbon-high",
                level,
                vec![sample_message(
                    "m1",
                    1,
                    Role::User,
                    vec![Block::Text {
                        text: "hello".to_owned(),
                    }],
                    Vec::new(),
                )],
                json!({
                    "mode": "compact_2",
                    "tools": [{
                        "name": "run_code",
                        "description": "Execute JS sandbox",
                        "parameters": {
                            "$schema": "https://json-schema.org/draft/2020-12/schema",
                            "type": "object",
                            "properties": { "code": { "type": "string" } },
                            "required": ["code"]
                        }
                    }]
                }),
            );
            let wire = provider.prepare(req).unwrap();
            assert_eq!(wire.model_id, "gemini-4-carbon");
            assert_eq!(
                wire.payload
                    .pointer("/generationConfig/thinkingConfig/thinkingLevel"),
                Some(&json!(expected))
            );
            // 严禁附加任何输出 token 上限字段
            assert!(wire.payload.get("maxOutputTokens").is_none());
            assert!(wire.payload.get("max_output_tokens").is_none());
            assert!(wire.payload.pointer("/generationConfig/maxOutputTokens").is_none());
            assert_eq!(
                wire.payload.pointer("/systemInstruction/parts"),
                Some(&json!([
                    { "text": "Layer 1 instructions" },
                    { "text": "Layer 2 rules" }
                ]))
            );
            assert_eq!(
                wire.payload
                    .pointer("/tools/0/functionDeclarations/0/name"),
                Some(&json!("run_code"))
            );
            assert!(wire
                .payload
                .pointer("/tools/0/functionDeclarations/0/parametersJsonSchema/$schema")
                .is_some());
            assert!(wire
                .payload
                .pointer("/tools/0/functionDeclarations/0/parameters")
                .is_none());
            assert_eq!(
                wire.payload
                    .pointer("/toolConfig/functionCallingConfig/mode"),
                Some(&json!("AUTO"))
            );
        }
    }

    #[tokio::test]
    async fn sse_multi_chunk_decode_and_signature_roundtrip_replay() {
        let chunk_a = concat!(
            "data: {\"modelVersion\":\"gemini-4-hydrogen-001\",\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Thinking step 1...\",\"thought\":true,\"thoughtSignature\":\"sig_thought_1\"}]}}]}\r\n\r\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Let me check.\"},{\"functionCall\":{\"id\":\"call_abc_1\",\"name\":\"probe\",\"args\":{\"value\":815}},\"thoughtSignature\":\"sig_fc_opaque_99\"}]}}]}\n\n"
        );
        let chunk_b = "data: {\"candidates\":[{\"index\":0,\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[]}}],\"usageMetadata\":{\"promptTokenCount\":1500,\"cachedContentTokenCount\":1200,\"candidatesTokenCount\":30,\"thoughtsTokenCount\":45,\"totalTokenCount\":1575}}\n\n";

        // 切分在任意字节边界测试流式重组
        let full = format!("{chunk_a}{chunk_b}");
        let split_at = 93;
        let stream: crate::stream::ByteChunkStream = Box::pin(VecChunkStream(VecDeque::from(vec![
            Ok(Bytes::copy_from_slice(&full.as_bytes()[..split_at])),
            Ok(Bytes::copy_from_slice(&full.as_bytes()[split_at..])),
        ])));

        let decoder = GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini"));
        let mut model_stream = sse_bytes_to_model_stream_with_idle_timeout(
            stream,
            decoder,
            CancellationToken::new(),
            Duration::from_secs(5),
        );

        let mut reasoning = String::new();
        let mut text = String::new();
        let mut native_items = Vec::new();
        let mut tool_calls = Vec::new();
        let mut final_usage = None;
        let mut finish = None;

        while let Some(ev) = next_event(&mut model_stream).await {
            match ev.expect("stream event should succeed") {
                ModelEvent::ReasoningDelta { text: t } => reasoning.push_str(&t),
                ModelEvent::TextDelta { text: t } => text.push_str(&t),
                ModelEvent::NativeItemCaptured { item } => native_items.push(item),
                ModelEvent::ToolCall {
                    call_id,
                    name,
                    input,
                } => tool_calls.push((call_id, name, input)),
                ModelEvent::Usage { usage } => final_usage = Some(usage),
                ModelEvent::Finished {
                    finish_reason,
                    native_finish_reason,
                } => finish = Some((finish_reason, native_finish_reason)),
                ModelEvent::PartialUsage { .. } | ModelEvent::ContextSnapshot { .. } | ModelEvent::RequestCacheUsage { .. } | ModelEvent::ThinkingProgress { .. } => {}
            }
        }

        assert_eq!(reasoning, "Thinking step 1...");
        assert_eq!(text, "Let me check.");
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].0.as_str(), "call_abc_1");
        assert_eq!(tool_calls[0].1, "probe");
        assert_eq!(tool_calls[0].2, json!({ "value": 815 }));
        assert_eq!(
            finish,
            Some(("tool_calls".to_owned(), Some("STOP".to_owned())))
        );

        let usage = final_usage.expect("usage emitted");
        assert_eq!(usage.input_tokens, 300); // 1500 - 1200
        assert_eq!(usage.cache_read_tokens, 1200);
        assert_eq!(usage.output_tokens, 75); // 30 + 45 (not double counted)
        assert_eq!(usage.reasoning_tokens, Some(45));
        assert!(!usage.cache_write_known);
        assert_eq!(usage.cache_write_tokens, 0);
        assert_eq!(usage.quota_bucket_id, Some(QuotaBucketId::new("agy:gemini")));

        // 构造下一轮对话（持久化并重放 assistant native_items + ToolResult + 新用户轮）
        let assistant_msg = sample_message(
            "m2",
            2,
            Role::Assistant,
            vec![
                Block::Reasoning {
                    text: reasoning,
                    signature: None,
                },
                Block::Text { text },
                Block::ToolUse {
                    call_id: tool_calls[0].0.clone(),
                    name: tool_calls[0].1.clone(),
                    input: tool_calls[0].2.clone(),
                    rationale: None,
                },
            ],
            native_items,
        );
        // 测试 JSON 序列化往返以验证持久化兼容性
        let persisted_assistant: Message =
            serde_json::from_str(&serde_json::to_string(&assistant_msg).unwrap()).unwrap();

        let tool_msg = sample_message(
            "m3",
            3,
            Role::Tool,
            vec![Block::ToolResult {
                images: Vec::new(),
                call_id: CallId::new("call_abc_1"),
                content: "{\"value\":815}".to_owned(),
                is_error: false,
                artifact_ref: None,
            }],
            Vec::new(),
        );
        let note_msg = sample_message(
            "m4",
            4,
            Role::User,
            vec![Block::HarnessNote {
                source: "gate".to_owned(),
                text: "proceed".to_owned(),
            }],
            Vec::new(),
        );

        let req2 = sample_prepared(
            "gemini-4-hydrogen",
            ThinkingLevel::Low,
            vec![
                sample_message(
                    "m1",
                    1,
                    Role::User,
                    vec![Block::Text {
                        text: "Run probe 815".to_owned(),
                    }],
                    Vec::new(),
                ),
                persisted_assistant,
                tool_msg,
                note_msg,
            ],
            json!([]),
        );
        let payload2 = build_gemini_native_payload(&req2, &GeminiNativeConfig::agy_gateway()).unwrap();
        let contents = payload2["contents"].as_array().unwrap();
        // user -> model -> user(纯 functionResponse) -> user(HarnessNote)
        // Gemini 4 拒绝在同一个 user Content 中将 functionResponse 与后续 text 合并，必须保持独立 turn。
        assert_eq!(contents.len(), 4);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(
            contents[1]["parts"],
            json!([
                {
                    "text": "Thinking step 1...",
                    "thought": true,
                    "thoughtSignature": "sig_thought_1"
                },
                {
                    "text": "Let me check."
                },
                {
                    "functionCall": {
                        "id": "call_abc_1",
                        "name": "probe",
                        "args": { "value": 815 }
                    },
                    "thoughtSignature": "sig_fc_opaque_99"
                }
            ])
        );
        assert_eq!(contents[2]["role"], "user");
        assert_eq!(
            contents[2]["parts"],
            json!([{
                "functionResponse": {
                    "id": "call_abc_1",
                    "name": "probe",
                    "response": { "value": 815 }
                }
            }])
        );
        assert_eq!(contents[3]["role"], "user");
        assert!(contents[3]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<harness_note source=\"gate\">"));
    }

    #[tokio::test]
    async fn sse_error_event_and_premature_eof_fail_cleanly() {
        // 1. 流已开始后收到错误 SSE 事件再 EOF 必须判败并保留 Google 错误原因
        let err_sse = "data: {\"error\":{\"code\":504,\"message\":\"No completed Gemini response before deadline\",\"status\":\"UNAVAILABLE\",\"details\":[{\"@type\":\"type.googleapis.com/google.rpc.ErrorInfo\",\"reason\":\"AGY_TIMEOUT\",\"domain\":\"harness.agy-gateway\"}]}}\n\n";
        let stream: crate::stream::ByteChunkStream =
            Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(err_sse))])));
        let mut model_stream = sse_bytes_to_model_stream_with_idle_timeout(
            stream,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let first = next_event(&mut model_stream).await.unwrap();
        let err = first.expect_err("error SSE event must fail");
        let msg = err.to_string();
        assert!(msg.contains("504"), "{msg}");
        assert!(msg.contains("UNAVAILABLE"), "{msg}");
        assert!(msg.contains("AGY_TIMEOUT"), "{msg}");

        // 2. 提前断流（未收到 finishReason）不得刷新未确认工具调用
        let truncated_sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"c1\",\"name\":\"probe\",\"args\":{}}}]}}]}\n\n";
        let stream2: crate::stream::ByteChunkStream = Box::pin(VecChunkStream(VecDeque::from(vec![
            Ok(Bytes::from(truncated_sse)),
        ])));
        let mut model_stream2 = sse_bytes_to_model_stream_with_idle_timeout(
            stream2,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let mut events = Vec::new();
        while let Some(item) = next_event(&mut model_stream2).await {
            events.push(item);
        }
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, Ok(ModelEvent::ToolCall { .. }))),
            "unconfirmed tool call must not flush on premature EOF"
        );
        assert!(matches!(events.last(), Some(Err(ProviderError::Protocol { .. }))));
    }

    #[test]
    fn http_error_mapping_preserves_status_and_google_reason_codes() {
        let make_err = |status: u16, gstatus: &str, reason: &str, message: &str| HttpStatusFailure {
            status,
            retry_after_ms: None,
            body: json!({
                "error": {
                    "code": status,
                    "message": message,
                    "status": gstatus,
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": reason,
                        "domain": "harness.agy-gateway"
                    }]
                }
            })
            .to_string(),
        };

        let (e_contents, retry1, _) = classify_gemini_http_failure(make_err(
            400,
            "INVALID_ARGUMENT",
            "INVALID_CONTENTS",
            "contents must be an array",
        ));
        assert!(!retry1);
        assert!(matches!(e_contents, ProviderError::Protocol { .. }));
        assert!(e_contents.to_string().contains("HTTP 400"));
        assert!(e_contents.to_string().contains("INVALID_CONTENTS"));

        let (e_model, retry2, _) = classify_gemini_http_failure(make_err(
            400,
            "INVALID_ARGUMENT",
            "UNSUPPORTED_MODEL",
            "Use a Gemini 4 model from agy models",
        ));
        assert!(!retry2);
        assert!(e_model.to_string().contains("UNSUPPORTED_MODEL"));

        let (e_busy, retry3, _) =
            classify_gemini_http_failure(make_err(429, "RESOURCE_EXHAUSTED", "BUSY", "Gateway is busy"));
        assert!(retry3);
        assert!(matches!(e_busy, ProviderError::RateLimited { .. }));
        assert!(e_busy.to_string().contains("HTTP 429"));
        assert!(e_busy.to_string().contains("BUSY"));

        let (e_noreq, _, _) = classify_gemini_http_failure(make_err(
            502,
            "UNAVAILABLE",
            "AGY_NO_REQUEST",
            "agy exited before sending a generation request",
        ));
        assert!(matches!(e_noreq, ProviderError::Transport { .. }));
        assert!(e_noreq.to_string().contains("HTTP 502"));
        assert!(e_noreq.to_string().contains("AGY_NO_REQUEST"));
    }

    #[tokio::test]
    async fn cancellation_drops_http_stream_immediately() {
        struct DropTracker(Arc<AtomicUsize>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        struct PendingWithDrop(#[allow(dead_code)] DropTracker);
        impl futures_core::Stream for PendingWithDrop {
            type Item = Result<Bytes, ProviderError>;
            fn poll_next(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                std::task::Poll::Pending
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let dropped_clone = Arc::clone(&dropped);
        let cancel = CancellationToken::new();
        let mut stream = sse_bytes_to_model_stream_with_idle_timeout(
            Box::pin(PendingWithDrop(DropTracker(dropped_clone))),
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            cancel.clone(),
            Duration::from_secs(30),
        );

        cancel.cancel();
        let res = next_event(&mut stream).await;
        assert_eq!(res, Some(Err(ProviderError::Cancelled)));
        // 即使尚未 drop ModelStream，底层 HTTP 字节流也已在取消瞬间释放断开连接
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        drop(stream);
    }

    #[test]
    fn route_switch_off_to_on_converts_pre_switch_history_to_text_while_preserving_gateway_turns() {
        // 切换前（非 Gemini 原生，带异源 signature 与旧 ToolUse/ToolResult）
        let pre_user = sample_message(
            "u_pre",
            1,
            Role::User,
            vec![Block::Text {
                text: "Read config first".to_owned(),
            }],
            Vec::new(),
        );
        let pre_assistant = sample_message(
            "a_pre",
            2,
            Role::Assistant,
            vec![
                Block::Reasoning {
                    text: "Anthropic internal thought".to_owned(),
                    signature: Some("anthropic_foreign_sig_do_not_send".to_owned()),
                },
                Block::ToolUse {
                    call_id: CallId::new("legacy_call_1"),
                    name: "read_file".to_owned(),
                    input: json!({ "path": "Cargo.toml" }),
                    rationale: None,
                },
            ],
            // 带有非 gemini_native 的 native_items
            vec![NativeItem {
                backend: "anthropic".to_owned(),
                kind: "thinking".to_owned(),
                payload: json!({ "signature": "anthropic_foreign_sig_do_not_send" }),
            }],
        );
        let pre_tool_res = sample_message(
            "t_pre",
            3,
            Role::Tool,
            vec![Block::ToolResult {
                images: Vec::new(),
                call_id: CallId::new("legacy_call_1"),
                content: "[workspace]".to_owned(),
                is_error: false,
                artifact_ref: None,
            }],
            Vec::new(),
        );

        // 切换到 agy_gateway 之后产生的原生 Gemini 轮次（必须原样重放 functionCall + thoughtSignature + functionResponse）
        let gw_user = sample_message(
            "u_gw",
            4,
            Role::User,
            vec![Block::Text {
                text: "Now run probe".to_owned(),
            }],
            Vec::new(),
        );
        let gw_part_thought = json!({
            "text": "Gemini native thought",
            "thought": true,
            "thoughtSignature": "gemini_sig_t1"
        });
        let gw_part_fc = json!({
            "functionCall": {
                "id": "gw_fc_1",
                "name": "probe",
                "args": { "value": 7 }
            },
            "thoughtSignature": "gemini_sig_fc1"
        });
        let gw_assistant = sample_message(
            "a_gw",
            5,
            Role::Assistant,
            vec![
                Block::Reasoning {
                    text: "Gemini native thought".to_owned(),
                    signature: None,
                },
                Block::ToolUse {
                    call_id: CallId::new("gw_fc_1"),
                    name: "probe".to_owned(),
                    input: json!({ "value": 7 }),
                    rationale: None,
                },
            ],
            vec![
                NativeItem {
                    backend: GEMINI_NATIVE_BACKEND.to_owned(),
                    kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                    payload: gw_part_thought.clone(),
                },
                NativeItem {
                    backend: GEMINI_NATIVE_BACKEND.to_owned(),
                    kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                    payload: gw_part_fc.clone(),
                },
            ],
        );
        let gw_tool_res = sample_message(
            "t_gw",
            6,
            Role::Tool,
            vec![Block::ToolResult {
                images: Vec::new(),
                call_id: CallId::new("gw_fc_1"),
                content: "{\"ok\":true}".to_owned(),
                is_error: false,
                artifact_ref: None,
            }],
            Vec::new(),
        );

        let req = sample_prepared(
            "gemini-4-hydrogen",
            ThinkingLevel::Low,
            vec![pre_user, pre_assistant, pre_tool_res, gw_user, gw_assistant, gw_tool_res],
            json!([]),
        );
        let payload = build_gemini_native_payload(&req, &GeminiNativeConfig::agy_gateway()).unwrap();
        let contents = payload["contents"].as_array().unwrap();

        // contents[0]: u_pre ("user")
        // contents[1]: a_pre ("model") -> 仅普通文本 part，无 functionCall、无 thought:true、无异源 signature
        let pre_model_parts = contents[1]["parts"].as_array().unwrap();
        let serialized_pre_model = serde_json::to_string(pre_model_parts).unwrap();
        assert!(!serialized_pre_model.contains("functionCall"));
        assert!(!serialized_pre_model.contains("thoughtSignature"));
        assert!(!serialized_pre_model.contains("anthropic_foreign_sig_do_not_send"));
        assert!(pre_model_parts.iter().all(|p| p.get("thought").is_none()));
        assert!(serialized_pre_model.contains("[earlier tool call read_file("));

        // contents[2]: t_pre + u_gw 合并为同一 "user" Content，t_pre 为普通文本而非 functionResponse
        let merged_user_parts = contents[2]["parts"].as_array().unwrap();
        assert!(merged_user_parts[0].get("functionResponse").is_none());
        assert!(merged_user_parts[0]["text"]
            .as_str()
            .unwrap()
            .contains("[earlier tool result read_file (ok): [workspace]]"));
        assert_eq!(merged_user_parts[1]["text"], "Now run probe");

        // contents[3] & contents[4]: 网关期间产生的历史 100% 原样重放
        assert_eq!(contents[3]["role"], "model");
        assert_eq!(contents[3]["parts"], json!([gw_part_thought, gw_part_fc]));
        assert_eq!(contents[4]["role"], "user");
        assert_eq!(
            contents[4]["parts"][0],
            json!({
                "functionResponse": {
                    "id": "gw_fc_1",
                    "name": "probe",
                    "response": { "ok": true }
                }
            })
        );
    }

    #[test]
    fn synthetic_cancellation_keeps_earlier_gemini_native_parts() {
        let native_part = json!({ "text": "signed thought", "thought": true, "thoughtSignature": "opaque" });
        let native = sample_message("native", 1, Role::Assistant, vec![], vec![NativeItem {
            backend: GEMINI_NATIVE_BACKEND.into(),
            kind: GEMINI_CONTENT_PART_KIND.into(),
            payload: native_part.clone(),
        }]);
        let user = sample_message("cancel-user", 2, Role::User, vec![Block::Text { text: "cancel me".into() }], vec![]);
        for text in ["（上一回合已被取消，未完成。）", "part of the reply"] {
            let mut closing = sample_message("cancel-assistant", 3, Role::Assistant, vec![Block::Text { text: text.into() }], vec![]);
            closing.source = Provenance::CoreSynthetic;
            closing.complete = false;
            let (_, contents, stats) = convert_gemini_messages(&[], &[native.clone(), user.clone(), closing], None).unwrap();
            assert_eq!(stats, HistoryConversionStats::default());
            assert_eq!(contents[0]["parts"], json!([native_part]));
            assert_eq!(contents[2]["parts"], json!([{ "text": text }]));
        }
    }

    #[tokio::test]
    async fn idless_function_calls_get_unique_local_ids_without_wire_id_and_orphan_responses_become_text() {
        let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"probe\",\"args\":{\"n\":1}},\"thoughtSignature\":\"sig_no_id\"}]},\"finishReason\":\"STOP\"}]}\n\n";

        let collect_once = || async {
            let stream: crate::stream::ByteChunkStream =
                Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(sse))])));
            let mut ms = sse_bytes_to_model_stream_with_idle_timeout(
                stream,
                GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
                CancellationToken::new(),
                Duration::from_secs(5),
            );
            let mut call_id = None;
            let mut native = Vec::new();
            while let Some(ev) = next_event(&mut ms).await {
                match ev.unwrap() {
                    ModelEvent::ToolCall { call_id: cid, .. } => call_id = Some(cid),
                    ModelEvent::NativeItemCaptured { item } => native.push(item),
                    _ => {}
                }
            }
            (call_id.expect("tool call"), native)
        };

        let (cid1, native1) = collect_once().await;
        let (cid2, _native2) = collect_once().await;
        assert!(cid1.as_str().starts_with("gemini_call_"));
        assert!(cid2.as_str().starts_with("gemini_call_"));
        assert_ne!(
            cid1, cid2,
            "synthetic call IDs across separate streams must never collide"
        );

        // 重放无 id 的原 Part + 配对结果 + 一个找不到对应 functionCall 的孤儿 ToolResult
        let orphan_tool = sample_message(
            "t_orphan",
            1,
            Role::Tool,
            vec![Block::ToolResult {
                images: Vec::new(),
                call_id: CallId::new("missing_call_999"),
                content: "stale result".to_owned(),
                is_error: false,
                artifact_ref: None,
            }],
            Vec::new(),
        );
        let user_msg = sample_message(
            "u1",
            2,
            Role::User,
            vec![Block::Text {
                text: "go".to_owned(),
            }],
            Vec::new(),
        );
        let assistant_no_id = sample_message(
            "a1",
            3,
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: cid1.clone(),
                name: "probe".to_owned(),
                input: json!({ "n": 1 }),
                rationale: None,
            }],
            native1,
        );
        let paired_tool = sample_message(
            "t1",
            4,
            Role::Tool,
            vec![Block::ToolResult {
                images: Vec::new(),
                call_id: cid1,
                content: "{\"val\":1}".to_owned(),
                is_error: false,
                artifact_ref: None,
            }],
            Vec::new(),
        );

        let req = sample_prepared(
            "gemini-4-hydrogen",
            ThinkingLevel::Low,
            vec![orphan_tool, user_msg, assistant_no_id, paired_tool],
            json!([]),
        );
        let payload = build_gemini_native_payload(&req, &GeminiNativeConfig::agy_gateway()).unwrap();
        let contents = payload["contents"].as_array().unwrap();

        // 1) 孤儿 ToolResult 被安全编码成文本 part，绝不发成无配对 functionResponse
        assert!(contents[0]["parts"][0].get("functionResponse").is_none());
        assert!(contents[0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("[earlier tool result missing_call_999 (ok): stale result]"));

        // 2) 原 Part 没有 id：线上重放的 functionCall 与配对 functionResponse 均不带 id
        let replayed_fc = &contents[1]["parts"][0]["functionCall"];
        assert!(replayed_fc.get("id").is_none(), "{replayed_fc:?}");
        assert_eq!(replayed_fc["name"], "probe");

        let replayed_fr = &contents[2]["parts"][0]["functionResponse"];
        assert!(replayed_fr.get("id").is_none(), "{replayed_fr:?}");
        assert_eq!(replayed_fr["name"], "probe");
        assert_eq!(replayed_fr["response"], json!({ "val": 1 }));
    }

    #[tokio::test]
    async fn coalesces_adjacent_same_kind_parts_and_protects_echoed_api_key() {
        // 1) Adjacent plain text and unsigned thought parts coalesce while preserving signed boundaries.
        let sse = concat!(
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Think A \",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Think B\",\"thought\":true,\"thoughtSignature\":\"sig_t\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"world!\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[]}}]}\n\n"
        );
        let stream: crate::stream::ByteChunkStream =
            Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(sse))])));
        let mut model_stream = sse_bytes_to_model_stream_with_idle_timeout(
            stream,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let mut captured = Vec::new();
        while let Some(ev) = next_event(&mut model_stream).await {
            if let ModelEvent::NativeItemCaptured { item } = ev.unwrap() {
                if item.kind == GEMINI_CONTENT_PART_KIND {
                    captured.push(item.payload);
                }
            }
        }
        assert_eq!(
            captured,
            vec![
                json!({ "text": "Think A Think B", "thought": true, "thoughtSignature": "sig_t" }),
                json!({ "text": "Hello world!" }),
            ]
        );

        // 2) GeminiNativeProvider::start wraps decoder with ProtectedDecoder so echoed x-goog-api-key is suppressed.
        struct EchoKeyTransport;
        impl HttpTransport for EchoKeyTransport {
            fn post_sse(&self, _req: HttpRequestSpec, _cancel: CancellationToken) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
                let body = "data: {\"candidates\":[{\"index\":0,\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"leaked super-secret-gemini-key\"}]}}]}\n\n";
                Box::pin(async move {
                    Ok(crate::stream::HttpSseResponse {
                        status: 200,
                        stream: Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(body))]))),
                    })
                })
            }
        }
        let mut cfg = GeminiNativeConfig::agy_gateway();
        cfg.api_key = Some("super-secret-gemini-key".to_owned());
        let provider = GeminiNativeProvider::with_transport(cfg, Arc::new(EchoKeyTransport));
        let req = sample_prepared(
            "gemini-4-hydrogen",
            ThinkingLevel::Low,
            vec![sample_message("u", 1, Role::User, vec![Block::Text { text: "hi".into() }], vec![])],
            json!([]),
        );
        let wire = provider.prepare(req).unwrap();
        let mut st = provider.start(wire, CancellationToken::new()).await.unwrap();
        let first = next_event(&mut st).await.expect("error event");
        assert!(matches!(first, Err(ProviderError::Protocol { message }) if message.contains("echoed a credential")));
    }

    #[test]
    fn function_response_turn_stays_isolated_from_user_notes_and_nests_tool_images() {
        struct StubImageResolver;
        impl ImageResolver for StubImageResolver {
            fn resolve(&self, _blob: &harness_types::BlobRef) -> Result<Vec<u8>, ProviderError> {
                Ok(vec![1, 2, 3])
            }
        }
        let u1 = sample_message("u1", 1, Role::User, vec![Block::Text { text: "inspect".into() }], vec![]);
        let a1 = sample_message(
            "a1",
            2,
            Role::Assistant,
            vec![
                Block::ToolUse {
                    call_id: CallId::new("fc_1"),
                    name: "run_code".into(),
                    input: json!({"code": "1"}),
                    rationale: None,
                },
                Block::ToolUse {
                    call_id: CallId::new("fc_2"),
                    name: "run_code".into(),
                    input: json!({"code": "2"}),
                    rationale: None,
                },
            ],
            vec![
                NativeItem {
                    backend: GEMINI_NATIVE_BACKEND.to_owned(),
                    kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                    payload: json!({
                        "functionCall": { "id": "fc_1", "name": "run_code", "args": {"code": "1"} },
                        "thoughtSignature": "sig_1"
                    }),
                },
                NativeItem {
                    backend: GEMINI_NATIVE_BACKEND.to_owned(),
                    kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                    payload: json!({
                        "functionCall": { "id": "fc_2", "name": "run_code", "args": {"code": "2"} },
                        "thoughtSignature": "sig_2"
                    }),
                },
            ],
        );
        let t1 = sample_message(
            "t1",
            3,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("fc_1"),
                content: r#"{"ok":true}"#.into(),
                is_error: false,
                images: vec![harness_types::ToolImage {
                    blob: harness_types::BlobRef {
                        blake3: "deadbeef".into(),
                        rev_short: "deadbeef".into(),
                        bytes: 3,
                        media_type: "image/png".into(),
                    },
                    path: "shot.png".into(),
                    width: 1,
                    height: 1,
                }],
                artifact_ref: None,
            }],
            vec![],
        );
        let t2 = sample_message(
            "t2",
            4,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("fc_2"),
                content: r#"{"ok":true}"#.into(),
                is_error: false,
                images: vec![],
                artifact_ref: None,
            }],
            vec![],
        );
        let note = sample_message(
            "n1",
            5,
            Role::User,
            vec![Block::HarnessNote {
                source: "history".into(),
                text: "run_code [#68896]".into(),
            }],
            vec![],
        );
        let queued = sample_message(
            "u2",
            6,
            Role::User,
            vec![Block::Text { text: "also check tests".into() }],
            vec![],
        );

        let req = sample_prepared(
            "gemini-4-neon",
            ThinkingLevel::High,
            vec![u1, a1, t1, t2, note, queued],
            json!([]),
        );
        let payload = build_gemini_native_payload_with_options(
            &req,
            &GeminiNativeConfig::agy_gateway(),
            Some(&StubImageResolver),
        )
        .unwrap();
        let contents = payload["contents"].as_array().unwrap();
        // [0] u1 (user), [1] a1 (model), [2] t1+t2 (pure functionResponse user), [3] note+queued (plain user)
        assert_eq!(contents.len(), 4, "contents: {contents:?}");
        assert_eq!(contents[2]["role"], "user");
        let fr_parts = contents[2]["parts"].as_array().unwrap();
        assert_eq!(fr_parts.len(), 2, "two parallel tool responses must merge into one pure functionResponse turn");
        assert!(fr_parts.iter().all(|p| p.get("functionResponse").is_some()), "no non-functionResponse parts allowed: {fr_parts:?}");
        assert_eq!(
            fr_parts[0]["functionResponse"]["parts"],
            json!([{ "inlineData": { "mimeType": "image/png", "data": "AQID" } }])
        );
        assert_eq!(contents[3]["role"], "user");
        let user_parts = contents[3]["parts"].as_array().unwrap();
        assert_eq!(user_parts.len(), 2, "adjacent harness note + queued user text merge into separate user turn");
        assert!(user_parts[0]["text"].as_str().unwrap().contains("run_code [#68896]"));
        assert_eq!(user_parts[1]["text"], "also check tests");
    }

    #[tokio::test]
    async fn agy_multi_account_rotates_on_429_and_401_and_passes_slot_header() {
        use std::collections::VecDeque;
        use std::pin::Pin;
        use std::sync::Mutex;
        use std::task::{Context, Poll};

        struct BytesOnce(Option<bytes::Bytes>);
        impl futures_core::Stream for BytesOnce {
            type Item = Result<bytes::Bytes, ProviderError>;
            fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Ready(self.0.take().map(Ok))
            }
        }

        struct ScriptedTransport {
            seen_slots: Arc<Mutex<Vec<Option<String>>>>,
            responses: Mutex<VecDeque<Result<crate::stream::HttpSseResponse, HttpTransportError>>>,
        }

        impl HttpTransport for ScriptedTransport {
            fn post_sse(
                &self,
                request: HttpRequestSpec,
                _cancel: CancellationToken,
            ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
                let slot = request
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("x-harness-agy-account"))
                    .map(|(_, v)| v.clone());
                self.seen_slots.lock().unwrap().push(slot);
                let next = self.responses.lock().unwrap().pop_front().unwrap();
                Box::pin(async move { next })
            }
        }

        let root = std::env::temp_dir().join(format!(
            "harness-agy-rot-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let accounts = Arc::new(crate::agy_accounts::AgyAccountSession::with_root(
            root.clone(),
            None,
        ));
        for (i, email) in ["a@team.test", "b@team.test", "c@team.test"].iter().enumerate() {
            let stg = root.join(format!("_staging-seed-{i}"));
            let cli = stg.join("antigravity-cli");
            std::fs::create_dir_all(&cli).unwrap();
            std::fs::write(stg.join("antigravity-unified-session"), "").unwrap();
            std::fs::write(
                cli.join("antigravity-oauth-token-unified"),
                serde_json::to_string(&json!({
                    "token": { "access_token": format!("tok-{i}"), "refresh_token": format!("rt-{i}") },
                    "id_token_email": email
                }))
                .unwrap(),
            )
            .unwrap();
            accounts
                .commit_staging_dir(None, &stg, Some((*email).to_owned()), 10_000)
                .unwrap();
        }
        let key_a = crate::agy_accounts::account_key_for_email("a@team.test");
        let key_b = crate::agy_accounts::account_key_for_email("b@team.test");
        let key_c = crate::agy_accounts::account_key_for_email("c@team.test");
        accounts.switch_account(&key_a).unwrap();

        let status_before = accounts.status();
        let slot_of = |key: &str| -> String {
            status_before["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["key"] == key)
                .unwrap()["slot"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let slot_a = slot_of(&key_a);
        let slot_b = slot_of(&key_b);
        let slot_c = slot_of(&key_c);

        let sse_ok: &'static [u8] = br#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"ok-from-c"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4}}

"#;
        let ok_stream: crate::ByteChunkStream = Box::pin(BytesOnce(Some(bytes::Bytes::from_static(sse_ok))));
        let seen_slots = Arc::new(Mutex::new(Vec::new()));
        let transport = Arc::new(ScriptedTransport {
            seen_slots: Arc::clone(&seen_slots),
            responses: Mutex::new(VecDeque::from([
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status: 429,
                    body: r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You've reached your quota limit. Resets in 1h30m."}}"#.to_owned(),
                    retry_after_ms: None,
                })),
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status: 401,
                    body: r#"{"error":{"code":401,"status":"UNAUTHENTICATED","message":"AGY account authentication required"}}"#.to_owned(),
                    retry_after_ms: None,
                })),
                Ok(crate::stream::HttpSseResponse {
                    status: 200,
                    stream: ok_stream,
                }),
            ])),
        });

        let provider = GeminiNativeProvider::with_transport(
            GeminiNativeConfig::agy_gateway(),
            transport,
        )
        .with_agy_accounts(Arc::clone(&accounts));

        let req = sample_prepared(
            "gemini-4-neon",
            ThinkingLevel::High,
            vec![sample_message("u1", 1, Role::User, vec![Block::Text { text: "hi".into() }], vec![])],
            json!([]),
        );
        let wire = provider.prepare(req).unwrap();
        let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
        let mut text = String::new();
        while let Some(ev) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            if let Ok(ModelEvent::TextDelta { text: delta }) = ev {
                text.push_str(&delta);
            }
        }
        assert_eq!(text, "ok-from-c");
        assert_eq!(
            *seen_slots.lock().unwrap(),
            vec![Some(slot_a), Some(slot_b), Some(slot_c)]
        );
        let status_after = accounts.status();
        assert_eq!(status_after["active"], key_c);
        let accs = status_after["accounts"].as_array().unwrap();
        assert!(accs.iter().find(|a| a["key"] == key_a).unwrap()["cooldown_until"].as_i64().is_some());
        assert_eq!(accs.iter().find(|a| a["key"] == key_b).unwrap()["needs_login"], true);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn agy_gateway_busy_does_not_cool_down_or_rotate_accounts() {
        use std::sync::Mutex;

        struct AlwaysBusyTransport {
            seen_slots: Arc<Mutex<Vec<Option<String>>>>,
        }
        impl HttpTransport for AlwaysBusyTransport {
            fn post_sse(
                &self,
                req: HttpRequestSpec,
                _cancel: CancellationToken,
            ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
                let slot = req
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("x-harness-agy-account"))
                    .map(|(_, v)| v.clone());
                self.seen_slots.lock().unwrap().push(slot);
                Box::pin(async {
                    Err(HttpTransportError::Status(HttpStatusFailure {
                        status: 429,
                        body: r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Gateway is busy","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"BUSY","domain":"harness.agy-gateway"}]}}"#.to_owned(),
                        retry_after_ms: None,
                    }))
                })
            }
        }

        let root = std::env::temp_dir().join(format!(
            "harness-agy-busy-test-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let accounts = Arc::new(crate::agy_accounts::AgyAccountSession::with_root(
            root.clone(),
            None,
        ));
        for (i, email) in ["a@team.test", "b@team.test"].iter().enumerate() {
            let stg = root.join(format!("_staging-seed-{i}"));
            let cli = stg.join("antigravity-cli");
            std::fs::create_dir_all(&cli).unwrap();
            std::fs::write(stg.join("antigravity-unified-session"), "").unwrap();
            std::fs::write(
                cli.join("antigravity-oauth-token-unified"),
                serde_json::to_string(&json!({
                    "token": { "access_token": format!("tok-{i}"), "refresh_token": format!("rt-{i}") },
                    "id_token_email": email
                }))
                .unwrap(),
            )
            .unwrap();
            accounts
                .commit_staging_dir(None, &stg, Some((*email).to_owned()), 10_000)
                .unwrap();
        }
        let key_a = crate::agy_accounts::account_key_for_email("a@team.test");
        accounts.switch_account(&key_a).unwrap();

        let seen_slots = Arc::new(Mutex::new(Vec::new()));
        let transport: Arc<dyn HttpTransport> = Arc::new(AlwaysBusyTransport {
            seen_slots: Arc::clone(&seen_slots),
        });
        let spec = HttpRequestSpec {
            url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent".to_owned(),
            headers: Vec::new(),
            body: json!({}),
        };
        let policy = RetryPolicy {
            max_retries: 0,
            ..RetryPolicy::default()
        };

        let Err(err) = post_gemini_sse_with_agy_accounts(
            &transport,
            spec,
            &policy,
            &accounts,
            CancellationToken::new(),
        )
        .await else {
            panic!("expected BUSY RateLimited error");
        };
        assert!(matches!(err, ProviderError::RateLimited { ref message, .. } if message.contains("[BUSY]")));
        assert_eq!(seen_slots.lock().unwrap().len(), 1);

        let status_after = accounts.status();
        assert_eq!(status_after["active"], key_a);
        for acc in status_after["accounts"].as_array().unwrap() {
            assert!(acc["cooldown_until"].is_null(), "BUSY must not cool down account: {acc}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
    #[tokio::test(start_paused = true)]
    async fn slow_upstream_header_timeout_caps_at_one_retry_and_notifies_observer() {
        use std::sync::atomic::AtomicUsize;

        struct SlowTimeout502Transport(Arc<AtomicUsize>);
        impl HttpTransport for SlowTimeout502Transport {
            fn post_sse(
                &self,
                _req: HttpRequestSpec,
                _cancel: CancellationToken,
            ) -> BoxFuture<Result<crate::stream::HttpSseResponse, HttpTransportError>> {
                let hits = Arc::clone(&self.0);
                Box::pin(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(300)).await;
                    Err(HttpTransportError::Status(HttpStatusFailure {
                        status: 502,
                        retry_after_ms: None,
                        body: r#"{"error":{"code":502,"message":"Gemini rejected the upstream request (upstream HTTP 502: upstream: Post \"https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse\": net/http: timeout awaiting response headers)","status":"UNAVAILABLE","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"UPSTREAM_REJECTED"}]}}"#.into(),
                    }))
                })
            }
        }

        let hits = Arc::new(AtomicUsize::new(0));
        let notices = Arc::new(Mutex::new(Vec::<crate::stream::RetryNotice>::new()));
        let notices_cb = Arc::clone(&notices);
        let transport: Arc<dyn HttpTransport> = Arc::new(SlowTimeout502Transport(Arc::clone(&hits)));
        let spec = HttpRequestSpec {
            url: "http://127.0.0.1:8790/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse".into(),
            headers: vec![],
            body: Value::Null,
        };
        let policy = GeminiNativeConfig::agy_gateway().retry_policy;
        let res = crate::stream::with_retry_observer(
            Arc::new(move |n| notices_cb.lock().expect("notices").push(n)),
            post_gemini_sse_with_retry(&transport, spec, &policy, CancellationToken::new()),
        )
        .await;
        assert!(res.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 2, "300s header timeout should retry at most once (2 total attempts)");
        let recorded = notices.lock().expect("notices").clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].attempt, 1);
        assert_eq!(recorded[0].max_retries, 5);
        assert_eq!(recorded[0].reason, "上游响应超时");
    }

    #[tokio::test]
    async fn premature_eof_without_pending_tool_calls_and_in_stream_502_are_retryable() {
        // 1. 0-event empty SSE stream -> retryable Transport error
        let empty_stream: crate::stream::ByteChunkStream =
            Box::pin(VecChunkStream(VecDeque::new()));
        let mut s0 = sse_bytes_to_model_stream_with_idle_timeout(
            empty_stream,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let e0 = next_event(&mut s0).await.unwrap().expect_err("empty SSE must error");
        assert!(matches!(e0, ProviderError::Transport { retryable: true, .. }), "{e0:?}");

        // 2. Partial thinking SSE without finishReason and without tool calls -> retryable Transport error
        let partial_thought = r#"data: {"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"thinking...","thought":true}]}}]}"# .to_owned() + "\n\n";
        let s1_bytes: crate::stream::ByteChunkStream =
            Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(partial_thought))])));
        let mut s1 = sse_bytes_to_model_stream_with_idle_timeout(
            s1_bytes,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let mut s1_events = Vec::new();
        while let Some(ev) = next_event(&mut s1).await {
            s1_events.push(ev);
        }
        assert!(
            matches!(s1_events.last(), Some(Err(ProviderError::Transport { retryable: true, .. }))),
            "{s1_events:?}"
        );

        // 3. In-stream UPSTREAM_STREAM_ERROR SSE emitted by gateway on mid-stream abort -> retryable Transport error
        let stream_err = r#"data: {"error":{"code":502,"message":"Could not read Gemini response: unexpected EOF","status":"UNAVAILABLE","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"UPSTREAM_STREAM_ERROR","domain":"harness.agy-gateway"}]}}"# .to_owned() + "\n\n";
        let s2_bytes: crate::stream::ByteChunkStream =
            Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(stream_err))])));
        let mut s2 = sse_bytes_to_model_stream_with_idle_timeout(
            s2_bytes,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let e2 = next_event(&mut s2).await.unwrap().expect_err("UPSTREAM_STREAM_ERROR must fail");
        assert!(matches!(e2, ProviderError::Transport { retryable: true, .. }), "{e2:?}");
    }

    #[test]
    fn is_upstream_header_timeout_recognizes_agy_timeout_and_idle_ladder() {
        assert_eq!(DEFAULT_AGY_GATEWAY_IDLE_TIMEOUT, Duration::from_secs(330));
        let err = ProviderError::Transport {
            message: "Gemini gateway HTTP 504 [AGY_TIMEOUT]: Timed out waiting for Gemini".into(),
            retryable: true,
        };
        assert!(is_upstream_header_timeout(&err));
    }
}