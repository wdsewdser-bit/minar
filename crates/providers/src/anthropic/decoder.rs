//! The events of an answer.

use std::collections::BTreeMap;

use harness_types::{CallId, ModelEvent, NativeItem, ProviderError, QuotaBucketId, StopClass, TokenUsage};
use serde_json::{json, Value};

use crate::response_observation;
use crate::stream::{classify_inband_error, is_stuck, labelled_error_message, SseEvent, SseEventDecoder};

/// A content block that is not complete yet. Thinking has no signature until the server names one, and a server that does
/// not sign names an empty one.
#[derive(Clone, Debug)]
enum OpenBlock {
    Thinking { text: String, signature: Option<String> },
    RedactedThinking { data: String },
    ToolUse { call_id: CallId, name: String, partial_json: String },
}

impl OpenBlock {
    /// What a block has collected, once it is complete. Thinking counts only when its signature was named.
    fn close(self) -> Option<ModelEvent> {
        let captured = |kind: &str, payload: Value| {
            let item = NativeItem { backend: "anthropic".to_owned(), kind: kind.to_owned(), payload };
            Some(ModelEvent::NativeItemCaptured { item })
        };
        match self {
            Self::Thinking { text, signature: Some(signature) } if !text.is_empty() || !signature.is_empty() => {
                captured("thinking", json!({ "type": "thinking", "thinking": text, "signature": signature }))
            }
            Self::Thinking { .. } => None,
            Self::RedactedThinking { data } => {
                captured("redacted_thinking", json!({ "type": "redacted_thinking", "data": data }))
            }
            Self::ToolUse { call_id, name, partial_json } => {
                let input = harness_types::decode_tool_arguments(&partial_json);
                Some(ModelEvent::ToolCall { call_id, name, input })
            }
        }
    }
}

/// Stateful decoder for Anthropic `/v1/messages` SSE streams.
pub struct AnthropicStreamDecoder {
    observed_id: Option<String>,
    blocks: BTreeMap<u64, OpenBlock>,
    usage: TokenUsage,
    /// Which counters were named: input, output, cache reads, cache writes.
    counted: [bool; 4],
    saw_usage: bool,
    stop_reason: Option<String>,
    stopped: bool,
    thought_tokens: u64,
}

impl AnthropicStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self {
            observed_id: None,
            blocks: BTreeMap::new(),
            usage: TokenUsage { quota_bucket_id: Some(quota_bucket_id), ..TokenUsage::default() },
            counted: [false; 4],
            saw_usage: false,
            stop_reason: None,
            stopped: false,
            thought_tokens: 0,
        }
    }

    fn update_usage(&mut self, reported: &Value) {
        self.saw_usage = true;
        let usage = &mut self.usage;
        let counters = [
            ("input_tokens", &mut usage.input_tokens),
            ("output_tokens", &mut usage.output_tokens),
            ("cache_read_input_tokens", &mut usage.cache_read_tokens),
            ("cache_creation_input_tokens", &mut usage.cache_write_tokens),
        ];
        for ((key, counter), counted) in counters.into_iter().zip(&mut self.counted) {
            if let Some(count) = reported[key].as_u64() {
                *counter = count;
                *counted = true;
            }
        }
        let written = &reported["cache_creation"];
        let (short, long) = (&written["ephemeral_5m_input_tokens"], &written["ephemeral_1h_input_tokens"]);
        usage.cache_write_5m_tokens = short.as_u64().or(usage.cache_write_5m_tokens);
        usage.cache_write_1h_tokens = long.as_u64().or(usage.cache_write_1h_tokens);
        let parts = [usage.cache_write_5m_tokens, usage.cache_write_1h_tokens];
        let sum: u64 = parts.into_iter().flatten().sum();
        if written.is_object() && reported.get("cache_creation_input_tokens").is_none() && sum > 0 {
            usage.cache_write_tokens = sum;
        }
        usage.cache_write_known = self.counted[3] || parts.iter().any(Option::is_some);
    }

    fn message_start(&mut self, message: &Value) -> Option<ModelEvent> {
        self.observed_id = message["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        let usage = message.get("usage")?;
        self.update_usage(usage);
        let known = usage["input_tokens"].is_u64();
        known.then(|| ModelEvent::ContextSnapshot { input_tokens: self.usage.total_input_tokens() })
    }

    /// Some servers put the first piece, or everything, into the start of a block.
    fn block_start(&mut self, index: u64, block: &Value) -> Option<ModelEvent> {
        let field = |name: &str| block[name].as_str().unwrap_or_default().to_owned();
        let (open, event) = match block["type"].as_str()? {
            "text" => return text_delta(&block["text"]),
            "thinking" => {
                let signature = block["signature"].as_str().map(str::to_owned);
                let thinking = OpenBlock::Thinking { text: field("thinking"), signature };
                (thinking, reasoning_delta(&block["thinking"]))
            }
            "redacted_thinking" => (OpenBlock::RedactedThinking { data: field("data") }, None),
            "tool_use" => {
                let input = block["input"].as_object().filter(|input| !input.is_empty());
                let partial_json = input.and_then(|input| serde_json::to_string(input).ok()).unwrap_or_default();
                (OpenBlock::ToolUse { call_id: CallId::new(field("id")), name: field("name"), partial_json }, None)
            }
            _ => return None,
        };
        self.blocks.insert(index, open);
        event
    }

    fn block_delta(&mut self, index: u64, delta: &Value) -> Option<ModelEvent> {
        let kind = delta["type"].as_str()?;
        let event = match kind {
            "text_delta" => text_delta(&delta["text"]),
            "thinking_delta" => reasoning_delta(&delta["thinking"]),
            _ => None,
        };
        let (collected, piece) = match (kind, self.blocks.get_mut(&index)) {
            ("thinking_delta", Some(OpenBlock::Thinking { text, .. })) => (text, &delta["thinking"]),
            ("signature_delta", Some(OpenBlock::Thinking { signature, .. })) => {
                (signature.get_or_insert_default(), &delta["signature"])
            }
            ("input_json_delta", Some(OpenBlock::ToolUse { partial_json, .. })) => {
                (partial_json, &delta["partial_json"])
            }
            _ => return event,
        };
        collected.push_str(piece.as_str().unwrap_or_default());
        event
    }

    /// Each piece of a thought can say how many tokens came since the one before.
    fn thinking_progress(&mut self, delta: &Value) -> Option<ModelEvent> {
        self.thought_tokens += delta["estimated_tokens"].as_u64().filter(|&tokens| tokens > 0)?;
        Some(ModelEvent::ThinkingProgress { estimated_tokens: self.thought_tokens })
    }

    fn message_stop(&mut self) -> Vec<ModelEvent> {
        self.stopped = true;
        // Some compatible servers leave out content_block_stop; a tool call must not disappear with it.
        let open = std::mem::take(&mut self.blocks).into_values();
        let mut out: Vec<ModelEvent> = open.filter_map(OpenBlock::close).collect();
        let usage = self.saw_usage.then(|| self.usage.clone());
        if let Some(id) = &self.observed_id {
            let [input, output, read, write] = self.counted;
            out.push(response_observation::direct("anthropic", id, usage.as_ref(), input, output, read, write));
        }
        out.extend(usage.map(|usage| ModelEvent::Usage { usage }));
        let native = self.stop_reason.as_deref().unwrap_or_default();
        out.push(ModelEvent::Finished {
            finish_reason: StopClass::of(native).finish_reason(native == "tool_use").to_owned(),
            native_finish_reason: self.stop_reason.clone(),
        });
        out
    }
}

impl SseEventDecoder for AnthropicStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let data: Value = serde_json::from_str(data)
            .map_err(|err| ProviderError::Protocol { message: format!("invalid Anthropic SSE JSON: {err}") })?;
        let index = data["index"].as_u64().unwrap_or(0);
        let event = match data["type"].as_str().or(event.event.as_deref()).unwrap_or_default() {
            "message_start" => self.message_start(&data["message"]),
            "content_block_start" => self.block_start(index, &data["content_block"]),
            "content_block_delta" => {
                let delta = &data["delta"];
                let piece = self.block_delta(index, delta);
                if matches!(self.blocks.get(&index), Some(OpenBlock::ToolUse { partial_json, .. }) if is_stuck(partial_json))
                {
                    self.stop_reason = Some("max_tokens".to_owned());
                    return Ok(self.message_stop());
                }
                return Ok(piece.into_iter().chain(self.thinking_progress(delta)).collect());
            }
            "content_block_stop" => self.blocks.remove(&index).and_then(OpenBlock::close),
            "message_delta" => {
                if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                if let Some(usage) = data.get("usage") {
                    self.update_usage(usage);
                }
                None
            }
            "message_stop" if !self.stopped => return Ok(self.message_stop()),
            "error" => {
                let error = &data["error"];
                let text = error["message"].as_str().unwrap_or("Anthropic stream error");
                return Err(classify_inband_error(error, labelled_error_message(text, error["type"].as_str())));
            }
            _ => None,
        };
        Ok(event.into_iter().collect())
    }

    /// Open tool calls stay inside: the stream ended early, and this is an error.
    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if self.stopped {
            return Ok(Vec::new());
        }
        let message = "Anthropic SSE stream ended prematurely before message_stop".to_owned();
        Err(ProviderError::Protocol { message })
    }
}

fn text_delta(piece: &Value) -> Option<ModelEvent> {
    let text = piece.as_str().filter(|text| !text.is_empty())?.to_owned();
    Some(ModelEvent::TextDelta { text })
}

fn reasoning_delta(piece: &Value) -> Option<ModelEvent> {
    let text = piece.as_str().filter(|text| !text.is_empty())?.to_owned();
    Some(ModelEvent::ReasoningDelta { text })
}
