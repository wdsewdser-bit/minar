//! harness-context：纯函数上下文折叠引擎与确定性拼装管线（W03）。
//! harness-context: pure-function context compaction engine & deterministic assembly pipeline (W03).
//!
//! 本 crate 严格遵守零生命周期 `'a` 与字节确定性约束：
//! - 禁止业务公开结构体携带 `'a`；
//! - 禁止使用 `HashMap` 迭代顺序（统一使用 `BTreeMap` / `BTreeSet` / `Vec`）；
//! - 所有上下文拼装与提取均为纯函数，同输入保证 100% 相同输出字节。
//!
//! This crate enforces lifetime-free public structs and byte-level determinism:
//! - No `'a` lifetimes on public domain types;
//! - Never depend on `HashMap` iteration order (use `BTreeMap` / `BTreeSet` / `Vec`);
//! - Pure functions guaranteeing 100% identical output bytes for identical inputs.

pub mod note_parser;
pub mod rewind_squash;
pub mod sandwich;
pub mod skeletal_tower;

use harness_types::events::{Block, Message};

pub use note_parser::{
    extract_notes, extract_notes_with_seqs, strip_historical_thinking, validate_rationale,
    NoteExtractionResult,
};
pub use rewind_squash::{
    assemble_rewind_squash, should_mark_tx_start, PreflightGateStatus, RewindSquashInput,
    SquashOutcome, SquashedFileDiff, DEFAULT_TX_START_THRESHOLD_TOKENS,
};
pub use sandwich::{
    assemble_sandwich, AssembledContext, BridgeOverheadReport, LayerBudgetUsage, SandwichInput,
};
pub use skeletal_tower::{
    build_skeletal_tower, dehydrate_long_code_blocks, evaluate_handoff, fold_expired_images,
    ChapterCard, HandoffAction, HandoffDecision, HandoffReason, HotFileEntry, LedgerNoteEntry,
    PinnedItem, SkeletalTower, SkeletalTowerInput, TowerBudget, DEFAULT_IMAGE_TTL_TURNS,
};

/// 确定性纯函数 Token 估算器（ASCII 按 4 字符/token 向上取整，非 ASCII 字符按 1 token/字符）。
/// Deterministic pure token estimator (4 ASCII chars/token ceil + 1 token per non-ASCII char).
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_chars: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    ascii_chars.div_ceil(4) + non_ascii_chars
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
        Block::ToolUse {
            name,
            input,
            rationale,
            ..
        } => {
            estimate_tokens(name)
                + estimate_tokens(&input.to_string())
                + rationale.as_deref().map(estimate_tokens).unwrap_or(0)
                + 8
        }
        Block::ToolResult { content, .. } => estimate_tokens(content) + 6,
        Block::Image { blob, alt_text } => {
            // 图像未折叠前按保守高权重计入（约 1000 tok + alt_text）
            // Unfolded image carries conservative multimodal weight (~1000 tok + alt_text).
            1000 + (blob.bytes / 1024).min(600)
                + alt_text.as_deref().map(estimate_tokens).unwrap_or(0)
        }
        Block::PrefetchedContext { slices } => slices
            .iter()
            .map(|s| {
                estimate_tokens(&s.path)
                    + estimate_tokens(&s.verbatim_lines)
                    + estimate_tokens(&s.reason)
                    + 8
            })
            .sum(),
        Block::SystemSquash { summary, .. } => estimate_tokens(summary) + 8,
    }
}
