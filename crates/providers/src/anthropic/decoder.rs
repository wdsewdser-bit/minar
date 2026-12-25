//! The events of an answer.

use std::collections::BTreeMap;

use harness_types::{CallId, ModelEvent, NativeItem, ProviderError, QuotaBucketId, StopClass, TokenUsage};
use serde_json::{json, Value};

use crate::stream::{classify_inband_error, labelled_error_message, SseEvent, SseEventDecoder};

#[derive(Clone, Debug)]
enum ActiveAnthropicBlock {
    Text,
    Thinking { text: String, signature: Option<String> },
    RedactedThinking { data: String },
    ToolUse { call_id: CallId, name: String, partial_json: String },
}

/// Stateful decoder for Anthropic `/v1/messages` SSE streams.
pub struct AnthropicStreamDecoder {
    observed_id: Option<String>,
    counters_seen: [bool; 4],
    quota_bucket_id: QuotaBucketId,
    blocks: BTreeMap<usize, ActiveAnthropicBlock>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    cache_write_5m_tokens: Option<u64>,
    cache_write_1h_tokens: Option<u64>,
    saw_usage: bool,
    saw_message_stop: bool,
    emitted_finished: bool,
    stop_reason: Option<String>,
}

impl AnthropicStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            quota_bucket_id,
            observed_id: None,
            counters_seen: [false; 4],
            blocks: BTreeMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            saw_usage: false,
            saw_message_stop: false,
            emitted_finished: false,
            stop_reason: None,
        }
    }

    pub(super) fn update_usage(&mut self, usage: &Value) {
        self.saw_usage = true;
        for (i, key) in ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
            .iter()
            .enumerate()
        {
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
                let sum = self.cache_write_5m_tokens.unwrap_or(0) + self.cache_write_1h_tokens.unwrap_or(0);
                if sum > 0 {
                    self.cache_write_tokens = sum;
                }
            }
        }
    }

    pub(super) fn build_token_usage(&self) -> TokenUsage {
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

    /// Emits what a block has collected, once it is complete.
    fn close_block(block: ActiveAnthropicBlock, out: &mut Vec<ModelEvent>) {
        let mut capture = |kind: &str, payload: Value| {
            let item = NativeItem { backend: "anthropic".to_owned(), kind: kind.to_owned(), payload };
            out.push(ModelEvent::NativeItemCaptured { item });
        };
        match block {
            ActiveAnthropicBlock::Text => {}
            ActiveAnthropicBlock::Thinking { text, signature } => {
                if let Some(signature) = signature.filter(|s| !s.is_empty()) {
                    capture("thinking", json!({ "type": "thinking", "thinking": text, "signature": signature }));
                }
            }
            ActiveAnthropicBlock::RedactedThinking { data } => {
                capture("redacted_thinking", json!({ "type": "redacted_thinking", "data": data }));
            }
            ActiveAnthropicBlock::ToolUse { call_id, name, partial_json } => {
                let input = harness_types::decode_tool_arguments(&partial_json);
                out.push(ModelEvent::ToolCall { call_id, name, input });
            }
        }
    }
}

impl SseEventDecoder for AnthropicStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(trimmed)
            .map_err(|err| ProviderError::Protocol { message: format!("invalid Anthropic SSE JSON: {err}") })?;

        let event_type = val.get("type").and_then(Value::as_str).or(event.event.as_deref()).unwrap_or("");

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
                            self.blocks
                                .insert(index, ActiveAnthropicBlock::Thinking { text: init_text, signature: init_sig });
                        }
                        Some("redacted_thinking") => {
                            let data = cb.get("data").and_then(Value::as_str).unwrap_or("").to_owned();
                            self.blocks.insert(index, ActiveAnthropicBlock::RedactedThinking { data });
                        }
                        Some("tool_use") => {
                            let id = cb.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                            let name = cb.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
                            let init_input = match cb.get("input") {
                                Some(Value::Object(m)) if !m.is_empty() => serde_json::to_string(m).unwrap_or_default(),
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
                                    out.push(ModelEvent::ReasoningDelta { text: thinking.to_owned() });
                                }
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                if let Some(ActiveAnthropicBlock::Thinking { signature, .. }) =
                                    self.blocks.get_mut(&index)
                                {
                                    let buf = signature.get_or_insert_with(String::new);
                                    buf.push_str(sig);
                                }
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                if let Some(ActiveAnthropicBlock::ToolUse { partial_json, .. }) =
                                    self.blocks.get_mut(&index)
                                {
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
                    Self::close_block(block, &mut out);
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
                // Some compatible servers leave out content_block_stop; a tool call must not disappear with it.
                for block in std::mem::take(&mut self.blocks).into_values() {
                    Self::close_block(block, &mut out);
                }
                if let Some(id) = self.observed_id.as_deref() {
                    let [input, output, read, write] = self.counters_seen;
                    out.push(crate::response_observation::direct(
                        "anthropic",
                        id,
                        self.saw_usage.then(|| self.build_token_usage()).as_ref(),
                        input,
                        output,
                        read,
                        write,
                    ));
                }
                if self.saw_usage {
                    out.push(ModelEvent::Usage { usage: self.build_token_usage() });
                }
                if !self.emitted_finished {
                    self.emitted_finished = true;
                    let native_finish_reason = self.stop_reason.clone();
                    let native = native_finish_reason.as_deref().unwrap_or_default();
                    let finish_reason = StopClass::of(native).finish_reason(native == "tool_use").to_owned();
                    out.push(ModelEvent::Finished { finish_reason, native_finish_reason });
                }
            }
            "error" => {
                let error = &val["error"];
                let text = error["message"].as_str().unwrap_or("Anthropic stream error");
                return Err(classify_inband_error(error, labelled_error_message(text, error["type"].as_str())));
            }
            _ => {}
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if !self.saw_message_stop {
            // The stream ended early: an open tool call must not come out as complete, this is an error.
            self.blocks.clear();
            return Err(ProviderError::Protocol {
                message: "Anthropic SSE stream ended prematurely before message_stop".to_owned(),
            });
        }
        Ok(Vec::new())
    }
}
