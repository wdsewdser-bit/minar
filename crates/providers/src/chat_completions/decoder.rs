//! The events of an answer.

use std::collections::BTreeMap;

use harness_types::{CallId, ModelEvent, ProviderError, QuotaBucketId, StopClass, TokenUsage};
use serde_json::Value;

use crate::stream::{classify_inband_error, is_stuck, labelled_error_message, SseEvent, SseEventDecoder};

#[derive(Clone, Debug, Default)]
struct ActiveChatToolCall {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
}

/// Stateful decoder for OpenAI/DeepSeek Chat Completions SSE streams.
pub struct ChatCompletionsStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    tool_calls: Vec<ActiveChatToolCall>,
    finish_reason: Option<String>,
    refusal: BTreeMap<u64, String>,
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
            // Chat Completions does not report cache writes: leave them unknown.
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
        let native_finish_reason = self.finish_reason.clone();
        let native = native_finish_reason.as_deref().unwrap_or_default();
        let class = if refused && native == "stop" { StopClass::Safety } else { StopClass::of(native) };
        let finish_reason = class.finish_reason(matches!(native, "tool_calls" | "function_call")).to_owned();
        out.push(ModelEvent::Finished { finish_reason, native_finish_reason });
        out
    }

    fn on_choice(&mut self, choice: &Value, out: &mut Vec<ModelEvent>) {
        let delta = &choice["delta"];
        let piece = |field: &str| delta[field].as_str().filter(|text| !text.is_empty());
        self.on_refusal(choice, out);
        // The same text under both names, or under the one the server knows.
        if let Some(text) = piece("reasoning_content").or_else(|| piece("reasoning")) {
            out.push(ModelEvent::ReasoningDelta { text: text.to_owned() });
        }
        if let Some(text) = piece("content") {
            out.push(ModelEvent::TextDelta { text: text.to_owned() });
        }
        for fragment in delta["tool_calls"].as_array().into_iter().flatten() {
            self.add_tool_call_fragment(fragment);
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.to_owned());
        }
    }

    /// A refusal is shown as text. Some servers repeat all of it at the end.
    fn on_refusal(&mut self, choice: &Value, out: &mut Vec<ModelEvent>) {
        let (piece, full) = (choice["delta"]["refusal"].as_str(), choice["message"]["refusal"].as_str());
        if piece.or(full).is_none() {
            return;
        }
        let seen = self.refusal.entry(choice["index"].as_u64().unwrap_or(0)).or_default();
        let shown = seen.len();
        seen.push_str(piece.unwrap_or_default());
        let rest = full.and_then(|full| full.strip_prefix(seen.as_str())).unwrap_or_default().to_owned();
        seen.push_str(&rest);
        if seen.len() > shown {
            out.push(ModelEvent::TextDelta { text: seen[shown..].to_owned() });
        }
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

        if val["usage"].is_object() {
            self.latest_usage = Some(self.parse_usage(&val["usage"]));
        }

        let mut out = Vec::new();
        for choice in val["choices"].as_array().into_iter().flatten() {
            self.on_choice(choice, &mut out);
        }
        if self.tool_calls.last().is_some_and(|call| is_stuck(&call.arguments)) {
            self.finish_reason = Some("length".to_owned());
            out.extend(self.finish());
        }
        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if !self.is_answered() {
            // The stream ended early: a tool call that was not confirmed must not come out, this is an error.
            return Err(ProviderError::Protocol {
                message: "Chat Completions SSE stream ended prematurely without a finish_reason".to_owned(),
            });
        }
        // Some compatible servers never send [DONE].
        Ok(self.finish())
    }
}
