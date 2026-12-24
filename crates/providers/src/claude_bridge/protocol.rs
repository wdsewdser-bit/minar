use std::collections::{HashMap, HashSet};

use harness_types::{BackendEvent, CallId, ModelEvent, NativeItem, ProviderError, QuotaBucketId, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::config::*;
/// Claude stdio 桥接与 `stream-json` 逐行解析器（可离线注入夹具测试）。
/// Line-by-line parser for both Node bridge event envelopes and raw Claude `stream-json` fixtures.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClaudeStreamParser {
    quota_bucket_id: QuotaBucketId,
    defer_finished_until_idle: bool,
    pub(super) claude_session_id: Option<String>,
    pub(super) open_tool_ids: HashSet<String>,
    pub(super) last_assistant_uuid: Option<String>,
    partial_text_blocks: HashSet<u64>,
    stream_message_id: String,
    streamed_text: HashMap<String, HashMap<u64, String>>,
    snapshot_text: HashMap<String, HashMap<usize, String>>,
    partial_thinking_blocks: HashSet<u64>,
    #[serde(default)]
    streamed_thinking: HashMap<String, HashMap<u64, String>>,
    #[serde(default)]
    snapshot_thinking: HashMap<String, HashMap<usize, String>>,
    #[serde(default)]
    thinking_tokens_estimated: u64,
    #[serde(default)]
    saw_system_thinking_tokens: bool,
    pub(super) safe_rewind_anchor: Option<String>,
    pub(super) observed_safe_anchors: Vec<String>,
    pub(super) emitted_anchors: HashSet<String>,
    pub(super) emitted_text_any: bool,
    pub(super) emitted_usage_any: bool,
    pub(super) emitted_finished: bool,
    pub(super) pending_finished: Option<ModelEvent>,
    pub(super) last_result_is_error: bool,
    pub(super) last_result_error_msg: Option<String>,
    pub(super) tail_strip_guard: Option<TailStripGuard>,
    pub(super) tail_strip_degrade_reason: Option<String>,
    usage_by_message_id: HashMap<String, TokenUsage>,
    active_usage_message: Option<String>,
    prior_window_usage: Option<TokenUsage>,
    prior_window_is_partial: bool,
    context_snapshot_ids: HashSet<String>,
    cache_request_ids: HashSet<String>,
}

impl Default for ClaudeStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

fn claude_finished(native_finish_reason: Option<String>) -> ModelEvent {
    let reason = match native_finish_reason.as_deref() {
        Some("max_tokens" | "model_context_window_exceeded" | "length") => "length",
        _ => "stop",
    };
    ModelEvent::Finished { finish_reason: reason.into(), native_finish_reason }
}

impl ClaudeStreamParser {
    pub fn new() -> Self {
        Self {
            quota_bucket_id: QuotaBucketId::new("claude:weekly"),
            defer_finished_until_idle: false,
            claude_session_id: None,
            open_tool_ids: HashSet::new(),
            last_assistant_uuid: None,
            partial_text_blocks: Default::default(),
            stream_message_id: String::new(),
            streamed_text: Default::default(),
            snapshot_text: Default::default(),
            partial_thinking_blocks: Default::default(),
            streamed_thinking: Default::default(),
            snapshot_thinking: Default::default(),
            thinking_tokens_estimated: 0,
            saw_system_thinking_tokens: false,
            safe_rewind_anchor: None,
            observed_safe_anchors: Vec::new(),
            emitted_anchors: HashSet::new(),
            emitted_text_any: false,
            emitted_usage_any: false,
            emitted_finished: false,
            pending_finished: None,
            last_result_is_error: false,
            last_result_error_msg: None,
            tail_strip_guard: None,
            tail_strip_degrade_reason: None,
            usage_by_message_id: HashMap::new(),
            active_usage_message: None,
            prior_window_usage: None,
            prior_window_is_partial: false,
            context_snapshot_ids: HashSet::new(),
            cache_request_ids: HashSet::new(),
        }
    }

    pub fn with_defer_finished(mut self, defer: bool) -> Self {
        self.defer_finished_until_idle = defer;
        self
    }

    pub fn claude_session_id(&self) -> Option<&str> {
        self.claude_session_id.as_deref()
    }

    pub fn safe_rewind_anchor(&self) -> Option<&str> {
        self.safe_rewind_anchor.as_deref()
    }

    pub fn last_assistant_uuid(&self) -> Option<&str> {
        self.last_assistant_uuid.as_deref()
    }

    pub fn observed_safe_anchors(&self) -> &[String] {
        &self.observed_safe_anchors
    }

    pub fn is_tail_strip_degraded(&self) -> bool {
        self.tail_strip_guard.is_some_and(TailStripGuard::is_degraded)
    }

    /// 是否已产出终态（Finished 或错误）/ Whether a terminal event was already emitted.
    pub fn has_finished(&self) -> bool {
        self.emitted_finished
    }

    pub fn tail_strip_degrade_reason(&self) -> Option<&str> {
        self.tail_strip_degrade_reason.as_deref()
    }

    pub fn feed_line(&mut self, raw_line: &str) -> Vec<Result<BackendEvent, ProviderError>> {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        self.feed_value(&v)
    }

    pub fn feed_value(&mut self, v: &Value) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        let top_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        if top_type == "event" {
            if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                if !sid.trim().is_empty() {
                    self.claude_session_id = Some(sid.to_owned());
                }
            }
            let event_name = v.get("event").and_then(Value::as_str).unwrap_or("");
            let data = v.get("data").unwrap_or(&Value::Null);
            match event_name {
                "state_changed" => {
                    let to = data
                        .get("to")
                        .and_then(Value::as_str)
                        .or_else(|| v.get("state").and_then(Value::as_str))
                        .unwrap_or("");
                    if !to.is_empty() {
                        out.push(Ok(BackendEvent::StateChanged { state: to.to_owned() }));
                    }
                }
                "tail_strip_cache_check" => {
                    out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                        item: NativeItem {
                            backend: "claude-bridge".into(),
                            kind: event_name.into(),
                            payload: data.clone(),
                        },
                    })));
                }
                "warning" => {
                    let code = data.get("code").and_then(Value::as_str).unwrap_or("WARNING");
                    let msg = data.get("message").and_then(Value::as_str).unwrap_or("");
                    if code == "TAIL_STRIP_CACHE_MISS_DEGRADED" {
                        if self.is_tail_strip_degraded() {
                            return out;
                        }
                        self.tail_strip_guard = Some(
                            TailStripGuard::from_value(data.pointer("/details/tail_strip_guard"))
                                .unwrap_or(TailStripGuard::PERMANENT),
                        );
                        self.tail_strip_degrade_reason = Some(msg.to_owned());
                    } else if code == "TAIL_STRIP_RESTORED" {
                        self.tail_strip_guard = Some(TailStripGuard::RESTORED);
                        self.tail_strip_degrade_reason = None;
                    }
                    out.push(Ok(BackendEvent::Warning { message: format!("[{code}] {msg}") }));
                }
                "window_usage" => {
                    if !self.emitted_usage_any {
                        let raw = &data["usage"];
                        let rejected = data["rejected_candidate"] == true;
                        let usage = raw.as_object().map(|_| parse_claude_usage(raw, &self.quota_bucket_id));
                        self.prior_window_is_partial |= rejected || usage.is_none();
                        if rejected {
                            self.prior_window_usage =
                                Self::sum_usage(self.prior_window_usage.take().into_iter().chain(usage));
                        } else {
                            self.prior_window_usage = if let Some(usage) = usage {
                                Self::sum_usage(self.prior_window_usage.take().into_iter().chain([usage]))
                            } else {
                                self.current_usage()
                            };
                            self.usage_by_message_id.clear();
                            self.active_usage_message = None;
                        }
                        out.extend(self.partial_usage().map(Ok));
                    }
                }
                "window_handoff" => {
                    if let Some(sid) = data["session_id"].as_str().filter(|v| !v.is_empty()) {
                        self.claude_session_id = Some(sid.to_owned());
                        self.last_assistant_uuid = None;
                        self.safe_rewind_anchor = None;
                        self.observed_safe_anchors.clear();
                        out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                            item: NativeItem {
                                backend: "claude-bridge".into(),
                                kind: "window_handoff".into(),
                                payload: data.clone(),
                            },
                        })));
                    }
                }
                "stream_message" => {
                    self.parse_stream_message(data, &mut out);
                }
                "turn_completed" => {
                    if let Some(sid) = data.get("session_id").and_then(Value::as_str) {
                        if !sid.trim().is_empty() {
                            self.claude_session_id = Some(sid.to_owned());
                        }
                    }
                    if let Some(last_uuid) = data.get("last_assistant_uuid").and_then(Value::as_str) {
                        if !last_uuid.is_empty() {
                            self.last_assistant_uuid = Some(last_uuid.to_owned());
                        }
                    }
                    if let Some(anchor) = data.get("safe_rewind_anchor").and_then(Value::as_str) {
                        if !anchor.is_empty() {
                            self.record_safe_anchor(anchor, &mut out);
                        }
                    }
                    let tail_strip_guard = TailStripGuard::from_value(data.get("tail_strip_guard"));
                    if let Some(cc) = data.get("cache_check").and_then(Value::as_object) {
                        if cc.get("degrade").and_then(Value::as_bool) == Some(true) {
                            let reason = cc
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or("post-strip cache_read degraded")
                                .to_owned();
                            if !self.is_tail_strip_degraded() {
                                out.push(Ok(BackendEvent::Warning {
                                    message: format!("[TAIL_STRIP_CACHE_MISS_DEGRADED] {reason}"),
                                }));
                            }
                            self.tail_strip_guard = Some(tail_strip_guard.unwrap_or(TailStripGuard::PERMANENT));
                            self.tail_strip_degrade_reason = Some(reason);
                        }
                    }
                    if let Some(guard) = tail_strip_guard {
                        // Refresh the cooldown snapshot so it survives a bridge process replacement.
                        self.tail_strip_guard = Some(guard);
                        if !guard.is_degraded() {
                            self.tail_strip_degrade_reason = None;
                        }
                    }
                    if !self.emitted_usage_any {
                        if let Some(u) = data.get("usage").and_then(|u| {
                            u.get("resultUsage").filter(|v| v.is_object()).or_else(|| {
                                // A single last request cannot replace an observed turn total.
                                u.get("lastRequest").filter(|v| {
                                    self.usage_by_message_id.is_empty()
                                        && self.prior_window_usage.is_none()
                                        && v.is_object()
                                })
                            })
                        }) {
                            self.emitted_usage_any = true;
                            out.push(Ok(BackendEvent::Model(ModelEvent::Usage {
                                usage: parse_claude_usage(u, &self.quota_bucket_id),
                            })));
                        }
                    }
                    let is_error = data.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    if !self.emitted_text_any {
                        if let Some(txt) = data.get("result_text").and_then(Value::as_str) {
                            if !txt.is_empty() && !is_error {
                                self.emitted_text_any = true;
                                out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta { text: txt.to_owned() })));
                            }
                        }
                    }
                    if !self.emitted_finished {
                        if is_error {
                            let err_msg = data
                                .get("result_text")
                                .and_then(Value::as_str)
                                .unwrap_or("Claude turn completed with is_error=true");
                            self.last_result_is_error = true;
                            self.last_result_error_msg = Some(err_msg.to_owned());
                            if !self.defer_finished_until_idle {
                                self.emitted_finished = true;
                                out.push(Err(classify_claude_error(err_msg, false)));
                            }
                        } else if self.pending_finished.is_none() || data["batch_boundary_end"] == true {
                            let reason = if data["batch_boundary_end"] == true {
                                "harness_batch_boundary_end"
                            } else {
                                data["stop_reason"].as_str().unwrap_or("success")
                            };
                            let fin = claude_finished(Some(reason.to_owned()));
                            if self.defer_finished_until_idle {
                                self.pending_finished = Some(fin);
                            } else {
                                self.emitted_finished = true;
                                out.push(Ok(BackendEvent::Model(fin)));
                            }
                        }
                    }
                }
                "tail_stripped" => {
                    out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                        item: NativeItem {
                            backend: "claude-bridge".into(),
                            kind: "tail_stripped".into(),
                            payload: data.clone(),
                        },
                    })));
                    if data.get("changed").and_then(Value::as_bool) == Some(true) {
                        let stripped = data.get("strippedBlocks").and_then(Value::as_u64).unwrap_or(0);
                        let dropped = data.get("droppedEntries").and_then(Value::as_u64).unwrap_or(0);
                        out.push(Ok(BackendEvent::StateChanged {
                            state: format!("tail_stripped:{stripped}:{dropped}"),
                        }));
                    }
                }
                "error" => {
                    let code = data.get("code").and_then(Value::as_str).unwrap_or("BRIDGE_ERROR");
                    let msg = data.get("message").and_then(Value::as_str).unwrap_or("Bridge error");
                    let fatal = data.get("fatal").and_then(Value::as_bool).unwrap_or(false);
                    if fatal {
                        out.push(Err(classify_claude_error(&format!("[{code}] {msg}"), true)));
                    } else {
                        out.push(Ok(BackendEvent::Warning { message: format!("[{code}] {msg}") }));
                    }
                }
                _ => {}
            }
            return out;
        }

        self.parse_stream_message(v, &mut out);
        out
    }

    pub(super) fn record_safe_anchor(&mut self, uuid: &str, out: &mut Vec<Result<BackendEvent, ProviderError>>) {
        self.safe_rewind_anchor = Some(uuid.to_owned());
        if !self.observed_safe_anchors.iter().any(|a| a == uuid) {
            self.observed_safe_anchors.push(uuid.to_owned());
        }
        if self.emitted_anchors.insert(uuid.to_owned()) {
            out.push(Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref: uuid.to_owned() }));
        }
    }

    pub(super) fn observe_cache_request(
        &mut self,
        message: &Value,
        usage: &TokenUsage,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if message["model"] == "<synthetic>" {
            return;
        }
        if let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) {
            if self.cache_request_ids.insert(id.to_owned()) {
                out.push(Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage {
                    cache_read_tokens: usage.cache_read_tokens,
                    cache_write_tokens: usage.cache_write_tokens,
                })));
            }
        }
    }

    pub(super) fn parse_stream_message(&mut self, v: &Value, out: &mut Vec<Result<BackendEvent, ProviderError>>) {
        if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
            if !sid.trim().is_empty() {
                self.claude_session_id = Some(sid.to_owned());
            }
        }
        let actual =
            v["message"]["model"].as_str().or_else(|| v["model"].as_str()).map(str::to_owned).or_else(|| {
                v["modelUsage"].as_object().filter(|m| m.len() == 1).and_then(|m| m.keys().next().cloned())
            });
        if let Some(model) = actual.filter(|model| model != "<synthetic>" && v["parent_tool_use_id"].is_null()) {
            out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                item: NativeItem {
                    backend: "claude-bridge".into(),
                    kind: "actual_model".into(),
                    payload: json!({"model":model}),
                },
            })));
        }
        let msg_type = v.get("type").and_then(Value::as_str).unwrap_or("");
        match msg_type {
            "stream_event" => {
                let event = &v["event"];
                if event["type"] == "message_start" {
                    self.partial_text_blocks.clear();
                    self.partial_thinking_blocks.clear();
                    if v["parent_tool_use_id"].is_null() {
                        self.thinking_tokens_estimated = 0;
                        self.saw_system_thinking_tokens = false;
                    }
                    let message = &event["message"];
                    self.stream_message_id = message["id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("anonymous-{}", self.streamed_text.len()));
                    let raw = &message["usage"];
                    if !self.emitted_usage_any && v["parent_tool_use_id"].is_null() {
                        self.active_usage_message = message["id"]
                            .as_str()
                            .filter(|id| !id.is_empty() && message["model"] != "<synthetic>")
                            .map(str::to_owned);
                        if let Some(id) = self.active_usage_message.as_deref() {
                            out.push(Ok(BackendEvent::Model(crate::response_observation::sdk(
                                id,
                                "start",
                                raw,
                                &Value::Null,
                            ))));
                        }
                        if let Some(id) = self.active_usage_message.clone().filter(|_| raw["input_tokens"].is_u64()) {
                            let usage = parse_claude_usage(raw, &self.quota_bucket_id);
                            if raw["output_tokens"].is_u64() {
                                self.record_usage_snapshot(&id, usage, out);
                            } else {
                                // Cache the start counters for a later output-only delta;
                                // this transport has not reported an output snapshot yet.
                                self.usage_by_message_id.entry(id).or_insert(usage);
                            }
                        }
                    }
                    // Prefer input-side usage on the start frame. If the transport omits
                    // cache counters there, the assistant snapshot is the fallback.
                    if !self.emitted_usage_any
                        && v["parent_tool_use_id"].is_null()
                        && raw["input_tokens"].is_u64()
                        && (raw["cache_read_input_tokens"].is_u64() || raw["cache_creation_input_tokens"].is_u64())
                    {
                        let usage = parse_claude_usage(raw, &self.quota_bucket_id);
                        self.observe_cache_request(message, &usage, out);
                    }
                }
                if matches!(event["type"].as_str(), Some("message_delta" | "message_stop"))
                    && !self.emitted_usage_any
                    && v["parent_tool_use_id"].is_null()
                {
                    if let Some(id) = self.active_usage_message.as_deref() {
                        let phase = if event["type"] == "message_stop" { "stop" } else { "delta" };
                        out.push(Ok(BackendEvent::Model(crate::response_observation::sdk(
                            id,
                            phase,
                            &event["usage"],
                            &Value::Null,
                        ))));
                    }
                }
                if event["type"] == "message_delta" && !self.emitted_usage_any && v["parent_tool_use_id"].is_null() {
                    if let Some(id) = self.active_usage_message.clone() {
                        if let Some(usage) = event.get("usage").filter(|usage| usage.is_object()) {
                            if self.usage_by_message_id.contains_key(&id) || usage["input_tokens"].is_u64() {
                                self.record_usage_snapshot(&id, parse_claude_usage(usage, &self.quota_bucket_id), out);
                            }
                        }
                    }
                }
                if event["type"] == "content_block_delta" {
                    let index = event["index"].as_u64().unwrap_or(0);
                    if let Some(text) = event["delta"]["text"].as_str() {
                        self.partial_text_blocks.insert(index);
                        self.streamed_text
                            .entry(self.stream_message_id.clone())
                            .or_default()
                            .entry(index)
                            .or_default()
                            .push_str(text);
                        self.emitted_text_any = true;
                        out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta { text: text.into() })));
                    }
                    if let Some(text) = event["delta"]["thinking"].as_str() {
                        if !text.is_empty() {
                            self.partial_thinking_blocks.insert(index);
                            self.streamed_thinking
                                .entry(self.stream_message_id.clone())
                                .or_default()
                                .entry(index)
                                .or_default()
                                .push_str(text);
                            out.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text: text.into() })));
                        } else if v["parent_tool_use_id"].is_null() && !self.saw_system_thinking_tokens {
                            if let Some(delta_tokens) = event["delta"]["estimated_tokens"].as_u64().filter(|&t| t > 0) {
                                self.thinking_tokens_estimated =
                                    self.thinking_tokens_estimated.saturating_add(delta_tokens);
                                out.push(Ok(BackendEvent::Model(ModelEvent::ThinkingProgress {
                                    estimated_tokens: self.thinking_tokens_estimated,
                                })));
                            }
                        }
                    }
                }
            }
            "system" => {
                if v["parent_tool_use_id"].is_null() && v["subtype"] == "thinking_tokens" {
                    if let Some(tokens) = v["estimated_tokens"].as_u64() {
                        self.saw_system_thinking_tokens = true;
                        self.thinking_tokens_estimated = self.thinking_tokens_estimated.max(tokens);
                        if self.thinking_tokens_estimated > 0 {
                            out.push(Ok(BackendEvent::Model(ModelEvent::ThinkingProgress {
                                estimated_tokens: self.thinking_tokens_estimated,
                            })));
                        }
                    }
                }
            }
            "assistant" => {
                let Some(message) = v.get("message") else {
                    return;
                };
                if let Some(content) = message.get("content").and_then(Value::as_array) {
                    for (index, block) in content.iter().enumerate() {
                        let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                        match btype {
                            "text" => {
                                if let Some(text) = block.get("text").and_then(Value::as_str) {
                                    // SDK 快照可能压缩 thinking/tool 块后的索引；按原生消息身份和已发文本对齐。
                                    // SDK snapshots can compact thinking/tool indices; reconcile by native message identity and emitted text.
                                    let native_id = message["id"]
                                        .as_str()
                                        .or_else(|| v["uuid"].as_str())
                                        .unwrap_or(&self.stream_message_id)
                                        .to_owned();
                                    let snapshots = self.snapshot_text.entry(native_id.clone()).or_default();
                                    if snapshots.get(&index).is_some_and(|prior| prior == text) {
                                        continue;
                                    }
                                    let previous = snapshots.insert(index, text.to_owned());
                                    if previous.as_deref().is_some_and(|prior| prior.starts_with(text)) {
                                        continue;
                                    }
                                    // CLI 代写的接口报错不是模型的回答，只当提示发出 / An API error the CLI writes in the model's place is a notice, not part of the answer.
                                    if message["model"] == "<synthetic>" && v["error"].is_string() {
                                        out.push(Ok(BackendEvent::Warning {
                                            message: format!("[CLAUDE_API_ERROR] {text}"),
                                        }));
                                        continue;
                                    }
                                    let streamed = self.streamed_text.get(&native_id).or_else(|| {
                                        if message["id"].is_null() {
                                            self.streamed_text.get(&self.stream_message_id)
                                        } else {
                                            None
                                        }
                                    });
                                    let emitted = streamed
                                        .into_iter()
                                        .flat_map(|blocks| blocks.values())
                                        .map(String::as_str)
                                        .chain(previous.as_deref())
                                        .filter(|prior| text.starts_with(*prior))
                                        .map(str::len)
                                        .max()
                                        .unwrap_or(0);
                                    let text = &text[emitted..];
                                    if !text.is_empty() {
                                        self.emitted_text_any = true;
                                        out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta {
                                            text: text.to_owned(),
                                        })));
                                    }
                                }
                            }
                            "thinking" => {
                                let thinking_txt = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                                if !thinking_txt.is_empty() {
                                    let native_id = message["id"]
                                        .as_str()
                                        .or_else(|| v["uuid"].as_str())
                                        .unwrap_or(&self.stream_message_id)
                                        .to_owned();
                                    let snapshots = self.snapshot_thinking.entry(native_id.clone()).or_default();
                                    let duplicate = snapshots.get(&index).is_some_and(|prior| prior == thinking_txt);
                                    if !duplicate {
                                        let previous = snapshots.insert(index, thinking_txt.to_owned());
                                        if !previous.as_deref().is_some_and(|prior| prior.starts_with(thinking_txt)) {
                                            let streamed = self.streamed_thinking.get(&native_id).or_else(|| {
                                                if message["id"].is_null() {
                                                    self.streamed_thinking.get(&self.stream_message_id)
                                                } else {
                                                    None
                                                }
                                            });
                                            let emitted = streamed
                                                .into_iter()
                                                .flat_map(|blocks| blocks.values())
                                                .map(String::as_str)
                                                .chain(previous.as_deref())
                                                .filter(|prior| thinking_txt.starts_with(*prior))
                                                .map(str::len)
                                                .max()
                                                .unwrap_or(0);
                                            let delta = &thinking_txt[emitted..];
                                            if !delta.is_empty() {
                                                out.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta {
                                                    text: delta.to_owned(),
                                                })));
                                            }
                                        }
                                    }
                                }
                                let sig = block.get("signature").and_then(Value::as_str).unwrap_or("");
                                if !sig.is_empty() {
                                    out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                                        item: NativeItem {
                                            backend: "claude-bridge".to_owned(),
                                            kind: "thinking".to_owned(),
                                            payload: block.clone(),
                                        },
                                    })));
                                }
                            }
                            "redacted_thinking" => {
                                out.push(Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured {
                                    item: NativeItem {
                                        backend: "claude-bridge".to_owned(),
                                        kind: "redacted_thinking".to_owned(),
                                        payload: block.clone(),
                                    },
                                })));
                            }
                            "tool_use" => {
                                let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                                if !id.is_empty() {
                                    self.open_tool_ids.insert(id.clone());
                                }
                                let raw_name = block.get("name").and_then(Value::as_str).unwrap_or("unknown");
                                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                                out.push(Ok(BackendEvent::Model(ModelEvent::ToolCall {
                                    call_id: CallId::new(if id.is_empty() { "tool_unknown".to_owned() } else { id }),
                                    name: restore_mcp_tool_name(raw_name),
                                    input,
                                })));
                            }
                            _ => {}
                        }
                    }
                }

                if !self.emitted_usage_any && v["parent_tool_use_id"].is_null() && message["model"] != "<synthetic>" {
                    if let Some(mid) = message["id"].as_str().filter(|id| !id.is_empty()) {
                        out.push(Ok(BackendEvent::Model(crate::response_observation::sdk(
                            mid,
                            "assistant",
                            &message["usage"],
                            &message["content"],
                        ))));
                    }
                    if let (Some(mid), Some(raw_usage)) = (
                        message["id"].as_str().filter(|id| !id.is_empty()),
                        message.get("usage").filter(|u| u["input_tokens"].is_u64()),
                    ) {
                        let usage = parse_claude_usage(raw_usage, &self.quota_bucket_id);
                        self.observe_cache_request(message, &usage, out);
                        // A context sample describes one request, not the whole turn.
                        if self.context_snapshot_ids.insert(mid.to_owned()) {
                            out.push(Ok(BackendEvent::Model(ModelEvent::ContextSnapshot {
                                input_tokens: usage.total_input_tokens(),
                            })));
                        }
                        if raw_usage["output_tokens"].is_u64() {
                            self.record_usage_snapshot(mid, usage, out);
                        }
                    }
                }

                if let Some(uuid) = v.get("uuid").and_then(Value::as_str) {
                    if !uuid.is_empty() {
                        self.last_assistant_uuid = Some(uuid.to_owned());
                        let survives_strip = message.get("content").and_then(Value::as_array).is_some_and(|content| {
                            content.iter().any(|block| {
                                block
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .is_some_and(|kind| !matches!(kind, "thinking" | "redacted_thinking"))
                            })
                        });
                        if self.open_tool_ids.is_empty() && survives_strip {
                            self.record_safe_anchor(uuid, out);
                        }
                    }
                }
            }
            "user" => {
                if let Some(content) = v.get("message").and_then(|m| m.get("content")).and_then(Value::as_array) {
                    for block in content {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                            if let Some(tid) = block.get("tool_use_id").and_then(Value::as_str) {
                                self.open_tool_ids.remove(tid);
                            }
                        }
                    }
                }
            }
            "result" => {
                let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                if let Some(raw) = v.get("harness_window_result_usage") {
                    self.emitted_usage_any = true;
                    let usage = if raw.is_object() {
                        Self::sum_usage(
                            self.prior_window_usage
                                .iter()
                                .cloned()
                                .chain([parse_claude_usage(raw, &self.quota_bucket_id)]),
                        )
                    } else {
                        self.current_usage()
                    };
                    if let Some(usage) = usage {
                        out.push(Ok(BackendEvent::Model(if self.prior_window_is_partial || raw.is_null() {
                            ModelEvent::PartialUsage { usage }
                        } else {
                            ModelEvent::Usage { usage }
                        })));
                    }
                } else if let Some(u) = v.get("usage").filter(|v| v.is_object()) {
                    self.emitted_usage_any = true;
                    out.push(Ok(BackendEvent::Model(ModelEvent::Usage {
                        usage: parse_claude_usage(u, &self.quota_bucket_id),
                    })));
                }
                if is_error {
                    let err_msg = v
                        .get("result")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            v.get("errors")
                                .and_then(Value::as_array)
                                .map(|arr| arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "))
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| "Claude result returned is_error=true".to_owned());
                    self.last_result_is_error = true;
                    self.last_result_error_msg = Some(err_msg.clone());
                    if !self.defer_finished_until_idle {
                        self.emitted_finished = true;
                        out.push(Err(classify_claude_error(&err_msg, false)));
                    }
                    return;
                }

                if !self.emitted_text_any {
                    if let Some(res_text) = v.get("result").and_then(Value::as_str) {
                        if !res_text.is_empty() {
                            self.emitted_text_any = true;
                            out.push(Ok(BackendEvent::Model(ModelEvent::TextDelta { text: res_text.to_owned() })));
                        }
                    }
                }
                let native_finish = if v["harness_batch_boundary_end"].as_bool() == Some(true) {
                    Some("harness_batch_boundary_end".to_owned())
                } else {
                    v["stop_reason"].as_str().or_else(|| v["subtype"].as_str()).map(str::to_owned)
                };
                let fin = claude_finished(native_finish);
                if self.defer_finished_until_idle {
                    self.pending_finished = Some(fin);
                } else {
                    self.emitted_finished = true;
                    out.push(Ok(BackendEvent::Model(fin)));
                }
            }
            _ => {}
        }
    }

    // The stream delta and assistant snapshots may report different subsets of
    // cumulative counters for one request. Do not let a stale snapshot or an
    // output-only delta erase counters already observed for this message.
    pub(super) fn record_usage_snapshot(
        &mut self,
        id: &str,
        mut usage: TokenUsage,
        out: &mut Vec<Result<BackendEvent, ProviderError>>,
    ) {
        if let Some(prev) = self.usage_by_message_id.get(id) {
            usage.input_tokens = usage.input_tokens.max(prev.input_tokens);
            usage.output_tokens = usage.output_tokens.max(prev.output_tokens);
            usage.cache_read_tokens = usage.cache_read_tokens.max(prev.cache_read_tokens);
            usage.cache_write_tokens = usage.cache_write_tokens.max(prev.cache_write_tokens);
            let max_known = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a.max(b)).or(a).or(b);
            usage.cache_write_5m_tokens = max_known(usage.cache_write_5m_tokens, prev.cache_write_5m_tokens);
            usage.cache_write_1h_tokens = max_known(usage.cache_write_1h_tokens, prev.cache_write_1h_tokens);
            usage.reasoning_tokens = max_known(usage.reasoning_tokens, prev.reasoning_tokens);
            if prev == &usage {
                return;
            }
        }
        self.usage_by_message_id.insert(id.to_owned(), usage);
        out.extend(self.partial_usage().map(Ok));
    }

    // Sum distinct requests and already settled windows as a lower bound.
    // The final SDK result replaces it rather than adding to it.
    pub(super) fn partial_usage(&self) -> Option<BackendEvent> {
        self.current_usage().map(|usage| BackendEvent::Model(ModelEvent::PartialUsage { usage }))
    }

    pub(super) fn current_usage(&self) -> Option<TokenUsage> {
        Self::sum_usage(self.prior_window_usage.iter().chain(self.usage_by_message_id.values()).cloned())
    }

    pub(super) fn sum_usage(mut samples: impl Iterator<Item = TokenUsage>) -> Option<TokenUsage> {
        let mut total = samples.next()?;
        let sum_known = |a: Option<u64>, b: Option<u64>| Some(a?.saturating_add(b?));
        for sample in samples {
            total.input_tokens = total.input_tokens.saturating_add(sample.input_tokens);
            total.output_tokens = total.output_tokens.saturating_add(sample.output_tokens);
            total.cache_read_tokens = total.cache_read_tokens.saturating_add(sample.cache_read_tokens);
            total.cache_write_tokens = total.cache_write_tokens.saturating_add(sample.cache_write_tokens);
            total.cache_write_known &= sample.cache_write_known;
            total.reasoning_tokens = sum_known(total.reasoning_tokens, sample.reasoning_tokens);
            total.cache_write_5m_tokens = sum_known(total.cache_write_5m_tokens, sample.cache_write_5m_tokens);
            total.cache_write_1h_tokens = sum_known(total.cache_write_1h_tokens, sample.cache_write_1h_tokens);
        }
        Some(total)
    }

    /// 当桥接状态机回到 `Idle` 时刷新缓冲的 `Finished`。
    pub fn flush_on_idle(&mut self) -> Option<Result<BackendEvent, ProviderError>> {
        if self.emitted_finished {
            return None;
        }
        if self.last_result_is_error {
            self.emitted_finished = true;
            let msg = self.last_result_error_msg.take().unwrap_or_else(|| "Claude turn failed".to_owned());
            return Some(Err(classify_claude_error(&msg, false)));
        }
        if let Some(fin) = self.pending_finished.take() {
            self.emitted_finished = true;
            return Some(Ok(BackendEvent::Model(fin)));
        }
        None
    }

    /// 进程意外提前 EOF 时收尾 / Finalize on unexpected bridge EOF.
    pub fn finish_on_eof(&mut self, detail: Option<&str>) -> Vec<Result<BackendEvent, ProviderError>> {
        let mut out = Vec::new();
        if self.emitted_finished {
            return out;
        }
        if let Some(ev) = self.flush_on_idle() {
            out.push(ev);
            return out;
        }
        let msg = detail
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "claude-bridge stream ended unexpectedly before Idle/result".to_owned());
        out.push(Err(ProviderError::Transport { message: msg, retryable: true }));
        out
    }
}

pub(super) fn classify_claude_error(msg: &str, retryable_default: bool) -> ProviderError {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("overloaded_error") || lower.contains("http 529") {
        ProviderError::Transport { message: msg.to_owned(), retryable: true }
    } else if is_rate_limit_text(msg) {
        ProviderError::RateLimited { message: msg.to_owned(), retry_after_ms: None }
    } else if is_auth_error_text(msg) {
        ProviderError::AuthRequired { message: msg.to_owned() }
    } else {
        ProviderError::Transport { message: msg.to_owned(), retryable: retryable_default }
    }
}

#[test]
fn claude_usage_exhaustion_is_rate_limited_and_preserves_reset_detail() {
    for detail in [
        "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore) · out of usage credits",
        "Usage limit reached. Resets at 4:20am (Asia/Singapore)",
    ] {
        assert!(matches!(classify_claude_error(detail, false),
            ProviderError::RateLimited { message, .. } if message == detail));
    }
    assert!(matches!(classify_claude_error("connection lost", false), ProviderError::Transport { .. }));
}

#[test]
fn claude_keepalive_rpc_rate_limit_keeps_provider_reset() {
    // BridgeProcessClient maps failed cache_keepalive RPCs using this same classifier.
    let detail =
        r#"[KEEPALIVE_FAILED] API Error: 429 {"type":"error","error":{"type":"rate_limit_error","reset_at_ms":46000}}"#;
    let ProviderError::RateLimited { message, retry_after_ms } = classify_claude_error(detail, false) else {
        panic!("SDK rate limit was not typed");
    };
    assert_eq!(retry_after_ms, None);
    assert_eq!(crate::quota_reset_from_message(&message, 1000), Some(46_000));
    assert!(matches!(
        classify_claude_error("[KEEPALIVE_FAILED] Ephemeral query failed or ended without result", false),
        ProviderError::Transport { .. }
    ));
}

#[test]
fn claude_overload_takes_precedence_over_rate_limit_text() {
    for detail in [r#"API Error: 429 {"type":"overloaded_error"}"#, "HTTP 529: Overloaded"] {
        assert!(matches!(classify_claude_error(detail, false),
            ProviderError::Transport { message, retryable: true } if message == detail));
    }
    assert!(matches!(classify_claude_error("API Error: 429 insufficient_quota", false),
        ProviderError::RateLimited { message, .. } if message.contains("insufficient_quota")));
}
