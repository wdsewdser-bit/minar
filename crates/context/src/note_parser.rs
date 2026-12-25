//! Code-fence-aware <note> extractor and historical thinking stripper.
//!
//! A Markdown parser finds the code: a regular expression gets indented fences and code spans over several lines wrong.

use std::collections::BTreeSet;

use harness_types::backend::RequestCapabilities;
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::features::HarnessFeatures;
use harness_types::message::{Block, Message, NoteTag, Role};
use pulldown_cmark::{Event, Options, Parser, Tag};
use serde::{Deserialize, Serialize};

use crate::normalize_newlines;

/// Pure result of code-aware <note> extraction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NoteExtractionResult {
    /// Extracted <note> records outside code spans.
    pub notes: Vec<NoteTag>,
    /// Deterministic diagnostics (e.g. INVALID_NOTE_EVIDENCE).
    pub diagnostics: Vec<RejectionError>,
    /// Text with extracted <note> tags stripped.
    pub cleaned_text: String,
}

struct CodeMasks {
    code_blocks: Vec<(usize, usize)>,
    inline_codes: Vec<(usize, usize)>,
    all_masked: Vec<(usize, usize)>,
}

/// Extract inline <note> tags outside code blocks/spans when enable_inline_notes is true.
pub fn extract_notes(text: &str, features: &HarnessFeatures) -> NoteExtractionResult {
    extract_notes_internal(text, features, None)
}

/// Extract inline <note> tags and validate evidence_seq against valid session sequence numbers.
pub fn extract_notes_with_seqs(
    text: &str,
    features: &HarnessFeatures,
    valid_session_seqs: &BTreeSet<u64>,
) -> NoteExtractionResult {
    extract_notes_internal(text, features, Some(valid_session_seqs))
}

fn extract_notes_internal(
    raw_text: &str,
    features: &HarnessFeatures,
    valid_session_seqs: Option<&BTreeSet<u64>>,
) -> NoteExtractionResult {
    let text = normalize_newlines(raw_text);

    // Pass through normalized text when disabled.
    if !features.enable_inline_notes {
        return NoteExtractionResult { notes: Vec::new(), diagnostics: Vec::new(), cleaned_text: text };
    }

    // Most replies hold no note; skip the Markdown parse for them.
    if !text.contains("<note") {
        return NoteExtractionResult { notes: Vec::new(), diagnostics: Vec::new(), cleaned_text: text };
    }

    let mut mask_text = text.clone();
    let mut masks = compute_code_masks(&mask_text);
    let mut notes = Vec::new();
    let mut diagnostics = Vec::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();

    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_offset_masked(i, &masks.all_masked) {
            i = advance_char(&text, i);
            continue;
        }

        if is_note_open_at(&text, i) {
            let after_tag = i + "<note".len();
            if let Some((attr_end, self_closing)) = find_tag_close(&text, after_tag, &masks.all_masked) {
                let attr_str = &text[after_tag..attr_end];
                let open_end = if self_closing { attr_end + 2 } else { attr_end + 1 };

                if self_closing {
                    let (note, diag) = build_note_tag(attr_str, "", valid_session_seqs);
                    notes.push(note);
                    if let Some(d) = diag {
                        diagnostics.push(d);
                    }
                    remove_ranges.push((i, open_end));
                    i = open_end;
                    continue;
                } else if let Some((body_end, close_end, used_fallback)) =
                    find_closing_note_tag(&text, open_end, &masks)
                {
                    let body = text[open_end..body_end].trim();
                    let (note, diag) = build_note_tag(attr_str, body, valid_session_seqs);
                    notes.push(note);
                    if let Some(d) = diag {
                        diagnostics.push(d);
                    }
                    remove_ranges.push((i, close_end));

                    // Recompute masks after blanking backticks in closed <note> so stray backticks cannot invert parity.
                    if used_fallback || text[i..close_end].contains('`') {
                        // Fill with non-whitespace ASCII `'x'` (preserving `'\n'` & byte offsets) so >=4 spaces never form an indented code block.
                        let blanked: String =
                            mask_text[i..close_end].bytes().map(|b| if b == b'\n' { '\n' } else { 'x' }).collect();
                        mask_text.replace_range(i..close_end, &blanked);
                        masks = compute_code_masks(&mask_text);
                    }

                    i = close_end;
                    continue;
                }
            }
        }

        i = advance_char(&text, i);
    }

    let cleaned_text = if remove_ranges.is_empty() { text } else { strip_ranges(&text, &remove_ranges) };

    NoteExtractionResult { notes, diagnostics, cleaned_text }
}

fn is_note_open_at(text: &str, offset: usize) -> bool {
    let bytes = text.as_bytes();
    if bytes.get(offset) != Some(&b'<') || !text[offset..].starts_with("<note") {
        return false;
    }
    let after = offset + "<note".len();
    after < bytes.len()
        && (bytes[after].is_ascii_whitespace() || bytes[after] == b'>' || text[after..].starts_with("/>"))
}

/// Collect all CommonMark code block and inline code byte ranges via `pulldown-cmark` offset_iter.
fn compute_code_masks(text: &str) -> CodeMasks {
    let mut code_blocks = Vec::new();
    let mut inline_codes = Vec::new();
    let mut all = Vec::new();

    for (event, range) in Parser::new_ext(text, Options::empty()).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => {
                code_blocks.push((range.start, range.end));
                all.push((range.start, range.end));
            }
            Event::Code(_) => {
                inline_codes.push((range.start, range.end));
                all.push((range.start, range.end));
            }
            _ => {}
        }
    }

    CodeMasks {
        code_blocks: merge_sorted_ranges(code_blocks),
        inline_codes: merge_sorted_ranges(inline_codes),
        all_masked: merge_sorted_ranges(all),
    }
}

fn merge_sorted_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable();
    let mut merged = Vec::with_capacity(ranges.len());
    let mut cur = ranges[0];
    for r in ranges.into_iter().skip(1) {
        if r.0 <= cur.1 {
            cur.1 = cur.1.max(r.1);
        } else {
            merged.push(cur);
            cur = r;
        }
    }
    merged.push(cur);
    merged
}

fn is_offset_masked(offset: usize, masked: &[(usize, usize)]) -> bool {
    let idx = masked.partition_point(|&(start, _)| start <= offset);
    if idx == 0 {
        false
    } else {
        offset < masked[idx - 1].1
    }
}

fn enclosing_range(offset: usize, masked: &[(usize, usize)]) -> Option<(usize, usize)> {
    let idx = masked.partition_point(|&(start, _)| start <= offset);
    if idx == 0 {
        None
    } else if offset < masked[idx - 1].1 {
        Some(masked[idx - 1])
    } else {
        None
    }
}

fn advance_char(text: &str, offset: usize) -> usize {
    text[offset..].chars().next().map(|c| offset + c.len_utf8()).unwrap_or(text.len())
}

/// Find closing `>` or `/>` of `<note ...>`, aborting on masked regions or unquoted `<`.
fn find_tag_close(text: &str, start: usize, masked_ranges: &[(usize, usize)]) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if is_offset_masked(i, masked_ranges) {
            return None;
        }
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'<' {
                    // Another tag starts, so this one is not closed.
                    return None;
                } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    return Some((i, true));
                } else if b == b'>' {
                    return Some((i, false));
                }
            }
        }
        i += 1;
    }
    None
}

/// Find matching `</note>` after `open_end`, aborting if an unmasked `<note` appears first.
fn find_closing_note_tag(text: &str, open_end: usize, masks: &CodeMasks) -> Option<(usize, usize, bool)> {
    let next_note_limit = find_next_unmasked_note_open(text, open_end, &masks.all_masked).unwrap_or(text.len());
    let window = &text[..next_note_limit];

    // First a closing tag outside of all code.
    let mut pos = open_end;
    while pos < window.len() {
        if let Some(rel) = window[pos..].find("</note>") {
            let abs = pos + rel;
            if !is_offset_masked(abs, &masks.all_masked) {
                return Some((abs, abs + "</note>".len(), false));
            }
            pos = abs + 1;
        } else {
            break;
        }
    }

    // Else one that only looks like code, because a stray backtick in the note pairs with one behind it.
    let mut pos = open_end;
    while pos < window.len() {
        if let Some(rel) = window[pos..].find("</note>") {
            let abs = pos + rel;
            let close_end = abs + "</note>".len();
            if !is_offset_masked(abs, &masks.code_blocks) {
                if let Some((span_start, span_end)) = enclosing_range(abs, &masks.inline_codes) {
                    // Such a span starts in the note and ends behind the tag.
                    if span_start >= open_end && span_end > close_end {
                        return Some((abs, close_end, true));
                    }
                }
            }
            pos = abs + 1;
        } else {
            break;
        }
    }

    None
}

fn find_next_unmasked_note_open(text: &str, mut pos: usize, masked_ranges: &[(usize, usize)]) -> Option<usize> {
    while pos < text.len() {
        let rel = text[pos..].find("<note")?;
        let abs = pos + rel;
        if !is_offset_masked(abs, masked_ranges) && is_note_open_at(text, abs) {
            return Some(abs);
        }
        pos = abs + 1;
    }
    None
}

fn build_note_tag(
    attr_str: &str,
    body: &str,
    valid_session_seqs: Option<&BTreeSet<u64>>,
) -> (NoteTag, Option<RejectionError>) {
    let attrs = parse_attributes(attr_str);
    let kind =
        attrs.iter().find(|(k, _)| k == "kind").map(|(_, v)| v.clone()).unwrap_or_else(|| "progress".to_string());

    let task_key =
        attrs.iter().find(|(k, _)| k == "task" || k == "task_key").map(|(_, v)| v.clone()).filter(|v| !v.is_empty());

    let status = attrs.iter().find(|(k, _)| k == "status").map(|(_, v)| v.clone()).filter(|v| !v.is_empty());

    let raw_evidence = attrs
        .iter()
        .find(|(k, _)| k == "evidence" || k == "evidence_seq")
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let mut evidence_seq: Option<u64> = None;
    let mut diagnostic: Option<RejectionError> = None;

    if let Some(ev_raw) = raw_evidence {
        // The model copies references as it reads them: `#seq`.
        let ev_num = ev_raw.strip_prefix('#').unwrap_or(&ev_raw).trim();
        match ev_num.parse::<u64>() {
            Ok(seq) => {
                let is_valid = match valid_session_seqs {
                    Some(valid) => valid.contains(&seq),
                    None => true,
                };
                if is_valid {
                    evidence_seq = Some(seq);
                } else {
                    // Invalid evidence never overwrites the task lifecycle status.
                    diagnostic = Some(RejectionError::new(
                        RejectionCode::InvalidNoteEvidence,
                        format!(
                            "note evidence_seq {} does not exist in current session; cleared and marked unverified_evidence",
                            seq
                        ),
                    ));
                }
            }
            Err(_) => {
                diagnostic = Some(RejectionError::new(
                    RejectionCode::InvalidNoteEvidence,
                    format!(
                        "note evidence '{}' is not a valid sequence number; cleared and marked unverified_evidence",
                        ev_raw
                    ),
                ));
            }
        }
    }

    (
        NoteTag {
            kind,
            task_key,
            status,
            evidence_seq,
            evidence_status: diagnostic.as_ref().map(|_| "unverified_evidence".into()),
            content: body.to_string(),
        },
        diagnostic,
    )
}

fn parse_attributes(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let v = input[v_start..i].to_string();
            if i < bytes.len() && bytes[i] == q {
                i += 1;
            }
            v
        } else {
            let v_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            input[v_start..i].to_string()
        };

        if !key.is_empty() {
            out.push((key, val));
        }
    }

    out
}

fn strip_ranges(text: &str, ranges: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for &(start, end) in ranges {
        if cursor < start {
            out.push_str(&text[cursor..start]);
        }
        cursor = end.max(cursor);
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out.trim().to_string()
}

/// Remove assistant reasoning before the latest real user input, or everywhere when the protocol allows it.
/// Messages that hold nothing else are dropped.
pub fn strip_historical_thinking(
    messages: &mut Vec<Message>,
    features: &HarnessFeatures,
    capabilities: &RequestCapabilities,
) {
    if !features.enable_rationale || !capabilities.can_strip_thinking_in_window {
        return;
    }

    let strip_end = if capabilities.can_strip_thinking_mid_tool_loop {
        messages.len()
    } else {
        Message::active_user_turn_start(messages)
    };
    let mut index = 0;
    messages.retain_mut(|msg| {
        let historical = index < strip_end;
        index += 1;
        if !historical || msg.role != Role::Assistant {
            return true;
        }
        strip_thinking_from_message(msg);
        !msg.blocks.is_empty()
    });
}

/// Removes thinking, also as native items. Usage, model and tool calls stay.
pub fn strip_thinking_from_message(msg: &mut Message) -> bool {
    let before_blocks = msg.blocks.len();
    msg.blocks.retain(|b| !matches!(b, Block::Reasoning { .. }));
    let before_native = msg.native_items.len();
    msg.native_items.retain(|item| !is_thinking_native_item(item));
    let changed = msg.blocks.len() != before_blocks || msg.native_items.len() != before_native;
    if changed {
        msg.canonical_bytes_ref = None;
    }
    changed
}

fn is_thinking_native_item(item: &harness_types::NativeItem) -> bool {
    if matches!(item.kind.as_str(), "thinking" | "redacted_thinking" | "reasoning") {
        return true;
    }
    if item.backend == "gemini_native" && item.kind == "content_part" {
        let is_thought = item.payload.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
        let has_function_call = item.payload.get("functionCall").is_some();
        return is_thought && !has_function_call;
    }
    false
}

#[cfg(test)]
mod strip_thinking_tests {
    use super::*;
    use harness_types::{MessageId, NativeItem, Provenance};
    use serde_json::json;

    #[test]
    fn strip_thinking_removes_thinking_native_items_and_preserves_metadata_and_tool_calls() {
        let mut msg = Message {
            id: MessageId("m-1".into()),
            seq: 10,
            role: Role::Assistant,
            blocks: vec![
                Block::Reasoning { text: "secret chain".into(), signature: Some("sig".into()) },
                Block::Text { text: "final answer".into() },
            ],
            extracted_notes: vec![],
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete: true,
            native_items: vec![
                NativeItem {
                    backend: "anthropic".into(),
                    kind: "thinking".into(),
                    payload: json!({"thinking":"x","signature":"s"}),
                },
                NativeItem {
                    backend: "anthropic".into(),
                    kind: "redacted_thinking".into(),
                    payload: json!({"data":"abc"}),
                },
                NativeItem {
                    backend: "responses".into(),
                    kind: "reasoning".into(),
                    payload: json!({"encrypted_content":"enc"}),
                },
                NativeItem {
                    backend: "gemini_native".into(),
                    kind: "content_part".into(),
                    payload: json!({"thought":true,"text":"hmm"}),
                },
                NativeItem {
                    backend: "gemini_native".into(),
                    kind: "content_part".into(),
                    payload: json!({"thoughtSignature":"sig","functionCall":{"name":"run_code","args":{}}}),
                },
                NativeItem {
                    backend: "anthropic".into(),
                    kind: "token_usage".into(),
                    payload: json!({"input_tokens":10}),
                },
                NativeItem {
                    backend: "harness".into(),
                    kind: "request_backend".into(),
                    payload: json!({"provider":"anthropic"}),
                },
            ],
        };
        assert!(strip_thinking_from_message(&mut msg));
        assert!(msg.canonical_bytes_ref.is_none());
        assert_eq!(msg.blocks.len(), 1);
        assert!(matches!(msg.blocks[0], Block::Text { .. }));
        let remaining: Vec<(&str, &str)> =
            msg.native_items.iter().map(|i| (i.backend.as_str(), i.kind.as_str())).collect();
        assert_eq!(
            remaining,
            vec![("gemini_native", "content_part"), ("anthropic", "token_usage"), ("harness", "request_backend"),]
        );
    }
}
