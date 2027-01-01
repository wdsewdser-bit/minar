//! Builds the context of a request from what a session knows: pure functions without I/O, a clock or random values.
//!
//! The same input gives the same bytes on every system, because the prompt cache of the providers depends on it:
//! - the order of a `HashMap` never reaches the output;
//! - all line ends are LF.

mod handoff_policy;
pub mod note_parser;
mod note_text;
pub mod rewind_squash;
pub mod sandwich;
pub mod skeletal_tower;
pub mod tokenizer;
pub mod ultra_review;

use harness_types::message::{Block, Message};

pub use handoff_policy::{
    compute_handoff_input_usage, effective_context_limit, evaluate_handoff_at_limit, HandoffAction, HandoffDecision,
    HandoffInputUsage, HandoffReason,
};
pub use note_parser::{extract_notes, extract_notes_with_seqs, strip_historical_thinking, NoteExtractionResult};
pub use rewind_squash::{
    assemble_rewind_squash, should_mark_tx_start, squash_veto, PreflightGateStatus, RewindSquashInput, SquashOutcome,
    SquashVeto, SquashedFileDiff, DEFAULT_TX_START_THRESHOLD_TOKENS, SQUASH_EXCERPT_SIDE_CHARS,
    SQUASH_MAX_FILE_ENTRIES, SQUASH_SUMMARY_MAX_CHARS,
};
pub use sandwich::{
    assemble_sandwich_with_prefix_and_patch, sent_tool_surface_line, set_tool_surface_line, tool_surface_line,
    AssembledContext, BridgeOverheadReport, LayerBudgetUsage, SandwichInput,
};
pub use skeletal_tower::{
    build_skeletal_tower, compress_messages_to_chapter_card, dehydrate_long_code_blocks, fold_expired_images, is_tower,
    ChapterCard, HotFileEntry, LedgerNoteEntry, PinnedItem, SkeletalTower, SkeletalTowerInput, TowerBudget,
    DEFAULT_IMAGE_TTL_TURNS, STANDING_LABEL,
};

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

/// A rough estimate that needs no tokenizer: four ASCII characters or one other character are a token.
pub fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let (ascii_chars, non_ascii_chars) = count_token_chars(text);
    ascii_chars.div_ceil(4) + non_ascii_chars
}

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

pub fn estimate_message_tokens(msg: &Message) -> u64 {
    let mut total = 4; // Per-message framing overhead
    for block in &msg.blocks {
        total += estimate_block_tokens(block);
    }
    total
}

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
