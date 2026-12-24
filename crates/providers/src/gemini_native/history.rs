//! The conversation as Gemini contents. What another backend produced becomes plain text.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use harness_types::{BlobRef, Block, CallId, Message, NativeItem, Provenance, ProviderError, Role, ToolImage};
use serde_json::{json, Map, Value};

use super::{GEMINI_CONTENT_PART_KIND, GEMINI_NATIVE_BACKEND};
use crate::{resolve_image_base64, ImageResolver};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HistoryConversionStats {
    boundary_seq: u64,
    pub(super) converted_legacy_messages: usize,
    converted_legacy_tool_calls: usize,
    pub(super) unmatched_tool_results: usize,
}

pub(super) fn maybe_log_route_switch_once(session_id: &str, stats: &HistoryConversionStats) {
    static SEEN: OnceLock<Mutex<VecDeque<(String, u64, usize)>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(VecDeque::new()));
    let key = (session_id.to_owned(), stats.boundary_seq, stats.unmatched_tool_results);
    {
        let mut guard = seen.lock().expect("route_switch log cache");
        if guard.iter().any(|k| k == &key) {
            return;
        }
        if guard.len() >= 256 {
            guard.pop_front();
        }
        guard.push_back(key);
    }
    eprintln!(
        "warning: [agy_gateway] route_switch session={} boundary_seq={} converted_legacy_messages={} converted_legacy_tool_calls={} unmatched_tool_results={}",
        session_id,
        stats.boundary_seq,
        stats.converted_legacy_messages,
        stats.converted_legacy_tool_calls,
        stats.unmatched_tool_results
    );
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}...")
    }
}

fn try_coalesce_gemini_part(prev: &mut Value, next: &Value) -> bool {
    let (Some(prev_obj), Some(next_obj)) = (prev.as_object_mut(), next.as_object()) else {
        return false;
    };
    let (Some(prev_text), Some(next_text)) =
        (prev_obj.get("text").and_then(Value::as_str), next_obj.get("text").and_then(Value::as_str))
    else {
        return false;
    };
    // Plain text: both objects have only {"text": String}.
    if prev_obj.len() == 1 && next_obj.len() == 1 {
        let mut merged = String::with_capacity(prev_text.len() + next_text.len());
        merged.push_str(prev_text);
        merged.push_str(next_text);
        prev_obj.insert("text".to_owned(), Value::String(merged));
        return true;
    }
    // Unsigned thought text: prev is {"text": ..., "thought": true} (no thoughtSignature yet),
    // and next is {"text": ..., "thought": true} optionally carrying the closing thoughtSignature.
    let prev_is_unsigned_thought =
        prev_obj.len() == 2 && prev_obj.get("thought").and_then(Value::as_bool) == Some(true);
    if prev_is_unsigned_thought
        && next_obj.get("thought").and_then(Value::as_bool) == Some(true)
        && next_obj.keys().all(|k| matches!(k.as_str(), "text" | "thought" | "thoughtSignature"))
    {
        let mut merged = String::with_capacity(prev_text.len() + next_text.len());
        merged.push_str(prev_text);
        merged.push_str(next_text);
        prev_obj.insert("text".to_owned(), Value::String(merged));
        if let Some(sig) = next_obj.get("thoughtSignature") {
            prev_obj.insert("thoughtSignature".to_owned(), sig.clone());
        }
        return true;
    }
    false
}

pub(super) fn push_coalesced_part(out: &mut Vec<Value>, part: Value) {
    if let Some(prev) = out.last_mut() {
        if try_coalesce_gemini_part(prev, &part) {
            return;
        }
    }
    out.push(part);
}

fn coalesce_gemini_parts(parts: Vec<Value>) -> Vec<Value> {
    let mut coalesced = Vec::with_capacity(parts.len());
    for part in parts {
        push_coalesced_part(&mut coalesced, part);
    }
    coalesced
}

fn is_function_response_part(part: &Value) -> bool {
    part.get("functionResponse").is_some()
}

fn content_is_function_response(content: &Value) -> bool {
    content
        .get("parts")
        .and_then(Value::as_array)
        .is_some_and(|parts| !parts.is_empty() && parts.iter().all(is_function_response_part))
}

fn push_or_merge_single_run(
    contents: &mut Vec<Value>,
    role: &str,
    mut parts: Vec<Value>,
    is_function_response_run: bool,
) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        let compatible_kind = role != "user" || content_is_function_response(last) == is_function_response_run;
        if same_role && compatible_kind {
            if let Some(existing_parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
                existing_parts.append(&mut parts);
                return;
            }
        }
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn push_or_merge_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if role == "user" {
        // Gemini 4 / CloudCode rejects a `user` Content that mixes `functionResponse`
        // with trailing non-`functionResponse` parts (`text`, `inlineData`, etc.),
        // returning HTTP 400 "Requests ending with a model turn are not supported."
        // Keep pure `functionResponse` turns isolated from plain `user` parts (such as
        // `HarnessNote` or mid-turn queued user messages) while still merging adjacent
        // tool results with each other and adjacent plain user messages with each other.
        let mut run: Vec<Value> = Vec::new();
        let mut run_is_fr: Option<bool> = None;
        for part in parts {
            let is_fr = is_function_response_part(&part);
            if let Some(prev_is_fr) = run_is_fr {
                if prev_is_fr != is_fr {
                    push_or_merge_single_run(contents, "user", std::mem::take(&mut run), prev_is_fr);
                }
            }
            run_is_fr = Some(is_fr);
            run.push(part);
        }
        if let Some(is_fr) = run_is_fr {
            push_or_merge_single_run(contents, "user", run, is_fr);
        }
        return;
    }
    push_or_merge_single_run(contents, role, parts, false);
}

fn format_function_response_object(text: &str, is_error: bool) -> Value {
    if is_error {
        return json!({ "error": text });
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        if parsed.is_object() {
            return parsed;
        }
        return json!({ "output": parsed });
    }
    json!({ "output": text })
}

/// How many characters of one item another backend produced are kept.
#[derive(Clone, Copy, Debug)]
pub(super) struct ForeignItemLimits {
    tool_result: usize,
    /// The arguments of a call, and one block of reasoning.
    detail: usize,
}

impl ForeignItemLimits {
    /// 2,000 and 600 characters for a window of 100,000 tokens or less, and in proportion for a larger one.
    pub(super) fn for_window(window: Option<u64>) -> Self {
        let window = window.and_then(|tokens| usize::try_from(tokens).ok()).unwrap_or(0).max(100_000);
        Self { tool_result: window / 50, detail: window / 1_000 * 6 }
    }
}

/// A native call that waits for its results.
#[derive(Clone, Debug)]
struct PendingNativeGeminiCall {
    tool_name: String,
    /// The `id` of the `functionCall` part. A call without one gets its result without one.
    wire_id: Option<String>,
    remaining_responses: usize,
}

/// The contents of one request. Every tool result finds the call it answers.
struct HistoryBuilder<'a> {
    image_resolver: Option<&'a dyn ImageResolver>,
    limits: ForeignItemLimits,
    contents: Vec<Value>,
    pending_calls: HashMap<String, PendingNativeGeminiCall>,
    /// The calls that became text, so their results become text as well.
    foreign_calls: HashMap<String, String>,
    stats: HistoryConversionStats,
}

impl HistoryBuilder<'_> {
    fn inline_image(&self, blob: &BlobRef) -> Result<Value, ProviderError> {
        let data = resolve_image_base64(self.image_resolver, blob)?;
        Ok(json!({ "inlineData": { "mimeType": blob.media_type, "data": data } }))
    }

    fn push_user(&mut self, msg: &Message) -> Result<(), ProviderError> {
        let mut parts: Vec<Value> = Vec::new();
        for block in &msg.blocks {
            match block {
                Block::Text { text } => parts.push(json!({ "text": text })),
                Block::Image { blob, .. } => parts.push(self.inline_image(blob)?),
                Block::PrefetchedContext { slices } => parts.extend(slices.iter().map(|slice| {
                    json!({
                        "text": format!(
                            "[prefetch {}:{}..{} @ {}]\n{}",
                            slice.path, slice.start_line, slice.end_line, slice.rev_short, slice.verbatim_lines
                        ),
                    })
                })),
                Block::SystemSquash { summary, .. } => parts.push(json!({ "text": summary })),
                Block::HarnessNote { source, text } => {
                    parts.push(json!({ "text": harness_types::format_harness_note(source, text) }));
                }
                Block::ToolResult { call_id, content, is_error, images, .. } => {
                    parts.extend(self.tool_result(call_id, content, *is_error, images, msg.seq)?);
                }
                Block::Reasoning { .. } | Block::ToolUse { .. } => {}
            }
        }
        push_or_merge_content(&mut self.contents, "user", parts);
        Ok(())
    }

    fn push_tool_results(&mut self, msg: &Message) -> Result<(), ProviderError> {
        let mut parts: Vec<Value> = Vec::new();
        for block in &msg.blocks {
            if let Block::ToolResult { call_id, content, is_error, images, .. } = block {
                parts.extend(self.tool_result(call_id, content, *is_error, images, msg.seq)?);
            }
        }
        push_or_merge_content(&mut self.contents, "user", parts);
        Ok(())
    }

    fn tool_result(
        &mut self,
        call_id: &CallId,
        content: &str,
        is_error: bool,
        images: &[ToolImage],
        seq: u64,
    ) -> Result<Vec<Value>, ProviderError> {
        // Without a resolver no picture can be sent: the text says where it is saved.
        let (text, pictures) = if self.image_resolver.is_some() {
            let pictures = images.iter().map(|image| self.inline_image(&image.blob)).collect::<Result<Vec<_>, _>>()?;
            (Cow::Borrowed(content), pictures)
        } else if images.is_empty() {
            (Cow::Borrowed(content), Vec::new())
        } else {
            (Cow::Owned(crate::tool_images::fallback(content, images)), Vec::new())
        };
        if let Some(call) = self.pending_calls.get_mut(call_id.as_str()).filter(|call| call.remaining_responses > 0) {
            call.remaining_responses -= 1;
            return Ok(vec![function_response(call, &text, is_error, pictures)]);
        }
        let label = match self.foreign_calls.get(call_id.as_str()) {
            Some(name) => name,
            // A function response without its call is refused with HTTP 400, so this one becomes text too.
            None => {
                self.stats.unmatched_tool_results += 1;
                self.stats.boundary_seq = self.stats.boundary_seq.max(seq);
                call_id.as_str()
            }
        };
        let status = if is_error { "error" } else { "ok" };
        let preview = truncate_preview(&text, self.limits.tool_result);
        let mut parts = vec![json!({ "text": format!("[earlier tool result {label} ({status}): {preview}]") })];
        parts.extend(pictures);
        Ok(parts)
    }

    /// An answer of another backend. Its reasoning must never be sent as `thought`, nor its signature.
    fn push_foreign_assistant(&mut self, msg: &Message) {
        let mut parts: Vec<Value> = Vec::new();
        for block in &msg.blocks {
            match block {
                Block::Reasoning { text, .. } if !text.trim().is_empty() => {
                    let preview = truncate_preview(text, self.limits.detail);
                    parts.push(json!({ "text": format!("[earlier reasoning: {preview}]") }));
                }
                Block::Text { text } if !text.is_empty() => parts.push(json!({ "text": text })),
                Block::ToolUse { call_id, name, input, .. } => {
                    self.stats.converted_legacy_tool_calls += 1;
                    self.foreign_calls.insert(call_id.as_str().to_owned(), name.clone());
                    let args = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
                    let preview = truncate_preview(&args, self.limits.detail);
                    parts.push(json!({ "text": format!("[earlier tool call {name}({preview})]") }));
                }
                _ => {}
            }
        }
        if msg.source != Provenance::CoreSynthetic && !msg.blocks.is_empty() {
            self.stats.converted_legacy_messages += 1;
            self.stats.boundary_seq = self.stats.boundary_seq.max(msg.seq);
        }
        push_or_merge_content(&mut self.contents, "model", parts);
    }

    /// An answer of Gemini goes back exactly as it came, with thoughts, calls and signatures.
    fn push_native_assistant(&mut self, msg: &Message) {
        let native_parts: Vec<Value> =
            msg.native_items.iter().filter(|item| is_gemini_part(item)).map(|item| item.payload.clone()).collect();
        let mut call_ids = msg.blocks.iter().filter_map(|block| match block {
            Block::ToolUse { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        });
        for call in native_parts.iter().filter_map(|part| part.get("functionCall").and_then(Value::as_object)) {
            // The calls of the answer and the tool blocks of the message have the same order.
            let own_id = call_ids.next();
            let wire_id = call.get("id").and_then(Value::as_str).filter(|id| !id.is_empty());
            let Some(id) = wire_id.or(own_id) else { continue };
            self.pending_calls.entry(id.to_owned()).and_modify(|call| call.remaining_responses += 1).or_insert_with(
                || PendingNativeGeminiCall {
                    tool_name: call.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    wire_id: wire_id.map(str::to_owned),
                    remaining_responses: 1,
                },
            );
        }
        push_or_merge_content(&mut self.contents, "model", coalesce_gemini_parts(native_parts));
    }
}

fn function_response(call: &PendingNativeGeminiCall, text: &str, is_error: bool, pictures: Vec<Value>) -> Value {
    let mut response = Map::new();
    if let Some(id) = &call.wire_id {
        response.insert("id".to_owned(), json!(id));
    }
    response.insert("name".to_owned(), json!(call.tool_name));
    response.insert("response".to_owned(), format_function_response_object(text, is_error));
    // Pictures belong inside the response: Gemini 4 refuses other parts behind one with HTTP 400.
    if !pictures.is_empty() {
        response.insert("parts".to_owned(), Value::Array(pictures));
    }
    json!({ "functionResponse": Value::Object(response) })
}

fn is_gemini_part(item: &NativeItem) -> bool {
    item.backend == GEMINI_NATIVE_BACKEND && item.kind == GEMINI_CONTENT_PART_KIND
}

fn has_gemini_native_content_parts(msg: &Message) -> bool {
    msg.native_items.iter().any(is_gemini_part)
}

/// The last finished answer of another backend. Everything up to it is sent as text, and everything
/// behind it unchanged.
fn last_foreign_answer(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(|msg| {
        msg.role == Role::Assistant
            && msg.complete
            && msg.source != Provenance::CoreSynthetic
            && !has_gemini_native_content_parts(msg)
    })
}

/// Returns the parts of the system instruction, the contents, and what became text on the way.
pub(super) fn convert_gemini_messages(
    system_layers: &[String],
    messages: &[Message],
    image_resolver: Option<&dyn ImageResolver>,
    limits: ForeignItemLimits,
) -> Result<(Vec<Value>, Vec<Value>, HistoryConversionStats), ProviderError> {
    let mut system_parts: Vec<Value> =
        system_layers.iter().filter(|layer| !layer.is_empty()).map(|layer| json!({ "text": layer })).collect();
    let mut builder = HistoryBuilder {
        image_resolver,
        limits,
        contents: Vec::new(),
        pending_calls: HashMap::new(),
        foreign_calls: HashMap::new(),
        stats: HistoryConversionStats::default(),
    };
    let foreign_until = last_foreign_answer(messages);
    for (index, msg) in messages.iter().enumerate() {
        match msg.role {
            Role::System => system_parts.extend(msg.blocks.iter().filter_map(|block| match block {
                Block::Text { text } | Block::SystemSquash { summary: text, .. } if !text.is_empty() => {
                    Some(json!({ "text": text }))
                }
                _ => None,
            })),
            Role::User => builder.push_user(msg)?,
            Role::Tool => builder.push_tool_results(msg)?,
            Role::Assistant => {
                if foreign_until.is_some_and(|last| index <= last) || !has_gemini_native_content_parts(msg) {
                    builder.push_foreign_assistant(msg);
                } else {
                    builder.push_native_assistant(msg);
                }
            }
        }
    }
    Ok((system_parts, builder.contents, builder.stats))
}
