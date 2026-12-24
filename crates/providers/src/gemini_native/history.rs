//! The conversation as Gemini contents. What another backend produced becomes plain text.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use harness_types::{Block, CallId, Message, Provenance, ProviderError, Role};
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

#[derive(Clone, Debug)]
struct PendingNativeGeminiCall {
    tool_name: String,
    /// Some(wire_id) if the original Gemini functionCall Part carried `id`; None if it had no `id`.
    wire_id: Option<String>,
    remaining_responses: usize,
}

fn build_native_tool_result_parts(
    tool_name: &str,
    wire_id: Option<&str>,
    content: &str,
    is_error: bool,
    images: &[harness_types::ToolImage],
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let text_with_fallback = if images.is_empty() || image_resolver.is_some() {
        content.to_owned()
    } else {
        crate::tool_images::fallback(content, images)
    };
    let mut fr = Map::new();
    if let Some(id) = wire_id {
        fr.insert("id".to_owned(), json!(id));
    }
    fr.insert("name".to_owned(), json!(tool_name));
    fr.insert("response".to_owned(), format_function_response_object(&text_with_fallback, is_error));
    if let Some(resolver) = image_resolver {
        // Embed multimodal tool outputs inside `functionResponse.parts` instead of as
        // sibling `inlineData` parts in the `user` turn; Gemini 4 rejects sibling
        // non-`functionResponse` parts following `functionResponse` with HTTP 400.
        let mut nested_parts = Vec::with_capacity(images.len());
        for image in images {
            let b64 = resolve_image_base64(Some(resolver), &image.blob)?;
            nested_parts.push(json!({
                "inlineData": {
                    "mimeType": image.blob.media_type,
                    "data": b64,
                }
            }));
        }
        if !nested_parts.is_empty() {
            fr.insert("parts".to_owned(), Value::Array(nested_parts));
        }
    }
    Ok(vec![json!({ "functionResponse": Value::Object(fr) })])
}

fn build_plain_text_tool_result_parts(
    label: &str,
    content: &str,
    is_error: bool,
    images: &[harness_types::ToolImage],
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<Vec<Value>, ProviderError> {
    let text_with_fallback = if images.is_empty() || image_resolver.is_some() {
        content.to_owned()
    } else {
        crate::tool_images::fallback(content, images)
    };
    let status = if is_error { "error" } else { "ok" };
    let preview = truncate_preview(&text_with_fallback, 2000);
    let mut out = vec![json!({
        "text": format!("[earlier tool result {label} ({status}): {preview}]")
    })];
    if let Some(resolver) = image_resolver {
        for image in images {
            let b64 = resolve_image_base64(Some(resolver), &image.blob)?;
            out.push(json!({
                "inlineData": {
                    "mimeType": image.blob.media_type,
                    "data": b64,
                }
            }));
        }
    }
    Ok(out)
}

fn has_gemini_native_content_parts(msg: &Message) -> bool {
    msg.native_items.iter().any(|item| item.backend == GEMINI_NATIVE_BACKEND && item.kind == GEMINI_CONTENT_PART_KIND)
}

fn encode_legacy_assistant_as_text_parts(
    msg: &Message,
    legacy_tool_names: &mut HashMap<String, String>,
    stats: &mut HistoryConversionStats,
) -> Vec<Value> {
    let mut parts: Vec<Value> = Vec::new();
    let mut converted_non_text = false;
    for block in &msg.blocks {
        match block {
            Block::Reasoning { text, .. } => {
                // 严禁把非 Gemini 或切通道前的思考伪装成 thought:true 或塞入异源 signature。
                converted_non_text = true;
                if !text.trim().is_empty() {
                    parts.push(json!({
                        "text": format!("[earlier reasoning: {}]", truncate_preview(text, 600))
                    }));
                }
            }
            Block::Text { text } if !text.is_empty() => {
                parts.push(json!({ "text": text }));
            }
            Block::ToolUse { call_id, name, input, .. } => {
                converted_non_text = true;
                stats.converted_legacy_tool_calls += 1;
                legacy_tool_names.insert(call_id.as_str().to_owned(), name.clone());
                let args_compact = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned());
                let args_preview = truncate_preview(&args_compact, 600);
                parts.push(json!({
                    "text": format!("[earlier tool call {name}({args_preview})]")
                }));
            }
            _ => {}
        }
    }
    if msg.source != Provenance::CoreSynthetic && (converted_non_text || !msg.blocks.is_empty()) {
        stats.converted_legacy_messages += 1;
        stats.boundary_seq = stats.boundary_seq.max(msg.seq);
    }
    parts
}

pub(super) fn convert_gemini_messages(
    system_layers: &[String],
    messages: &[Message],
    image_resolver: Option<&dyn ImageResolver>,
) -> Result<(Vec<Value>, Vec<Value>, HistoryConversionStats), ProviderError> {
    let mut system_parts: Vec<Value> =
        system_layers.iter().filter(|s| !s.is_empty()).map(|s| json!({ "text": s })).collect();

    let mut contents: Vec<Value> = Vec::new();
    let mut stats = HistoryConversionStats::default();

    // 定位最近一次从非 Gemini 原生路径切入网关的边界：最后一个不含原生 parts、且非合成的 Assistant 消息。
    // 该边界及之前的历史全部走纯文本降级，边界之后的当前网关区间必须 100% 原样重放。
    let last_non_gateway_assistant_idx: Option<usize> = messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| {
            m.role == Role::Assistant
                && m.complete
                && m.source != Provenance::CoreSynthetic
                && !has_gemini_native_content_parts(m)
        })
        .map(|(idx, _)| idx);

    let mut pending_gemini_calls: HashMap<String, PendingNativeGeminiCall> = HashMap::new();
    let mut legacy_tool_names: HashMap<String, String> = HashMap::new();

    for (idx, msg) in messages.iter().enumerate() {
        let before_switch_boundary = last_non_gateway_assistant_idx.is_some_and(|boundary| idx <= boundary);

        match msg.role {
            Role::System => {
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } if !text.is_empty() => {
                            system_parts.push(json!({ "text": text }));
                        }
                        Block::SystemSquash { summary, .. } if !summary.is_empty() => {
                            system_parts.push(json!({ "text": summary }));
                        }
                        _ => {}
                    }
                }
            }
            Role::User => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    match block {
                        Block::Text { text } => {
                            parts.push(json!({ "text": text }));
                        }
                        Block::Image { blob, .. } => {
                            let b64 = resolve_image_base64(image_resolver, blob)?;
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": blob.media_type,
                                    "data": b64,
                                }
                            }));
                        }
                        Block::PrefetchedContext { slices } => {
                            for slice in slices {
                                parts.push(json!({
                                    "text": format!(
                                        "[prefetch {}:{}..{} @ {}]\n{}",
                                        slice.path,
                                        slice.start_line,
                                        slice.end_line,
                                        slice.rev_short,
                                        slice.verbatim_lines
                                    ),
                                }));
                            }
                        }
                        Block::SystemSquash { summary, .. } => {
                            parts.push(json!({ "text": summary }));
                        }
                        Block::HarnessNote { source, text } => {
                            parts.push(json!({
                                "text": harness_types::format_harness_note(source, text),
                            }));
                        }
                        Block::ToolResult { call_id, content, is_error, images, .. } => {
                            parts.extend(encode_tool_result_block(
                                call_id,
                                content,
                                *is_error,
                                images,
                                image_resolver,
                                &mut pending_gemini_calls,
                                &legacy_tool_names,
                                &mut stats,
                                msg.seq,
                            )?);
                        }
                        Block::Reasoning { .. } | Block::ToolUse { .. } => {}
                    }
                }
                push_or_merge_content(&mut contents, "user", parts);
            }
            Role::Tool => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.blocks {
                    if let Block::ToolResult { call_id, content, is_error, images, .. } = block {
                        parts.extend(encode_tool_result_block(
                            call_id,
                            content,
                            *is_error,
                            images,
                            image_resolver,
                            &mut pending_gemini_calls,
                            &legacy_tool_names,
                            &mut stats,
                            msg.seq,
                        )?);
                    }
                }
                push_or_merge_content(&mut contents, "user", parts);
            }
            Role::Assistant => {
                if before_switch_boundary || !has_gemini_native_content_parts(msg) {
                    let text_parts = encode_legacy_assistant_as_text_parts(msg, &mut legacy_tool_names, &mut stats);
                    push_or_merge_content(&mut contents, "model", text_parts);
                    continue;
                }

                // 网关区间内：100% 原样重放捕获的 Gemini 原生 candidate parts（含 thought、functionCall、thoughtSignature 等）。
                let block_tool_ids: Vec<(String, String)> = msg
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolUse { call_id, name, .. } => Some((call_id.as_str().to_owned(), name.clone())),
                        _ => None,
                    })
                    .collect();

                let native_parts: Vec<Value> = msg
                    .native_items
                    .iter()
                    .filter(|item| item.backend == GEMINI_NATIVE_BACKEND && item.kind == GEMINI_CONTENT_PART_KIND)
                    .map(|item| item.payload.clone())
                    .collect();

                let mut fc_idx = 0usize;
                for part in &native_parts {
                    if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                        let name = fc.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
                        if let Some(id) = fc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            pending_gemini_calls
                                .entry(id.to_owned())
                                .and_modify(|e| e.remaining_responses += 1)
                                .or_insert(PendingNativeGeminiCall {
                                    tool_name: name,
                                    wire_id: Some(id.to_owned()),
                                    remaining_responses: 1,
                                });
                        } else if let Some((synthetic_id, _)) = block_tool_ids.get(fc_idx) {
                            // 原 Part 无 id：线上 functionCall 保持无 id，配对的 functionResponse 也保持无 id。
                            pending_gemini_calls
                                .entry(synthetic_id.clone())
                                .and_modify(|e| e.remaining_responses += 1)
                                .or_insert(PendingNativeGeminiCall {
                                    tool_name: name,
                                    wire_id: None,
                                    remaining_responses: 1,
                                });
                        }
                        fc_idx += 1;
                    }
                }
                let native_parts = coalesce_gemini_parts(native_parts);
                push_or_merge_content(&mut contents, "model", native_parts);
            }
        }
    }

    Ok((system_parts, contents, stats))
}

fn encode_tool_result_block(
    call_id: &CallId,
    content: &str,
    is_error: bool,
    images: &[harness_types::ToolImage],
    image_resolver: Option<&dyn ImageResolver>,
    pending_gemini_calls: &mut HashMap<String, PendingNativeGeminiCall>,
    legacy_tool_names: &HashMap<String, String>,
    stats: &mut HistoryConversionStats,
    msg_seq: u64,
) -> Result<Vec<Value>, ProviderError> {
    if let Some(entry) = pending_gemini_calls.get_mut(call_id.as_str()) {
        if entry.remaining_responses > 0 {
            entry.remaining_responses -= 1;
            let tool_name = entry.tool_name.clone();
            let wire_id = entry.wire_id.clone();
            return build_native_tool_result_parts(
                &tool_name,
                wire_id.as_deref(),
                content,
                is_error,
                images,
                image_resolver,
            );
        }
    }

    // 若属于切通道前的旧工具调用结果，成对转为普通文本；若是找不到对应 functionCall 的孤儿结果，也降级为文本避免上游 400。
    if let Some(legacy_name) = legacy_tool_names.get(call_id.as_str()) {
        build_plain_text_tool_result_parts(legacy_name, content, is_error, images, image_resolver)
    } else {
        stats.unmatched_tool_results += 1;
        stats.boundary_seq = stats.boundary_seq.max(msg_seq);
        build_plain_text_tool_result_parts(call_id.as_str(), content, is_error, images, image_resolver)
    }
}
