//! From the SSE events of an answer to model events.

use std::collections::BTreeMap;

use harness_types::{CallId, ModelEvent, NativeItem, ProviderError, QuotaBucketId, StopClass, TokenUsage};
use serde_json::{json, Value};

use crate::stream::{classify_inband_error, labelled_error_message, SseEvent, SseEventDecoder};

#[derive(Clone, Debug)]
struct ActiveFunctionCall {
    output_index: Option<u64>,
    call_id: CallId,
    name: String,
    arguments: String,
}

/// Stateful decoder for OpenAI `/v1/responses` SSE streams.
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
                // Separate the parts of a summary: otherwise their headings run together.
                if val["summary_index"].as_u64().unwrap_or(0) > 0 {
                    out.push(ModelEvent::ReasoningDelta { text: "\n\n".to_owned() });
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
                            // The whole item: id, summary and encrypted_content.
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
                // response.failed has the error in response.error, the error event has message and code itself.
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
            // The stream ended early: an open function_call must not come out, this is an error.
            self.active_calls.clear();
            return Err(ProviderError::Protocol {
                message: "OpenAI Responses SSE stream ended prematurely before response.completed".to_owned(),
            });
        }
        Ok(Vec::new())
    }
}
