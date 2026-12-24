//! OpenAI Chat Completions & DeepSeek compatible native adapter (SPEC 3.2, W07).
//!
//! 支持特性 / Supported features:
//! - OpenAI 与 DeepSeek 双 Dialect：DeepSeek thinking 工具续轮回传 `reasoning_content`，OpenAI 绝不发送（B1）
//! - 按模型能力校验 `ThinkingLevel`：OpenAI `Off` 发 `"none"`（拒绝 `o3` `Off`/`gpt-5` `XHigh`），DeepSeek `deepseek-reasoner` 拒绝 `Off`（B3）
//! - DeepSeek 默认通道桶 `deepseek:api`，免费池显式白名单匹配（U2）；端到端 `quota_bucket_id` 与未知缓存写语义（U1/U3）
//! - `[DONE]` + `finish_reason` 完整性校验与提前 EOF 丢弃未确认工具调用（S2）、O1 图像解析与 SEC1/SEC2

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use harness_types::{
    Block, CallId, Message, ModelEvent, PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities, Role,
    ThinkingLevel, ThinkingTextAvailability, TokenUsage, ToolImage, WireRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::capabilities::{
    resolve_openai_reasoning_effort, CapabilityTable, ChannelTtlConfig, DeepSeekThinkingMode, OpenAiReasoningMode,
    ProviderThinkingMode, DEFAULT_NATIVE_CACHE_TTL_SECS,
};
use crate::keeper_http::{
    current_native_stream_context, open_keeper_model_stream, KeeperModelRequest, NativeDecoderSpec,
};
use crate::optional_part::OptionalPart;
use crate::stream::{
    classify_inband_error, labelled_error_message, open_model_stream, HttpRequestSpec, HttpTimeoutConfig,
    HttpTransport, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
};
use crate::{
    build_request_key, compute_wire_hash, extract_tool_definitions, resolve_quota_bucket, resolve_v1_endpoint,
    tool_images, BoxFuture, ImageResolver, ModelStream, PreparedBucketStore, RequestProvider,
};

/// Chat Completions 适配器方言 / Dialect for OpenAI-compatible Chat Completions adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatCompletionsDialect {
    OpenAi,
    DeepSeek,
}

/// Chat Completions 适配器配置（自定义 `Debug` 脱敏 `api_key`，SEC1）。
/// Configuration for `ChatCompletionsProvider` (custom `Debug` redacts `api_key`, SEC1).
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
            // U2: DeepSeek 通道默认桶必须为 deepseek:api（免费池仅走显式模型白名单）。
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

/// OpenAI Chat Completions & DeepSeek 适配器 / Chat Completions provider adapter.
pub struct ChatCompletionsProvider {
    config: ChatCompletionsConfig,
    transport: Arc<dyn HttpTransport>,
    image_resolver: Option<Arc<dyn ImageResolver>>,
    capabilities_table: CapabilityTable,
    buckets: PreparedBucketStore,
    /// The pictures of tool results. Whether a model takes them is a guess until it was asked.
    tool_images: OptionalPart,
}

impl ChatCompletionsProvider {
    pub fn new(config: ChatCompletionsConfig) -> Self {
        let transport = Arc::new(ReqwestTransport::with_timeouts(config.http_timeouts));
        Self::with_transport(config, transport)
    }

    pub fn with_transport(config: ChatCompletionsConfig, transport: Arc<dyn HttpTransport>) -> Self {
        let mut ttl = ChannelTtlConfig::default();
        match config.dialect {
            ChatCompletionsDialect::OpenAi => ttl.openai_cache_ttl_secs = config.cache_ttl_secs,
            ChatCompletionsDialect::DeepSeek => ttl.deepseek_cache_ttl_secs = config.cache_ttl_secs,
        }
        Self {
            config,
            transport,
            image_resolver: None,
            capabilities_table: CapabilityTable::new(ttl),
            buckets: PreparedBucketStore::default(),
            tool_images: OptionalPart::new(tool_images::remove_chat_messages, tool_images::may_refuse_images),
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

    pub fn config(&self) -> &ChatCompletionsConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_chat_completions_payload_with_options(
            req,
            &self.config,
            &self.capabilities_table,
            self.image_resolver.as_deref(),
        )
    }
}

impl RequestProvider for ChatCompletionsProvider {
    fn capabilities(&self) -> RequestCapabilities {
        let mut caps = RequestCapabilities::native_api(self.config.cache_ttl_secs);
        caps.can_strip_thinking_in_window = self.config.strip_historical_thinking;
        caps.can_strip_thinking_mid_tool_loop =
            self.config.strip_historical_thinking && self.config.dialect != ChatCompletionsDialect::DeepSeek;
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
        caps.lossless_thinking_switch = false;
        if self.config.dialect == ChatCompletionsDialect::DeepSeek {
            caps.thinking_text_available = ThinkingTextAvailability::Always;
        }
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
        let mut payload =
            build_chat_completions_payload_with_options(&request, &self.config, table, self.image_resolver.as_deref())?;
        self.tool_images.leave_out_if_refused(&mut payload);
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

    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let transport = Arc::clone(&self.transport);
        let tool_images = self.tool_images.clone();
        let retry_policy = self.config.retry_policy.clone();
        let http_timeouts = self.config.http_timeouts;
        let idle_timeout = http_timeouts.stream_idle_timeout;
        let url = resolve_v1_endpoint(&self.config.base_url, "chat/completions");
        let api_key = self.config.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let dialect_label = match self.config.dialect {
            ChatCompletionsDialect::OpenAi => "OpenAI",
            ChatCompletionsDialect::DeepSeek => "DeepSeek",
        };
        let bucket = self.buckets.lookup(&request.request_key, &request.wire_hash).unwrap_or_else(|| {
            resolve_quota_bucket(
                &request.provider_id,
                &request.model_id,
                None,
                Some(&self.config.default_quota_bucket_id),
            )
        });
        let body = request.payload;

        Box::pin(async move {
            let key = api_key.ok_or_else(|| ProviderError::AuthRequired {
                message: format!("{dialect_label} Chat Completions api_key is not configured"),
            })?;
            let keeper = current_native_stream_context();
            let retry_observer = crate::stream::current_retry_observer();
            let send = move |body: Value| -> BoxFuture<Result<ModelStream, ProviderError>> {
                let spec = HttpRequestSpec {
                    url: url.clone(),
                    headers: vec![
                        ("content-type".to_owned(), "application/json".to_owned()),
                        ("authorization".to_owned(), format!("Bearer {key}")),
                    ],
                    body,
                };
                let (retry_policy, cancel, bucket) = (retry_policy.clone(), cancel.clone(), bucket.clone());
                if let Some(ctx) = keeper.clone() {
                    let decoder = NativeDecoderSpec::ChatCompletions { quota_bucket_id: bucket.0 };
                    let request = KeeperModelRequest {
                        timeouts: http_timeouts,
                        retry_policy,
                        retry_observer: retry_observer.clone(),
                        ..KeeperModelRequest::new(spec, decoder)
                    };
                    return Box::pin(open_keeper_model_stream(ctx, request, cancel));
                }
                let transport = Arc::clone(&transport);
                Box::pin(open_model_stream(transport, spec, retry_policy, cancel, idle_timeout, move || {
                    ChatCompletionsStreamDecoder::new(bucket.clone())
                }))
            };
            tool_images.open(body, send).await
        })
    }
}

pub fn build_chat_completions_payload(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
) -> Result<Value, ProviderError> {
    let mut ttl = ChannelTtlConfig::default();
    match config.dialect {
        ChatCompletionsDialect::OpenAi => ttl.openai_cache_ttl_secs = config.cache_ttl_secs,
        ChatCompletionsDialect::DeepSeek => ttl.deepseek_cache_ttl_secs = config.cache_ttl_secs,
    }
    let table = CapabilityTable::new(ttl);
    build_chat_completions_payload_with_options(req, config, &table, None)
}

pub fn build_chat_completions_payload_with_options(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(req.model_id));
    let max_tokens_field = match config.dialect {
        ChatCompletionsDialect::OpenAi => "max_completion_tokens",
        ChatCompletionsDialect::DeepSeek => "max_tokens",
    };
    payload.insert(max_tokens_field.to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));
    if config.stream_include_usage {
        payload.insert("stream_options".to_owned(), json!({ "include_usage": true }));
    }

    // B3: 按 Dialect 与模型能力校验并设置思考参数。
    apply_chat_thinking_config(&mut payload, req, config, table)?;

    let tools_arr: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            })
        })
        .collect();
    if !tools_arr.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools_arr));
    }

    if config.dialect == ChatCompletionsDialect::OpenAi
        && table
            .resolve(req.provider_id.as_str(), "openai", &req.model_id)
            .is_some_and(|entry| matches!(entry.thinking_mode, ProviderThinkingMode::OpenAi(_)))
    {
        let mut hasher = blake3::Hasher::new();
        hasher.update(crate::cache_cohort(req.session_id.as_str()).as_bytes());
        hasher.update(b":");
        hasher.update(req.provider_id.as_str().as_bytes());
        hasher.update(b":");
        hasher.update(req.model_id.as_bytes());
        let digest = hasher.finalize();
        payload.insert("prompt_cache_key".to_owned(), Value::String(format!("minar-{}", &digest.to_hex()[..32])));
    }

    let shows_tool_images = config.dialect == ChatCompletionsDialect::OpenAi
        && table.supports_vision(req.provider_id.as_str(), "openai", &req.model_id);
    let messages = convert_chat_messages(req, config, shows_tool_images, image_resolver)?;
    payload.insert("messages".to_owned(), Value::Array(messages));

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

fn apply_chat_thinking_config(
    payload: &mut Map<String, Value>,
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    table: &CapabilityTable,
) -> Result<(), ProviderError> {
    if table
        .get(req.provider_id.as_str(), &req.model_id)
        .is_some_and(|entry| entry.effort_variants.values().any(|wire| wire == &req.model_id))
    {
        return Ok(());
    }
    match config.dialect {
        ChatCompletionsDialect::OpenAi => {
            let mut level = req.thinking;
            let mode = match table.resolve(req.provider_id.as_str(), "openai", &req.model_id) {
                Some(entry) => match entry.thinking_mode {
                    ProviderThinkingMode::OpenAi(m) => {
                        let mode = entry.openai_reasoning_mode(m);
                        level = entry.openai_reasoning_level(mode, level);
                        mode
                    }
                    // Generic OpenAI-compatible gateways historically pass effort through.
                    ProviderThinkingMode::Fixed => OpenAiReasoningMode::Efforts {
                        allow_none: true,
                        allow_xhigh: true,
                        allow_max: crate::capabilities::is_gpt_model(&req.model_id),
                    },
                    ProviderThinkingMode::DeepSeek(_) if entry.provider_id.as_str() != "deepseek" => {
                        OpenAiReasoningMode::Efforts {
                            allow_none: true,
                            allow_xhigh: true,
                            allow_max: crate::capabilities::is_gpt_model(&req.model_id),
                        }
                    }
                    _ => {
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!("non-OpenAI model {} on OpenAI Chat adapter", req.model_id),
                        });
                    }
                },
                None => OpenAiReasoningMode::Efforts {
                    allow_none: true,
                    allow_xhigh: true,
                    allow_max: crate::capabilities::is_gpt_model(&req.model_id),
                },
            };
            if let Some(effort) = resolve_openai_reasoning_effort(&req.model_id, mode, level)? {
                payload.insert("reasoning_effort".to_owned(), json!(effort));
            }
        }
        ChatCompletionsDialect::DeepSeek => {
            let ds_mode = match table.resolve(req.provider_id.as_str(), "deepseek", &req.model_id) {
                Some(entry) => match entry.thinking_mode {
                    ProviderThinkingMode::DeepSeek(m) => m,
                    _ => {
                        return Err(ProviderError::CapabilityUnsupported {
                            capability: format!("non-DeepSeek model {} on DeepSeek Chat adapter", req.model_id),
                        });
                    }
                },
                None => DeepSeekThinkingMode::Toggleable,
            };
            match (ds_mode, req.thinking) {
                (_, ThinkingLevel::Persistent) => {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "native ChatGPT 6.3 Persistent".into(),
                    });
                }
                (DeepSeekThinkingMode::AlwaysOn, ThinkingLevel::Off) => {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!(
                            "thinking=off is not supported by always-on DeepSeek model {}",
                            req.model_id
                        ),
                    });
                }
                (_, ThinkingLevel::Off) => {
                    payload.insert("thinking".to_owned(), json!({ "type": "disabled" }));
                }
                (_, level) => {
                    payload.insert("thinking".to_owned(), json!({ "type": "enabled" }));
                    if ds_mode == DeepSeekThinkingMode::Toggleable {
                        payload.insert("reasoning_effort".to_owned(), json!(level));
                    }
                }
            }
        }
    }
    Ok(())
}

/// The messages of a request in order. A tool message is text only, so the pictures of tool results follow in a user
/// message. It waits for the last result of the batch, because nothing may stand between calls and their results.
struct ChatMessages<'a> {
    out: Vec<Value>,
    waiting: Vec<&'a ToolImage>,
    shows_tool_images: bool,
    image_resolver: Option<&'a dyn ImageResolver>,
}

impl<'a> ChatMessages<'a> {
    fn push(&mut self, message: Value) -> Result<(), ProviderError> {
        self.show_waiting()?;
        self.out.push(message);
        Ok(())
    }

    fn push_tool_result(&mut self, call_id: &CallId, content: &str, images: &'a [ToolImage]) {
        let text = if self.shows_tool_images {
            self.waiting.extend(images);
            tool_images::chat_result(content, images)
        } else {
            tool_images::fallback(content, images)
        };
        self.out.push(json!({ "role": "tool", "tool_call_id": call_id.as_str(), "content": text }));
    }

    fn show_waiting(&mut self) -> Result<(), ProviderError> {
        if !self.waiting.is_empty() {
            self.out.push(tool_images::chat_message(&std::mem::take(&mut self.waiting), self.image_resolver)?);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Value>, ProviderError> {
        self.show_waiting()?;
        Ok(self.out)
    }
}

fn convert_chat_messages(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
    shows_tool_images: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut messages = ChatMessages { out: Vec::new(), waiting: Vec::new(), shows_tool_images, image_resolver };
    let layers: Vec<&str> = req.system_layers.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
    if !layers.is_empty() {
        messages.push(json!({ "role": "system", "content": layers.join("\n\n") }))?;
    }

    // A real user message ends the tool loop; user-role ToolResult blocks do not.
    let deepseek_thinking = config.dialect == ChatCompletionsDialect::DeepSeek && req.thinking != ThinkingLevel::Off;
    let turn_start = Message::active_user_turn_start(&req.messages);
    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => {
                let text = msg.blocks.iter().filter_map(|b| match b {
                    Block::Text { text } => Some(text.as_str()),
                    Block::SystemSquash { summary, .. } => Some(summary.as_str()),
                    _ => None,
                });
                let text: Vec<&str> = text.collect();
                if !text.is_empty() {
                    messages.push(json!({ "role": "system", "content": text.join("\n") }))?;
                }
            }
            Role::User | Role::Tool => {
                for block in &msg.blocks {
                    if let Block::ToolResult { call_id, content, images, .. } = block {
                        messages.push_tool_result(call_id, content, images);
                    }
                }
                if let Some(content) = chat_user_content(msg, config.dialect, image_resolver)? {
                    messages.push(json!({ "role": "user", "content": content }))?;
                }
            }
            Role::Assistant => {
                let calls_tools = msg.blocks.iter().any(|b| matches!(b, Block::ToolUse { .. }));
                let replay_reasoning =
                    deepseek_thinking && (!config.strip_historical_thinking || (index >= turn_start && calls_tools));
                if let Some(message) = chat_assistant_message(msg, replay_reasoning)? {
                    messages.push(message)?;
                }
            }
        }
    }
    messages.finish()
}

/// What a message says besides its tool results: plain text, or a list of parts when there are pictures.
fn chat_user_content(
    msg: &Message,
    dialect: ChatCompletionsDialect,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Option<Value>, ProviderError> {
    let mut parts: Vec<Value> = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text } => parts.push(json!({ "type": "text", "text": text })),
            Block::Image { blob, .. } => {
                if dialect == ChatCompletionsDialect::DeepSeek {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: format!(
                            "vision image blob {} is not supported by DeepSeek Chat Completions",
                            blob.rev_short
                        ),
                    });
                }
                parts.push(tool_images::chat_image(image_resolver, blob)?);
            }
            Block::PrefetchedContext { slices } => {
                for slice in slices {
                    parts.push(json!({
                        "type": "text",
                        "text": format!("[prefetch {}:{}..{} @ {}]\n{}", slice.path, slice.start_line, slice.end_line, slice.rev_short, slice.verbatim_lines),
                    }));
                }
            }
            Block::SystemSquash { summary, .. } => parts.push(json!({ "type": "text", "text": summary })),
            Block::HarnessNote { source, text } => {
                parts.push(json!({ "type": "text", "text": harness_types::format_harness_note(source, text) }));
            }
            Block::Reasoning { .. } | Block::ToolUse { .. } | Block::ToolResult { .. } => {}
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let texts: Option<Vec<&str>> = parts.iter().map(|part| part["text"].as_str()).collect();
    Ok(Some(match texts {
        Some(texts) => json!(texts.join("\n")),
        None => Value::Array(parts),
    }))
}

fn chat_assistant_message(msg: &Message, replay_reasoning: bool) -> Result<Option<Value>, ProviderError> {
    let mut text = String::new();
    let mut has_text = false;
    let mut reasoning = None::<String>;
    let mut tool_calls: Vec<Value> = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text: part } => {
                has_text = true;
                text.push_str(part);
            }
            Block::Reasoning { text, .. } if replay_reasoning => {
                reasoning.get_or_insert_default().push_str(text);
            }
            Block::ToolUse { call_id, name, input, .. } => {
                let arguments = serde_json::to_string(input).map_err(|err| ProviderError::Protocol {
                    message: format!("failed to serialize chat tool arguments: {err}"),
                })?;
                let function = json!({ "name": name, "arguments": arguments });
                tool_calls.push(json!({ "id": call_id.as_str(), "type": "function", "function": function }));
            }
            _ => {}
        }
    }
    if !has_text && tool_calls.is_empty() && reasoning.is_none() {
        return Ok(None);
    }
    let content = if has_text || tool_calls.is_empty() { json!(text) } else { Value::Null };
    let mut message = json!({ "role": "assistant", "content": content });
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    if let Some(reasoning) = reasoning {
        message["reasoning_content"] = json!(reasoning);
    }
    Ok(Some(message))
}

#[derive(Clone, Debug, Default)]
struct ActiveChatToolCall {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
}

/// Chat Completions SSE 流解码器 / Stateful decoder for OpenAI/DeepSeek Chat Completions SSE streams.
pub struct ChatCompletionsStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    tool_calls: Vec<ActiveChatToolCall>,
    finish_reason: Option<String>,
    refusal: BTreeMap<usize, String>,
    latest_usage: Option<TokenUsage>,
    finished: bool,
}

impl ChatCompletionsStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            tool_calls: Vec::new(),
            finish_reason: None,
            refusal: BTreeMap::new(),
            latest_usage: None,
            finished: false,
        }
    }

    fn parse_usage(&self, usage: &Value) -> TokenUsage {
        let prompt_tokens = usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read_tokens = usage
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
            .unwrap_or(0);
        let uncached_input = prompt_tokens.saturating_sub(cache_read_tokens);
        let output_tokens = usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
        let reasoning_tokens = usage.pointer("/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64);
        TokenUsage {
            input_tokens: uncached_input,
            output_tokens,
            cache_read_tokens,
            // U3: Chat Completions 不报告显式缓存写入，保留 unknown 状态。
            cache_write_tokens: 0,
            reasoning_tokens,
            cache_write_known: false,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: None,
            cache_write_12h_tokens: None,
            quota_bucket_id: Some(self.quota_bucket_id.clone()),
        }
    }

    /// Whether the model came to an end. Until then a tool call can still be cut off.
    fn is_answered(&self) -> bool {
        self.finish_reason.is_some()
    }

    /// What is only known once the stream is over: the calls, the usage, and why the answer ended.
    fn finish(&mut self) -> Vec<ModelEvent> {
        if !self.is_answered() || std::mem::replace(&mut self.finished, true) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for call in std::mem::take(&mut self.tool_calls) {
            let input = harness_types::decode_tool_arguments(&call.arguments);
            out.push(ModelEvent::ToolCall { call_id: CallId::new(call.id), name: call.name, input });
        }
        out.extend(self.latest_usage.take().map(|usage| ModelEvent::Usage { usage }));
        let refused = self.refusal.values().any(|text| !text.is_empty());
        let finish_reason = match self.finish_reason.as_deref() {
            Some("stop") if refused => "refusal".to_owned(),
            native => map_chat_finish_reason(native),
        };
        out.push(ModelEvent::Finished { finish_reason, native_finish_reason: self.finish_reason.clone() });
        out
    }

    /// Adds one fragment to the call it belongs to.
    ///
    /// The protocol numbers the calls and sends id and name once. Compatible servers deviate: they leave the number
    /// out or give every call the same one, repeat the name, send an empty id later, or make up an id per fragment.
    fn add_tool_call_fragment(&mut self, fragment: &Value) {
        let index = fragment["index"].as_u64();
        let id = fragment["id"].as_str().unwrap_or("");
        let name = fragment["function"]["name"].as_str().unwrap_or("");
        let position = match index {
            Some(_) => self.tool_calls.iter().rposition(|call| call.index == index),
            None => self.tool_calls.len().checked_sub(1),
        };
        // Without a number a new id is the only sign of the next call; with one, the name has to come along.
        let belongs = |call: &ActiveChatToolCall| {
            id.is_empty() || call.id.is_empty() || call.id == id || (index.is_some() && name.is_empty())
        };
        let position = position.filter(|&at| belongs(&self.tool_calls[at])).unwrap_or_else(|| {
            self.tool_calls.push(ActiveChatToolCall { index, ..Default::default() });
            self.tool_calls.len() - 1
        });
        let call = &mut self.tool_calls[position];
        if call.id.is_empty() {
            id.clone_into(&mut call.id);
        }
        if call.name != name {
            call.name.push_str(name);
        }
        call.arguments.push_str(fragment["function"]["arguments"].as_str().unwrap_or(""));
    }
}

fn map_chat_finish_reason(native: Option<&str>) -> String {
    match native {
        Some("tool_calls") => "tool_calls".to_owned(),
        Some("length") => "length".to_owned(),
        Some("stop") => "stop".to_owned(),
        Some(other) if !other.is_empty() => other.to_owned(),
        _ => "stop".to_owned(),
    }
}

impl SseEventDecoder for ChatCompletionsStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        if trimmed == "[DONE]" {
            return Ok(self.finish());
        }

        let val: Value = serde_json::from_str(trimmed)
            .map_err(|err| ProviderError::Protocol { message: format!("invalid Chat Completions SSE JSON: {err}") })?;

        if let Some(error) = val.get("error").filter(|error| !error.is_null()) {
            // OpenAI sends an object; some compatible servers send the bare text.
            let text = error["message"].as_str().or(error.as_str()).unwrap_or("Chat Completions stream error");
            let label = error["code"].as_str().or(error["type"].as_str());
            return Err(classify_inband_error(error, labelled_error_message(text, label)));
        }

        if let Some(usage) = val.get("usage") {
            if usage.is_object() {
                self.latest_usage = Some(self.parse_usage(usage));
            }
        }

        let mut out = Vec::new();
        if let Some(choices) = val.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let index = choice["index"].as_u64().unwrap_or(0) as usize;
                if let Some(text) = choice.pointer("/delta/refusal").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.refusal.entry(index).or_default().push_str(text);
                    out.push(ModelEvent::TextDelta { text: text.to_owned() });
                }
                if let Some(full) = choice.pointer("/message/refusal").and_then(Value::as_str) {
                    let seen = self.refusal.entry(index).or_default();
                    if let Some(tail) = full.strip_prefix(seen.as_str()).filter(|s| !s.is_empty()) {
                        seen.push_str(tail);
                        out.push(ModelEvent::TextDelta { text: tail.to_owned() });
                    }
                }
                if let Some(delta) = choice.get("delta") {
                    let text = |field: &str| delta[field].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
                    // The same text under both names, or under the one the server knows.
                    if let Some(text) = text("reasoning_content").or_else(|| text("reasoning")) {
                        out.push(ModelEvent::ReasoningDelta { text });
                    }
                    if let Some(text) = text("content") {
                        out.push(ModelEvent::TextDelta { text });
                    }
                    for fragment in delta["tool_calls"].as_array().into_iter().flatten() {
                        self.add_tool_call_fragment(fragment);
                    }
                }
                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    self.finish_reason = Some(reason.to_owned());
                }
            }
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if !self.is_answered() {
            // S2: 提前 EOF 不得刷新未确认的 tool_calls，必须显式报协议错误。
            return Err(ProviderError::Protocol {
                message: "Chat Completions SSE stream ended prematurely without a finish_reason".to_owned(),
            });
        }
        // Some compatible servers never send [DONE].
        Ok(self.finish())
    }
}

#[cfg(test)]
mod deepseek_thinking_tests {
    use super::*;
    use harness_types::{ProviderId, RunId, SessionId, StepId, Tier};

    #[test]
    fn deepseek_toggleable_rejects_persistent_thinking() {
        let provider = ChatCompletionsProvider::new(ChatCompletionsConfig::deepseek());
        let req = PreparedRequest {
            session_id: SessionId::new("s"),
            run_id: RunId::new("r"),
            step_id: StepId::new("st"),
            provider_id: ProviderId::new("deepseek"),
            model_id: "deepseek-chat".to_owned(),
            tier: Tier::Med,
            thinking: ThinkingLevel::Persistent,
            quota_bucket_id: QuotaBucketId::new("deepseek:api"),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 4096,
        };
        assert!(matches!(provider.prepare(req), Err(ProviderError::CapabilityUnsupported { .. })));
    }
}
