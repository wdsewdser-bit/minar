//! Anthropic Messages API Adapter（W07）。
//! Anthropic Messages API adapter (W07).
//!
//! 功能 / Features:
//! - 最多 4 个 `cache_control` 断点注入与超限截断（tools / system / messages）；
//! - `clear_thinking_20251015` 与历史 `Block::Reasoning` 按开关剥离或保留；
//! - SSE 流解码为规范 `ModelEvent`（TextDelta / ReasoningDelta / ToolCall / Usage / Finished）；
//! - Usage 规范化（in / cache_read / cache_write / out）并填充 `quota_bucket_id`。

use std::collections::BTreeMap;
use std::sync::Arc;

use harness_types::{
    Block, CallId, Message, ModelEvent, PreparedRequest, ProviderError, QuotaBucketId,
    RequestCapabilities, Role, ThinkingLevel, TokenUsage, WireRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::capabilities::DEFAULT_NATIVE_CACHE_TTL_SECS;
use crate::stream::{
    post_sse_with_retry, sse_bytes_to_model_stream, HttpRequestSpec, HttpTransport,
    ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
};
use crate::{
    build_request_key, compute_wire_hash, extract_tool_definitions, resolve_quota_bucket,
    BoxFuture, ModelStream, NormalizedUsage, RequestProvider,
};

/// Anthropic Messages 单次请求硬性允许的最大 `cache_control` 断点数 / Max `cache_control` breakpoints allowed by Anthropic.
pub const MAX_ANTHROPIC_CACHE_BREAKPOINTS: usize = 4;

/// 默认思考预算配置 / Default thinking token budgets per `ThinkingLevel`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    fn budget_for(&self, level: ThinkingLevel) -> Option<u64> {
        match level {
            ThinkingLevel::Off => None,
            ThinkingLevel::Low => Some(self.low),
            ThinkingLevel::Medium => Some(self.medium),
            ThinkingLevel::High => Some(self.high),
            ThinkingLevel::XHigh => Some(self.xhigh),
        }
    }
}

/// Anthropic Messages Adapter 配置 / Configuration for `AnthropicProvider`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnthropicConfig {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub anthropic_version: String,
    #[serde(default)]
    pub beta_headers: Vec<String>,
    /// 每通道缓存有效期（秒，默认 300，可配置）/ Per-channel cache TTL in seconds (default 300, configurable).
    pub cache_ttl_secs: u64,
    /// 是否剥离历史已封口消息中的 `Block::Reasoning`（对应 `enable_rationale` 开关）。
    /// Whether to strip historical `Block::Reasoning` from completed messages.
    pub strip_historical_thinking: bool,
    /// 在剥离历史思考时是否同时注入 Anthropic `clear_thinking_20251015` 服务端编辑策略。
    /// Whether to emit `context_management.edits` (`clear_thinking_20251015`) when stripping thinking.
    pub emit_clear_thinking_edit: bool,
    /// 注入的 `cache_control` 断点上限（固定夹紧到 <= 4）/ Max breakpoints to inject (clamped to <= 4).
    pub max_cache_breakpoints: usize,
    pub default_quota_bucket_id: QuotaBucketId,
    pub thinking_budgets: ThinkingBudgetConfig,
    pub retry_policy: RetryPolicy,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com".to_owned(),
            api_key: None,
            anthropic_version: "2023-06-01".to_owned(),
            beta_headers: Vec::new(),
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            strip_historical_thinking: true,
            emit_clear_thinking_edit: true,
            max_cache_breakpoints: MAX_ANTHROPIC_CACHE_BREAKPOINTS,
            default_quota_bucket_id: QuotaBucketId::new("anthropic:api"),
            thinking_budgets: ThinkingBudgetConfig::default(),
            retry_policy: RetryPolicy::default(),
        }
    }
}

/// Anthropic Messages 原生 API Adapter / Anthropic Messages native API adapter.
#[derive(Clone)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    transport: Arc<dyn HttpTransport>,
}

impl AnthropicProvider {
    /// 使用默认 `ReqwestTransport`（rustls）构建 / Construct with default `ReqwestTransport` (rustls).
    pub fn new(config: AnthropicConfig) -> Self {
        Self {
            config,
            transport: Arc::new(ReqwestTransport::new()),
        }
    }

    /// 使用自定义 `HttpTransport` 构建（便于测试注入 Mock）/ Construct with custom `HttpTransport`.
    pub fn with_transport(config: AnthropicConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    /// 返回当前配置只读引用 / Borrow provider configuration.
    pub fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    /// 构造带自定义选项的线格式载荷（纯函数，便于测试直接校验断点与 thinking 开关）。
    /// Build wire payload with explicit config (pure helper for deterministic testing).
    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_anthropic_payload(req, &self.config)
    }
}

impl RequestProvider for AnthropicProvider {
    fn capabilities(&self) -> RequestCapabilities {
        // Opus / Fable 切思考能力未验证，按 false 处理；cache_ttl_secs 取每通道配置。
        // Opus/Fable thinking switch is unverified -> false; cache_ttl_secs is per-channel configurable.
        RequestCapabilities::native_api(self.config.cache_ttl_secs)
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        let payload = build_anthropic_payload(&request, &self.config)?;
        let wire_hash = compute_wire_hash(&payload)?;
        Ok(WireRequest {
            request_key: build_request_key(&request),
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
        let config = self.config.clone();
        let transport = Arc::clone(&self.transport);
        let quota_bucket_id = resolve_quota_bucket(
            &request.provider_id,
            &request.model_id,
            None,
            Some(&config.default_quota_bucket_id),
        );
        Box::pin(async move {
            let url = format!("{}/v1/messages", config.base_url.trim_end_matches('/'));
            let mut headers = vec![
                ("anthropic-version".to_owned(), config.anthropic_version.clone()),
                ("content-type".to_owned(), "application/json".to_owned()),
                ("accept".to_owned(), "text/event-stream".to_owned()),
            ];
            if let Some(ref key) = config.api_key {
                if !key.trim().is_empty() {
                    headers.push(("x-api-key".to_owned(), key.clone()));
                }
            }
            if !config.beta_headers.is_empty() {
                headers.push(("anthropic-beta".to_owned(), config.beta_headers.join(",")));
            }
            let spec = HttpRequestSpec {
                url,
                headers,
                body: request.payload,
            };
            let resp = post_sse_with_retry(&transport, spec, &config.retry_policy, cancel.clone()).await?;
            let decoder = AnthropicStreamDecoder::new(quota_bucket_id);
            Ok(sse_bytes_to_model_stream(resp.stream, decoder, cancel))
        })
    }
}

/// 按配置构造 Anthropic Messages 请求体：含 4 断点注入/截断与 `clear_thinking`/历史 thinking 处理。
/// Build Anthropic Messages wire JSON: 4-breakpoint injection/truncation + clear_thinking/history toggle.
pub fn build_anthropic_payload(
    req: &PreparedRequest,
    config: &AnthropicConfig,
) -> Result<Value, ProviderError> {
    let mut system_blocks: Vec<Value> = req
        .system_layers
        .iter()
        .filter(|s| !s.trim().is_empty())
        .map(|layer| {
            json!({
                "type": "text",
                "text": layer,
            })
        })
        .collect();

    let tools: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.parameters,
            })
        })
        .collect();

    // 转换并合并连续同角色消息（Role::Tool 归入 user 的 tool_result），同时按开关剥离或保留历史 thinking。
    // Convert messages, merge consecutive same-role turns (Role::Tool -> user), and apply thinking toggle.
    let mut wire_messages: Vec<WireAnthropicMessage> = Vec::new();
    for msg in &req.messages {
        if msg.role == Role::System {
            for b in &msg.blocks {
                if let Block::Text { text } = b {
                    if !text.trim().is_empty() {
                        system_blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
            }
            continue;
        }

        let role = match msg.role {
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
            Role::System => unreachable!(),
        };
        let blocks = convert_message_blocks(msg, config.strip_historical_thinking);
        if blocks.is_empty() {
            continue;
        }

        if let Some(last) = wire_messages.last_mut() {
            if last.role == role {
                last.content.extend(blocks);
                last.is_pinned = last.is_pinned || msg.is_pinned;
                continue;
            }
        }
        wire_messages.push(WireAnthropicMessage {
            role,
            content: blocks,
            is_pinned: msg.is_pinned,
        });
    }

    let messages_json: Vec<Value> = wire_messages
        .iter()
        .map(|m| {
            json!({
                "role": m.role,
                "content": m.content,
            })
        })
        .collect();

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(req.model_id.clone()));
    body.insert("max_tokens".to_owned(), json!(req.max_output_tokens));
    body.insert("stream".to_owned(), Value::Bool(true));

    if !system_blocks.is_empty() {
        body.insert("system".to_owned(), Value::Array(system_blocks));
    }
    if !tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    body.insert("messages".to_owned(), Value::Array(messages_json));

    if let Some(budget) = config.thinking_budgets.budget_for(req.thinking) {
        let effective_budget = if req.max_output_tokens > 1024 && budget >= req.max_output_tokens {
            req.max_output_tokens - 1
        } else {
            budget
        };
        body.insert(
            "thinking".to_owned(),
            json!({
                "type": "enabled",
                "budget_tokens": effective_budget,
            }),
        );
        if config.strip_historical_thinking && config.emit_clear_thinking_edit {
            body.insert(
                "context_management".to_owned(),
                json!({
                    "edits": [
                        {
                            "type": "clear_thinking_20251015",
                            "keep": {
                                "type": "thinking_turns",
                                "value": 1
                            }
                        }
                    ]
                }),
            );
        }
    }

    let mut payload = Value::Object(body);
    let pinned_indices: Vec<usize> = wire_messages
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| if m.is_pinned { Some(idx) } else { None })
        .collect();
    let max_bp = config.max_cache_breakpoints.min(MAX_ANTHROPIC_CACHE_BREAKPOINTS);
    inject_cache_breakpoints(&mut payload, config.cache_ttl_secs, &pinned_indices, max_bp);
    Ok(payload)
}

struct WireAnthropicMessage {
    role: &'static str,
    content: Vec<Value>,
    is_pinned: bool,
}

fn convert_message_blocks(msg: &Message, strip_historical_thinking: bool) -> Vec<Value> {
    let mut out = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text } => {
                out.push(json!({ "type": "text", "text": text }));
            }
            Block::Reasoning { text, signature } => {
                // 当剥离开关开启且消息已封口时剥离历史思考；关闭开关（或未封口当前步）时保留。
                // Strip historical thinking on completed messages when enabled; keep when disabled or incomplete.
                if strip_historical_thinking && msg.complete {
                    continue;
                }
                let mut obj = Map::new();
                obj.insert("type".to_owned(), Value::String("thinking".to_owned()));
                obj.insert("thinking".to_owned(), Value::String(text.clone()));
                if let Some(sig) = signature {
                    obj.insert("signature".to_owned(), Value::String(sig.clone()));
                }
                out.push(Value::Object(obj));
            }
            Block::ToolUse { call_id, name, input, .. } => {
                out.push(json!({
                    "type": "tool_use",
                    "id": call_id.as_str(),
                    "name": name,
                    "input": input,
                }));
            }
            Block::ToolResult { call_id, content, is_error, .. } => {
                out.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call_id.as_str(),
                    "content": content,
                    "is_error": is_error,
                }));
            }
            Block::Image { blob, alt_text } => {
                let desc = match alt_text {
                    Some(alt) if !alt.is_empty() => format!("[image:{} rev:{} alt:{}]", blob.media_type, blob.rev_short, alt),
                    _ => format!("[image:{} rev:{} blake3:{}]", blob.media_type, blob.rev_short, blob.blake3),
                };
                out.push(json!({ "type": "text", "text": desc }));
            }
            Block::PrefetchedContext { slices } => {
                let rendered: Vec<String> = slices
                    .iter()
                    .map(|s| format!("<slice path=\"{}\" lines=\"{}-{}\" rev=\"{}\" reason=\"{}\">\n{}\n</slice>", s.path, s.start_line, s.end_line, s.rev_short, s.reason, s.verbatim_lines))
                    .collect();
                out.push(json!({
                    "type": "text",
                    "text": format!("<prefetched_context>\n{}\n</prefetched_context>", rendered.join("\n")),
                }));
            }
            Block::SystemSquash { summary, squashed_through_seq } => {
                out.push(json!({
                    "type": "text",
                    "text": format!("<system_squash through_seq=\"{squashed_through_seq}\">{summary}</system_squash>"),
                }));
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum BreakpointTarget {
    ToolsLast(usize),
    SystemBlock(usize),
    MessageLastBlock(usize, usize),
}

/// 构造符合通道 `cache_ttl_secs` 的 `cache_control` 对象。
/// Build `cache_control` marker reflecting per-channel `cache_ttl_secs`.
pub fn cache_control_marker(cache_ttl_secs: u64) -> Value {
    if cache_ttl_secs >= 3600 {
        json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        json!({ "type": "ephemeral" })
    }
}

/// 按优先级注入最多 `max_breakpoints`（<= 4）个 `cache_control` 断点，超额自动截断。
/// Inject up to `max_breakpoints` (<= 4) prioritized `cache_control` breakpoints and truncate excess.
pub fn inject_cache_breakpoints(
    payload: &mut Value,
    cache_ttl_secs: u64,
    pinned_message_indices: &[usize],
    max_breakpoints: usize,
) {
    let cap = max_breakpoints.min(MAX_ANTHROPIC_CACHE_BREAKPOINTS);
    if cap == 0 {
        let _ = truncate_cache_breakpoints(payload, 0);
        return;
    }

    let marker = cache_control_marker(cache_ttl_secs);
    let mut candidates: Vec<BreakpointTarget> = Vec::new();

    let tools_len = payload.get("tools").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    let sys_len = payload.get("system").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
    let msgs_len = payload.get("messages").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);

    // 高优先级核心 4 断点：tools 末尾、system 末尾、messages 倒数第 2 条、messages 末条。
    // Core 4 prioritized breakpoints: last tool, last system block, penultimate message, last message.
    if tools_len > 0 {
        candidates.push(BreakpointTarget::ToolsLast(tools_len - 1));
    }
    if sys_len > 0 {
        candidates.push(BreakpointTarget::SystemBlock(sys_len - 1));
    }
    if msgs_len >= 1 {
        if let Some(last_block) = last_content_block_idx(payload, msgs_len - 1) {
            candidates.push(BreakpointTarget::MessageLastBlock(msgs_len - 1, last_block));
        }
    }
    if msgs_len >= 2 {
        if let Some(prev_block) = last_content_block_idx(payload, msgs_len - 2) {
            candidates.push(BreakpointTarget::MessageLastBlock(msgs_len - 2, prev_block));
        }
    }

    // 额外候选断点（Pin 消息与多段 system 前缀）：按上限截断，确保总断点数永不超 4。
    // Additional candidates (pinned messages & earlier system layers): truncated so total never exceeds 4.
    for &pin_idx in pinned_message_indices {
        if pin_idx < msgs_len {
            if let Some(block_idx) = last_content_block_idx(payload, pin_idx) {
                let target = BreakpointTarget::MessageLastBlock(pin_idx, block_idx);
                if !candidates.contains(&target) {
                    candidates.push(target);
                }
            }
        }
    }
    if sys_len > 1 {
        for idx in (0..(sys_len - 1)).rev() {
            let target = BreakpointTarget::SystemBlock(idx);
            if !candidates.contains(&target) {
                candidates.push(target);
            }
        }
    }

    // 截断至 <= cap（最多 4 个）/ Truncate candidates to <= cap (max 4).
    candidates.truncate(cap);

    for target in candidates {
        match target {
            BreakpointTarget::ToolsLast(idx) => {
                if let Some(obj) = payload
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .and_then(|arr| arr.get_mut(idx))
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("cache_control".to_owned(), marker.clone());
                }
            }
            BreakpointTarget::SystemBlock(idx) => {
                if let Some(obj) = payload
                    .get_mut("system")
                    .and_then(Value::as_array_mut)
                    .and_then(|arr| arr.get_mut(idx))
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("cache_control".to_owned(), marker.clone());
                }
            }
            BreakpointTarget::MessageLastBlock(msg_idx, block_idx) => {
                if let Some(obj) = payload
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                    .and_then(|msgs| msgs.get_mut(msg_idx))
                    .and_then(|m| m.get_mut("content"))
                    .and_then(Value::as_array_mut)
                    .and_then(|blocks| blocks.get_mut(block_idx))
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("cache_control".to_owned(), marker.clone());
                }
            }
        }
    }

    let _ = truncate_cache_breakpoints(payload, cap);
}

fn last_content_block_idx(payload: &Value, msg_idx: usize) -> Option<usize> {
    let len = payload
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|msgs| msgs.get(msg_idx))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| blocks.len())
        .unwrap_or(0);
    len.checked_sub(1)
}

/// 统计载荷中 `cache_control` 断点总数 / Count total `cache_control` markers in an Anthropic payload.
pub fn count_cache_breakpoints(payload: &Value) -> usize {
    let mut count = 0usize;
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        for t in tools {
            if t.get("cache_control").is_some() {
                count += 1;
            }
        }
    }
    if let Some(sys) = payload.get("system").and_then(Value::as_array) {
        for s in sys {
            if s.get("cache_control").is_some() {
                count += 1;
            }
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("cache_control").is_some() {
                        count += 1;
                    }
                }
            }
        }
    }
    count
}

/// 若载荷中已有 `cache_control` 断点数超过 `max_breakpoints`，按保留尾部与静态前缀原则截断超额断点。
/// Truncate excess `cache_control` markers in-place if total exceeds `max_breakpoints`, returning final count.
pub fn truncate_cache_breakpoints(payload: &mut Value, max_breakpoints: usize) -> usize {
    let cap = max_breakpoints.min(MAX_ANTHROPIC_CACHE_BREAKPOINTS);
    let total = count_cache_breakpoints(payload);
    if total <= cap {
        return total;
    }

    // 收集全部带 cache_control 的位置，按保留优先级：tools 末 -> system 末 -> messages 末 2 条 -> 其余。
    // Collect all marker coordinates; keep tools_last, system_last, last 2 message markers, then drop excess.
    let mut positions: Vec<(u8, usize, usize)> = Vec::new();
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        for (i, t) in tools.iter().enumerate() {
            if t.get("cache_control").is_some() {
                positions.push((0, i, 0));
            }
        }
    }
    if let Some(sys) = payload.get("system").and_then(Value::as_array) {
        for (i, s) in sys.iter().enumerate() {
            if s.get("cache_control").is_some() {
                positions.push((1, i, 0));
            }
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for (mi, m) in msgs.iter().enumerate() {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                for (bi, b) in blocks.iter().enumerate() {
                    if b.get("cache_control").is_some() {
                        positions.push((2, mi, bi));
                    }
                }
            }
        }
    }

    let tools_last_pos = positions.iter().filter(|p| p.0 == 0).last().copied();
    let sys_last_pos = positions.iter().filter(|p| p.0 == 1).last().copied();
    let msg_tail_two: Vec<(u8, usize, usize)> = positions
        .iter()
        .filter(|p| p.0 == 2)
        .rev()
        .take(2)
        .copied()
        .collect();

    let mut keep: Vec<(u8, usize, usize)> = Vec::new();
    if let Some(p) = tools_last_pos {
        if keep.len() < cap {
            keep.push(p);
        }
    }
    if let Some(p) = sys_last_pos {
        if keep.len() < cap && !keep.contains(&p) {
            keep.push(p);
        }
    }
    for p in msg_tail_two.into_iter().rev() {
        if keep.len() < cap && !keep.contains(&p) {
            keep.push(p);
        }
    }
    for p in &positions {
        if keep.len() < cap && !keep.contains(p) {
            keep.push(*p);
        }
    }

    for pos in positions {
        if keep.contains(&pos) {
            continue;
        }
        match pos {
            (0, i, _) => {
                if let Some(obj) = payload
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .and_then(|a| a.get_mut(i))
                    .and_then(Value::as_object_mut)
                {
                    obj.remove("cache_control");
                }
            }
            (1, i, _) => {
                if let Some(obj) = payload
                    .get_mut("system")
                    .and_then(Value::as_array_mut)
                    .and_then(|a| a.get_mut(i))
                    .and_then(Value::as_object_mut)
                {
                    obj.remove("cache_control");
                }
            }
            (2, mi, bi) => {
                if let Some(obj) = payload
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                    .and_then(|a| a.get_mut(mi))
                    .and_then(|m| m.get_mut("content"))
                    .and_then(Value::as_array_mut)
                    .and_then(|b| b.get_mut(bi))
                    .and_then(Value::as_object_mut)
                {
                    obj.remove("cache_control");
                }
            }
            _ => {}
        }
    }

    count_cache_breakpoints(payload)
}

#[derive(Debug)]
enum ActiveBlock {
    Text,
    Thinking,
    Other,
    ToolUse {
        call_id: String,
        name: String,
        partial_json: String,
    },
}

/// Anthropic Messages SSE 流解码器 / Stateful SSE event decoder for Anthropic Messages API.
pub struct AnthropicStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    blocks: BTreeMap<usize, ActiveBlock>,
    usage: TokenUsage,
    saw_usage: bool,
    finish_reason: Option<String>,
    native_finish_reason: Option<String>,
    finished_emitted: bool,
}

impl AnthropicStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            blocks: BTreeMap::new(),
            usage: TokenUsage::default(),
            saw_usage: false,
            finish_reason: None,
            native_finish_reason: None,
            finished_emitted: false,
        }
    }

    /// 返回带 `quota_bucket_id` 的规范化用量 / Return normalized usage tagged with `quota_bucket_id`.
    pub fn normalized_usage(&self) -> Option<NormalizedUsage> {
        if self.saw_usage {
            Some(NormalizedUsage::from_token_usage(
                self.quota_bucket_id.clone(),
                self.usage.clone(),
            ))
        } else {
            None
        }
    }

    fn merge_usage(&mut self, usage_val: &Value) {
        let Some(obj) = usage_val.as_object() else {
            return;
        };
        self.saw_usage = true;
        if let Some(v) = obj.get("input_tokens").and_then(Value::as_u64) {
            self.usage.input_tokens = v;
        }
        if let Some(v) = obj.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_read_tokens = v;
        }
        if let Some(v) = obj.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_write_tokens = v;
        } else if let Some(cc) = obj.get("cache_creation").and_then(Value::as_object) {
            let w5 = cc
                .get("ephemeral_5m_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let w1h = cc
                .get("ephemeral_1h_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if w5 + w1h > 0 {
                self.usage.cache_write_tokens = w5 + w1h;
            }
        }
        if let Some(v) = obj.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output_tokens = v;
        }
    }
}

impl SseEventDecoder for AnthropicStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|err| ProviderError::Protocol {
            message: format!("invalid JSON in Anthropic SSE frame: {err}"),
        })?;

        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        let mut out = Vec::new();
        match ev_type {
            "ping" => {}
            "message_start" => {
                if let Some(u) = val.get("message").and_then(|m| m.get("usage")) {
                    self.merge_usage(u);
                }
            }
            "content_block_start" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(cb) = val.get("content_block") {
                    let cb_type = cb.get("type").and_then(Value::as_str).unwrap_or("");
                    let active = match cb_type {
                        "text" => ActiveBlock::Text,
                        "thinking" => ActiveBlock::Thinking,
                        "tool_use" => ActiveBlock::ToolUse {
                            call_id: cb
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            name: cb
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            partial_json: String::new(),
                        },
                        _ => ActiveBlock::Other,
                    };
                    self.blocks.insert(index, active);
                }
            }
            "content_block_delta" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = val.get("delta") {
                    let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                    match delta_type {
                        "text_delta" => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    out.push(ModelEvent::TextDelta {
                                        text: text.to_owned(),
                                    });
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    out.push(ModelEvent::ReasoningDelta {
                                        text: text.to_owned(),
                                    });
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                                if let Some(ActiveBlock::ToolUse { partial_json, .. }) =
                                    self.blocks.get_mut(&index)
                                {
                                    partial_json.push_str(partial);
                                }
                            }
                        }
                        "signature_delta" | _ => {
                            // 签名增量或未知 delta 类型忽略不崩溃 / Ignore signature_delta and unknown delta types.
                        }
                    }
                }
            }
            "content_block_stop" => {
                let index = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(ActiveBlock::ToolUse {
                    call_id,
                    name,
                    partial_json,
                }) = self.blocks.remove(&index)
                {
                    let input: Value = if partial_json.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&partial_json).map_err(|err| {
                            ProviderError::Protocol {
                                message: format!("invalid Anthropic tool_use JSON arguments: {err}"),
                            }
                        })?
                    };
                    out.push(ModelEvent::ToolCall {
                        call_id: CallId::new(call_id),
                        name,
                        input,
                    });
                }
            }
            "message_delta" => {
                if let Some(u) = val.get("usage") {
                    self.merge_usage(u);
                }
                if let Some(sr) = val
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.native_finish_reason = Some(sr.to_owned());
                    self.finish_reason = Some(normalize_anthropic_stop_reason(sr).to_owned());
                }
            }
            "message_stop" => {
                if self.saw_usage {
                    out.push(ModelEvent::Usage {
                        usage: self.usage.clone(),
                    });
                }
                self.finished_emitted = true;
                out.push(ModelEvent::Finished {
                    finish_reason: self
                        .finish_reason
                        .clone()
                        .unwrap_or_else(|| "stop".to_owned()),
                    native_finish_reason: self.native_finish_reason.clone(),
                });
            }
            "error" => {
                let err_obj = val.get("error").unwrap_or(&val);
                let err_type = err_obj.get("type").and_then(Value::as_str).unwrap_or("");
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic SSE error")
                    .to_owned();
                return Err(match err_type {
                    "authentication_error" | "permission_error" => {
                        ProviderError::AuthRequired { message }
                    }
                    "rate_limit_error" => ProviderError::RateLimited {
                        message,
                        retry_after_ms: None,
                    },
                    "overloaded_error" => ProviderError::Transport {
                        message,
                        retryable: true,
                    },
                    _ => ProviderError::Protocol { message },
                });
            }
            _ => {
                // 未知 SSE 事件类型静默忽略，确保向前兼容不崩溃 / Ignore unknown event types safely.
            }
        }
        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        // 若流正常结束且已收到 message_delta 但缺少 message_stop，仍补充发出 Usage（不重复发 Finished）。
        // If stream terminates after message_delta without message_stop, flush remaining usage safely.
        let mut out = Vec::new();
        if !self.finished_emitted && self.saw_usage && self.finish_reason.is_some() {
            out.push(ModelEvent::Usage {
                usage: self.usage.clone(),
            });
            self.finished_emitted = true;
            out.push(ModelEvent::Finished {
                finish_reason: self
                    .finish_reason
                    .clone()
                    .unwrap_or_else(|| "stop".to_owned()),
                native_finish_reason: self.native_finish_reason.clone(),
            });
        }
        Ok(out)
    }
}

fn normalize_anthropic_stop_reason(reason: &str) -> &str {
    match reason {
        "end_turn" | "stop_sequence" => "stop",
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        other => other,
    }
}
