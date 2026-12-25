//! The `stream-json` messages of Claude, as the bridge passes them on.
//!
//! A message arrives twice: in pieces while it is written, and as snapshots of its blocks once they are complete.

use std::collections::HashMap;

use harness_types::{BackendEvent, CallId, ModelEvent};
use serde_json::{json, Value};

use super::super::restore_mcp_tool_name;
use super::{captured, model, ClaudeStreamParser, Events, BATCH_BOUNDARY_END, SYNTHETIC};

/// A snapshot repeats a message that was just written: the text of older ones is not needed any more.
const KEPT_MESSAGES: usize = 8;

/// Not a message of a subagent.
fn is_main(frame: &Value) -> bool {
    frame["parent_tool_use_id"].is_null()
}

/// The model that wrote a message, or the only one a result was billed for.
fn answering_model(frame: &Value) -> Option<&str> {
    let billed =
        || frame["modelUsage"].as_object().filter(|models| models.len() == 1)?.keys().next().map(String::as_str);
    frame["message"]["model"].as_str().or_else(|| frame["model"].as_str()).or_else(billed)
}

impl ClaudeStreamParser {
    pub(super) fn on_message(&mut self, frame: &Value, out: &mut Events) {
        self.note_session(&frame["session_id"]);
        if let Some(name) = answering_model(frame).filter(|name| *name != SYNTHETIC && is_main(frame)) {
            out.push(captured("actual_model", &json!({"model": name})));
        }
        match frame["type"].as_str().unwrap_or("") {
            "stream_event" => self.on_stream_event(frame, out),
            "system" => self.on_system(frame, out),
            "assistant" => self.on_assistant(frame, out),
            "user" => self.on_user(frame),
            "result" => self.on_result(frame, out),
            _ => {}
        }
    }

    fn on_stream_event(&mut self, frame: &Value, out: &mut Events) {
        let (event, main) = (&frame["event"], is_main(frame));
        match event["type"].as_str().unwrap_or("") {
            "message_start" => {
                self.begin_message(event["message"]["id"].as_str());
                if main {
                    self.thinking_tokens_estimated = 0;
                    self.saw_system_thinking_tokens = false;
                    self.usage_at_start(&event["message"], out);
                }
            }
            "message_delta" | "message_stop" if main => self.usage_on_the_way(event, out),
            "content_block_delta" => self.on_piece(event, main, out),
            _ => {}
        }
    }

    fn begin_message(&mut self, id: Option<&str>) {
        self.stream_message_id = match id {
            Some(id) => id.to_owned(),
            None => format!("anonymous-{}", self.messages_begun),
        };
        self.messages_begun += 1;
        self.keep_text_of(self.stream_message_id.clone());
    }

    /// From now on the text of this message is kept, and that of the oldest one is not.
    fn keep_text_of(&mut self, id: String) {
        if self.recent_messages.contains(&id) {
            return;
        }
        self.recent_messages.push_back(id);
        if self.recent_messages.len() <= KEPT_MESSAGES {
            return;
        }
        // The message that is being written stays, whatever else arrives meanwhile.
        let oldest = self.recent_messages.iter().position(|id| *id != self.stream_message_id);
        oldest.and_then(|oldest| self.recent_messages.remove(oldest));
        let recent = &self.recent_messages;
        self.streamed_text.retain(|id, _| recent.contains(id));
        self.streamed_thinking.retain(|id, _| recent.contains(id));
        self.snapshot_text.retain(|id, _| recent.contains(id));
        self.snapshot_thinking.retain(|id, _| recent.contains(id));
    }

    fn on_piece(&mut self, event: &Value, main: bool, out: &mut Events) {
        let (index, delta) = (event["index"].as_u64().unwrap_or(0), &event["delta"]);
        if let Some(text) = delta["text"].as_str() {
            append(&mut self.streamed_text, &self.stream_message_id, index, text);
            self.emitted_text_any = true;
            out.push(model(ModelEvent::TextDelta { text: text.to_owned() }));
        }
        match delta["thinking"].as_str() {
            // Some models hide what they think and only say how much.
            Some("") if main && !self.saw_system_thinking_tokens => {
                if let Some(tokens) = delta["estimated_tokens"].as_u64().filter(|&tokens| tokens > 0) {
                    self.thinking_tokens_estimated = self.thinking_tokens_estimated.saturating_add(tokens);
                    out.push(self.thinking_progress());
                }
            }
            Some("") | None => {}
            Some(text) => {
                append(&mut self.streamed_thinking, &self.stream_message_id, index, text);
                out.push(model(ModelEvent::ReasoningDelta { text: text.to_owned() }));
            }
        }
    }

    fn on_system(&mut self, frame: &Value, out: &mut Events) {
        let tokens = frame["estimated_tokens"].as_u64();
        let Some(tokens) = tokens.filter(|_| frame["subtype"] == "thinking_tokens" && is_main(frame)) else { return };
        self.saw_system_thinking_tokens = true;
        self.thinking_tokens_estimated = self.thinking_tokens_estimated.max(tokens);
        if self.thinking_tokens_estimated > 0 {
            out.push(self.thinking_progress());
        }
    }

    fn thinking_progress(&self) -> super::Event {
        model(ModelEvent::ThinkingProgress { estimated_tokens: self.thinking_tokens_estimated })
    }

    fn on_assistant(&mut self, frame: &Value, out: &mut Events) {
        let Some(message) = frame.get("message") else { return };
        let blocks = message["content"].as_array().map(Vec::as_slice).unwrap_or_default();
        self.keep_text_of(message_keys(frame, &self.stream_message_id).1.to_owned());
        for (index, block) in blocks.iter().enumerate() {
            match block["type"].as_str().unwrap_or("") {
                "text" => self.on_text(frame, index, block["text"].as_str().unwrap_or(""), out),
                kind @ "thinking" => {
                    self.on_thinking(frame, index, block["thinking"].as_str().unwrap_or(""), out);
                    if block["signature"].as_str().is_some_and(|signature| !signature.is_empty()) {
                        out.push(captured(kind, block));
                    }
                }
                kind @ "redacted_thinking" => out.push(captured(kind, block)),
                "tool_use" => self.on_tool_use(block, out),
                _ => {}
            }
        }
        if is_main(frame) {
            self.usage_of_answer(message, out);
        }
        let Some(uuid) = frame["uuid"].as_str().filter(|uuid| !uuid.is_empty()) else { return };
        self.note_assistant(uuid);
        // A message of nothing but thinking goes with the strip of the tail, so it is no anchor.
        let mut kinds = blocks.iter().filter_map(|block| block["type"].as_str());
        if self.open_tool_ids.is_empty() && kinds.any(|kind| !matches!(kind, "thinking" | "redacted_thinking")) {
            self.record_safe_anchor(uuid, out);
        }
    }

    fn on_text(&mut self, frame: &Value, index: usize, text: &str, out: &mut Events) {
        let (written, repeated) = message_keys(frame, &self.stream_message_id);
        let snapshots = self.snapshot_text.entry(repeated.to_owned()).or_default();
        let new = unsent(self.streamed_text.get(written), snapshots, index, text);
        if new.is_empty() {
            return;
        }
        // An API error that the CLI writes in the model's place is a notice, not part of the answer.
        if frame["message"]["model"] == SYNTHETIC && frame["error"].is_string() {
            out.push(Ok(BackendEvent::Warning { message: format!("[CLAUDE_API_ERROR] {text}") }));
        } else {
            self.emitted_text_any = true;
            out.push(model(ModelEvent::TextDelta { text: new.to_owned() }));
        }
    }

    fn on_thinking(&mut self, frame: &Value, index: usize, text: &str, out: &mut Events) {
        let (written, repeated) = message_keys(frame, &self.stream_message_id);
        let snapshots = self.snapshot_thinking.entry(repeated.to_owned()).or_default();
        let new = unsent(self.streamed_thinking.get(written), snapshots, index, text);
        if !new.is_empty() {
            out.push(model(ModelEvent::ReasoningDelta { text: new.to_owned() }));
        }
    }

    fn on_tool_use(&mut self, block: &Value, out: &mut Events) {
        let id = block["id"].as_str().filter(|id| !id.is_empty());
        self.open_tool_ids.extend(id.map(str::to_owned));
        out.push(model(ModelEvent::ToolCall {
            call_id: CallId::new(id.unwrap_or("tool_unknown")),
            name: restore_mcp_tool_name(block["name"].as_str().unwrap_or("unknown")),
            input: block.get("input").cloned().unwrap_or_else(|| json!({})),
        }));
    }

    fn on_user(&mut self, frame: &Value) {
        for block in frame["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_result" {
                self.open_tool_ids.remove(block["tool_use_id"].as_str().unwrap_or(""));
            }
        }
    }

    fn on_result(&mut self, frame: &Value, out: &mut Events) {
        self.usage_of_result(frame, out);
        let text = frame["result"].as_str();
        if frame["is_error"] == true {
            let errors = || {
                let errors =
                    frame["errors"].as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
                Some(errors).filter(|errors| !errors.is_empty())
            };
            let text = text.filter(|text| !text.is_empty()).map(str::to_owned).or_else(errors);
            return self.fail(text.as_deref().unwrap_or("Claude result returned is_error=true"), out);
        }
        self.text_of_result(text, out);
        let reason = match frame["harness_batch_boundary_end"] == true {
            true => Some(BATCH_BOUNDARY_END),
            false => frame["stop_reason"].as_str().or_else(|| frame["subtype"].as_str()),
        };
        self.finish(reason, out);
    }

    /// The answer as the result has it, for a turn whose messages showed none.
    pub(super) fn text_of_result(&mut self, text: Option<&str>, out: &mut Events) {
        if let Some(text) = text.filter(|text| !text.is_empty() && !self.emitted_text_any) {
            self.emitted_text_any = true;
            out.push(model(ModelEvent::TextDelta { text: text.to_owned() }));
        }
    }
}

/// Under which ids the pieces of the message in a snapshot and its earlier snapshots are kept.
fn message_keys<'a>(frame: &'a Value, current: &'a str) -> (&'a str, &'a str) {
    let id = frame["message"]["id"].as_str();
    (id.unwrap_or(current), id.or_else(|| frame["uuid"].as_str()).unwrap_or(current))
}

fn append(pieces: &mut HashMap<String, HashMap<u64, String>>, message: &str, index: u64, text: &str) {
    if !pieces.contains_key(message) {
        pieces.insert(message.to_owned(), HashMap::new());
    }
    if let Some(blocks) = pieces.get_mut(message) {
        blocks.entry(index).or_default().push_str(text);
    }
}

/// The part of a snapshot that was not sent yet. The SDK numbers the blocks of a snapshot differently from those of
/// the stream when thinking or tool blocks come before them, so all pieces of the message are compared.
fn unsent<'a>(
    streamed: Option<&HashMap<u64, String>>,
    snapshots: &mut HashMap<usize, String>,
    index: usize,
    text: &'a str,
) -> &'a str {
    if text.is_empty() {
        return "";
    }
    let previous = snapshots.insert(index, text.to_owned());
    if previous.as_deref().is_some_and(|previous| previous.starts_with(text)) {
        return "";
    }
    let sent = streamed.into_iter().flat_map(HashMap::values).chain(&previous);
    let sent = sent.filter(|sent| text.starts_with(sent.as_str())).map(String::len).max();
    &text[sent.unwrap_or(0)..]
}
