//! From the SSE events of an answer to model events.

use std::collections::BTreeMap;

use harness_types::{
    decode_tool_arguments, unusable_tool_arguments, CallId, ModelEvent, NativeItem, ProviderError, QuotaBucketId,
    StopClass, TokenUsage,
};
use serde_json::{json, Value};

use super::freeform::arguments_of;
use crate::stream::{
    classify_inband_error, is_stuck, labelled_error_message, SseEvent, SseEventDecoder, RESPONSES_EARLY_EOF,
};

/// What the model writes for a call.
#[derive(Clone, Copy, Debug)]
enum CallKind {
    /// JSON.
    Function,
    /// Plain text. Unlike JSON, it does not show that it was cut off.
    Custom,
}

impl CallKind {
    /// None: the item is no call.
    fn of(item: &Value) -> Option<Self> {
        match item["type"].as_str()? {
            "function_call" => Some(Self::Function),
            "custom_tool_call" => Some(Self::Custom),
            _ => None,
        }
    }

    /// The input of the call in one of its items or events.
    fn input(self, place: &Value) -> Option<&str> {
        let field = match self {
            Self::Function => "arguments",
            Self::Custom => "input",
        };
        place[field].as_str()
    }
}

/// A call that is not complete yet.
#[derive(Clone, Debug)]
struct ActiveCall {
    kind: CallKind,
    output_index: Option<u64>,
    call_id: CallId,
    name: String,
    input: String,
}

/// Stateful decoder for OpenAI `/v1/responses` SSE streams.
pub struct ResponsesStreamDecoder {
    observed_id: Option<String>,
    quota_bucket_id: QuotaBucketId,
    active_calls: BTreeMap<String, ActiveCall>,
    /// Position and id of every call already emitted.
    emitted_calls: Vec<(Option<u64>, CallId)>,
    refusals: BTreeMap<(u64, u64), String>,
    saw_terminal_event: bool,
    // Only a positively identified, empty in-progress lifecycle snapshot permits an opening retry.
    saw_empty_created: bool,
    saw_other_frame: bool,
    frames: u64,
    requested_service_tier: Option<String>,
    // The subscription adapter and compatible servers do not have the prices of the API.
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
            saw_empty_created: false,
            saw_other_frame: false,
            frames: 0,
            requested_service_tier: None,
            read_openai_cache_writes: false,
        }
    }

    pub(crate) fn set_requested_service_tier(&mut self, tier: Option<String>) {
        self.requested_service_tier = tier;
    }

    /// Notes the id of the answer and reports the service tier that was used.
    fn note_response(&mut self, event: &str, response: &Value, out: &mut Vec<ModelEvent>) {
        if let Some(id) = response["id"].as_str().filter(|id| !id.is_empty()) {
            self.observed_id = Some(id.to_owned());
        }
        let (tier, requested) = (response["service_tier"].as_str(), &self.requested_service_tier);
        if tier.is_some() || (event != "response.created" && requested.is_some()) {
            out.push(native(
                "service_tier",
                json!({"service_tier": tier, "event": event, "requested_service_tier": requested}),
            ));
        }
    }

    fn start_call(&mut self, event: &Value) {
        let item = &event["item"];
        let Some(kind) = CallKind::of(item) else { return };
        let text = |key: &str| item[key].as_str();
        let call = ActiveCall {
            kind,
            output_index: event["output_index"].as_u64(),
            call_id: CallId::new(text("call_id").or(text("id")).unwrap_or("")),
            name: text("name").unwrap_or("").to_owned(),
            input: kind.input(item).unwrap_or("").to_owned(),
        };
        self.active_calls.insert(item_key(&item["id"], event), call);
    }

    fn finish_item(&mut self, event: &Value, out: &mut Vec<ModelEvent>) {
        let (index, item) = (event["output_index"].as_u64(), &event["item"]);
        match item["type"].as_str() {
            // The item does not say whether its text is complete, so the end of the answer has to.
            Some("custom_tool_call") if item["status"].is_null() => self.start_call(event),
            Some("function_call" | "custom_tool_call") => {
                let tracked = self.active_calls.remove(&item_key(&item["id"], event));
                self.finish_call(index, item, tracked, false, out);
            }
            Some("message") => {
                self.finish_refusal_item(index.unwrap_or(0), item, out);
                if let Some(phase) = item["phase"].as_str() {
                    out.push(native("phase", json!({ "phase": phase })));
                }
            }
            // The whole item: id, summary and encrypted_content.
            Some("reasoning") => out.push(native("reasoning", item.clone())),
            _ => {}
        }
    }

    /// The end of the answer: what is still open, the usage and the reason to stop.
    fn finish(&mut self, incomplete: bool, response: &Value, out: &mut Vec<ModelEvent>) {
        self.saw_terminal_event = true;
        for (index, item) in response["output"].as_array().into_iter().flatten().enumerate() {
            self.finish_refusal_item(index as u64, item, out);
        }
        self.finish_open_calls(&response["output"], !incomplete, out);
        let reported = &response["usage"];
        let usage = self.parse_usage(reported);
        if response.get("usage").is_some() {
            out.push(ModelEvent::Usage { usage: usage.clone() });
        }
        if let Some(id) = self.observed_id.as_deref() {
            let input = reported["input_tokens"].as_u64();
            let read = reported["input_tokens_details"]["cached_tokens"].as_u64();
            out.push(crate::response_observation::direct(
                "responses",
                id,
                Some(&usage),
                input.is_some(),
                reported["output_tokens"].is_u64(),
                read.zip(input).is_some_and(|(read, input)| read <= input),
                true,
            ));
        }
        let class = if incomplete {
            match StopClass::of(response["incomplete_details"]["reason"].as_str().unwrap_or_default()) {
                StopClass::Normal => StopClass::Truncated,
                class => class,
            }
        } else if self.refusals.values().any(|text| !text.is_empty()) {
            StopClass::Safety
        } else {
            StopClass::Normal
        };
        let finish_reason = class.finish_reason(false).to_owned();
        let native_finish_reason = response["status"].as_str().map(str::to_owned);
        out.push(ModelEvent::Finished { finish_reason, native_finish_reason });
    }

    /// Emits a call from its closing item, filled up with what was streamed before it. `complete` is whether the answer
    /// is, for an item that does not say it of itself.
    fn finish_call(
        &mut self,
        output_index: Option<u64>,
        item: &Value,
        tracked: Option<ActiveCall>,
        complete: bool,
        out: &mut Vec<ModelEvent>,
    ) {
        let text = |key: &str| item[key].as_str();
        let call_id = match (text("call_id"), &tracked) {
            (Some(id), _) => CallId::new(id),
            (None, Some(call)) => call.call_id.clone(),
            (None, None) => CallId::new(""),
        };
        let name = text("name").or(tracked.as_ref().map(|call| call.name.as_str())).unwrap_or("").to_owned();
        let kind = CallKind::of(item).or(tracked.as_ref().map(|call| call.kind)).unwrap_or(CallKind::Function);
        let input = kind
            .input(item)
            .filter(|input| !input.is_empty())
            .or(tracked.as_ref().map(|call| call.input.as_str()))
            .unwrap_or("");
        let input = match kind {
            CallKind::Function => decode_tool_arguments(input),
            CallKind::Custom if text("status").map_or(complete, |status| status == "completed") => arguments_of(input),
            CallKind::Custom => unusable_tool_arguments("the text was cut off", input.len()),
        };
        self.emitted_calls.push((output_index, call_id.clone()));
        out.push(ModelEvent::ToolCall { call_id, name, input });
    }

    /// Emits the calls whose closing event never came: some compatible servers leave it out, and the turn would end
    /// without the call and without an error. The final output may give an item another id, so the position counts too.
    fn finish_open_calls(&mut self, output: &Value, complete: bool, out: &mut Vec<ModelEvent>) {
        for (index, item) in output.as_array().into_iter().flatten().enumerate() {
            let index = Some(index as u64);
            let call_id = item["call_id"].as_str().unwrap_or("");
            let same_call = |position: Option<u64>, id: &CallId| {
                position == index || (!call_id.is_empty() && id.as_str() == call_id)
            };
            if CallKind::of(item).is_none() || self.emitted_calls.iter().any(|(at, id)| same_call(*at, id)) {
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
            self.finish_call(index, &item, tracked, complete, out);
        }
        let mut open: Vec<_> = std::mem::take(&mut self.active_calls).into_values().collect();
        open.sort_by_key(|call| call.output_index);
        for call in open {
            self.finish_call(call.output_index, &Value::Null, Some(call), complete, out);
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
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        self.frames = self.frames.saturating_add(1);
        if data == "[DONE]" {
            // A bare terminator is not confirmation of successful completion, nor a safe opening retry.
            self.saw_other_frame = true;
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_str(data)
            .map_err(|err| ProviderError::Protocol { message: format!("invalid OpenAI Responses SSE JSON: {err}") })?;
        let kind = val["type"].as_str().or(event.event.as_deref()).unwrap_or("");
        // The upstream may have emitted tool/answer content even if this decoder did not
        // expose it to the actor. Treat unrecognised or contradictory frames conservatively.
        let response = &val["response"];
        let empty_lifecycle = matches!(kind, "response.created" | "response.in_progress")
            && event.event.as_deref().is_none_or(|name| name == kind)
            && response["id"].as_str().is_some_and(|id| !id.is_empty())
            && response["status"] == "in_progress"
            && response["output"].as_array().is_some_and(Vec::is_empty)
            && response["error"].is_null()
            && response["incomplete_details"].is_null()
            && response["usage"].is_null()
            && val["error"].is_null()
            && self.observed_id.as_deref().is_none_or(|id| response["id"].as_str() == Some(id));
        if empty_lifecycle && kind == "response.created" {
            self.saw_empty_created = true;
        } else if !empty_lifecycle || !self.saw_empty_created {
            self.saw_other_frame = true;
        }
        let part = (val["output_index"].as_u64().unwrap_or(0), val["content_index"].as_u64().unwrap_or(0));
        let delta = || val["delta"].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
        let mut out = Vec::new();
        match kind {
            "response.created" => self.note_response(kind, &val["response"], &mut out),
            "response.completed" | "response.incomplete" => {
                self.note_response(kind, &val["response"], &mut out);
                self.finish(kind == "response.incomplete", &val["response"], &mut out);
            }
            "response.output_text.delta" => out.extend(delta().map(|text| ModelEvent::TextDelta { text })),
            "response.refusal.delta" => {
                if let Some(text) = delta() {
                    self.refusals.entry(part).or_default().push_str(&text);
                    out.push(ModelEvent::TextDelta { text });
                }
            }
            "response.refusal.done" | "response.content_part.done" => {
                if let Some(full) = val["refusal"].as_str().or_else(|| val["part"]["refusal"].as_str()) {
                    self.finish_refusal(part, full, &mut out);
                }
            }
            // The parts of a summary need a gap, or their headings run together.
            "response.reasoning_summary_part.added" if val["summary_index"].as_u64().unwrap_or(0) > 0 => {
                out.push(ModelEvent::ReasoningDelta { text: "\n\n".to_owned() });
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                out.extend(delta().map(|text| ModelEvent::ReasoningDelta { text }));
            }
            "response.output_item.added" => self.start_call(&val),
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let call = self.active_calls.get_mut(&item_key(&val["item_id"], &val));
                if let (Some(call), Some(more)) = (call, delta()) {
                    call.input.push_str(&more);
                    if is_stuck(&call.input) {
                        self.finish(true, &Value::Null, &mut out);
                    }
                }
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                if let Some(call) = self.active_calls.get_mut(&item_key(&val["item_id"], &val)) {
                    if let Some(all) = call.kind.input(&val) {
                        call.input = all.to_owned();
                    }
                }
            }
            "response.output_item.done" => self.finish_item(&val, &mut out),
            "response.failed" | "error" => {
                return Err(reported_error(&val, kind, self.observed_id.as_deref(), self.frames))
            }
            _ => {}
        }
        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        if self.saw_terminal_event {
            return Ok(Vec::new());
        }
        if self.saw_empty_created && !self.saw_other_frame {
            // No reply, reasoning, tool-call item, unknown frame or terminal error was observed.
            // The shared opening retry budget permits at most one repeat of this wire request.
            return Err(ProviderError::Transport { message: RESPONSES_EARLY_EOF.to_owned(), retryable: true });
        }
        Err(ProviderError::Protocol {
            message: format!(
                "OpenAI Responses SSE stream ended prematurely before response.completed ({} frames; reply state unconfirmed; not replayed)",
                self.frames
            ),
        })
    }
}

/// A part of the answer that the conversation keeps as it came.
fn native(kind: &str, payload: Value) -> ModelEvent {
    let item = NativeItem { backend: "responses".to_owned(), kind: kind.to_owned(), payload };
    ModelEvent::NativeItemCaptured { item }
}

/// What the events of one item have in common: its id, or its place in the output if it has none.
fn item_key(id: &Value, event: &Value) -> String {
    id.as_str().map_or_else(|| event["output_index"].as_u64().unwrap_or(0).to_string(), str::to_owned)
}

/// `response.failed` has the error in `response.error`; the `error` event has its fields at the top or in `error`.
fn reported_error(event: &Value, event_kind: &str, observed_id: Option<&str>, frames: u64) -> ProviderError {
    let nested = [&event["response"]["error"], &event["error"]];
    let field = |name: &str| {
        let mut places = nested.into_iter().chain([event]);
        places.find_map(|place| place[name].as_str().filter(|text| !text.is_empty()))
    };
    let kind = nested.iter().find_map(|error| error["type"].as_str());
    let message = field("message").unwrap_or("Responses stream error");
    // An explicit block is not a transient transport failure. Preserve only bounded
    // correlation metadata (never the failed request, tool arguments, or response body).
    if message.trim().trim_end_matches('.').eq_ignore_ascii_case("Request blocked") {
        let safe_id = |id: &str, prefix: &str| {
            id.len() <= 128
                && id.strip_prefix(prefix).is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        };
        let mut details = format!("event={event_kind}, frames={frames}");
        if let Some(seq) = event["sequence_number"].as_u64() {
            details.push_str(&format!(", sequence={seq}"));
        }
        if let Some(id) = event["response"]["id"].as_str().or(observed_id).filter(|id| safe_id(id, "resp_")) {
            details.push_str(&format!(", response_id={id}"));
        }
        if let Some(id) = field("request_id").filter(|id| safe_id(id, "req_")) {
            details.push_str(&format!(", request_id={id}"));
        }
        let label = if field("code") == Some("invalid_request_error") || kind == Some("invalid_request_error") {
            " (invalid_request_error)"
        } else {
            ""
        };
        return ProviderError::Protocol {
            message: format!("Request blocked.{label} [{details}; not automatically retried]"),
        };
    }
    let message = labelled_error_message(message, field("code").or(kind));
    classify_inband_error(&json!({ "code": field("code"), "type": kind }), message)
}
