//! OpenAI Responses API native adapter (SPEC 3.2, W07).
//!
//! 支持特性 / Supported features:
//! - 按模型能力校验 `ThinkingLevel`：`Off` 明确发送 `"none"`，拒绝不支持的 `Off`/`XHigh`（B3）
//! - 请求 summary 与 encrypted_content，捕获原生 `reasoning` item；默认只回传当前回合的（见 `optional_part`），显式关闭摘除则全部原样重放（B2）
//! - Quota buckets survive normalization; optional OpenAI write counts are not inferred.
//! - 提前 EOF 报错并丢弃未确认工具调用（S2）、真实 `input_image` 解析（O1）、配置密钥脱敏与超时（SEC1/SEC2）

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use harness_types::backend::StableDeveloperPrefix;
use harness_types::{
    Block, CallId, Message, ModelEvent, NativeItem, PreparedRequest, ProviderError, QuotaBucketId, RequestCapabilities,
    Role, StopClass, TokenUsage, WireRequest,
};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::capabilities::{
    resolve_openai_reasoning_effort, CapabilityTable, ChannelTtlConfig, OpenAiReasoningMode, ProviderThinkingMode,
    DEFAULT_NATIVE_CACHE_TTL_SECS,
};
use crate::keeper_http::{
    current_native_stream_context, open_keeper_model_stream, KeeperModelRequest, NativeDecoderSpec,
};
use crate::optional_part::OptionalPart;
use crate::stream::{
    classify_inband_error, labelled_error_message, open_model_stream, ClientOptions, HttpRequestSpec,
    HttpTimeoutConfig, HttpTransport, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
};
use crate::{
    active_turn_start_index, build_request_key, compute_wire_hash, extract_tool_definitions, resolve_quota_bucket,
    resolve_v1_endpoint, BoxFuture, ImageResolver, ModelStream, PreparedBucketStore, RequestProvider,
};

/// OpenAI Responses API 适配器配置（自定义 `Debug` 脱敏 `api_key`，SEC1）。
/// Configuration for `ResponsesProvider` (custom `Debug` redacts `api_key`, SEC1).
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

pub(crate) fn is_official_responses_endpoint(base_url: &str) -> bool {
    reqwest::Url::parse(&resolve_v1_endpoint(base_url, "responses"))
        .is_ok_and(|url| url.as_str() == "https://api.openai.com/v1/responses")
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
        self.stable_developer_prefix && is_official_responses_endpoint(&self.base_url)
    }

    /// An opted-in first-party payload must not leave this endpoint via a redirect.
    fn follow_redirects(&self) -> bool {
        !self.stable_prefix_enabled()
    }
}

/// OpenAI Responses API 适配器 / OpenAI Responses API provider.
pub struct ResponsesProvider {
    config: ResponsesConfig,
    transport: Arc<dyn HttpTransport>,
    image_resolver: Option<Arc<dyn ImageResolver>>,
    capabilities_table: CapabilityTable,
    buckets: PreparedBucketStore,
    /// The encrypted reasoning of the running turn. An endpoint cannot read what another account issued.
    reasoning: OptionalPart,
}

impl ResponsesProvider {
    pub fn new(config: ResponsesConfig) -> Self {
        let transport = ReqwestTransport::with_options(ClientOptions {
            follow_redirects: config.follow_redirects(),
            ..ClientOptions::new(config.http_timeouts.connect_timeout)
        });
        Self::with_transport(config, Arc::new(transport))
    }

    pub fn with_transport(config: ResponsesConfig, transport: Arc<dyn HttpTransport>) -> Self {
        let mut ttl = ChannelTtlConfig::default();
        ttl.openai_cache_ttl_secs = config.cache_ttl_secs;
        Self {
            config,
            transport,
            image_resolver: None,
            capabilities_table: CapabilityTable::new(ttl),
            buckets: PreparedBucketStore::default(),
            reasoning: OptionalPart::new(remove_reasoning, refuses_reasoning),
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

    pub fn config(&self) -> &ResponsesConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_responses_payload_with_options(
            req,
            &self.config,
            &self.capabilities_table,
            self.image_resolver.as_deref(),
        )
    }

    fn prepare_with_layout(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
        stable_prefix: Option<&StableDeveloperPrefix>,
    ) -> Result<WireRequest, ProviderError> {
        let mut payload = build_responses_payload_inner(
            &request,
            &self.config,
            table,
            self.image_resolver.as_deref(),
            stable_prefix,
        )?;
        self.reasoning.leave_out_if_refused(&mut payload);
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
}

impl RequestProvider for ResponsesProvider {
    fn capabilities(&self) -> RequestCapabilities {
        self.config.capabilities()
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, &self.capabilities_table)
    }

    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        self.prepare_with_layout(request, table, None)
    }

    fn prepare_with_stable_developer_prefix(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
        prefix: &StableDeveloperPrefix,
    ) -> Result<WireRequest, ProviderError> {
        self.prepare_with_layout(request, table, Some(prefix))
    }

    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let transport = Arc::clone(&self.transport);
        let reasoning = self.reasoning.clone();
        let retry_policy = self.config.retry_policy.clone();
        let http_timeouts = self.config.http_timeouts;
        let idle_timeout = http_timeouts.stream_idle_timeout;
        let url = resolve_v1_endpoint(&self.config.base_url, "responses");
        let read_openai_cache_writes = crate::direct_usage_billing_profile("responses", &self.config.base_url)
            == harness_types::UsageBillingProfile::OpenAiApi;
        let api_key = self.config.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let bucket = self.buckets.lookup(&request.request_key, &request.wire_hash).unwrap_or_else(|| {
            resolve_quota_bucket(
                &request.provider_id,
                &request.model_id,
                None,
                Some(&self.config.default_quota_bucket_id),
            )
        });
        let body = request.payload;
        let follow_redirects = self.config.follow_redirects();

        Box::pin(async move {
            let key = api_key.ok_or_else(|| ProviderError::AuthRequired {
                message: "OpenAI Responses api_key is not configured".to_owned(),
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
                    let decoder = NativeDecoderSpec::Responses { quota_bucket_id: bucket.0, read_openai_cache_writes };
                    let request = KeeperModelRequest {
                        timeouts: http_timeouts,
                        retry_policy,
                        follow_redirects,
                        retry_observer: retry_observer.clone(),
                        ..KeeperModelRequest::new(spec, decoder)
                    };
                    return Box::pin(open_keeper_model_stream(ctx, request, cancel));
                }
                Box::pin(open_model_stream(
                    Arc::clone(&transport),
                    spec,
                    retry_policy,
                    cancel,
                    idle_timeout,
                    move || {
                        let mut decoder = ResponsesStreamDecoder::new(bucket.clone());
                        decoder.read_openai_cache_writes = read_openai_cache_writes;
                        decoder
                    },
                ))
            };
            reasoning.open(body, send).await
        })
    }
}

pub fn build_responses_payload(req: &PreparedRequest, config: &ResponsesConfig) -> Result<Value, ProviderError> {
    let mut ttl = ChannelTtlConfig::default();
    ttl.openai_cache_ttl_secs = config.cache_ttl_secs;
    let table = CapabilityTable::new(ttl);
    build_responses_payload_with_options(req, config, &table, None)
}

pub fn build_responses_payload_with_options(
    req: &PreparedRequest,
    config: &ResponsesConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    build_responses_payload_inner(req, config, table, image_resolver, None)
}

fn build_responses_payload_inner(
    req: &PreparedRequest,
    config: &ResponsesConfig,
    table: &CapabilityTable,
    image_resolver: Option<&dyn ImageResolver>,
    stable_prefix: Option<&StableDeveloperPrefix>,
) -> Result<Value, ProviderError> {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(req.model_id));
    payload.insert("max_output_tokens".to_owned(), json!(req.max_output_tokens));
    payload.insert("stream".to_owned(), json!(true));

    let (standing, remaining) = stable_prefix
        .filter(|_| {
            config.stable_prefix_enabled()
                && req.provider_id.as_str() != "chatgpt"
                && crate::capabilities::supports_openai_responses_developer_prefix(&req.model_id)
        })
        .and_then(|prefix| prefix.split_verified(&req.system_layers))
        .unwrap_or((&[], &req.system_layers));
    let mut instructions: Vec<&str> = nonempty_layers(remaining).collect();
    // Retain existing top-level placement for system squash and other system message text.
    instructions.extend(req.messages.iter().filter(|m| m.role == Role::System).flat_map(|m| {
        m.blocks.iter().filter_map(|b| match b {
            Block::SystemSquash { summary, .. } => Some(summary.as_str()),
            Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
    }));
    if !instructions.is_empty() {
        payload.insert("instructions".to_owned(), json!(instructions.join("\n\n")));
    }

    // B2 + B3: 按模型能力校验推理档位；Off 显式发 "none"；启用推理时请求 encrypted_content 与 summary。
    // Folded models express thinking in the advertised wire ID, never a second time in the payload.
    if !table
        .get(req.provider_id.as_str(), &req.model_id)
        .is_some_and(|entry| entry.effort_variants.values().any(|wire| wire == &req.model_id))
    {
        let mut level = req.thinking;
        let mut openai_extensions = true;
        let reasoning_mode = match table.resolve(req.provider_id.as_str(), "responses", &req.model_id) {
            Some(entry) => match entry.thinking_mode {
                ProviderThinkingMode::OpenAi(m) => {
                    let mode = entry.openai_reasoning_mode(m);
                    level = entry.openai_reasoning_level(mode, level);
                    mode
                }
                _ => {
                    // A model family is not a wire protocol. Compatible endpoints may
                    // implement effort but not OpenAI summaries/encrypted reasoning.
                    openai_extensions = false;
                    let levels = &entry.supported_thinking_levels;
                    if !levels.contains(&level) {
                        level = crate::capabilities::advertised_upper_effort(levels, level)
                            .or_else(|| levels.iter().copied().filter(|l| *l < level).max())
                            .unwrap_or(harness_types::ThinkingLevel::Off);
                    }
                    entry.openai_reasoning_mode(OpenAiReasoningMode::Efforts {
                        allow_none: true,
                        allow_xhigh: true,
                        allow_max: true,
                    })
                }
            },
            None => OpenAiReasoningMode::Efforts {
                allow_none: true,
                allow_xhigh: true,
                allow_max: crate::capabilities::is_gpt_model(&req.model_id),
            },
        };

        let effort = resolve_openai_reasoning_effort(&req.model_id, reasoning_mode, level);
        let effort = if openai_extensions { effort? } else { effort.unwrap_or(None) };
        if let Some(effort) = effort {
            let mut reasoning_obj = Map::new();
            reasoning_obj.insert("effort".to_owned(), json!(effort));
            if openai_extensions && effort != "none" {
                if let Some(summary) = config.reasoning_summary.as_deref().filter(|s| !s.is_empty()) {
                    reasoning_obj.insert("summary".to_owned(), json!(summary));
                }
                payload.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
            }
            payload.insert("reasoning".to_owned(), Value::Object(reasoning_obj));
        }
    }

    let tools_arr: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    if !tools_arr.is_empty() {
        payload.insert("tools".to_owned(), Value::Array(tools_arr));
    }

    let vision = table.supports_vision(req.provider_id.as_str(), "responses", &req.model_id);
    let mut input = convert_responses_messages(req, config.strip_historical_thinking, vision, image_resolver)?;
    if !standing.is_empty() {
        let text = nonempty_layers(standing).collect::<Vec<_>>().join("\n\n");
        // On these models OpenAI renders top-level developer guidance after
        // input. Keeping the suffix there avoids moving turn-specific guidance
        // or changing the role/order of user, assistant and tool items.
        input.insert(
            0,
            json!({
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": text }],
            }),
        );
    }
    payload.insert("input".to_owned(), Value::Array(input));

    // OpenAI (and relays forwarding it) route cache lookups by prompt_cache_key; without it
    // multi-node relays never hit. Session-scoped, hashed so the raw id is not exposed.
    // chatgpt adds its own key in its adapter; endpoints resolved to a non-OpenAI thinking
    // mode (same signal as openai_extensions above) are compatible-only and may reject it.
    let openai_semantics = req.provider_id.as_str() != "chatgpt"
        && !matches!(
            table.resolve(req.provider_id.as_str(), "responses", &req.model_id)
                .map(|e| e.thinking_mode),
            Some(t) if !matches!(t, ProviderThinkingMode::OpenAi(_))
        );
    if openai_semantics {
        let digest =
            blake3::hash(format!("minar-prompt-cache:{}", crate::cache_cohort(req.session_id.as_str())).as_bytes());
        payload.insert("prompt_cache_key".to_owned(), json!(format!("minar-{}", &digest.to_hex()[..32])));
    }

    let mut payload = Value::Object(payload);
    config.extra_body.apply(&mut payload, &req.model_id);
    Ok(payload)
}

fn nonempty_layers(layers: &[String]) -> impl Iterator<Item = &str> {
    layers.iter().map(String::as_str).filter(|layer| !layer.is_empty())
}

/// The reasoning items of an answer as they came, to be sent back in front of it. A summary never becomes an item.
fn replayed_reasoning(msg: &Message) -> impl Iterator<Item = Value> + '_ {
    let native = |item: &&NativeItem| matches!(item.backend.as_str(), "responses" | "openai_responses");
    msg.native_items.iter().filter(native).filter(|item| item.kind == "reasoning").map(|item| {
        let mut reasoning = item.payload.clone();
        if let Some(fields) = reasoning.as_object_mut() {
            fields.insert("type".to_owned(), json!("reasoning"));
        }
        reasoning
    })
}

/// Whether the endpoint can go on from the reasoning of `msg`: it needs something behind it, and only the provider that
/// encrypted it can read it.
fn reasoning_continues(msg: &Message, provider_id: &str) -> bool {
    let answered_by = msg.native_items.iter().find(|item| item.kind == "request_backend");
    answered_by.is_none_or(|item| item.payload["provider_id"] == provider_id)
        && msg.blocks.iter().any(|block| matches!(block, Block::Text { .. } | Block::ToolUse { .. }))
}

/// Whether there was any.
fn remove_reasoning(body: &mut Value) -> bool {
    let Some(input) = body["input"].as_array_mut() else { return false };
    let before = input.len();
    input.retain(|item| item["type"] != "reasoning");
    input.len() != before
}

/// Upstreams name the item (`rs_…`), its encrypted content, or the place in the input where an item of this type is
/// not known.
fn refuses_reasoning(error: &ProviderError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    let says = |part: &str| text.contains(part);
    says("encrypted_content")
        || says("encrypted content")
        || says("item rs_")
        || says("'rs_")
        || says("input[") && says("'reasoning'")
}

fn convert_responses_messages(
    req: &PreparedRequest,
    strip_historical_thinking: bool,
    vision: bool,
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let mut items = Vec::new();
    let running_turn = active_turn_start_index(&req.messages);

    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::System => continue,
            Role::User => {
                let mut content = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            content.push(json!({ "type": "input_text", "text": text }));
                        }
                        Block::Image { blob, .. } => {
                            content.push(crate::tool_images::responses_image(image_resolver, blob)?);
                        }
                        Block::PrefetchedContext { slices } => {
                            for slice in slices {
                                content.push(json!({
                                    "type": "input_text",
                                    "text": format!("[prefetch {}:{}..{} @ {}]\n{}", slice.path, slice.start_line, slice.end_line, slice.rev_short, slice.verbatim_lines),
                                }));
                            }
                        }
                        Block::SystemSquash { summary, .. } => {
                            content.push(json!({ "type": "input_text", "text": summary }));
                        }
                        Block::HarnessNote { source, text } => {
                            content.push(json!({
                                "type": "input_text",
                                "text": harness_types::format_harness_note(source, text),
                            }));
                        }
                        Block::ToolResult { call_id, content: out, images, .. } => {
                            if !content.is_empty() {
                                items.push(json!({
                                    "type": "message",
                                    "role": "user",
                                    "content": std::mem::take(&mut content),
                                }));
                            }
                            items.push(json!({
                                "type": "function_call_output",
                                "call_id": call_id.as_str(),
                                "output": crate::tool_images::responses(out, images, vision, image_resolver)?,
                            }));
                        }
                        Block::Reasoning { .. } | Block::ToolUse { .. } => {}
                    }
                }
                if !content.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                }
            }
            Role::Tool => {
                for block in &msg.blocks {
                    if let Block::ToolResult { call_id, content, images, .. } = block {
                        items.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id.as_str(),
                            "output": crate::tool_images::responses(content, images, vision, image_resolver)?,
                        }));
                    }
                }
            }
            Role::Assistant => {
                if !strip_historical_thinking {
                    items.extend(replayed_reasoning(msg));
                } else if index >= running_turn && reasoning_continues(msg, req.provider_id.as_str()) {
                    let encrypted =
                        |item: &Value| item["encrypted_content"].as_str().is_some_and(|text| !text.is_empty());
                    items.extend(replayed_reasoning(msg).filter(encrypted));
                }

                let mut assistant_content = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            assistant_content.push(json!({
                                "type": "output_text",
                                "text": text,
                            }));
                        }
                        Block::ToolUse { call_id, name, input, .. } => {
                            if !assistant_content.is_empty() {
                                items.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": std::mem::take(&mut assistant_content),
                                }));
                            }
                            let arguments = serde_json::to_string(input).map_err(|err| ProviderError::Protocol {
                                message: format!("failed to serialize tool arguments: {err}"),
                            })?;
                            items.push(json!({
                                "type": "function_call",
                                "call_id": call_id.as_str(),
                                "name": name,
                                "arguments": arguments,
                            }));
                        }
                        Block::Reasoning { .. }
                        | Block::ToolResult { .. }
                        | Block::Image { .. }
                        | Block::PrefetchedContext { .. }
                        | Block::SystemSquash { .. }
                        | Block::HarnessNote { .. } => {}
                    }
                }
                if !assistant_content.is_empty() {
                    items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": assistant_content,
                    }));
                }
            }
        }
    }

    Ok(items)
}

#[derive(Clone, Debug)]
struct ActiveFunctionCall {
    output_index: Option<u64>,
    call_id: CallId,
    name: String,
    arguments: String,
}

/// OpenAI Responses SSE 流解码器 / Stateful decoder for OpenAI `/v1/responses` SSE streams.
pub struct ResponsesStreamDecoder {
    observed_id: Option<String>,
    quota_bucket_id: QuotaBucketId,
    active_calls: BTreeMap<String, ActiveFunctionCall>,
    /// Position and id of every call already emitted.
    emitted_calls: Vec<(Option<u64>, CallId)>,
    refusals: BTreeMap<(u64, u64), String>,
    saw_terminal_event: bool,
    requested_service_tier: Option<String>,
    // The subscription adapter and compatible relays are not the direct pricing protocol.
    pub(crate) read_openai_cache_writes: bool,
}

impl ResponsesStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            observed_id: None,
            active_calls: BTreeMap::new(),
            emitted_calls: Vec::new(),
            refusals: BTreeMap::new(),
            saw_terminal_event: false,
            requested_service_tier: None,
            read_openai_cache_writes: false,
        }
    }

    pub(crate) fn set_requested_service_tier(&mut self, tier: Option<String>) {
        self.requested_service_tier = tier;
    }

    /// Emits a call from its closing item, filled up with what was streamed before it.
    fn finish_call(
        &mut self,
        output_index: Option<u64>,
        item: &Value,
        tracked: Option<ActiveFunctionCall>,
        out: &mut Vec<ModelEvent>,
    ) {
        let text = |key: &str| item[key].as_str();
        let call_id = match (text("call_id"), &tracked) {
            (Some(id), _) => CallId::new(id),
            (None, Some(call)) => call.call_id.clone(),
            (None, None) => CallId::new(""),
        };
        let name = text("name").or(tracked.as_ref().map(|call| call.name.as_str())).unwrap_or("").to_owned();
        let arguments = text("arguments")
            .filter(|arguments| !arguments.is_empty())
            .or(tracked.as_ref().map(|call| call.arguments.as_str()))
            .unwrap_or("");
        let input = harness_types::decode_tool_arguments(arguments);
        self.emitted_calls.push((output_index, call_id.clone()));
        out.push(ModelEvent::ToolCall { call_id, name, input });
    }

    /// Emits the calls whose closing event never came: some compatible servers leave it out, and the turn would end
    /// without the call and without an error. The final output may give an item another id, so the position counts too.
    fn finish_open_calls(&mut self, output: &Value, out: &mut Vec<ModelEvent>) {
        for (index, item) in output.as_array().into_iter().flatten().enumerate() {
            let index = Some(index as u64);
            let call_id = item["call_id"].as_str().unwrap_or("");
            let same_call = |position: Option<u64>, id: &CallId| {
                position == index || (!call_id.is_empty() && id.as_str() == call_id)
            };
            if item["type"] != "function_call" || self.emitted_calls.iter().any(|(at, id)| same_call(*at, id)) {
                continue;
            }
            let key = self.active_calls.iter().find(|(_, call)| same_call(call.output_index, &call.call_id));
            let key = key.map(|(key, _)| key.clone());
            let tracked = key.and_then(|key| self.active_calls.remove(&key));
            // The id that was streamed is the one the rest of the turn knows.
            let mut item = item.clone();
            if let Some(call) = &tracked {
                item["call_id"] = json!(call.call_id.as_str());
            }
            self.finish_call(index, &item, tracked, out);
        }
        let mut open: Vec<_> = std::mem::take(&mut self.active_calls).into_values().collect();
        open.sort_by_key(|call| call.output_index);
        for call in open {
            self.finish_call(call.output_index, &Value::Null, Some(call), out);
        }
    }

    fn finish_refusal(&mut self, key: (u64, u64), full: &str, out: &mut Vec<ModelEvent>) {
        let seen = self.refusals.entry(key).or_default();
        if let Some(tail) = full.strip_prefix(seen.as_str()).filter(|s| !s.is_empty()) {
            seen.push_str(tail);
            out.push(ModelEvent::TextDelta { text: tail.to_owned() });
        }
    }

    fn finish_refusal_item(&mut self, index: u64, item: &Value, out: &mut Vec<ModelEvent>) {
        for (part_index, part) in item["content"].as_array().into_iter().flatten().enumerate() {
            if part["type"] == "refusal" {
                if let Some(full) = part["refusal"].as_str() {
                    self.finish_refusal((index, part_index as u64), full, out);
                }
            }
        }
    }

    fn parse_usage(&self, usage: &Value) -> TokenUsage {
        let total_input = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let output_tokens = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read_tokens =
            usage.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
        let non_read_input = total_input.saturating_sub(cache_read_tokens);
        let details = &usage["input_tokens_details"];
        let writes = if self.read_openai_cache_writes {
            let buckets = &details["cache_write_tokens_details"];
            let split = match (buckets["ttl_30m_tokens"].as_u64(), buckets["ttl_12h_tokens"].as_u64()) {
                (Some(short), Some(long)) => short.checked_add(long).map(|sum| (short, long, sum)),
                _ => None,
            };
            let total = match details.get("cache_write_tokens") {
                Some(total) => total.as_u64(),
                None => split.map(|(_, _, sum)| sum),
            }
            .filter(|&total| cache_read_tokens <= total_input && total <= non_read_input);
            let split = split.filter(|(_, _, sum)| Some(*sum) == total);
            (total, split)
        } else {
            (None, None)
        };
        let (cache_write_total, split) = writes;
        let reasoning_tokens = usage.pointer("/output_tokens_details/reasoning_tokens").and_then(Value::as_u64);
        TokenUsage {
            // Official Responses writes and reads are disjoint subsets of input;
            // exclude both from ordinary input. Missing/inconsistent writes stay unknown.
            input_tokens: non_read_input - cache_write_total.unwrap_or(0),
            output_tokens,
            cache_read_tokens,
            cache_write_tokens: cache_write_total.unwrap_or(0),
            reasoning_tokens,
            cache_write_known: cache_write_total.is_some(),
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            cache_write_30m_tokens: split.map(|(short, _, _)| short),
            cache_write_12h_tokens: split.map(|(_, long, _)| long),
            quota_bucket_id: Some(self.quota_bucket_id.clone()),
        }
    }
}

#[tokio::test]
async fn native_responses_meters_reported_openai_writes_without_applying_them_to_relays() {
    use std::task::{Context, Poll};
    struct BytesOnce(Option<bytes::Bytes>);
    impl futures_core::Stream for BytesOnce {
        type Item = Result<bytes::Bytes, ProviderError>;
        fn poll_next(mut self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.0.take().map(Ok))
        }
    }
    struct Mock(Value);
    impl HttpTransport for Mock {
        fn post_sse(
            &self,
            _: HttpRequestSpec,
            _: CancellationToken,
        ) -> BoxFuture<Result<crate::HttpSseResponse, crate::HttpTransportError>> {
            let data = json!({ "type":"response.completed", "response":{"status":"completed","usage":self.0} });
            Box::pin(async move {
                Ok(crate::HttpSseResponse {
                    status: 200,
                    stream: Box::pin(BytesOnce(Some(bytes::Bytes::from(format!(
                        "event: response.completed\ndata: {data}\n\n"
                    ))))),
                })
            })
        }
    }

    let usage = json!({
        "input_tokens":12000,"output_tokens":100,
        "input_tokens_details":{
            "cached_tokens":4000, "cache_write_tokens":7000,
            "cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}
        },
        "output_tokens_details":{"reasoning_tokens":20}
    });
    let decode = async |base_url: &str, usage: Value| {
        let provider = ResponsesProvider::with_transport(
            ResponsesConfig {
                base_url: base_url.into(),
                api_key: Some("fixture-not-a-key".into()),
                ..Default::default()
            },
            Arc::new(Mock(usage)),
        );
        let wire = provider
            .prepare(PreparedRequest {
                session_id: "fixture".into(),
                run_id: "r".into(),
                step_id: "s".into(),
                provider_id: "openai".into(),
                model_id: "gpt-5".into(),
                tier: harness_types::Tier::Low,
                thinking: harness_types::ThinkingLevel::Low,
                quota_bucket_id: "fixture".into(),
                system_layers: vec![],
                messages: vec![],
                tools_schema: json!([]),
                max_output_tokens: 100,
            })
            .unwrap();
        let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            if let ModelEvent::Usage { usage } = event.unwrap() {
                return usage;
            }
        }
        panic!("no usage on completed response");
    };
    let official = "https://api.openai.com/v1";
    let u = decode(official, usage.clone()).await;
    assert_eq!(
        (u.input_tokens, u.cache_read_tokens, u.cache_write_tokens, u.total_input_tokens()),
        (1000, 4000, 7000, 12000)
    );
    assert_eq!((u.output_tokens, u.reasoning_tokens), (100, Some(20)));
    assert_eq!((u.cache_write_30m_tokens, u.cache_write_12h_tokens), (Some(3000), Some(4000)));
    assert_eq!((u.cache_write_5m_tokens, u.cache_write_1h_tokens), (None, None));
    assert!(u.cache_write_known);

    // Existing compatible gateways may emit look-alike fields; no new billing categorization.
    let relay = decode("https://relay.example/v1", usage.clone()).await;
    assert_eq!((relay.input_tokens, relay.cache_write_known, relay.cache_write_30m_tokens), (8000, false, None));

    let mut total_only = usage.clone();
    total_only["input_tokens_details"].as_object_mut().unwrap().remove("cache_write_tokens_details");
    let u = decode(official, total_only).await;
    assert!(u.cache_write_known);
    assert_eq!((u.input_tokens, u.cache_write_tokens, u.cache_write_30m_tokens), (1000, 7000, None));

    let mut wrong_split = usage.clone();
    wrong_split["input_tokens_details"]["cache_write_tokens_details"]["ttl_30m_tokens"] = json!(5000);
    let u = decode(official, wrong_split).await;
    assert!(u.cache_write_known);
    assert_eq!((u.input_tokens, u.cache_write_tokens, u.cache_write_12h_tokens), (1000, 7000, None));

    let mut impossible = usage.clone();
    impossible["input_tokens_details"]["cache_write_tokens"] = json!(9000);
    let u = decode(official, impossible).await;
    assert_eq!((u.input_tokens, u.cache_write_known, u.cache_write_30m_tokens), (8000, false, None));

    let mut absent = usage.clone();
    absent["input_tokens_details"] = json!({"cached_tokens":4000});
    let u = decode(official, absent.clone()).await;
    assert_eq!((u.input_tokens, u.cache_write_known, u.cache_write_12h_tokens), (8000, false, None));
    absent["input_tokens_details"]["cache_write_tokens"] = json!(0);
    absent["input_tokens_details"]["cache_write_tokens_details"] = json!({"ttl_30m_tokens":0,"ttl_12h_tokens":0});
    let u = decode(official, absent).await;
    assert_eq!((u.input_tokens, u.cache_write_known, u.cache_write_12h_tokens), (8000, true, Some(0)));
}

#[test]
fn reports_actual_service_tier_without_equating_it_to_requested_tier() {
    let mut decoder = ResponsesStreamDecoder::new("test".into());
    decoder.set_requested_service_tier(Some("priority".into()));
    for (event, tier) in [("response.created", "flex"), ("response.completed", "default")] {
        let output = decoder
            .on_sse_event(SseEvent {
                event: None,
                data: json!({"type":event,"response":{"service_tier":tier}}).to_string(),
                id: None,
                retry_ms: None,
            })
            .unwrap();
        assert!(matches!(&output[0], ModelEvent::NativeItemCaptured { item }
            if item.payload["service_tier"] == tier && item.payload["requested_service_tier"] == "priority"));
    }
}

impl SseEventDecoder for ResponsesStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(trimmed)
            .map_err(|err| ProviderError::Protocol { message: format!("invalid OpenAI Responses SSE JSON: {err}") })?;

        let event_type = val.get("type").and_then(Value::as_str).or(event.event.as_deref()).unwrap_or("");

        let mut out = Vec::new();
        if matches!(event_type, "response.created" | "response.completed" | "response.incomplete") {
            if let Some(id) = val["response"]["id"].as_str().filter(|id| !id.is_empty()) {
                self.observed_id = Some(id.to_owned());
            }
            let tier = val.pointer("/response/service_tier").and_then(Value::as_str);
            if tier.is_some() || (event_type != "response.created" && self.requested_service_tier.is_some()) {
                out.push(ModelEvent::NativeItemCaptured { item: NativeItem {
                    backend: "responses".into(), kind: "service_tier".into(),
                    payload: json!({"service_tier": tier, "event": event_type, "requested_service_tier": self.requested_service_tier}),
                }});
            }
        }

        let output_index = val["output_index"].as_u64().unwrap_or(0);
        let part_key = (output_index, val["content_index"].as_u64().unwrap_or(0));
        match event_type {
            "response.refusal.delta" => {
                if let Some(delta) = val["delta"].as_str().filter(|s| !s.is_empty()) {
                    self.refusals.entry(part_key).or_default().push_str(delta);
                    out.push(ModelEvent::TextDelta { text: delta.to_owned() });
                }
            }
            "response.refusal.done" | "response.content_part.done" => {
                if let Some(full) = val["refusal"].as_str().or_else(|| val["part"]["refusal"].as_str()) {
                    self.finish_refusal(part_key, full, &mut out);
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        out.push(ModelEvent::TextDelta { text: delta.to_owned() });
                    }
                }
            }
            "response.reasoning_summary_part.added" => {
                // 多段摘要之间补段落分隔，否则各段标题首尾相连。
                if val["summary_index"].as_u64().unwrap_or(0) > 0 {
                    out.push(ModelEvent::ReasoningDelta {
                        text: "

"
                        .to_owned(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        out.push(ModelEvent::ReasoningDelta { text: delta.to_owned() });
                    }
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let item_key = item.get("id").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
                            val.get("output_index").and_then(Value::as_u64).unwrap_or(0).to_string()
                        });
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("id").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_owned();
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                        let args = item.get("arguments").and_then(Value::as_str).unwrap_or("").to_owned();
                        self.active_calls.insert(
                            item_key,
                            ActiveFunctionCall {
                                output_index: val["output_index"].as_u64(),
                                call_id: CallId::new(call_id),
                                name,
                                arguments: args,
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let item_key = val
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| val.get("output_index").and_then(Value::as_u64).unwrap_or(0).to_string());
                if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                    if let Some(call) = self.active_calls.get_mut(&item_key) {
                        call.arguments.push_str(delta);
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let item_key = val
                    .get("item_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| val.get("output_index").and_then(Value::as_u64).unwrap_or(0).to_string());
                if let Some(full) = val.get("arguments").and_then(Value::as_str) {
                    if let Some(call) = self.active_calls.get_mut(&item_key) {
                        call.arguments = full.to_owned();
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call") => {
                            let item_key =
                                item.get("id").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| {
                                    val.get("output_index").and_then(Value::as_u64).unwrap_or(0).to_string()
                                });
                            let tracked = self.active_calls.remove(&item_key);
                            self.finish_call(val["output_index"].as_u64(), item, tracked, &mut out);
                        }
                        Some("message") => self.finish_refusal_item(output_index, item, &mut out),
                        Some("reasoning") => {
                            // B2: 完整捕获原生 reasoning item（含 id / summary / encrypted_content）。
                            out.push(ModelEvent::NativeItemCaptured {
                                item: NativeItem {
                                    backend: "responses".to_owned(),
                                    kind: "reasoning".to_owned(),
                                    payload: item.clone(),
                                },
                            });
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                self.saw_terminal_event = true;
                for (index, item) in val["response"]["output"].as_array().into_iter().flatten().enumerate() {
                    self.finish_refusal_item(index as u64, item, &mut out);
                }
                self.finish_open_calls(&val["response"]["output"], &mut out);
                if let Some(usage) = val.pointer("/response/usage") {
                    out.push(ModelEvent::Usage { usage: self.parse_usage(usage) });
                }
                if let Some(id) = self.observed_id.as_deref() {
                    let usage = &val["response"]["usage"];
                    let read = usage["input_tokens_details"]["cached_tokens"].as_u64();
                    let input = usage["input_tokens"].as_u64();
                    out.push(crate::response_observation::direct(
                        "responses",
                        id,
                        Some(&self.parse_usage(usage)),
                        input.is_some(),
                        usage["output_tokens"].is_u64(),
                        read.zip(input).is_some_and(|(a, b)| a <= b),
                        true,
                    ));
                }
                let native_status = val.pointer("/response/status").and_then(Value::as_str).map(str::to_owned);
                let class = if event_type == "response.incomplete" {
                    match StopClass::of(
                        val.pointer("/response/incomplete_details/reason").and_then(Value::as_str).unwrap_or_default(),
                    ) {
                        StopClass::Normal => StopClass::Truncated,
                        class => class,
                    }
                } else if self.refusals.values().any(|text| !text.is_empty()) {
                    StopClass::Safety
                } else {
                    StopClass::Normal
                };
                let finish_reason = class.finish_reason(false).to_owned();
                out.push(ModelEvent::Finished { finish_reason, native_finish_reason: native_status });
            }
            "response.failed" | "error" => {
                // response.failed 把错误放在 response.error；顶层 error 事件的 message、code 直接在事件上。
                // response.failed nests the error under response.error; a top-level error event carries message and code itself.
                let field = |name: &str| {
                    [val.pointer("/response/error"), val.get("error"), Some(&val)]
                        .into_iter()
                        .flatten()
                        .find_map(|node| node.get(name).and_then(Value::as_str).filter(|s| !s.is_empty()))
                };
                let nested = val.pointer("/response/error").or_else(|| val.get("error")).unwrap_or(&Value::Null);
                let kind = nested["type"].as_str();
                let message = labelled_error_message(
                    field("message").unwrap_or("Responses stream error"),
                    field("code").or(kind),
                );
                return Err(classify_inband_error(&json!({ "code": field("code"), "type": kind }), message));
            }
            _ => {}
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if !self.saw_terminal_event {
            // S2: 提前 EOF 不得刷新未闭合的 function_call，必须显式报协议错误。
            self.active_calls.clear();
            return Err(ProviderError::Protocol {
                message: "OpenAI Responses SSE stream ended prematurely before response.completed".to_owned(),
            });
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;

    #[test]
    fn refusals_of_reasoning_items_are_recognised_by_what_they_name() {
        let refuses = |message: &str| refuses_reasoning(&ProviderError::Protocol { message: message.into() });
        for message in [
            "HTTP 400: The encrypted content for item rs_1 could not be verified. Reason: Encrypted content could not be \
             decrypted or parsed. (invalid_encrypted_content)",
            "Item 'rs_1' of type 'reasoning' was provided without its required following item.",
            "Item with id 'rs_1' not found. Items are not persisted when `store` is set to false.",
            "Unknown parameter: 'input[1].encrypted_content'.",
            "Invalid value: 'reasoning'. Supported values are: 'message' and 'function_call'. (input[1].type)",
        ] {
            assert!(refuses(message), "{message}");
        }
        for message in
            ["HTTP 400: Unsupported value: 'max' for 'reasoning.effort'", "HTTP 400: input[2].content is too long"]
        {
            assert!(!refuses(message), "{message}");
        }
    }

    #[test]
    fn only_the_reasoning_items_are_taken_out() {
        let item = |kind: &str| json!({ "type": kind });
        let mut body = json!({ "input": [item("message"), item("reasoning"), item("function_call")] });
        assert!(remove_reasoning(&mut body));
        assert_eq!(body, json!({ "input": [item("message"), item("function_call")] }));
        assert!(!remove_reasoning(&mut body), "nothing is left to take out");
    }
}
