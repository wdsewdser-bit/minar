//! OpenAI Chat Completions 与 DeepSeek 兼容 API Adapter（W07）。
//! OpenAI Chat Completions and DeepSeek-compatible API adapter (W07).
//!
//! 支持 / Supports:
//! - `OpenAi`（`reasoning_effort`、`max_completion_tokens`、`prompt_tokens_details.cached_tokens`）；
//! - `DeepSeek`（`thinking: {type: enabled|disabled}`、`reasoning_content` 流与历史开关、`prompt_cache_hit_tokens` / `prompt_cache_miss_tokens`、`deepseek:free_daily` 配额桶）；
//! - 跨 chunk 分片工具调用参数（`choices[0].delta.tool_calls`）与 `[DONE]`/`EOF` 统一收尾。

use std::collections::BTreeMap;
use std::sync::Arc;

use harness_types::{
    Block, CallId, Message, ModelEvent, PreparedRequest, ProviderError, QuotaBucketId,
    RequestCapabilities, Role, ThinkingLevel, ThinkingTextAvailability, TokenUsage, WireRequest,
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

/// Chat Completions 协议方言 / Wire dialect for Chat Completions compatible providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatCompletionsDialect {
    OpenAi,
    DeepSeek,
}

/// Chat Completions Adapter 配置 / Configuration for `ChatCompletionsProvider`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatCompletionsConfig {
    pub dialect: ChatCompletionsDialect,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub cache_ttl_secs: u64,
    pub strip_historical_thinking: bool,
    pub stream_include_usage: bool,
    pub default_quota_bucket_id: QuotaBucketId,
    pub retry_policy: RetryPolicy,
}

impl ChatCompletionsConfig {
    /// OpenAI Chat Completions 默认配置 / Default OpenAI Chat Completions config.
    pub fn openai() -> Self {
        Self {
            dialect: ChatCompletionsDialect::OpenAi,
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            strip_historical_thinking: true,
            stream_include_usage: true,
            default_quota_bucket_id: QuotaBucketId::new("openai:api"),
            retry_policy: RetryPolicy::default(),
        }
    }

    /// DeepSeek Chat Completions 兼容配置（默认接入 `deepseek:free_daily` 免费池）。
    /// Default DeepSeek-compatible config (defaults to `deepseek:free_daily` quota bucket).
    pub fn deepseek() -> Self {
        Self {
            dialect: ChatCompletionsDialect::DeepSeek,
            base_url: "https://api.deepseek.com".to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            strip_historical_thinking: true,
            stream_include_usage: true,
            default_quota_bucket_id: QuotaBucketId::new("deepseek:free_daily"),
            retry_policy: RetryPolicy::default(),
        }
    }
}

impl Default for ChatCompletionsConfig {
    fn default() -> Self {
        Self::openai()
    }
}

/// OpenAI Chat Completions / DeepSeek 兼容 Adapter / Chat Completions & DeepSeek adapter.
#[derive(Clone)]
pub struct ChatCompletionsProvider {
    config: ChatCompletionsConfig,
    transport: Arc<dyn HttpTransport>,
}

impl ChatCompletionsProvider {
    pub fn new(config: ChatCompletionsConfig) -> Self {
        Self {
            config,
            transport: Arc::new(ReqwestTransport::new()),
        }
    }

    pub fn with_transport(config: ChatCompletionsConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    pub fn config(&self) -> &ChatCompletionsConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_chat_completions_payload(req, &self.config)
    }
}

impl RequestProvider for ChatCompletionsProvider {
    fn capabilities(&self) -> RequestCapabilities {
        let mut caps = RequestCapabilities::native_api(self.config.cache_ttl_secs);
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
        caps.lossless_thinking_switch = false;
        caps.thinking_text_available = ThinkingTextAvailability::Always;
        if self.config.dialect == ChatCompletionsDialect::DeepSeek {
            caps.supports_vision = false;
        }
        caps
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        let payload = build_chat_completions_payload(&request, &self.config)?;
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
            let base = config.base_url.trim_end_matches('/');
            let url = if base.ends_with("/chat/completions") {
                base.to_owned()
            } else {
                format!("{base}/chat/completions")
            };
            let mut headers = vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("accept".to_owned(), "text/event-stream".to_owned()),
            ];
            if let Some(ref key) = config.api_key {
                if !key.trim().is_empty() {
                    headers.push(("authorization".to_owned(), format!("Bearer {key}")));
                }
            }
            let spec = HttpRequestSpec {
                url,
                headers,
                body: request.payload,
            };
            let resp = post_sse_with_retry(&transport, spec, &config.retry_policy, cancel.clone()).await?;
            let decoder = ChatCompletionsStreamDecoder::new(quota_bucket_id);
            Ok(sse_bytes_to_model_stream(resp.stream, decoder, cancel))
        })
    }
}

/// 构造 OpenAI Chat Completions / DeepSeek 兼容请求载荷。
/// Build wire payload for OpenAI Chat Completions or DeepSeek-compatible API.
pub fn build_chat_completions_payload(
    req: &PreparedRequest,
    config: &ChatCompletionsConfig,
) -> Result<Value, ProviderError> {
    let mut wire_messages: Vec<Value> = Vec::new();

    let sys_joined: String = req
        .system_layers
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    if !sys_joined.is_empty() {
        wire_messages.push(json!({
            "role": "system",
            "content": sys_joined,
        }));
    }

    for msg in &req.messages {
        append_chat_messages(&mut wire_messages, msg, config.strip_historical_thinking);
    }

    let tools: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                }
            })
        })
        .collect();

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(req.model_id.clone()));
    body.insert("messages".to_owned(), Value::Array(wire_messages));
    body.insert("stream".to_owned(), Value::Bool(true));
    if config.stream_include_usage {
        body.insert("stream_options".to_owned(), json!({ "include_usage": true }));
    }

    match config.dialect {
        ChatCompletionsDialect::OpenAi => {
            body.insert("max_completion_tokens".to_owned(), json!(req.max_output_tokens));
            if let Some(effort) = map_openai_reasoning_effort(req.thinking) {
                body.insert("reasoning_effort".to_owned(), Value::String(effort.to_owned()));
            }
        }
        ChatCompletionsDialect::DeepSeek => {
            body.insert("max_tokens".to_owned(), json!(req.max_output_tokens));
            let thinking_type = match req.thinking {
                ThinkingLevel::Off => "disabled",
                ThinkingLevel::Low
                | ThinkingLevel::Medium
                | ThinkingLevel::High
                | ThinkingLevel::XHigh => "enabled",
            };
            body.insert("thinking".to_owned(), json!({ "type": thinking_type }));
        }
    }

    if !tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(tools));
    }

    Ok(Value::Object(body))
}

fn map_openai_reasoning_effort(level: ThinkingLevel) -> Option<&'static str> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High => Some("high"),
        ThinkingLevel::XHigh => Some("xhigh"),
    }
}

fn append_chat_messages(
    out: &mut Vec<Value>,
    msg: &Message,
    strip_historical_thinking: bool,
) {
    if msg.role == Role::Tool {
        for block in &msg.blocks {
            match block {
                Block::ToolResult { call_id, content, .. } => {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id.as_str(),
                        "content": content,
                    }));
                }
                Block::Text { text } => {
                    out.push(json!({
                        "role": "user",
                        "content": text,
                    }));
                }
                _ => {}
            }
        }
        return;
    }

    let role_str = match msg.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => unreachable!(),
    };

    let mut text_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut trailing_tool_results: Vec<Value> = Vec::new();

    for block in &msg.blocks {
        match block {
            Block::Text { text } => text_parts.push(text.clone()),
            Block::Reasoning { text, .. } => {
                if !(strip_historical_thinking && msg.complete) {
                    reasoning_parts.push(text.clone());
                }
            }
            Block::ToolUse { call_id, name, input, .. } => {
                let args = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
                tool_calls.push(json!({
                    "id": call_id.as_str(),
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args,
                    }
                }));
            }
            Block::ToolResult { call_id, content, .. } => {
                trailing_tool_results.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id.as_str(),
                    "content": content,
                }));
            }
            Block::Image { blob, alt_text } => {
                let desc = match alt_text {
                    Some(alt) if !alt.is_empty() => format!("[image:{} rev:{} alt:{}]", blob.media_type, blob.rev_short, alt),
                    _ => format!("[image:{} rev:{} blake3:{}]", blob.media_type, blob.rev_short, blob.blake3),
                };
                text_parts.push(desc);
            }
            Block::PrefetchedContext { slices } => {
                let rendered: Vec<String> = slices
                    .iter()
                    .map(|s| format!("<slice path=\"{}\" lines=\"{}-{}\" rev=\"{}\" reason=\"{}\">\n{}\n</slice>", s.path, s.start_line, s.end_line, s.rev_short, s.reason, s.verbatim_lines))
                    .collect();
                text_parts.push(format!("<prefetched_context>\n{}\n</prefetched_context>", rendered.join("\n")));
            }
            Block::SystemSquash { summary, squashed_through_seq } => {
                text_parts.push(format!("<system_squash through_seq=\"{squashed_through_seq}\">{summary}</system_squash>"));
            }
        }
    }

    if !text_parts.is_empty() || !tool_calls.is_empty() || !reasoning_parts.is_empty() {
        let mut obj = Map::new();
        obj.insert("role".to_owned(), Value::String(role_str.to_owned()));
        if text_parts.is_empty() {
            obj.insert("content".to_owned(), Value::Null);
        } else {
            obj.insert("content".to_owned(), Value::String(text_parts.join("\n")));
        }
        if !reasoning_parts.is_empty() && msg.role == Role::Assistant {
            obj.insert("reasoning_content".to_owned(), Value::String(reasoning_parts.join("\n")));
        }
        if !tool_calls.is_empty() && msg.role == Role::Assistant {
            obj.insert("tool_calls".to_owned(), Value::Array(tool_calls));
        }
        out.push(Value::Object(obj));
    }
    out.extend(trailing_tool_results);
}

#[derive(Debug, Default)]
struct PendingToolCall {
    call_id: String,
    name: String,
    arguments: String,
}

/// OpenAI Chat Completions / DeepSeek SSE 流解码器。
/// Stateful SSE event decoder for OpenAI Chat Completions & DeepSeek streams.
pub struct ChatCompletionsStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    tool_calls: BTreeMap<usize, PendingToolCall>,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
    native_finish_reason: Option<String>,
    finished_emitted: bool,
}

impl ChatCompletionsStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            tool_calls: BTreeMap::new(),
            usage: None,
            finish_reason: None,
            native_finish_reason: None,
            finished_emitted: false,
        }
    }

    pub fn normalized_usage(&self) -> Option<NormalizedUsage> {
        self.usage
            .as_ref()
            .map(|u| NormalizedUsage::from_token_usage(self.quota_bucket_id.clone(), u.clone()))
    }

    fn flush_tool_calls(&mut self, out: &mut Vec<ModelEvent>) -> Result<(), ProviderError> {
        let pending = std::mem::take(&mut self.tool_calls);
        for (idx, tc) in pending {
            let input: Value = if tc.arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&tc.arguments).map_err(|err| ProviderError::Protocol {
                    message: format!("invalid Chat Completions tool call arguments JSON: {err}"),
                })?
            };
            let call_id = if tc.call_id.is_empty() {
                format!("call_{idx}")
            } else {
                tc.call_id
            };
            out.push(ModelEvent::ToolCall {
                call_id: CallId::new(call_id),
                name: tc.name,
                input,
            });
        }
        Ok(())
    }

    fn finalize_stream(&mut self, out: &mut Vec<ModelEvent>) -> Result<(), ProviderError> {
        self.flush_tool_calls(out)?;
        if let Some(usage) = self.usage.take() {
            out.push(ModelEvent::Usage { usage });
        }
        if !self.finished_emitted {
            if let Some(reason) = self.finish_reason.take() {
                self.finished_emitted = true;
                out.push(ModelEvent::Finished {
                    finish_reason: reason,
                    native_finish_reason: self.native_finish_reason.take(),
                });
            }
        }
        Ok(())
    }
}

impl SseEventDecoder for ChatCompletionsStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            let mut out = Vec::new();
            if self.finish_reason.is_none() && !self.finished_emitted {
                self.finish_reason = Some(if self.tool_calls.is_empty() {
                    "stop".to_owned()
                } else {
                    "tool_calls".to_owned()
                });
            }
            self.finalize_stream(&mut out)?;
            return Ok(out);
        }

        let val: Value = serde_json::from_str(trimmed).map_err(|err| ProviderError::Protocol {
            message: format!("invalid JSON in Chat Completions SSE frame: {err}"),
        })?;

        if let Some(err_obj) = val.get("error") {
            if !err_obj.is_null() {
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Chat Completions SSE error")
                    .to_owned();
                return Err(ProviderError::Protocol { message: msg });
            }
        }

        let mut out = Vec::new();

        if let Some(u) = val.get("usage") {
            if !u.is_null() {
                let usage = normalize_chat_completions_usage(u);
                self.usage = Some(usage);
            }
        }

        if let Some(choices) = val.get("choices").and_then(Value::as_array) {
            if let Some(choice) = choices.first() {
                if let Some(delta) = choice.get("delta") {
                    if let Some(reasoning) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                    {
                        if !reasoning.is_empty() {
                            out.push(ModelEvent::ReasoningDelta {
                                text: reasoning.to_owned(),
                            });
                        }
                    }
                    if let Some(text) = delta.get("content").and_then(Value::as_str) {
                        if !text.is_empty() {
                            out.push(ModelEvent::TextDelta {
                                text: text.to_owned(),
                            });
                        }
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let entry = self.tool_calls.entry(idx).or_default();
                            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                                if !id.is_empty() {
                                    entry.call_id = id.to_owned();
                                }
                            }
                            if let Some(func) = tc.get("function") {
                                if let Some(name) = func.get("name").and_then(Value::as_str) {
                                    if !name.is_empty() {
                                        entry.name.push_str(name);
                                    }
                                }
                                if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                    entry.arguments.push_str(args);
                                }
                            }
                        }
                    }
                }
                if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
                    self.flush_tool_calls(&mut out)?;
                    self.native_finish_reason = Some(fr.to_owned());
                    self.finish_reason = Some(fr.to_owned());
                }
            }
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        let mut out = Vec::new();
        self.finalize_stream(&mut out)?;
        Ok(out)
    }
}

/// 将 OpenAI Chat Completions / DeepSeek usage 规范化为 `in(未命中缓存) / cache_read / cache_write(=0) / out`。
/// Normalize OpenAI Chat Completions / DeepSeek usage into uncached input, cache_read, cache_write (=0), and output.
pub fn normalize_chat_completions_usage(u: &Value) -> TokenUsage {
    let prompt_tokens = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
    let ds_hit = u.get("prompt_cache_hit_tokens").and_then(Value::as_u64);
    let ds_miss = u.get("prompt_cache_miss_tokens").and_then(Value::as_u64);
    let oai_cached = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64);

    let cache_read = ds_hit.or(oai_cached).unwrap_or(0);
    let input_uncached = match ds_miss {
        Some(miss) => miss,
        None => prompt_tokens.saturating_sub(cache_read),
    };
    let output = u
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = u
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64);

    TokenUsage {
        input_tokens: input_uncached,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: 0,
        reasoning_tokens: reasoning,
    }
}
