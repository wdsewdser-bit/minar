//! 代码块感知 <note> 提取器与 rationale / thinking 安全摘除（SPEC 4.3 & 1.8）。
//! Code-fence-aware <note> extractor and rationale / thinking stripper (SPEC 4.3 & 1.8).

use std::collections::BTreeSet;

use harness_types::backend::RequestCapabilities;
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::events::{Block, Message, NoteTag};
use harness_types::features::HarnessFeatures;
use serde::{Deserialize, Serialize};

/// 最小有效 rationale 字符数（不含空白字符）/ Minimum non-whitespace chars for rationale (SPEC 1.8).
pub const MIN_RATIONALE_CHARS: usize = 15;

/// <note> 提取结果（纯函数输出）/ Pure result of code-aware <note> extraction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NoteExtractionResult {
    /// 提取到的结构化笔记（已排除代码块与行内代码）/ Extracted <note> records outside code spans.
    pub notes: Vec<NoteTag>,
    /// 非法 evidence_seq 等反向拒绝诊断信息 / Deterministic diagnostics (e.g. INVALID_NOTE_EVIDENCE).
    pub diagnostics: Vec<RejectionError>,
    /// 剥离有效 <note> 标签后的正文文本（开关关闭时原样保留）/ Text with extracted <note> tags stripped.
    pub cleaned_text: String,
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
    text: &str,
    features: &HarnessFeatures,
    valid_session_seqs: Option<&BTreeSet<u64>>,
) -> NoteExtractionResult {
    // 开关关闭时直接原样透传，不解析也不剥离 <note> / Pass through unchanged when disabled.
    if !features.enable_inline_notes {
        return NoteExtractionResult {
            notes: Vec::new(),
            diagnostics: Vec::new(),
            cleaned_text: text.to_string(),
        };
    }

    let masked_ranges = compute_code_masked_ranges(text);
    let mut notes = Vec::new();
    let mut diagnostics = Vec::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();

    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_offset_masked(i, &masked_ranges) {
            i = advance_char(text, i);
            continue;
        }

        if bytes[i] == b'<' && text[i..].starts_with("<note") {
            let after_tag = i + "<note".len();
            let valid_boundary = after_tag < bytes.len()
                && (bytes[after_tag].is_ascii_whitespace()
                    || bytes[after_tag] == b'>'
                    || text[after_tag..].starts_with("/>"));

            if valid_boundary {
                if let Some((attr_end, self_closing)) = find_tag_close(text, after_tag) {
                    let attr_str = &text[after_tag..attr_end];
                    let open_end = if self_closing {
                        attr_end + 2 // skip "/>"
                    } else {
                        attr_end + 1 // skip ">"
                    };

                    if self_closing {
                        let (note, diag) =
                            build_note_tag(attr_str, "", valid_session_seqs);
                        notes.push(note);
                        if let Some(d) = diag {
                            diagnostics.push(d);
                        }
                        remove_ranges.push((i, open_end));
                        i = open_end;
                        continue;
                    } else if let Some((body_end, close_end)) =
                        find_closing_note_tag(text, open_end, &masked_ranges)
                    {
                        let body = text[open_end..body_end].trim();
                        let (note, diag) =
                            build_note_tag(attr_str, body, valid_session_seqs);
                        notes.push(note);
                        if let Some(d) = diag {
                            diagnostics.push(d);
                        }
                        remove_ranges.push((i, close_end));
                        i = close_end;
                        continue;
                    }
                }
            }
        }

        i = advance_char(text, i);
    }

    let cleaned_text = if remove_ranges.is_empty() {
        text.to_string()
    } else {
        strip_ranges(text, &remove_ranges)
    };

    NoteExtractionResult {
        notes,
        diagnostics,
        cleaned_text,
    }
}

/// 计算文本中所有 Markdown 围栏代码块（``` 与 ~~~，含缩进与未闭合围栏）及行内代码片段的字节掩码区间。
/// Compute sorted non-overlapping byte intervals [start, end) covering all fenced & inline code.
fn compute_code_masked_ranges(text: &str) -> Vec<(usize, usize)> {
    let fenced = find_fenced_code_ranges(text);
    let mut all = fenced.clone();

    // 在非围栏区块内扫描行内反引号代码片段 / Scan inline backtick code spans outside fenced blocks.
    let mut cursor = 0usize;
    for (f_start, f_end) in &fenced {
        if cursor < *f_start {
            collect_inline_code_ranges(text, cursor, *f_start, &mut all);
        }
        cursor = (*f_end).max(cursor);
    }
    if cursor < text.len() {
        collect_inline_code_ranges(text, cursor, text.len(), &mut all);
    }

    merge_sorted_ranges(all)
}

/// 状态机扫描 Markdown 围栏代码块（支持 ``` / ~~~、任意前导缩进、长度匹配、未闭合延伸至 EOF）。
/// State machine for Markdown fenced code blocks (supports ``` / ~~~, indentation, unclosed fences).
fn find_fenced_code_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let bytes = text.as_bytes();
    let mut line_start = 0usize;

    struct OpenFence {
        ch: u8,
        len: usize,
        start_offset: usize,
    }
    let mut active: Option<OpenFence> = None;

    while line_start < bytes.len() {
        let mut line_end = line_start;
        while line_end < bytes.len() && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        let line_end_with_nl = if line_end < bytes.len() && bytes[line_end] == b'\n' {
            line_end + 1
        } else {
            line_end
        };

        let line = &text[line_start..line_end];
        let trimmed_ws = line.trim_start_matches(|c| c == ' ' || c == '\t');
        let trimmed = trimmed_ws.trim_end_matches('\r');

        match &active {
            None => {
                if let Some((ch, len, rest)) = parse_fence_opener(trimmed) {
                    // CommonMark 规则：反引号围栏的 info string 不能包含反引号（否则属于单行行内代码）。
                    // CommonMark rule: backtick fence info strings cannot contain backticks (inline span).
                    if !(ch == b'`' && rest.contains('`')) {
                        active = Some(OpenFence {
                            ch,
                            len,
                            start_offset: line_start,
                        });
                    }
                }
            }
            Some(fence) => {
                if is_fence_closer(trimmed, fence.ch, fence.len) {
                    ranges.push((fence.start_offset, line_end_with_nl));
                    active = None;
                }
            }
        }

        line_start = line_end_with_nl;
    }

    // 未闭合围栏一直屏蔽到文本末尾 / Unclosed fence masks all remaining bytes through EOF.
    if let Some(fence) = active {
        ranges.push((fence.start_offset, text.len()));
    }

    ranges
}

fn parse_fence_opener(trimmed: &str) -> Option<(u8, usize, &str)> {
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let ch = bytes[0];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len >= 3 {
        Some((ch, len, &trimmed[len..]))
    } else {
        None
    }
}

fn is_fence_closer(trimmed: &str, ch: u8, min_len: usize) -> bool {
    let bytes = trimmed.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len < min_len {
        return false;
    }
    bytes[len..].iter().all(|&b| b == b' ' || b == b'\t' || b == b'\r')
}

/// 在区间 [region_start, region_end) 内扫描行内反引号代码（跨单行或同段落多行，不跨空行）。
/// Scan inline backtick code spans within [region_start, region_end), stopping at blank lines.
fn collect_inline_code_ranges(
    text: &str,
    region_start: usize,
    region_end: usize,
    out: &mut Vec<(usize, usize)>,
) {
    let bytes = text.as_bytes();
    let mut i = region_start;
    while i < region_end {
        // 跳过正文中的反斜杠转义，避免 \` 误开行内代码 / Skip backslash escapes outside code spans.
        if bytes[i] == b'\\' && i + 1 < region_end {
            i = advance_char(text, i + 1);
            continue;
        }
        if bytes[i] == b'`' {
            let mut k = 0usize;
            while i + k < region_end && bytes[i + k] == b'`' {
                k += 1;
            }
            if let Some(close_end) = find_matching_backtick_run(bytes, i + k, region_end, k) {
                out.push((i, close_end));
                i = close_end;
                continue;
            } else {
                // 未找到匹配闭合反引号：按字面量处理，继续向后扫描 / Unmatched run is literal text.
                i += k;
                continue;
            }
        }
        i += 1;
    }
}

fn find_matching_backtick_run(
    bytes: &[u8],
    mut pos: usize,
    region_end: usize,
    target_len: usize,
) -> Option<usize> {
    while pos < region_end {
        // 遇到空行（段落边界）则终止查找，防止未闭合反引号吞噬后续段落 / Stop at blank line boundary.
        if bytes[pos] == b'\n' {
            let mut j = pos + 1;
            while j < region_end && (bytes[j] == b' ' || bytes[j] == b'\t' || bytes[j] == b'\r') {
                j += 1;
            }
            if j < region_end && bytes[j] == b'\n' {
                return None;
            }
        }
        if bytes[pos] == b'`' {
            let mut run = 0usize;
            while pos + run < region_end && bytes[pos + run] == b'`' {
                run += 1;
            }
            if run == target_len {
                return Some(pos + run);
            }
            pos += run;
            continue;
        }
        pos += 1;
    }
    None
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

fn advance_char(text: &str, offset: usize) -> usize {
    text[offset..]
        .chars()
        .next()
        .map(|c| offset + c.len_utf8())
        .unwrap_or(text.len())
}

/// 查找 <note ...> 起始标签的闭合 '>' 或 '/>'（忽略引号内 '>'）。
/// Find closing '>' or '/>' of <note ...>, respecting quoted attribute values.
fn find_tag_close(text: &str, start: usize) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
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

fn find_closing_note_tag(
    text: &str,
    mut pos: usize,
    masked_ranges: &[(usize, usize)],
) -> Option<(usize, usize)> {
    while pos < text.len() {
        let rel = text[pos..].find("</note>")?;
        let abs = pos + rel;
        if !is_offset_masked(abs, masked_ranges) {
            return Some((abs, abs + "</note>".len()));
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

    let mut status = attrs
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
                    // SPEC 1.8 INVALID_NOTE_EVIDENCE: 仍保存笔记文本，但清空 evidence_seq 并标注 unverified_evidence。
                    // Keep note text, clear evidence_seq, and mark status as unverified_evidence.
                    status = Some("unverified_evidence".to_string());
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
                status = Some("unverified_evidence".to_string());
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
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
        {
            i += 1;
        }
        let key = input[key_start..i].trim().to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='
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

/// 窗口内历史 thinking 安全摘除（SPEC 4.3）。
/// Safely strip historical `Block::Reasoning` blocks within the active window.
///
/// 规则 / Rules:
/// - `enable_rationale == false`：完整保留原始 `thinking` 块；
/// - `enable_rationale == true` 且 `can_strip_thinking_in_window == false`（订阅桥接）：窗口内不剥离历史 thinking，
///   仅在 Rewind-Squash 或抽骨换窗边界自然丢弃；
/// - `enable_rationale == true` 且 `can_strip_thinking_in_window == true`（原生 API）：剥离已封口消息（`complete == true`）中的 `Block::Reasoning`。
pub fn strip_historical_thinking(
    messages: &[Message],
    features: &HarnessFeatures,
    capabilities: &RequestCapabilities,
) -> Vec<Message> {
    if !features.enable_rationale || !capabilities.can_strip_thinking_in_window {
        return messages.to_vec();
    }

    messages
        .iter()
        .map(|msg| {
            if !msg.complete {
                return msg.clone();
            }
            let mut cloned = msg.clone();
            cloned
                .blocks
                .retain(|b| !matches!(b, Block::Reasoning { .. }));
            cloned
        })
        .collect()
}
