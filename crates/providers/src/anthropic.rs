//! Anthropic Messages API native adapter (SPEC 3.2, W07).
//!
//! 支持特性 / Supported features:
//! - 官方 Adaptive Thinking（`thinking: {type: adaptive}` + `output_config.effort`）与 Budgeted 兼容，拒绝不支持档位（A1）
//! - 默认保留全部历史思维：清除思考块会让缓存从该块起失效；显式开启剥离时才发 `clear_thinking_20251015`（A2）
//! - 完整捕获 `signature_delta` 与 `redacted_thinking`，通过 `NativeItemCaptured` 原样重放，严禁伪造无签名 thinking（A3）
//! - 存在 `context_management` 时自动注入并去重 `context-management-2025-06-27` Beta 头（A4）
//! - `cache_control` 断点绝不落在 `thinking`/`redacted_thinking` 上（A5），落在稳定层边界与请求尾部（A6），总数 <= 4
//! - 流式提前 EOF 检测、`quota_bucket_id` 与 5m/1h 缓存写分项保留、真实 Base64 图像解析（S2/U1/U3/O1/SEC1/SEC2）

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::Arc;

use harness_types::{
    Block, CallId, Message, ModelEvent, NativeItem, PreparedRequest, ProviderError,
    QuotaBucketId, RequestCapabilities, Role, ThinkingLevel, TokenUsage, WireRequest,
};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::capabilities::{
    validate_anthropic_effort, AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode,
    CapabilityTable, ChannelTtlConfig, ProviderThinkingMode, DEFAULT_NATIVE_CACHE_TTL_SECS,
};
use crate::stream::{
    open_model_stream, RetrySignal, HttpRequestSpec,
    HttpTimeoutConfig, HttpTransport, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
};
use crate::{
    active_turn_start_index, build_request_key, compute_wire_hash, extract_tool_definitions,
    resolve_image_base64, resolve_quota_bucket, BoxFuture, ImageResolver, ModelStream,
    PreparedBucketStore, RequestProvider,
};

/// Normalize a service root, a version root, or a full Anthropic endpoint.
pub(crate) fn endpoint(base_url: &str, resource: &str) -> String {
    let base_url = base_url.trim();
    let (base, suffix) = base_url.split_at(base_url.find(['?', '#']).unwrap_or(base_url.len()));
    let base = base.trim_end_matches('/');
    let path = base.split_once("://").map_or(base, |(_, rest)| {
        rest.find('/').map_or("", |start| &rest[start..])
    });
    if path.ends_with("/v1/messages") || path.ends_with("/v1/models") {
        let (version_root, _) = base.rsplit_once('/').expect("endpoint has resource");
        format!("{version_root}/{resource}{suffix}")
    } else if path.ends_with("/v1") {
        format!("{base}/{resource}{suffix}")
    } else {
        format!("{base}/v1/{resource}{suffix}")
    }
}

/// Anthropic 允许的最大 `cache_control` 断点数 / Maximum Anthropic `cache_control` breakpoints.
pub const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;
/// `context_management` 所需 Beta 请求头值 / Required `anthropic-beta` header for `context_management`.
pub const ANTHROPIC_CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";

/// 传统显式预算模式下各思考档位映射 / Legacy token budgets per thinking level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThinkingBudgetConfig {
    pub low: u64,
    pub medium: u64,
    pub high: u64,
    pub xhigh: u64,
}

impl Default for ThinkingBudgetConfig {
    fn default() -> Self {
        Self {
            low: 2_048,
            medium: 8_192,
            high: 16_384,
            xhigh: 32_768,
        }
    }
}

impl ThinkingBudgetConfig {
    pub fn for_level(&self, level: ThinkingLevel) -> Option<u64> {
        match level {
            ThinkingLevel::Off | ThinkingLevel::Persistent => None,
            ThinkingLevel::Low => Some(self.low),
            ThinkingLevel::Medium => Some(self.medium),
            ThinkingLevel::High => Some(self.high),
            ThinkingLevel::XHigh | ThinkingLevel::Max => Some(self.xhigh),
        }
    }
}

/// Anthropic 原生 Messages 适配器配置（自定义 `Debug` 脱敏 `api_key`，SEC1）。
/// Configuration for `AnthropicProvider` (custom `Debug` redacts `api_key`, SEC1).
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
    pub thinking_budgets: ThinkingBudgetConfig,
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
            .field("thinking_budgets", &self.thinking_budgets)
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
            thinking_budgets: ThinkingBudgetConfig::default(),
            retry_policy: RetryPolicy::default(),
            http_timeouts: HttpTimeoutConfig::default(),
            extra_body: Default::default(),
        }
    }
}

/// Anthropic 原生 Messages API 适配器 / Anthropic native Messages API provider.
pub struct AnthropicProvider {
    config: AnthropicConfig,
    transport: Arc<dyn HttpTransport>,
    image_resolver: Option<Arc<dyn ImageResolver>>,
    capabilities_table: CapabilityTable,
    buckets: PreparedBucketStore,
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Self {
        let transport = Arc::new(ReqwestTransport::with_timeouts(config.http_timeouts));
        Self::with_transport(config, transport)
    }

    pub fn with_transport(config: AnthropicConfig, transport: Arc<dyn HttpTransport>) -> Self {
        let mut ttl = ChannelTtlConfig::default();
        ttl.anthropic_cache_ttl_secs = config.cache_ttl_secs;
        Self {
            config,
            transport,
            image_resolver: None,
            capabilities_table: CapabilityTable::new(ttl),
            buckets: PreparedBucketStore::default(),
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

    pub fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_anthropic_payload_with_options(
            req,
            &self.config,
            &self.capabilities_table,
            self.image_resolver.as_deref(),
        )
    }

    /// 生成含自动去重 `anthropic-beta` 头的请求头列表（A4）/ Build HTTP headers with auto-injected beta (A4).
    pub fn build_headers(&self, payload: &Value) -> Result<Vec<(String, String)>, ProviderError> {
        let api_key = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ProviderError::AuthRequired {
                message: "Anthropic api_key is not configured".to_owned(),
            })?;

        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-api-key".to_owned(), api_key.to_owned()),
            (
                "anthropic-version".to_owned(),
                self.config.anthropic_version.clone(),
            ),
        ];

        let mut betas = Vec::new();
        let mut seen = HashSet::new();
        for raw in &self.config.beta_headers {
            for part in raw.split(',') {
                let trimmed = part.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
                    betas.push(trimmed.to_owned());
                }
            }
        }
        if payload.get("context_management").is_some()
            && seen.insert(ANTHROPIC_CONTEXT_MANAGEMENT_BETA.to_owned())
        {
            betas.push(ANTHROPIC_CONTEXT_MANAGEMENT_BETA.to_owned());
        }
        if !betas.is_empty() {
            headers.push(("anthropic-beta".to_owned(), betas.join(",")));
        }

        Ok(headers)
    }
}

impl RequestProvider for AnthropicProvider {
    fn capabilities(&self) -> RequestCapabilities {
        let mut caps = RequestCapabilities::native_api(self.config.cache_ttl_secs);
        caps.lossless_thinking_switch = false;
        caps.can_strip_thinking_in_window = self.config.strip_historical_thinking;
        caps.thinking_counts_in_later_input = !self.config.strip_historical_thinking;
        caps
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, &self.capabilities_table)
    }

    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        let payload = build_anthropic_payload_with_options(
            &request, &self.config, table, self.image_resolver.as_deref(),
        )?;
        let request_key = build_request_key(&request);
        let wire_hash = compute_wire_hash(&payload)?;
        let bucket = resolve_quota_bucket(
            &request.provider_id,
            &request.model_id,
            Some(&request.quota_bucket_id),
            Some(&self.config.default_quota_bucket_id),
        );
        self.buckets.insert(&request_key, &wire_hash, bucket);
        Ok(WireRequest {
            request_key,
            provider_id: request.provider_id,
            model_id: request.model_id,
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
        let url = endpoint(&self.config.base_url, "messages");
        let headers_res = self.build_headers(&request.payload);
        let bucket = self
            .buckets
            .lookup(&request.request_key, &request.wire_hash)
            .unwrap_or_else(|| {
                resolve_quota_bucket(
                    &request.provider_id,
                    &request.model_id,
                    None,
                    Some(&self.config.default_quota_bucket_id),
                )
            });
        let body = request.payload;

        Box::pin(async move {
            let headers = headers_res?;
            let spec = HttpRequestSpec {
                url,
                headers,
                body,
            };
            if let Some(ctx) = crate::keeper_http::current_native_stream_context() {
                return crate::keeper_http::open_keeper_model_stream(
                    ctx,
                    spec,
                    http_timeouts,
                    idle_timeout,
                    retry_policy,
                    crate::stream::MAX_HEADER_TIMEOUT_RETRY_TOTAL,
                    crate::keeper_http::NativeDecoderSpec::Anthropic {
                        quota_bucket_id: bucket.0,
                    },
                    crate::stream::current_retry_observer(),
                    cancel,
                )
                .await;
            }
            open_model_stream(transport, spec, retry_policy, cancel, idle_timeout, move |signal| {
                let mut decoder = AnthropicStreamDecoder::new(bucket.clone());
                decoder.retry_signal = signal;
                decoder
            }).await
        })
    }
}

/// 无图像解析器时的便捷构建函数（主要供无图像单元测试调用）。
/// Convenience payload builder without image resolver.
pub fn build_anthropic_payload(
    req: &PreparedRequest,
    config: &AnthropicConfig,
) -> Result<Value, ProviderError> {
    let mut ttl = ChannelTtlConfig::default();
    ttl.anthropic_cache_ttl_secs = config.cache_ttl_secs;
    let table = CapabilityTable::new(ttl);
    build_anthropic_payload_with_options(req, config, &table, None)
}

pub fn build_anthropic_payload_with_options(
    req: &PreparedRequest,
    config: &AnthropicConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(req.model_id));
    payload.insert("max_tokens".to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));

    // A1: 按模型能力映射 thinking / output_config，拒绝不支持档位。
    apply_anthropic_thinking_config(&mut payload, req, config, table)?;

    // A2: 仅在显式开启剥离时使用服务端 clear_thinking_20251015（缓存从被清除的块起失效）；仅在思维实际开启时启用该 Edit，
    // 思维关闭或被夹紧关闭时改走客户端历史剥离，避免向 Anthropic 发送无效的 context_management 编辑。
    let thinking_active = matches!(
        payload
            .get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("adaptive" | "enabled")
    );
    let use_server_clear_thinking =
        config.strip_historical_thinking && config.emit_clear_thinking_edit && thinking_active;
    if use_server_clear_thinking {
        payload.insert(
            "context_management".to_owned(),
            json!({
                "edits": [{
                    "type": "clear_thinking_20251015",
                    "keep": {
                        "type": "thinking_turns",
                        "value": 1
                    }
                }]
            }),
        );
    }
    let strip_client_before_active =
        config.strip_historical_thinking && !use_server_clear_thinking;

    // 系统提示 / 交接底座层 / System & handoff layers.
    let mut system_blocks: Vec<Value> = req
        .system_layers
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| json!({ "type": "text", "text": s }))
        .collect();

    let stable_system_len = system_blocks.len();

    // 原生系统折叠不能被消息角色过滤丢弃 / Preserve native system squashes before role filtering.
    system_blocks.extend(req.messages.iter().filter(|m|m.role == Role::System).flat_map(|m|m.blocks.iter().filter_map(|b|match b {Block::Text{text} => Some(text),Block::SystemSquash{summary,..} => Some(summary),_ => None})).map(|text|json!({"type":"text","text":text})));

    // 工具定义 / Tool definitions.
    let mut tools_arr: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            })
        })
        .collect();

    let active_turn_start = active_turn_start_index(&req.messages);
    let mut wire_messages =
        convert_anthropic_messages(&req.messages, active_turn_start, strip_client_before_active, image_resolver)?;

    // A5 + A6 + N2: 在稳定层边界注入 cache_control（<= 4 个断点，绝不落在 thinking 块，最后一个断点在请求尾部，3600s 带 ttl:"1h"）。
    inject_anthropic_cache_breakpoints(
        &mut tools_arr,
        &mut system_blocks,
        stable_system_len,
        &mut wire_messages,
        config.max_cache_breakpoints,
        config.cache_ttl_secs,
    );

    if !system_blocks.is_empty() {
        payload.insert("system".to_owned(), Value::Array(system_blocks));
    }
    if !tools_arr.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools_arr));
    }
    payload.insert("messages".to_owned(), Value::Array(wire_messages));

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

fn apply_anthropic_thinking_config(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    config: &AnthropicConfig,
    table: &CapabilityTable,
) -> Result<(), ProviderError> {
    if table.get(req.provider_id.as_str(), &req.model_id)
        .is_some_and(|entry| entry.effort_variants.values().any(|wire| wire == &req.model_id)) {
        return Ok(());
    }
    let entry = table.resolve(req.provider_id.as_str(), "anthropic", &req.model_id);
    let mode = match entry {
        Some(entry) => match entry.thinking_mode {
            ProviderThinkingMode::Anthropic(m) => m,
            ProviderThinkingMode::DeepSeek(_) => AnthropicThinkingMode::Adaptive {
                off_behavior: AnthropicOffBehavior::Disabled,
                max_effort: AnthropicMaxEffort::Max,
            },
            _ => {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: format!("non-Anthropic model {} on Anthropic adapter", req.model_id),
                });
            }
        },
        None => AnthropicThinkingMode::Adaptive {
            off_behavior: AnthropicOffBehavior::Disabled,
            max_effort: AnthropicMaxEffort::Max,
        },
    };

    match mode {
        AnthropicThinkingMode::Adaptive {
            off_behavior,
            max_effort,
        } => match req.thinking {
            ThinkingLevel::Off => match off_behavior {
                AnthropicOffBehavior::Unsupported => {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=off is not supported by model {}", req.model_id),
                    });
                }
                AnthropicOffBehavior::Disabled => {
                    payload.insert("thinking".to_owned(), json!({ "type": "disabled" }));
                }
                AnthropicOffBehavior::BetweenTools => {
                    // claude-sonnet-5-5: Off 映射为纯 {"type": "between_tools"}，不附带其它字段。
                    payload.insert("thinking".to_owned(), json!({ "type": "between_tools" }));
                }
            },
            ThinkingLevel::Low => {
                validate_anthropic_effort(&req.model_id, max_effort, "low")?;
                payload.insert("thinking".to_owned(), json!({ "type": "adaptive" }));
                payload.insert("output_config".to_owned(), json!({ "effort": "low" }));
            }
            ThinkingLevel::Medium => {
                validate_anthropic_effort(&req.model_id, max_effort, "medium")?;
                payload.insert("thinking".to_owned(), json!({ "type": "adaptive" }));
                payload.insert("output_config".to_owned(), json!({ "effort": "medium" }));
            }
            ThinkingLevel::High => {
                validate_anthropic_effort(&req.model_id, max_effort, "high")?;
                payload.insert("thinking".to_owned(), json!({ "type": "adaptive" }));
                payload.insert("output_config".to_owned(), json!({ "effort": "high" }));
            }
            ThinkingLevel::Persistent => return Err(ProviderError::CapabilityUnsupported { capability: "native ChatGPT 6.3 Persistent".into() }),
            level @ (ThinkingLevel::XHigh | ThinkingLevel::Max) => {
                let wire_level = entry.and_then(|entry| {
                    crate::capabilities::advertised_upper_effort(&entry.supported_thinking_levels, level)
                }).unwrap_or_else(|| crate::capabilities::anthropic_upper_effort(max_effort, level));
                if wire_level == ThinkingLevel::Off {
                    let kind = match off_behavior {
                        AnthropicOffBehavior::BetweenTools => "between_tools",
                        _ => "disabled",
                    };
                    payload.insert("thinking".to_owned(), json!({ "type": kind }));
                    return Ok(());
                }
                let target_effort = crate::capabilities::thinking_level_suffix(wire_level);
                payload.insert("thinking".to_owned(), json!({ "type": "adaptive" }));
                payload.insert("output_config".to_owned(), json!({ "effort": target_effort }));
            }
        },
        AnthropicThinkingMode::Budgeted { allow_disabled } => match req.thinking {
            ThinkingLevel::Off => {
                if allow_disabled {
                    payload.insert("thinking".to_owned(), json!({ "type": "disabled" }));
                } else {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=off is not supported by model {}", req.model_id),
                    });
                }
            }
            ThinkingLevel::Persistent => {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: "native ChatGPT 6.3 Persistent".into(),
                });
            }
            level => {
                if let Some(raw_budget) = config.thinking_budgets.for_level(level) {
                    // Anthropic requires budget_tokens < max_tokens (and >= 1024 when enabled).
                    let clamped = if req.max_output_tokens > 1 {
                        raw_budget.min(req.max_output_tokens - 1)
                    } else {
                        0
                    };
                    if clamped >= 1024 {
                        payload.insert(
                            "thinking".to_owned(),
                            json!({ "type": "enabled", "budget_tokens": clamped }),
                        );
                    } else if allow_disabled {
                        payload.insert("thinking".to_owned(), json!({ "type": "disabled" }));
                    } else {
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!(
                                "max_output_tokens ({}) must exceed minimum thinking budget (1024) for model {}",
                                req.max_output_tokens, req.model_id
                            ),
                        });
                    }
                }
            }
        },
        AnthropicThinkingMode::None => {
            if !matches!(req.thinking, ThinkingLevel::Off | ThinkingLevel::Max) {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: format!("thinking={:?} is not supported by model {}", req.thinking, req.model_id),
                });
            }
        }
    }
    Ok(())
}

fn convert_anthropic_messages(
    messages: &[Message],
    active_turn_start: usize,
    strip_client_before_active: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut wire: Vec<Value> = Vec::new();

    for (msg_idx, msg) in messages.iter().enumerate() {
        let wire_role = match msg.role {
            Role::System => continue,
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
        };
        let is_real_user = msg.starts_user_turn();

        // A2: 活跃回合及工具循环（msg_idx >= active_turn_start）绝不按 msg.complete 提前剥离思考块。
        let strip_this_msg = strip_client_before_active && msg_idx < active_turn_start && msg.complete;

        let mut blocks_out = Vec::new();

        if wire_role == "assistant" && !strip_this_msg {
            // A3: 优先原样重放已捕获的 native_items（thinking 必须带非空 signature；redacted_thinking 原样保留）。
            let mut replayed_native_thinking = false;
            for item in &msg.native_items {
                if item.backend != "anthropic" {
                    continue;
                }
                match item.kind.as_str() {
                    "thinking" => {
                        let has_sig = item
                            .payload
                            .get("signature")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                        if has_sig {
                            let mut obj = item.payload.clone();
                            if let Some(m) = obj.as_object_mut() {
                                m.insert("type".to_owned(), json!("thinking"));
                            }
                            blocks_out.push(obj);
                            replayed_native_thinking = true;
                        }
                    }
                    "redacted_thinking" => {
                        if item.payload.get("data").and_then(Value::as_str).is_some() {
                            let mut obj = item.payload.clone();
                            if let Some(m) = obj.as_object_mut() {
                                m.insert("type".to_owned(), json!("redacted_thinking"));
                            }
                            blocks_out.push(obj);
                            replayed_native_thinking = true;
                        }
                    }
                    _ => {}
                }
            }
            // 若没有 native_items 思考条目，仅当 Block::Reasoning 带真实非空 signature 时才重放；绝不伪造无签名 thinking。
            if !replayed_native_thinking {
                for block in &msg.blocks {
                    if let Block::Reasoning { text, signature } = block {
                        if let Some(sig) = signature.as_deref().filter(|s| !s.is_empty()) {
                            blocks_out.push(json!({
                                "type": "thinking",
                                "thinking": text,
                                "signature": sig,
                            }));
                        }
                    }
                }
            }
        }

        for block in &msg.blocks {
            match block {
                Block::Text { text } => {
                    blocks_out.push(json!({ "type": "text", "text": text }));
                }
                Block::Reasoning { .. } => {}
                Block::ToolUse { call_id, name, input, .. } => {
                    blocks_out.push(json!({
                        "type": "tool_use",
                        "id": call_id.as_str(),
                        "name": name,
                        "input": input,
                    }));
                }
                Block::ToolResult { call_id, content, is_error, images, .. } => {
                    blocks_out.push(json!({
                        "type": "tool_result",
                        "tool_use_id": call_id.as_str(),
                        "content": crate::tool_images::anthropic(content,images,image_resolver)?,
                        "is_error": is_error,
                    }));
                }
                Block::Image { blob, .. } => {
                    let b64 = resolve_image_base64(image_resolver, blob)?;
                    blocks_out.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": blob.media_type,
                            "data": b64,
                        }
                    }));
                }
                Block::PrefetchedContext { slices } => {
                    for slice in slices {
                        blocks_out.push(json!({
                            "type": "text",
                            "text": format!("[prefetch {}:{}..{} @ {}]\n{}", slice.path, slice.start_line, slice.end_line, slice.rev_short, slice.verbatim_lines),
                        }));
                    }
                }
                Block::SystemSquash { summary, .. } => {
                    blocks_out.push(json!({ "type": "text", "text": summary }));
                }
                Block::HarnessNote { source, text } => {
                    blocks_out.push(json!({
                        "type": "text",
                        "text": harness_types::format_harness_note(source, text),
                    }));
                }
            }
        }

        if blocks_out.is_empty() {
            continue;
        }

        // 合并连续同角色消息（如相邻 ToolResult），但真实用户消息各自独立。
        let can_merge = wire
            .last()
            .and_then(|prev| prev.get("role").and_then(Value::as_str))
            == Some(wire_role)
            && !is_real_user;
        if can_merge {
            if let Some(prev_content) = wire
                .last_mut()
                .and_then(|prev| prev.get_mut("content"))
                .and_then(Value::as_array_mut)
            {
                prev_content.extend(blocks_out);
                continue;
            }
        }

        wire.push(json!({
            "role": wire_role,
            "content": blocks_out,
        }));
    }

    Ok(wire)
}

fn is_cacheable_anthropic_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        // The API rejects a breakpoint on an empty text block.
        Some("text") => block["text"].as_str().is_some_and(|text| !text.trim().is_empty()),
        _ => true,
    }
}

fn attach_ephemeral_cache(obj: &mut Map<String, Value>, cache_ttl_secs: u64) {
    let val = if cache_ttl_secs >= 3600 {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    };
    obj.insert("cache_control".to_owned(), val);
}

/// 统计 Anthropic 请求体中 `cache_control` 断点的总数 / Count `cache_control` breakpoints in payload.
pub fn count_cache_breakpoints(payload: &Value) -> usize {
    let mut count = 0usize;
    for key in ["tools", "system"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            count += arr.iter().filter(|v| v.get("cache_control").is_some()).count();
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                count += blocks
                    .iter()
                    .filter(|b| b.get("cache_control").is_some())
                    .count();
            }
        }
    }
    count
}

/// A5 + A6 断点注入：工具定义、稳定系统层，以及请求尾部。
/// Content after the last breakpoint is billed at the full input price on every request, so the last
/// one follows the tail: each tool-loop step then reads what the previous step wrote and pays only for
/// what it adds. The window is append-only, so the earlier tail stays a valid prefix.
/// Thinking blocks never carry a breakpoint; at most four are used.
fn inject_anthropic_cache_breakpoints(
    tools: &mut [Value],
    system: &mut [Value],
    stable_system_len: usize,
    messages: &mut [Value],
    max_breakpoints: usize,
    cache_ttl_secs: u64,
) {
    // 先清理可能存在的非法 thinking cache_control。
    for msg in messages.iter_mut() {
        if let Some(arr) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in arr {
                if !is_cacheable_anthropic_block(block) {
                    if let Some(obj) = block.as_object_mut() {
                        obj.remove("cache_control");
                    }
                }
            }
        }
    }

    let budget = max_breakpoints.min(MAX_ANTHROPIC_CACHE_BREAKPOINTS);
    let mut used = 0usize;

    // 1. 工具定义尾块 / Tools definition boundary.
    if used < budget {
        if let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
            attach_ephemeral_cache(last_tool, cache_ttl_secs);
            used += 1;
        }
    }

    // 2 & 3. 系统提示层边界：仅锚定稳定系统层（排除动态追加的 Role::System / SystemSquash），避免后续折叠破坏缓存前缀。
    let stable_end = if stable_system_len > 0 {
        stable_system_len.min(system.len())
    } else {
        system.len()
    };
    if used < budget && stable_end > 1 {
        if let Some(first_sys) = system.first_mut().and_then(Value::as_object_mut) {
            attach_ephemeral_cache(first_sys, cache_ttl_secs);
            used += 1;
        }
    }
    if used < budget && stable_end >= 1 {
        if let Some(last_stable_sys) = system.get_mut(stable_end - 1).and_then(Value::as_object_mut) {
            attach_ephemeral_cache(last_stable_sys, cache_ttl_secs);
            used += 1;
        }
    }

    // 4. 请求尾部最后一个可缓存块 / The last cacheable block of the request.
    if used < budget {
        if let Some(tail) = messages
            .iter_mut()
            .rev()
            .filter_map(|message| message.get_mut("content").and_then(Value::as_array_mut))
            .find_map(|blocks| blocks.iter_mut().rev().find(|block| is_cacheable_anthropic_block(block)))
            .and_then(Value::as_object_mut)
        {
            attach_ephemeral_cache(tail, cache_ttl_secs);
        }
    }
}

#[derive(Clone, Debug)]
enum ActiveAnthropicBlock {
    Text,
    Thinking { text: String, signature: Option<String> },
    RedactedThinking { data: String },
    ToolUse {
        call_id: CallId,
        name: String,
        partial_json: String,
    },
}

/// Anthropic SSE 流解码器 / Stateful decoder for Anthropic `/v1/messages` SSE streams.
pub struct AnthropicStreamDecoder {
    observed_id: Option<String>,
    counters_seen: [bool;4],
    quota_bucket_id: QuotaBucketId,
    blocks: BTreeMap<usize, ActiveAnthropicBlock>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    cache_write_5m_tokens: Option<u64>,
    cache_write_1h_tokens: Option<u64>,
    saw_usage: bool,
    pub(crate) retry_signal: RetrySignal,
    saw_any_event: bool,
    saw_message_stop: bool,
    emitted_finished: bool,
    stop_reason: Option<String>,
}

impl AnthropicStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            observed_id: None,
            counters_seen: [false;4],
            blocks: BTreeMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            saw_usage: false,
            retry_signal: RetrySignal::default(),
            saw_any_event: false,
            saw_message_stop: false,
            emitted_finished: false,
            stop_reason: None,
        }
    }

    fn update_usage(&mut self, usage: &Value) {
        self.saw_usage = true;
        for (i, key) in ["input_tokens","output_tokens","cache_read_input_tokens","cache_creation_input_tokens"].iter().enumerate() {
            self.counters_seen[i] |= usage[*key].is_u64();
        }
        if let Some(v) = usage.get("input_tokens").and_then(Value::as_u64) {
            self.input_tokens = v;
        }
        if let Some(v) = usage.get("output_tokens").and_then(Value::as_u64) {
            self.output_tokens = v;
        }
        if let Some(v) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.cache_read_tokens = v;
        }
        if let Some(v) = usage.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            self.cache_write_tokens = v;
        }
        if let Some(cc) = usage.get("cache_creation").and_then(Value::as_object) {
            if let Some(v5) = cc.get("ephemeral_5m_input_tokens").and_then(Value::as_u64) {
                self.cache_write_5m_tokens = Some(v5);
            }
            if let Some(v1) = cc.get("ephemeral_1h_input_tokens").and_then(Value::as_u64) {
                self.cache_write_1h_tokens = Some(v1);
            }
            if usage.get("cache_creation_input_tokens").is_none() {
                let sum = self.cache_write_5m_tokens.unwrap_or(0)
                    + self.cache_write_1h_tokens.unwrap_or(0);
                if sum > 0 {
                    self.cache_write_tokens = sum;
                }
            }
        }
    }

    fn build_token_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            reasoning_tokens: None,
            cache_write_known: self.counters_seen[3]
                || self.cache_write_5m_tokens.is_some()
                || self.cache_write_1h_tokens.is_some(),
            cache_write_5m_tokens: self.cache_write_5m_tokens,
            cache_write_1h_tokens: self.cache_write_1h_tokens,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            quota_bucket_id: Some(self.quota_bucket_id.clone()),
        }
    }
}

fn map_anthropic_stop_reason(native: Option<&str>) -> String {
    match native {
        Some("tool_use") => "tool_calls".to_owned(),
        Some("max_tokens") => "length".to_owned(),
        Some("end_turn") | Some("stop_sequence") => "stop".to_owned(),
        Some(other) if !other.is_empty() => other.to_owned(),
        _ => "stop".to_owned(),
    }
}

impl SseEventDecoder for AnthropicStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(trimmed).map_err(|err| ProviderError::Protocol {
            message: format!("invalid Anthropic SSE JSON: {err}"),
        })?;
        self.saw_any_event = true;

        let event_type = val
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        let mut out = Vec::new();

        match event_type {
            "message_start" => {
                self.observed_id = val["message"]["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
                if let Some(usage) = val.pointer("/message/usage") {
                    self.update_usage(usage);
                    if usage["input_tokens"].is_u64() {
                        out.push(ModelEvent::ContextSnapshot {
                            input_tokens: self.build_token_usage().total_input_tokens(),
                        });
                    }
                }
            }
            "content_block_start" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(cb) = val.get("content_block") {
                    match cb.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            self.blocks.insert(index, ActiveAnthropicBlock::Text);
                            if let Some(t) = cb.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                out.push(ModelEvent::TextDelta { text: t.to_owned() });
                            }
                        }
                        Some("thinking") => {
                            let init_text = cb.get("thinking").and_then(Value::as_str).unwrap_or("").to_owned();
                            let init_sig = cb.get("signature").and_then(Value::as_str).map(str::to_owned);
                            if !init_text.is_empty() {
                                out.push(ModelEvent::ReasoningDelta { text: init_text.clone() });
                            }
                            self.blocks.insert(
                                index,
                                ActiveAnthropicBlock::Thinking {
                                    text: init_text,
                                    signature: init_sig,
                                },
                            );
                        }
                        Some("redacted_thinking") => {
                            let data = cb.get("data").and_then(Value::as_str).unwrap_or("").to_owned();
                            self.blocks.insert(
                                index,
                                ActiveAnthropicBlock::RedactedThinking { data },
                            );
                        }
                        Some("tool_use") => {
                            let id = cb.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                            let name = cb.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                            let init_input = match cb.get("input") {
                                Some(Value::Object(m)) if !m.is_empty() => {
                                    serde_json::to_string(m).unwrap_or_default()
                                }
                                _ => String::new(),
                            };
                            self.blocks.insert(
                                index,
                                ActiveAnthropicBlock::ToolUse {
                                    call_id: CallId::new(id),
                                    name,
                                    partial_json: init_input,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = val.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    out.push(ModelEvent::TextDelta { text: text.to_owned() });
                                }
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(thinking) = delta.get("thinking").and_then(Value::as_str) {
                                if let Some(ActiveAnthropicBlock::Thinking { text, .. }) = self.blocks.get_mut(&index) {
                                    text.push_str(thinking);
                                }
                                if !thinking.is_empty() {
                                    out.push(ModelEvent::ReasoningDelta {
                                        text: thinking.to_owned(),
                                    });
                                }
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                if let Some(ActiveAnthropicBlock::Thinking { signature, .. }) = self.blocks.get_mut(&index) {
                                    let buf = signature.get_or_insert_with(String::new);
                                    buf.push_str(sig);
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                if let Some(ActiveAnthropicBlock::ToolUse { partial_json, .. }) = self.blocks.get_mut(&index) {
                                    partial_json.push_str(part);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = self.blocks.remove(&index) {
                    match block {
                        ActiveAnthropicBlock::Text => {}
                        ActiveAnthropicBlock::Thinking { text, signature } => {
                            if let Some(sig) = signature.filter(|s| !s.is_empty()) {
                                out.push(ModelEvent::NativeItemCaptured {
                                    item: NativeItem {
                                        backend: "anthropic".to_owned(),
                                        kind: "thinking".to_owned(),
                                        payload: json!({
                                            "type": "thinking",
                                            "thinking": text,
                                            "signature": sig,
                                        }),
                                    },
                                });
                            }
                        }
                        ActiveAnthropicBlock::RedactedThinking { data } => {
                            out.push(ModelEvent::NativeItemCaptured {
                                item: NativeItem {
                                    backend: "anthropic".to_owned(),
                                    kind: "redacted_thinking".to_owned(),
                                    payload: json!({
                                        "type": "redacted_thinking",
                                        "data": data,
                                    }),
                                },
                            });
                        }
                        ActiveAnthropicBlock::ToolUse { call_id, name, partial_json } => {
                            let input: Value = if partial_json.trim().is_empty() {
                                json!({})
                            } else {
                                serde_json::from_str(&partial_json).map_err(|err| {
                                    ProviderError::Protocol {
                                        message: format!("invalid Anthropic tool_use input JSON: {err}"),
                                    }
                                })?
                            };
                            out.push(ModelEvent::ToolCall {
                                call_id,
                                name,
                                input,
                            });
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = val.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(usage) = val.get("usage") {
                    self.update_usage(usage);
                }
            }
            "message_stop" => {
                self.saw_message_stop = true;
                if let Some(id) = self.observed_id.as_deref() {
                    let [input,output,read,write] = self.counters_seen;
                    out.push(crate::response_observation::direct(
                        "anthropic", id, self.saw_usage.then(||self.build_token_usage()).as_ref(), input, output, read, write,
                    ));
                }
                if self.saw_usage {
                    out.push(ModelEvent::Usage {
                        usage: self.build_token_usage(),
                    });
                }
                if !self.emitted_finished {
                    self.emitted_finished = true;
                    out.push(ModelEvent::Finished {
                        finish_reason: map_anthropic_stop_reason(self.stop_reason.as_deref()),
                        native_finish_reason: self.stop_reason.clone(),
                    });
                }
            }
            "error" => {
                if val["error"]["type"] == "overloaded_error" { self.retry_signal.reject(); }
                let msg = val
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");
                return Err(ProviderError::Protocol {
                    message: msg.to_owned(),
                });
            }
            _ => {}
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if !self.saw_any_event {
            return Ok(Vec::new());
        }
        if !self.saw_message_stop {
            // S2: 提前 EOF 不得刷新未闭合的 ToolUse，必须显式报协议错误。
            self.blocks.clear();
            return Err(ProviderError::Protocol {
                message: "Anthropic SSE stream ended prematurely before message_stop".to_owned(),
            });
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod anthropic_hardening_tests {
    use super::*;
    use harness_types::{ProviderId, RunId, SessionId, StepId, Tier};

    fn sample_req(model_id: &str, thinking: ThinkingLevel, max_output_tokens: u64) -> PreparedRequest {
        PreparedRequest {
            session_id: SessionId::new("s1"),
            run_id: RunId::new("r1"),
            step_id: StepId::new("st1"),
            provider_id: ProviderId::new("anthropic"),
            model_id: model_id.to_owned(),
            tier: Tier::Med,
            thinking,
            quota_bucket_id: QuotaBucketId::new("anthropic:api"),
            system_layers: vec!["sys".to_owned()],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens,
        }
    }

    #[test]
    fn clear_thinking_omitted_when_thinking_disabled_or_clamped_off() {
        let mut table = CapabilityTable::default();
        table.register_or_fold_provider_models(
            "anthropic",
            "anthropic",
            &["claude-no-think".into()],
            &[(
                "claude-no-think".into(),
                crate::capabilities::DynamicModelCapabilities {
                    supported_thinking_levels: Some(vec![ThinkingLevel::Off]),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            None,
        );
        let cfg = AnthropicConfig::default();
        let payload = build_anthropic_payload_with_options(
            &sample_req("claude-no-think", ThinkingLevel::Max, 4096),
            &cfg,
            &table,
            None,
        )
        .unwrap();
        assert_eq!(payload["thinking"]["type"], "disabled");
        assert!(payload.get("context_management").is_none());
    }

    #[test]
    fn budgeted_mode_rejects_persistent_and_clamps_budget_below_max_tokens() {
        let mut table = CapabilityTable::default();
        let mut entry = table.get("anthropic", "claude-haiku-5-5").unwrap().clone();
        entry.model_id = "claude-budgeted-test".to_owned();
        entry.thinking_mode = ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Budgeted {
            allow_disabled: true,
        });
        entry.supported_thinking_levels = crate::capabilities::levels_from_thinking_mode(entry.thinking_mode);
        table.register(entry);
        let cfg = AnthropicConfig::default();
        let err = build_anthropic_payload_with_options(
            &sample_req("claude-budgeted-test", ThinkingLevel::Persistent, 8192),
            &cfg,
            &table,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ProviderError::CapabilityUnsupported { .. }));

        // ThinkingBudgetConfig default xhigh=16384 exceeds max_output_tokens=4096 -> must clamp to 4095.
        let payload = build_anthropic_payload_with_options(
            &sample_req("claude-budgeted-test", ThinkingLevel::XHigh, 4096),
            &cfg,
            &table,
            None,
        )
        .unwrap();
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert_eq!(payload["thinking"]["budget_tokens"], 4095);
    }

    #[test]
    fn cache_write_known_reflects_actual_usage_fields() {
        let mut dec = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
        dec.update_usage(&json!({"input_tokens": 100, "output_tokens": 10}));
        assert!(!dec.build_token_usage().cache_write_known);

        dec.update_usage(&json!({"cache_creation_input_tokens": 0}));
        assert!(dec.build_token_usage().cache_write_known);
    }
}