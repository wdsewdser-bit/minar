//! OpenAI Responses API Adapter（W07）。
//! OpenAI Responses API adapter (W07).
//!
//! 支持 / Supports:
//! - `instructions` / `input` items（message / function_call / function_call_output / reasoning）；
//! - `reasoning.effort` 档位映射；
//! - 流式文本、推理摘要、跨 chunk 函数调用参数拼接、Usage 规范化（含 `cached_tokens` 拆分）与 `quota_bucket_id`。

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

/// OpenAI Responses Adapter 配置 / Configuration for `ResponsesProvider`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResponsesConfig {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub cache_ttl_secs: u64,
    pub strip_historical_thinking: bool,
    pub default_quota_bucket_id: QuotaBucketId,
    pub retry_policy: RetryPolicy,
}

impl Default for ResponsesConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com".to_owned(),
            api_key: None,
            cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            strip_historical_thinking: true,
            default_quota_bucket_id: QuotaBucketId::new("openai:api"),
            retry_policy: RetryPolicy::default(),
        }
    }
}

/// OpenAI Responses API Adapter / OpenAI Responses API adapter.
#[derive(Clone)]
pub struct ResponsesProvider {
    config: ResponsesConfig,
    transport: Arc<dyn HttpTransport>,
}

impl ResponsesProvider {
    pub fn new(config: ResponsesConfig) -> Self {
        Self {
            config,
            transport: Arc::new(ReqwestTransport::new()),
        }
    }

    pub fn with_transport(config: ResponsesConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    pub fn config(&self) -> &ResponsesConfig {
        &self.config
    }

    pub fn build_payload(&self, req: &PreparedRequest) -> Result<Value, ProviderError> {
        build_responses_payload(req, &self.config)
    }
}

impl RequestProvider for ResponsesProvider {
    fn capabilities(&self) -> RequestCapabilities {
        let mut caps = RequestCapabilities::native_api(self.config.cache_ttl_secs);
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
        caps.lossless_thinking_switch = false;
        caps
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        let payload = build_responses_payload(&request, &self.config)?;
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
            let url = format!("{}/v1/responses", config.base_url.trim_end_matches('/'));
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
            let decoder = ResponsesStreamDecoder::new(quota_bucket_id);
            Ok(sse_bytes_to_model_stream(resp.stream, decoder, cancel))
        })
    }
}

/// 构造 OpenAI Responses API 请求载荷 / Build OpenAI Responses API wire payload.
pub fn build_responses_payload(
    req: &PreparedRequest,
    config: &ResponsesConfig,
) -> Result<Value, ProviderError> {
    let mut system_parts: Vec<String> = req
        .system_layers
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();

    let mut input_items: Vec<Value> = Vec::new();
    for msg in &req.messages {
        if msg.role == Role::System {
            for b in &msg.blocks {
                if let Block::Text { text } = b {
                    if !text.trim().is_empty() {
                        system_parts.push(text.clone());
                    }
                }
            }
            continue;
        }
        append_responses_items(&mut input_items, msg, config.strip_historical_thinking);
    }

    let tools: Vec<Value> = extract_tool_definitions(&req.tools_schema)
        .into_iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters,
            })
        })
        .collect();

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(req.model_id.clone()));
    body.insert("input".to_owned(), Value::Array(input_items));
    body.insert("max_output_tokens".to_owned(), json!(req.max_output_tokens));
    body.insert("stream".to_owned(), Value::Bool(true));

    if !system_parts.is_empty() {
        body.insert("instructions".to_owned(), Value::String(system_parts.join("\n\n")));
    }
    if !tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    if let Some(effort) = map_reasoning_effort(req.thinking) {
        body.insert("reasoning".to_owned(), json!({ "effort": effort }));
    }

    Ok(Value::Object(body))
}

fn map_reasoning_effort(level: ThinkingLevel) -> Option<&'static str> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High => Some("high"),
        ThinkingLevel::XHigh => Some("xhigh"),
    }
}

fn append_responses_items(
    out: &mut Vec<Value>,
    msg: &Message,
    strip_historical_thinking: bool,
) {
    let mut text_parts: Vec<Value> = Vec::new();
    let mut trailing_calls: Vec<Value> = Vec::new();

    for block in &msg.blocks {
        match block {
            Block::Text { text } => {
                let part_type = if msg.role == Role::Assistant {
                    "output_text"
                } else {
                    "input_text"
                };
                text_parts.push(json!({ "type": part_type, "text": text }));
            }
            Block::Reasoning { text, .. } => {
                if strip_historical_thinking && msg.complete {
                    continue;
                }
                out.push(json!({
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": text }],
                }));
            }
            Block::ToolUse { call_id, name, input, .. } => {
                let args = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
                trailing_calls.push(json!({
                    "type": "function_call",
                    "call_id": call_id.as_str(),
                    "name": name,
                    "arguments": args,
                }));
            }
            Block::ToolResult { call_id, content, .. } => {
                trailing_calls.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id.as_str(),
                    "output": content,
                }));
            }
            Block::Image { blob, alt_text } => {
                let desc = match alt_text {
                    Some(alt) if !alt.is_empty() => format!("[image:{} rev:{} alt:{}]", blob.media_type, blob.rev_short, alt),
                    _ => format!("[image:{} rev:{} blake3:{}]", blob.media_type, blob.rev_short, blob.blake3),
                };
                text_parts.push(json!({ "type": "input_text", "text": desc }));
            }
            Block::PrefetchedContext { slices } => {
                let rendered: Vec<String> = slices
                    .iter()
                    .map(|s| format!("<slice path=\"{}\" lines=\"{}-{}\" rev=\"{}\" reason=\"{}\">\n{}\n</slice>", s.path, s.start_line, s.end_line, s.rev_short, s.reason, s.verbatim_lines))
                    .collect();
                text_parts.push(json!({
                    "type": "input_text",
                    "text": format!("<prefetched_context>\n{}\n</prefetched_context>", rendered.join("\n")),
                }));
            }
            Block::SystemSquash { summary, squashed_through_seq } => {
                text_parts.push(json!({
                    "type": "input_text",
                    "text": format!("<system_squash through_seq=\"{squashed_through_seq}\">{summary}</system_squash>"),
                }));
            }
        }
    }

    if !text_parts.is_empty() {
        let role_str = match msg.role {
            Role::User | Role::Tool => "user",
            Role::Assistant => "assistant",
            Role::System => "developer",
        };
        out.push(json!({
            "type": "message",
            "role": role_str,
            "content": text_parts,
        }));
    }
    out.extend(trailing_calls);
}

#[derive(Debug)]
struct PendingFunctionCall {
    call_id: String,
    name: String,
    arguments: String,
    emitted: bool,
}

/// OpenAI Responses SSE 流解码器 / Stateful SSE event decoder for OpenAI Responses API.
pub struct ResponsesStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    calls_by_item: BTreeMap<String, PendingFunctionCall>,
    item_id_by_output_index: BTreeMap<usize, String>,
    usage: Option<TokenUsage>,
    emitted_tool_calls: bool,
    finished_emitted: bool,
}

impl ResponsesStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            calls_by_item: BTreeMap::new(),
            item_id_by_output_index: BTreeMap::new(),
            usage: None,
            emitted_tool_calls: false,
            finished_emitted: false,
        }
    }

    pub fn normalized_usage(&self) -> Option<NormalizedUsage> {
        self.usage
            .as_ref()
            .map(|u| NormalizedUsage::from_token_usage(self.quota_bucket_id.clone(), u.clone()))
    }

    fn resolve_item_key(&self, val: &Value) -> Option<String> {
        if let Some(id) = val.get("item_id").and_then(Value::as_str) {
            return Some(id.to_owned());
        }
        if let Some(idx) = val.get("output_index").and_then(Value::as_u64) {
            if let Some(id) = self.item_id_by_output_index.get(&(idx as usize)) {
                return Some(id.clone());
            }
            return Some(format!("output_{idx}"));
        }
        None
    }

    fn emit_call(&mut self, item_key: &str, final_args: Option<&str>) -> Result<Option<ModelEvent>, ProviderError> {
        let Some(call) = self.calls_by_item.get_mut(item_key) else {
            return Ok(None);
        };
        if call.emitted {
            return Ok(None);
        }
        if let Some(args) = final_args {
            if !args.is_empty() {
                call.arguments = args.to_owned();
            }
        }
        let input: Value = if call.arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&call.arguments).map_err(|err| ProviderError::Protocol {
                message: format!("invalid Responses function_call arguments JSON: {err}"),
            })?
        };
        call.emitted = true;
        self.emitted_tool_calls = true;
        Ok(Some(ModelEvent::ToolCall {
            call_id: CallId::new(call.call_id.clone()),
            name: call.name.clone(),
            input,
        }))
    }
}

impl SseEventDecoder for ResponsesStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(trimmed).map_err(|err| ProviderError::Protocol {
            message: format!("invalid JSON in Responses SSE frame: {err}"),
        })?;

        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        let mut out = Vec::new();
        match ev_type {
            "response.output_text.delta" => {
                if let Some(text) = val.get("delta").and_then(Value::as_str) {
                    if !text.is_empty() {
                        out.push(ModelEvent::TextDelta {
                            text: text.to_owned(),
                        });
                    }
                }
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning.delta" => {
                if let Some(text) = val.get("delta").and_then(Value::as_str) {
                    if !text.is_empty() {
                        out.push(ModelEvent::ReasoningDelta {
                            text: text.to_owned(),
                        });
                    }
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let out_idx = val.get("output_index").and_then(Value::as_u64).map(|n| n as usize);
                        let item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("output_{}", out_idx.unwrap_or(0)));
                        let call_id = item
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or(item_id.as_str())
                            .to_owned();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let initial_args = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if let Some(idx) = out_idx {
                            self.item_id_by_output_index.insert(idx, item_id.clone());
                        }
                        self.calls_by_item.insert(
                            item_id,
                            PendingFunctionCall {
                                call_id,
                                name,
                                arguments: initial_args,
                                emitted: false,
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                    if let Some(key) = self.resolve_item_key(&val) {
                        if let Some(call) = self.calls_by_item.get_mut(&key) {
                            call.arguments.push_str(delta);
                        }
                    }
                }
            }
            "response.function_call_arguments.done" => {
                let final_args = val.get("arguments").and_then(Value::as_str);
                if let Some(key) = self.resolve_item_key(&val) {
                    if let Some(ev) = self.emit_call(&key, final_args)? {
                        out.push(ev);
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .or_else(|| self.resolve_item_key(&val));
                        if let Some(key) = item_id {
                            if !self.calls_by_item.contains_key(&key) {
                                let call_id = item
                                    .get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or(key.as_str())
                                    .to_owned();
                                let name = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                self.calls_by_item.insert(
                                    key.clone(),
                                    PendingFunctionCall {
                                        call_id,
                                        name,
                                        arguments: String::new(),
                                        emitted: false,
                                    },
                                );
                            }
                            let final_args = item.get("arguments").and_then(Value::as_str);
                            if let Some(ev) = self.emit_call(&key, final_args)? {
                                out.push(ev);
                            }
                        }
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                let resp = val.get("response").unwrap_or(&val);
                if let Some(u) = resp.get("usage") {
                    let usage = normalize_responses_usage(u);
                    self.usage = Some(usage.clone());
                    out.push(ModelEvent::Usage { usage });
                }
                let native_reason = if ev_type == "response.incomplete" {
                    resp.get("incomplete_details")
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("incomplete")
                        .to_owned()
                } else {
                    "completed".to_owned()
                };
                let finish_reason = if ev_type == "response.incomplete" {
                    "length".to_owned()
                } else if self.emitted_tool_calls {
                    "tool_calls".to_owned()
                } else {
                    "stop".to_owned()
                };
                self.finished_emitted = true;
                out.push(ModelEvent::Finished {
                    finish_reason,
                    native_finish_reason: Some(native_reason),
                });
            }
            "response.failed" | "error" => {
                let msg = val
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| val.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("OpenAI Responses SSE error")
                    .to_owned();
                return Err(ProviderError::Protocol { message: msg });
            }
            _ => {
                // 忽略未知事件类型（如 response.created / response.in_progress 等）/ Ignore unknown events.
            }
        }
        Ok(out)
    }
}

/// 将 OpenAI Responses API usage 规范化为 `in(未命中缓存) / cache_read / cache_write / out`。
/// Normalize OpenAI Responses API usage into uncached input, cache_read, cache_write (=0), and output.
pub fn normalize_responses_usage(u: &Value) -> TokenUsage {
    let total_in = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = u
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let reasoning = u
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64);
    TokenUsage {
        input_tokens: total_in.saturating_sub(cache_read),
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: 0,
        reasoning_tokens: reasoning,
    }
}
