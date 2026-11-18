//! 代码块感知 <note> 提取器与 rationale / thinking 安全摘除（SPEC 4.3 & 1.8）。
//! Code-fence-aware <note> extractor and rationale / thinking stripper (SPEC 4.3 & 1.8).
//!
//! 使用 `pulldown-cmark`（CommonMark 合规）获取代码块与行内代码的精确字节区间，
//! 杜绝手写正则/状态机在缩进闭合围栏或跨行行内代码上的误判。
//! Uses `pulldown-cmark` (CommonMark-compliant) offset_iter for code block and inline code ranges.

use std::collections::BTreeSet;

use harness_types::backend::RequestCapabilities;
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::events::{Block, Message, NoteTag, Role};
use harness_types::features::HarnessFeatures;
use pulldown_cmark::{Event, Options, Parser, Tag};
use serde::{Deserialize, Serialize};

use crate::normalize_newlines;

/// 最小有效 rationale 字符数（不含空白字符）/ Minimum non-whitespace chars for rationale (SPEC 1.8).
pub const MIN_RATIONALE_CHARS: usize = 15;

/// <note> 提取结果（纯函数输出）/ Pure result of code-aware <note> extraction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NoteExtractionResult {
    /// 提取到的结构化笔记（已排除代码块与行内代码）/ Extracted <note> records outside code spans.
    pub notes: Vec<NoteTag>,
    /// 非法 evidence_seq 等反向拒绝诊断信息 / Deterministic diagnostics (e.g. INVALID_NOTE_EVIDENCE).
    pub diagnostics: Vec<RejectionError>,
    /// 剥离有效 <note> 标签后的正文文本（开关关闭时保留归一化文本）/ Text with extracted <note> tags stripped.
    pub cleaned_text: String,
}

struct CodeMasks {
    code_blocks: Vec<(usize, usize)>,
    inline_codes: Vec<(usize, usize)>,
    all_masked: Vec<(usize, usize)>,
}

/// 当 enable_inline_notes 开启时提取正文 <note>（跳过围栏代码块与行内代码），不校验证据序号集。
/// Extract inline <note> tags outside code blocks/spans when enable_inline_notes is true.
pub fn extract_notes(text: &str, features: &HarnessFeatures) -> NoteExtractionResult {
    extract_notes_internal(text, features, None)
}

/// 提取正文 <note> 并依据当前会话有效 seq 集合校验 evidence_seq（SPEC 1.8 INVALID_NOTE_EVIDENCE）。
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

    // 开关关闭时直接透传归一化文本，不解析也不剥离 <note> / Pass through normalized text when disabled.
    if !features.enable_inline_notes {
        return NoteExtractionResult {
            notes: Vec::new(),
            diagnostics: Vec::new(),
            cleaned_text: text,
        };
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
            if let Some((attr_end, self_closing)) =
                find_tag_close(&text, after_tag, &masks.all_masked)
            {
                let attr_str = &text[after_tag..attr_end];
                let open_end = if self_closing {
                    attr_end + 2
                } else {
                    attr_end + 1
                };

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

                    // 若 <note> 体内含反引号或走孤立反引号 fallback 闭合，抹除该已提取标签内的反引号后重算掩码，
                    // 防止后续全文本反引号配对奇偶反转。
                    // Recompute masks after blanking backticks in closed <note> so stray backticks cannot invert parity.
                    if used_fallback || text[i..close_end].contains('`') {
                        // 用非空白 ASCII `'x'` 占位（保留 `'\n'` 与 1:1 字节偏移），避免 ≥4 个空格触发 CommonMark 缩进代码块。
                        // Fill with non-whitespace ASCII `'x'` (preserving `'\n'` & byte offsets) so >=4 spaces never form an indented code block.
                        let blanked: String = mask_text[i..close_end]
                            .bytes()
                            .map(|b| if b == b'\n' { '\n' } else { 'x' })
                            .collect();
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

    let cleaned_text = if remove_ranges.is_empty() {
        text
    } else {
        strip_ranges(&text, &remove_ranges)
    };

    NoteExtractionResult {
        notes,
        diagnostics,
        cleaned_text,
    }
}

fn is_note_open_at(text: &str, offset: usize) -> bool {
    let bytes = text.as_bytes();
    if bytes.get(offset) != Some(&b'<') || !text[offset..].starts_with("<note") {
        return false;
    }
    let after = offset + "<note".len();
    after < bytes.len()
        && (bytes[after].is_ascii_whitespace()
            || bytes[after] == b'>'
            || text[after..].starts_with("/>"))
}

/// 使用 `pulldown-cmark` 单趟取得全部代码块与行内代码字节区间。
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
    text[offset..]
        .chars()
        .next()
        .map(|c| offset + c.len_utf8())
        .unwrap_or(text.len())
}

/// 查找 `<note ...>` 起始标签闭合 `>` 或 `/>`：遇到掩码区间或非引号 `<` 立即放弃，防止跨块吞并。
/// Find closing `>` or `/>` of `<note ...>`, aborting on masked regions or unquoted `<`.
fn find_tag_close(
    text: &str,
    start: usize,
    masked_ranges: &[(usize, usize)],
) -> Option<(usize, bool)> {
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
                    // 未引号包裹的 `<` 说明前一个 `<note` 未闭合，绝不吞并后续标签 / Unclosed <note abort.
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

/// 在 `open_end` 之后查找匹配的 `</note>`；若先遇到新的未掩码 `<note` 起始标签则放弃。
/// Find matching `</note>` after `open_end`, aborting if an unmasked `<note` appears first.
fn find_closing_note_tag(
    text: &str,
    open_end: usize,
    masks: &CodeMasks,
) -> Option<(usize, usize, bool)> {
    let next_note_limit = find_next_unmasked_note_open(text, open_end, &masks.all_masked)
        .unwrap_or(text.len());
    let window = &text[..next_note_limit];

    // 1. 优先在 [open_end, next_note_limit) 中寻找完全未被代码块与行内代码掩码的 `</note>`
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

    // 2. 若未找到未掩码 `</note>`，检查是否有仅因标签体内孤立反引号与标签外反引号错位配对导致的 `</note>`
    // 2. Fallback: handle stray backtick inside <note> body paired across </note> with external backtick.
    let mut pos = open_end;
    while pos < window.len() {
        if let Some(rel) = window[pos..].find("</note>") {
            let abs = pos + rel;
            let close_end = abs + "</note>".len();
            if !is_offset_masked(abs, &masks.code_blocks) {
                if let Some((span_start, span_end)) = enclosing_range(abs, &masks.inline_codes) {
                    // 仅当该行内跨度起点在标签体内、且终点超出 `</note>` 之后才视为跨边界错配。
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

fn find_next_unmasked_note_open(
    text: &str,
    mut pos: usize,
    masked_ranges: &[(usize, usize)],
) -> Option<usize> {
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
    let kind = attrs
        .iter()
        .find(|(k, _)| k == "kind")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| "progress".to_string());

    let task_key = attrs
        .iter()
        .find(|(k, _)| k == "task" || k == "task_key")
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty());

    let status = attrs
        .iter()
        .find(|(k, _)| k == "status")
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty());

    let raw_evidence = attrs
        .iter()
        .find(|(k, _)| k == "evidence" || k == "evidence_seq")
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty());

    let mut evidence_seq: Option<u64> = None;
    let mut diagnostic: Option<RejectionError> = None;

    if let Some(ev_raw) = raw_evidence {
        match ev_raw.parse::<u64>() {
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

/// 校验 run_code.rationale 参数（SPEC 1.8 MISSING_RATIONALE & 4.3）。
/// Validate `run_code.rationale`: enforced (>= 15 non-whitespace chars) only when `enable_rationale` is true.
pub fn validate_rationale(
    rationale: Option<&str>,
    features: &HarnessFeatures,
) -> Result<(), RejectionError> {
    if !features.enable_rationale {
        return Ok(());
    }
    let effective_len = rationale
        .map(|s| s.chars().filter(|c| !c.is_whitespace()).count())
        .unwrap_or(0);
    if effective_len < MIN_RATIONALE_CHARS {
        return Err(RejectionError::new(
            RejectionCode::MissingRationale,
            format!(
                "enable_rationale is true: rationale requires at least {} non-whitespace characters (got {})",
                MIN_RATIONALE_CHARS, effective_len
            ),
        ));
    }
    Ok(())
}

/// 窗口内历史 thinking 安全摘除（SPEC 4.3）：剥离 `Block::Reasoning` 后清空失效的 `canonical_bytes_ref`，并移除空消息。
/// Strip assistant reasoning before the latest real user input, or throughout the request when the protocol allows it.
pub fn strip_historical_thinking(
    messages: &[Message],
    features: &HarnessFeatures,
    capabilities: &RequestCapabilities,
) -> Vec<Message> {
    if !features.enable_rationale || !capabilities.can_strip_thinking_in_window {
        return messages.to_vec();
    }

    let strip_end = if capabilities.can_strip_thinking_mid_tool_loop {
        messages.len()
    } else {
        Message::active_user_turn_start(messages)
    };
    messages
        .iter()
        .enumerate()
        .filter_map(|(idx, msg)| {
            if idx >= strip_end || msg.role != Role::Assistant {
                return Some(msg.clone());
            }
            let mut cloned = msg.clone();
            let before_len = cloned.blocks.len();
            cloned
                .blocks
                .retain(|b| !matches!(b, Block::Reasoning { .. }));
            if cloned.blocks.len() != before_len {
                cloned.canonical_bytes_ref = None;
            }
            if cloned.blocks.is_empty() {
                None
            } else {
                Some(cloned)
            }
        })
        .collect()
}
