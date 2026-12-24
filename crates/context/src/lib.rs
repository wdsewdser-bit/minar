//! harness-context：纯函数上下文折叠引擎与确定性拼装管线（W03）。
//! harness-context: pure-function context compaction engine & deterministic assembly pipeline (W03).
//!
//! 本 crate 严格遵守零生命周期 `'a` 与字节确定性约束：
//! - 禁止业务公开结构体携带 `'a`；
//! - 禁止使用 `HashMap` 迭代顺序（统一使用 `BTreeMap` / `BTreeSet` / `Vec`）；
//! - 所有上下文拼装与提取均为纯函数，跨平台归一化 \r\n -> \n，同输入保证 100% 相同输出字节。
//!
//! This crate enforces lifetime-free public structs and byte-level determinism:
//! - No `'a` lifetimes on public domain types;
//! - Never depend on `HashMap` iteration order (use `BTreeMap` / `BTreeSet` / `Vec`);
//! - Pure functions normalizing CRLF -> LF for 100% identical output bytes across platforms.

mod handoff_policy;
pub mod note_parser;
mod note_text;
pub mod rewind_squash;
pub mod sandwich;
pub mod skeletal_tower;
pub mod ultra_review;

use harness_types::message::{Block, Message};

pub use handoff_policy::{
    compute_handoff_input_usage, effective_context_limit, evaluate_handoff, evaluate_handoff_at_limit, HandoffAction,
    HandoffDecision, HandoffInputUsage, HandoffReason,
};
pub use note_parser::{extract_notes, extract_notes_with_seqs, strip_historical_thinking, NoteExtractionResult};
pub use rewind_squash::{
    assemble_rewind_squash, should_mark_tx_start, squash_veto, PreflightGateStatus, RewindSquashInput, SquashOutcome,
    SquashVeto, SquashedFileDiff, DEFAULT_TX_START_THRESHOLD_TOKENS, SQUASH_EXCERPT_SIDE_CHARS,
    SQUASH_MAX_FILE_ENTRIES, SQUASH_SUMMARY_MAX_CHARS,
};
pub use sandwich::{
    apply_bridge_tool_surface, assemble_sandwich, assemble_sandwich_with_prefix_and_patch, AssembledContext,
    BridgeOverheadReport, LayerBudgetUsage, SandwichInput,
};
pub use skeletal_tower::{
    build_skeletal_tower, compress_messages_to_chapter_card, dehydrate_long_code_blocks, fold_expired_images,
    ChapterCard, HotFileEntry, LedgerNoteEntry, PinnedItem, SkeletalTower, SkeletalTowerInput, TowerBudget,
    DEFAULT_IMAGE_TTL_TURNS, STANDING_LABEL,
};

/// 将文本中的 Windows/Mac 换行符统一归一化为 `\n`，确保跨平台字节与 Token 统计一致。
/// Normalize CRLF (`\r\n`) and lone CR (`\r`) to LF (`\n`) for cross-platform determinism.
pub fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Normalize the line endings of every text in a message. A changed message no longer matches the bytes
/// its provider signed, so it loses `canonical_bytes_ref`.
pub(crate) fn normalize_message(msg: &mut Message) {
    let mut changed = false;
    let mut fix = |text: &mut String| {
        if text.contains('\r') {
            *text = normalize_newlines(text);
            changed = true;
        }
    };
    for block in &mut msg.blocks {
        match block {
            Block::Text { text } | Block::Reasoning { text, .. } => fix(text),
            Block::ToolResult { content, .. } => fix(content),
            Block::PrefetchedContext { slices } => slices.iter_mut().for_each(|slice| fix(&mut slice.verbatim_lines)),
            Block::SystemSquash { summary, .. } => fix(summary),
            Block::HarnessNote { source, text } => {
                fix(source);
                fix(text);
            }
            Block::ToolUse { rationale, .. } => rationale.iter_mut().for_each(&mut fix),
            Block::Image { alt_text, .. } => alt_text.iter_mut().for_each(&mut fix),
        }
    }
    fix(&mut msg.skeletal_summary);
    msg.extracted_notes.iter_mut().for_each(|note| fix(&mut note.content));
    if changed {
        msg.canonical_bytes_ref = None;
    }
}

/// 统计文本的 (ASCII 字符数忽略 `\r`, 非 ASCII 字符数)，用于与换行符拼接完全精确一致的 Token 估算。
/// Count (ascii_chars excluding `\r`, non_ascii_chars) for exact newline-aware token accounting.
pub(crate) fn count_token_chars(text: &str) -> (u64, u64) {
    let mut ascii_chars: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch == '\r' {
            continue;
        }
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    (ascii_chars, non_ascii_chars)
}

/// 确定性纯函数 Token 估算器（忽略 `\r`，ASCII 按 4 字符/token 向上取整，非 ASCII 字符按 1 token/字符）。
/// Deterministic pure token estimator (ignores `\r`, 4 ASCII chars/token ceil + 1 token per non-ASCII char).
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let (ascii_chars, non_ascii_chars) = count_token_chars(text);
    ascii_chars.div_ceil(4) + non_ascii_chars
}

/// 按 UTF-8 `char` 边界将文本安全截断到不超过 `max_tokens`，超限时附加截断提示（若预算允许）。
/// Safely truncate text on a valid UTF-8 `char` boundary so `estimate_tokens(result) <= max_tokens`.
pub fn truncate_to_token_budget(text: &str, max_tokens: u64) -> String {
    if max_tokens == 0 || text.is_empty() {
        return String::new();
    }
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }

    let suffix = "...[已截断]";
    let suffix_tokens = estimate_tokens(suffix);
    let body_budget = if max_tokens > suffix_tokens + 2 { max_tokens - suffix_tokens } else { max_tokens };
    let use_suffix = max_tokens > suffix_tokens + 2;

    let mut ascii: u64 = 0;
    let mut non_ascii: u64 = 0;
    let mut cut_byte = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\r' {
            cut_byte = idx + ch.len_utf8();
            continue;
        }
        let next_ascii = ascii + u64::from(ch.is_ascii());
        let next_non_ascii = non_ascii + u64::from(!ch.is_ascii());
        let next_tokens = next_ascii.div_ceil(4) + next_non_ascii;
        if next_tokens > body_budget {
            break;
        }
        ascii = next_ascii;
        non_ascii = next_non_ascii;
        cut_byte = idx + ch.len_utf8();
    }

    let prefix = text[..cut_byte].trim_end();
    if use_suffix {
        format!("{}{}", prefix, suffix)
    } else {
        prefix.to_string()
    }
}

/// 估算单条结构化消息的 Token 体积 / Estimate token volume for a single structured Message.
pub fn estimate_message_tokens(msg: &Message) -> u64 {
    let mut total = 4; // 角色与消息框架固定开销 / Per-message framing overhead
    for block in &msg.blocks {
        total += estimate_block_tokens(block);
    }
    total
}

/// 估算单个消息内容块的 Token 体积 / Estimate token volume for a single Block.
pub fn estimate_block_tokens(block: &Block) -> u64 {
    match block {
        Block::Text { text } => estimate_tokens(text),
        Block::Reasoning { text, signature } => {
            estimate_tokens(text) + signature.as_deref().map(estimate_tokens).unwrap_or(0)
        }
        Block::ToolUse { name, input, rationale, .. } => {
            estimate_tokens(name)
                + estimate_tokens(&input.to_string())
                + rationale.as_deref().map(estimate_tokens).unwrap_or(0)
                + 8
        }
        Block::ToolResult { content, images, .. } => {
            estimate_tokens(content) + 6 + images.iter().map(|i| 1000 + (i.blob.bytes / 1024).min(600)).sum::<u64>()
        }
        Block::Image { blob, alt_text } => {
            // 图像未折叠前按保守高权重计入（约 1000 tok + alt_text）
            // Unfolded image carries conservative multimodal weight (~1000 tok + alt_text).
            1000 + (blob.bytes / 1024).min(600) + alt_text.as_deref().map(estimate_tokens).unwrap_or(0)
        }
        Block::PrefetchedContext { slices } => slices
            .iter()
            .map(|s| estimate_tokens(&s.path) + estimate_tokens(&s.verbatim_lines) + estimate_tokens(&s.reason) + 8)
            .sum(),
        Block::SystemSquash { summary, .. } => estimate_tokens(summary) + 8,
        Block::HarnessNote { source, text } => estimate_tokens(source) + estimate_tokens(text) + 8,
    }
}
