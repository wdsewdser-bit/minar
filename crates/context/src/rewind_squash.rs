//! 基于写前快照的事务级 Rewind-Squash 组装器（SPEC 4.4 & DESIGN 5.6）。
//! Transaction-level Rewind-Squash assembler with readonly guard & batch preflight gate (SPEC 4.4 & DESIGN 5.6).

use std::collections::BTreeSet;

use harness_types::backend::{BackendCommand, RequestCapabilities, SquashStrategy};
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::events::PreflightCompileStatus;
use harness_types::features::HarnessFeatures;
use harness_types::ids::{CheckpointId, MessageId};
use harness_types::message::{Block, Message, NoteTag, Provenance, Role};
use serde::{Deserialize, Serialize};

use crate::skeletal_tower::fold_expired_images;
use crate::{normalize_message, normalize_newlines};

/// 自动标记微事务起点（is_tx_start）的探查 + 思考累计 Token 阈值（SPEC 4.4）。
/// Cumulative exploration + thinking token threshold to auto-mark tx_start_checkpoint_id.
pub const DEFAULT_TX_START_THRESHOLD_TOKENS: u64 = 2_500;

/// 纯函数判定：当探查输出 + 思考 > 2,500 Tokens 且尚无活跃事务起点时，返回最近封口检查点作为 tx_start。
/// Pure check: mark latest sealed checkpoint as tx_start when exploration + thinking > 2,500 tokens.
pub fn should_mark_tx_start(
    exploration_output_tokens: u64,
    thinking_tokens: u64,
    current_tx_start: Option<&CheckpointId>,
    latest_sealed_checkpoint_id: Option<&CheckpointId>,
) -> Option<CheckpointId> {
    if current_tx_start.is_some() {
        return None;
    }
    if exploration_output_tokens.saturating_add(thinking_tokens) <= DEFAULT_TX_START_THRESHOLD_TOKENS {
        return None;
    }
    latest_sealed_checkpoint_id.cloned()
}

/// 批次级双层静默预检门禁状态（SPEC 4.4(3)）。
/// Batch two-tier silent preflight gate status (SPEC 4.4(3)).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PreflightGateStatus {
    /// 未运行预检 / Preflight was not executed.
    NotRun,
    /// 预检全部通过 / Preflight passed.
    Passed,
    /// 检出真实语法或类型错误：严禁折叠 / Real syntax/type error detected: disallow squash.
    Failed { diagnostics: Vec<String> },
    /// 编译器超时：标记为 skipped 并放行折叠 / Compiler timeout: mark skipped and allow squash.
    SkippedTimeout,
}

impl From<Option<PreflightCompileStatus>> for PreflightGateStatus {
    fn from(status: Option<PreflightCompileStatus>) -> Self {
        match status {
            None => Self::NotRun,
            Some(PreflightCompileStatus::Passed) => Self::Passed,
            Some(PreflightCompileStatus::Failed) => Self::Failed { diagnostics: Vec::new() },
            Some(PreflightCompileStatus::Skipped) => Self::SkippedTimeout,
        }
    }
}

/// 单个文件的 BLAKE3 快照变更摘要 / Per-file BLAKE3 snapshot diff summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquashedFileDiff {
    pub path: String,
    pub operation: String,
    pub pre_rev_short: String,
    pub post_rev_short: String,
    pub lines_added: u32,
    pub lines_removed: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unified_diff_excerpt: String,
}

/// Rewind-Squash 纯函数输入 / Pure input for Rewind-Squash assembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RewindSquashInput {
    pub features: HarnessFeatures,
    pub capabilities: RequestCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_checkpoint_id: Option<CheckpointId>,
    pub tx_start_through_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_native_ref: Option<String>,
    pub from_seq: u64,
    pub through_seq: u64,
    pub has_applied_file_writes: bool,
    pub explicit_squash_requested: bool,
    pub preflight_status: PreflightGateStatus,
    /// Optional caller-provided rationale or final prose, appended after tool rationales.
    #[serde(default)]
    pub rationales: Vec<String>,
    #[serde(default)]
    pub file_diffs: Vec<SquashedFileDiff>,
    #[serde(default)]
    pub window_messages: Vec<Message>,
}

/// Rewind-Squash 决策与组装结果 / Rewind-Squash outcome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SquashOutcome {
    /// enable_rewind_squash == false，跳过折叠 / Feature disabled.
    SkippedDisabled,
    /// 当前无活跃 tx_start_checkpoint_id / No active micro-transaction checkpoint.
    NoActiveTransaction,
    /// 命中反向拒绝门禁（READONLY_TX_NO_AUTO_SQUASH 或 PREFLIGHT_FAILED_NO_SQUASH）。
    /// Rejected by deterministic guard (READONLY_TX_NO_AUTO_SQUASH or PREFLIGHT_FAILED_NO_SQUASH).
    Rejected(RejectionError),
    /// agy-bridge 或自检失败（rewind_available == false）：退化为仅换窗瘦身并发出告警。
    /// Degraded to handoff-only compaction with explicit warning (never silent failure).
    DegradeToHandoffOnly { warning: String },
    /// 成功生成 Rewind-Squash 闪回命令与折叠块 / Successfully assembled Rewind-Squash.
    Executed {
        command: BackendCommand,
        system_squash_block: Block,
        summary: String,
        rewound_messages: Vec<Message>,
        preflight_skipped_timeout: bool,
    },
}

/// 组装事务级 Rewind-Squash 折叠结果（纯函数，字节确定性）。
/// Pure, byte-deterministic Rewind-Squash assembler.
///
/// 边界与安全规则：
/// 1. 仅折叠 `(effective_cut_seq, through_seq]` 区间，`seq > through_seq` 的消息原样保留；
/// 2. 边界处严格校验 `ToolUse` / `ToolResult` `call_id` 配对，若被切断则自动前移边界至配对完整处；
/// 3. 区间内 `is_pinned == true` 的消息、用户说过的每句话与最后一条 `Role::User` 输入必须保留；
/// 4. 被折叠消息中的 `extracted_notes`（尤其 todo/active/blocked）完整汇入 `SystemSquash`。
pub fn assemble_rewind_squash(input: &RewindSquashInput) -> SquashOutcome {
    if !input.features.enable_rewind_squash {
        return SquashOutcome::SkippedDisabled;
    }

    let Some(ref checkpoint_id) = input.tx_start_checkpoint_id else {
        return SquashOutcome::NoActiveTransaction;
    };

    // 1. 只读探查保护铁律（SPEC 4.4(2) & 1.8 READONLY_TX_NO_AUTO_SQUASH）
    // 1. Readonly protection: never auto-squash when no writes applied unless explicitly requested.
    if !input.has_applied_file_writes && !input.explicit_squash_requested {
        return SquashOutcome::Rejected(RejectionError::new(
            RejectionCode::ReadonlyTxNoAutoSquash,
            "no applied file writes since tx_start_checkpoint_id and squash_transaction is false; keeping hot cache intact",
        ));
    }

    // 2. 批次级双层静默预检门禁（SPEC 4.4(3) & 1.8 PREFLIGHT_FAILED_NO_SQUASH）
    // 2. Batch two-tier preflight gate when enable_silent_preflight is enabled.
    let mut preflight_skipped_timeout = false;
    if input.features.enable_silent_preflight {
        match &input.preflight_status {
            PreflightGateStatus::Failed { diagnostics } => {
                return SquashOutcome::Rejected(
                    RejectionError::new(
                        RejectionCode::PreflightFailedNoSquash,
                        "batch preflight reported syntax/type errors; disallowing Rewind-Squash so hot cache stays available",
                    )
                    .with_detail(serde_json::json!({ "diagnostics": diagnostics })),
                );
            }
            PreflightGateStatus::SkippedTimeout => {
                preflight_skipped_timeout = true;
            }
            PreflightGateStatus::Passed | PreflightGateStatus::NotRun => {}
        }
    } else if matches!(input.preflight_status, PreflightGateStatus::SkippedTimeout) {
        preflight_skipped_timeout = true;
    }

    // 3. 三轨执行策略与退化保护（SPEC 4.4(4)）
    // 3. Three-track execution & explicit degradation warning when rewind is unavailable.
    if input.capabilities.squash_strategy == SquashStrategy::MicroWindowRebuild {
        return SquashOutcome::DegradeToHandoffOnly {
            warning: "agy-bridge does not support in-window Rewind-Squash; degrading to skeletal handoff compaction"
                .to_string(),
        };
    }
    if !input.capabilities.rewind_available {
        return SquashOutcome::DegradeToHandoffOnly {
            warning:
                "backend rewind_available is false after self-check; degrading Rewind-Squash to handoff-only compaction"
                    .to_string(),
        };
    }

    let backend_checkpoint_ref = match input.capabilities.squash_strategy {
        SquashStrategy::ResumeSessionAt => input.tx_start_native_ref.clone(),
        SquashStrategy::NativeArrayRewind | SquashStrategy::MicroWindowRebuild => None,
    };

    let mut normalized_msgs = input.window_messages.clone();
    normalized_msgs.iter_mut().for_each(normalize_message);

    // 4. 先计算不割裂尾部 ToolUse/ToolResult 配对的后置边界，再计算前置边界，确保 SystemSquash 绝不插在配对中间
    // 4. Compute pairing-safe suffix cut first, then prefix cut, so SystemSquash never splits ToolUse/ToolResult.
    let suffix_cut_limit = compute_pairing_safe_suffix_cut(&normalized_msgs, input.through_seq);
    let Some(effective_through_seq) = suffix_cut_limit.filter(|&seq| seq > 0) else {
        return SquashOutcome::NoActiveTransaction;
    };
    let cut_limit = compute_pairing_safe_prefix_cut(
        &normalized_msgs,
        input.tx_start_through_seq.min(effective_through_seq),
        effective_through_seq,
    );

    let is_in_prefix = |m: &Message| -> bool {
        match cut_limit {
            Some(cut) => m.seq <= cut,
            None => false,
        }
    };
    let is_in_suffix = |m: &Message| -> bool {
        match suffix_cut_limit {
            Some(t) => m.seq > t,
            None => true,
        }
    };
    let is_in_interval = |m: &Message| -> bool { !is_in_prefix(m) && !is_in_suffix(m) };

    // 5. 确定区间内必须保留的消息（Pin 永驻消息、用户说过的每句话、最后一条 Role::User、以及与保留消息配对的工具消息）
    // 5. Preserve pinned messages, everything the user said, the last user-role message, and call_id pairing partners.
    let mut keep_flags: Vec<bool> = normalized_msgs
        .iter()
        .map(|m| is_in_prefix(m) || is_in_suffix(m) || m.is_pinned || m.is_real_user_input())
        .collect();

    if let Some(last_user_idx) = normalized_msgs.iter().rposition(|m| is_in_interval(m) && m.role == Role::User) {
        keep_flags[last_user_idx] = true;
    }

    // 闭环补全任何已保留消息的 ToolUse / ToolResult 配对伙伴，避免留下孤立 call_id
    // Fixed-point closure on call_id so no kept ToolUse or ToolResult is ever orphaned.
    loop {
        let mut kept_uses: BTreeSet<String> = BTreeSet::new();
        let mut kept_results: BTreeSet<String> = BTreeSet::new();
        for (idx, m) in normalized_msgs.iter().enumerate() {
            if !keep_flags[idx] {
                continue;
            }
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        kept_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        kept_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let unmatched: BTreeSet<String> = kept_uses.symmetric_difference(&kept_results).cloned().collect();
        if unmatched.is_empty() {
            break;
        }

        let mut added = false;
        for (idx, m) in normalized_msgs.iter().enumerate() {
            if keep_flags[idx] || !is_in_interval(m) {
                continue;
            }
            let carries_partner = m.blocks.iter().any(|b| match b {
                Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => unmatched.contains(&call_id.0),
                _ => false,
            });
            if carries_partner {
                keep_flags[idx] = true;
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    // 6. 汇总被折叠消息的 extracted_notes（未闭合任务 todo/active/blocked 优先）汇入 SystemSquash
    // 6. Collect extracted_notes from squashed interval messages (unresolved tasks first) into SystemSquash.
    let mut squashed_notes: Vec<NoteTag> = Vec::new();
    for (idx, m) in normalized_msgs.iter().enumerate() {
        if is_in_interval(m) && !keep_flags[idx] {
            for note in &m.extracted_notes {
                squashed_notes.push(note.clone());
            }
        }
    }
    squashed_notes.sort_by(|a, b| {
        note_priority(a)
            .cmp(&note_priority(b))
            .then_with(|| a.evidence_seq.cmp(&b.evidence_seq))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.task_key.cmp(&b.task_key))
            .then_with(|| a.status.cmp(&b.status))
            .then_with(|| a.content.cmp(&b.content))
    });
    squashed_notes.dedup();

    // 7. 确定性生成 system_squash 折叠文本（DESIGN 5.6 标准格式 + 笔记结晶）
    // 7. Deterministically format system_squash summary.
    let squash_seq = effective_through_seq.max(input.from_seq.min(effective_through_seq));
    let summary =
        format_system_squash_summary(input, effective_through_seq, preflight_skipped_timeout, &squashed_notes);
    let system_squash_block = Block::SystemSquash { summary: summary.clone(), squashed_through_seq: squash_seq };

    let command = BackendCommand::RewindTo {
        checkpoint_id: checkpoint_id.clone(),
        backend_checkpoint_ref,
        system_squash: summary.clone(),
    };

    // 8. 组装最终消息流：[前缀] + [区间内保留消息] + [SystemSquash] + [后缀消息]
    // 8. Assemble rewound message sequence, clearing stale canonical_bytes_ref on modified messages.
    let mut rewound_messages: Vec<Message> = Vec::new();
    let mut inserted_squash = false;

    // 使用 Role::User 原位保留折叠块在 tx_start 之后，避免被 Anthropic/Responses 上提至顶层 system/instructions 打穿前缀缓存。
    let synth_squash = Message {
        id: MessageId(format!("squash_{}_{}", input.from_seq, squash_seq)),
        seq: squash_seq,
        role: Role::User,
        blocks: vec![system_squash_block.clone()],
        extracted_notes: squashed_notes,
        skeletal_summary: summary.clone(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    };

    for (idx, m) in normalized_msgs.into_iter().enumerate() {
        if is_in_suffix(&m) && !inserted_squash {
            rewound_messages.push(synth_squash.clone());
            inserted_squash = true;
        }
        if !keep_flags[idx] {
            continue;
        }
        let mut msg = m;
        // Never mutate frozen `is_in_prefix` messages (preserves prompt cache prefix stability);
        // only strip historical thinking from kept messages inside the squashed interval.
        if is_in_interval(&msg)
            && input.features.enable_rationale
            && input.capabilities.can_strip_thinking_in_window
            && msg.complete
        {
            crate::note_parser::strip_thinking_from_message(&mut msg);
            if msg.blocks.is_empty() {
                continue;
            }
        }
        rewound_messages.push(msg);
    }

    if !inserted_squash {
        rewound_messages.push(synth_squash);
    }

    // At compaction boundary (Rewind-Squash), fold expired unpinned images strictly outside the
    // frozen `is_in_prefix` segment so prompt-cache prefix bytes stay intact while reclaimed
    // interval/suffix messages still honor `image_ttl_turns`.
    let folded_snapshot = fold_expired_images(&rewound_messages, input.features.image_ttl_turns);
    for (msg, folded) in rewound_messages.iter_mut().zip(folded_snapshot) {
        if !is_in_prefix(msg) {
            *msg = folded;
        }
    }

    SquashOutcome::Executed { command, system_squash_block, summary, rewound_messages, preflight_skipped_timeout }
}

/// 计算不破坏 `ToolUse` / `ToolResult` 配对的后置截断 seq；返回 `None` 表示全部消息均归入后缀。
/// Find largest `t <= initial_through_seq` such that no message in `<= t` pairs with `> t`.
fn compute_pairing_safe_suffix_cut(messages: &[Message], initial_through_seq: u64) -> Option<u64> {
    let mut through = Some(initial_through_seq);
    while let Some(t) = through {
        let mut pre_uses: BTreeSet<String> = BTreeSet::new();
        let mut pre_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq <= t) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        pre_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        pre_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let mut suffix_uses: BTreeSet<String> = BTreeSet::new();
        let mut suffix_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq > t) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        suffix_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        suffix_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let split_ids: BTreeSet<String> =
            pre_uses.intersection(&suffix_results).chain(pre_results.intersection(&suffix_uses)).cloned().collect();

        if split_ids.is_empty() {
            return Some(t);
        }

        let earliest_bad_seq = messages
            .iter()
            .filter(|m| m.seq <= t)
            .filter(|m| {
                m.blocks.iter().any(|b| match b {
                    Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => {
                        split_ids.contains(&call_id.0)
                    }
                    _ => false,
                })
            })
            .map(|m| m.seq)
            .min();

        match earliest_bad_seq {
            Some(0) | None => return None,
            Some(seq) => through = Some(seq - 1),
        }
    }
    None
}

/// 计算不破坏 `ToolUse` / `ToolResult` 配对的前置截断 seq；返回 `None` 表示前缀需为空（全部入折叠区间配对处理）。
/// Find largest `cut <= initial_cut` such that no ToolUse/ToolResult in `<= cut` has its partner in `(cut, through_seq]`.
fn compute_pairing_safe_prefix_cut(messages: &[Message], initial_cut: u64, through_seq: u64) -> Option<u64> {
    let mut cut = Some(initial_cut);
    while let Some(c) = cut {
        let mut prefix_uses: BTreeSet<String> = BTreeSet::new();
        let mut prefix_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq <= c) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        prefix_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        prefix_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        let mut interval_uses: BTreeSet<String> = BTreeSet::new();
        let mut interval_results: BTreeSet<String> = BTreeSet::new();
        for m in messages.iter().filter(|m| m.seq > c && m.seq <= through_seq) {
            for b in &m.blocks {
                match b {
                    Block::ToolUse { call_id, .. } => {
                        interval_uses.insert(call_id.0.clone());
                    }
                    Block::ToolResult { call_id, .. } => {
                        interval_results.insert(call_id.0.clone());
                    }
                    _ => {}
                }
            }
        }

        // 若前缀中的 ToolUse 在折叠区间有 ToolResult（或反之），则前缀边界割裂了工具配对
        let split_ids: BTreeSet<String> = prefix_uses
            .intersection(&interval_results)
            .chain(prefix_results.intersection(&interval_uses))
            .cloned()
            .collect();

        if split_ids.is_empty() {
            return Some(c);
        }

        let earliest_bad_seq = messages
            .iter()
            .filter(|m| m.seq <= c)
            .filter(|m| {
                m.blocks.iter().any(|b| match b {
                    Block::ToolUse { call_id, .. } | Block::ToolResult { call_id, .. } => {
                        split_ids.contains(&call_id.0)
                    }
                    _ => false,
                })
            })
            .map(|m| m.seq)
            .min();

        match earliest_bad_seq {
            Some(0) | None => return None,
            Some(seq) => cut = Some(seq - 1),
        }
    }
    None
}

fn note_priority(n: &NoteTag) -> u8 {
    match n.status.as_deref() {
        Some("todo" | "active" | "blocked") => 0,
        _ => 1,
    }
}

fn collect_squash_rationales(input: &RewindSquashInput) -> Vec<String> {
    let assistant_blocks = || {
        input
            .window_messages
            .iter()
            .filter(|msg| {
                msg.role == Role::Assistant && msg.seq > input.tx_start_through_seq && msg.seq <= input.through_seq
            })
            .flat_map(|msg| &msg.blocks)
    };
    let mut rationales: Vec<_> = assistant_blocks()
        .filter_map(|block| match block {
            Block::ToolUse { rationale, input, .. } => rationale
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .or_else(|| input.get("rationale").and_then(serde_json::Value::as_str)),
            _ => None,
        })
        .chain(input.rationales.iter().map(String::as_str))
        .map(|r| normalize_newlines(r.trim()))
        .filter(|r| !r.is_empty())
        .collect();
    // Fall back to assistant prose only when neither tool nor caller supplied a rationale.
    if rationales.is_empty() {
        rationales.extend(assistant_blocks().filter_map(|block| match block {
            Block::Text { text } if !text.trim().is_empty() => Some(normalize_newlines(text.trim())),
            _ => None,
        }));
    }
    rationales
}

fn format_system_squash_summary(
    input: &RewindSquashInput,
    effective_through_seq: u64,
    preflight_skipped_timeout: bool,
    squashed_notes: &[NoteTag],
) -> String {
    let mut lines = Vec::new();
    lines.push(format!("已完成微事务 [#{}~#{}]:", input.from_seq, effective_through_seq));

    let norm_rationales = collect_squash_rationales(input);
    let rationale_text = if norm_rationales.is_empty() {
        "无额外操作说明".to_string()
    } else {
        clip_chars(&norm_rationales.join("；"), SQUASH_RATIONALE_MAX_CHARS)
    };
    lines.push(format!("- 操作说明 (Rationale): {}", rationale_text));

    let preflight_tag = if preflight_skipped_timeout {
        "preflight_status = skipped (不支持、未配置或超时；未完成校验)"
    } else {
        match input.preflight_status {
            PreflightGateStatus::Passed => "预检通过",
            PreflightGateStatus::NotRun => "未运行预检",
            PreflightGateStatus::SkippedTimeout => "preflight_status = skipped (不支持、未配置或超时；未完成校验)",
            PreflightGateStatus::Failed { .. } => "预检失败",
        }
    };

    if input.file_diffs.is_empty() {
        lines.push(format!("- 快照变更摘要 (Snapshot Diff): 无文件写入 ({})", preflight_tag));
    } else {
        let mut sorted_diffs: Vec<SquashedFileDiff> = input
            .file_diffs
            .iter()
            .map(|d| SquashedFileDiff {
                path: normalize_newlines(&d.path),
                operation: normalize_newlines(&d.operation),
                pre_rev_short: d.pre_rev_short.clone(),
                post_rev_short: d.post_rev_short.clone(),
                lines_added: d.lines_added,
                lines_removed: d.lines_removed,
                unified_diff_excerpt: normalize_newlines(&d.unified_diff_excerpt),
            })
            .collect();
        sorted_diffs.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.operation.cmp(&b.operation))
                .then_with(|| a.pre_rev_short.cmp(&b.pre_rev_short))
                .then_with(|| a.post_rev_short.cmp(&b.post_rev_short))
                .then_with(|| a.lines_added.cmp(&b.lines_added))
                .then_with(|| a.lines_removed.cmp(&b.lines_removed))
                .then_with(|| a.unified_diff_excerpt.cmp(&b.unified_diff_excerpt))
        });
        sorted_diffs.dedup();
        lines.extend(format_file_diff_lines(sorted_diffs, preflight_tag));
    }

    let notes_start = lines.len();
    for note in squashed_notes {
        let task = note.task_key.as_deref().map(|t| format!(" task={}", t)).unwrap_or_default();
        let status = note.status.as_deref().map(|s| format!(" status={}", s)).unwrap_or_default();
        let ev = note.evidence_seq.map(|e| format!(" evidence=#{}", e)).unwrap_or_default();
        lines.push(format!(
            "- 事务笔记 (<note:{}{}{}{}>): {}",
            crate::skeletal_tower::note_display_kind(&note.kind),
            task,
            status,
            ev,
            normalize_newlines(note.content.trim())
        ));
    }

    // 兜底只截前面的说明与文件段，事务笔记完整保留 / The hard cap trims the head only; notes stay whole.
    let notes = lines.split_off(notes_start);
    let mut head = lines.join("\n");
    let notes_chars: usize = notes.iter().map(|n| n.chars().count() + 1).sum();
    let head_budget = SQUASH_SUMMARY_MAX_CHARS.saturating_sub(notes_chars).max(1_000);
    if head.chars().count() > head_budget {
        head = format!(
            "{}\n…(摘要超出 {} 字符上限，已截断)",
            head.chars().take(head_budget).collect::<String>(),
            SQUASH_SUMMARY_MAX_CHARS
        );
    }
    std::iter::once(head).chain(notes).collect::<Vec<_>>().join("\n")
}

/// 摘要中最多逐条列出的文件数 / Max file entries listed in a squash summary.
pub const SQUASH_MAX_FILE_ENTRIES: usize = 30;
/// diff 摘录前后各保留的字符数 / Chars kept from each side of a diff excerpt.
pub const SQUASH_EXCERPT_SIDE_CHARS: usize = 200;
/// 文件条目行的字符预算 / Char budget for file entry lines.
pub const SQUASH_FILE_SECTION_MAX_CHARS: usize = 12_000;
/// 全部 diff 摘录合计的字符预算 / Total char budget for all diff excerpts.
pub const SQUASH_EXCERPT_BUDGET_CHARS: usize = 6_000;
/// 操作说明的字符上限 / Char cap for the rationale line.
pub const SQUASH_RATIONALE_MAX_CHARS: usize = 2_000;
/// 整个摘要的兜底上限 / Hard cap for the whole summary.
pub const SQUASH_SUMMARY_MAX_CHARS: usize = 24_000;

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

const EXCERPT_AFTER_MARK: &str = "\n+++ snapshot after\n";
const EXCERPT_BEFORE_MARK: &str = "--- snapshot before\n";

/// 拆出摘录中的 before/after 两段（同时兼容快照格式与标准 unified diff）；格式不符时返回 None。
fn split_excerpt(e: &str) -> Option<(String, String)> {
    let norm = normalize_newlines(e);
    if let Some(rest) = norm.strip_prefix(EXCERPT_BEFORE_MARK) {
        if let Some(idx) = rest.find(EXCERPT_AFTER_MARK) {
            return Some((rest[..idx].to_string(), rest[idx + EXCERPT_AFTER_MARK.len()..].to_string()));
        }
    }
    let mut lines = norm.lines();
    let first = lines.next()?;
    let second = lines.next()?;
    if !first.starts_with("--- ") || !second.starts_with("+++ ") {
        return None;
    }
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut saw_hunk = false;
    for line in lines {
        if line.starts_with("@@") {
            saw_hunk = true;
            continue;
        }
        if line.starts_with("\\ No newline") {
            continue;
        }
        if let Some(removed) = line.strip_prefix('-') {
            if !line.starts_with("--- ") {
                before.push(removed);
            }
        } else if let Some(added) = line.strip_prefix('+') {
            if !line.starts_with("+++ ") {
                after.push(added);
            }
        }
    }
    if !saw_hunk && before.is_empty() && after.is_empty() {
        return None;
    }
    Some((before.join("\n"), after.join("\n")))
}

fn one_line(s: &str) -> String {
    s.trim().replace('\n', "\\n")
}

/// 同一路径的多次变更按 rev 衔接排出先后，与输入顺序无关。
/// Order same-path changes by rev chaining so the result is independent of input order.
fn chain_order(group: Vec<SquashedFileDiff>) -> Vec<SquashedFileDiff> {
    let n = group.len();
    let mut used = vec![false; n];
    let mut out = Vec::with_capacity(n);
    let start =
        (0..n).find(|&i| !(0..n).any(|j| j != i && group[j].post_rev_short == group[i].pre_rev_short)).unwrap_or(0);
    let mut cur = start;
    loop {
        used[cur] = true;
        out.push(cur);
        let post = &group[cur].post_rev_short;
        match (0..n).find(|&j| !used[j] && &group[j].pre_rev_short == post).or_else(|| (0..n).find(|&j| !used[j])) {
            Some(next) => cur = next,
            None => break,
        }
    }
    let mut slots: Vec<Option<SquashedFileDiff>> = group.into_iter().map(Some).collect();
    out.into_iter().filter_map(|i| slots[i].take()).collect()
}

fn merge_path_changes(group: Vec<SquashedFileDiff>) -> (SquashedFileDiff, usize) {
    let count = group.len();
    let ordered = chain_order(group);
    let first = &ordered[0];
    let last = &ordered[count - 1];
    let created = first.operation == "create" || first.pre_rev_short == "absent";
    let deleted = last.operation == "delete" || last.post_rev_short == "absent";
    let operation = match (created, deleted) {
        (true, true) => "create+delete".to_string(),
        (true, false) => "create".to_string(),
        (false, true) => "delete".to_string(),
        (false, false) => last.operation.clone(),
    };
    let excerpt = match (split_excerpt(&first.unified_diff_excerpt), split_excerpt(&last.unified_diff_excerpt)) {
        (Some((before, _)), Some((_, after))) => {
            let before = one_line(&before);
            let after = one_line(&after);
            if before.is_empty() && after.is_empty() {
                String::new()
            } else {
                format!(
                    "before: {} | after: {}",
                    clip_chars(&before, SQUASH_EXCERPT_SIDE_CHARS),
                    clip_chars(&after, SQUASH_EXCERPT_SIDE_CHARS)
                )
            }
        }
        _ => clip_chars(&one_line(&last.unified_diff_excerpt), SQUASH_EXCERPT_SIDE_CHARS * 2),
    };
    let merged = SquashedFileDiff {
        path: first.path.clone(),
        operation,
        pre_rev_short: first.pre_rev_short.clone(),
        post_rev_short: last.post_rev_short.clone(),
        lines_added: ordered.iter().fold(0u32, |a, d| a.saturating_add(d.lines_added)),
        lines_removed: ordered.iter().fold(0u32, |a, d| a.saturating_add(d.lines_removed)),
        unified_diff_excerpt: excerpt,
    };
    (merged, count)
}

/// 文件变更段：同路径合并、条目数与字符预算上限、摘录单行化。
/// File-change section: merge per path, cap entries and chars, single-line excerpts.
fn format_file_diff_lines(sorted_diffs: Vec<SquashedFileDiff>, preflight_tag: &str) -> Vec<String> {
    let mut groups: std::collections::BTreeMap<String, Vec<SquashedFileDiff>> = std::collections::BTreeMap::new();
    for d in sorted_diffs {
        groups.entry(d.path.clone()).or_default().push(d);
    }
    let total = groups.len();
    let mut out = Vec::new();
    let mut used_chars = 0usize;
    let mut excerpt_chars = 0usize;
    let mut listed = 0usize;
    for (_, group) in groups {
        if listed >= SQUASH_MAX_FILE_ENTRIES {
            break;
        }
        let (d, count) = merge_path_changes(group);
        let times = if count > 1 { format!(", {} 次变更", count) } else { String::new() };
        let head = format!(
            "- 快照变更摘要 (Snapshot Diff): {} {} (+{}/-{}, pre_rev: {} -> post_rev: {}{}, {})",
            d.operation,
            clip_chars(&d.path, 300),
            d.lines_added,
            d.lines_removed,
            d.pre_rev_short,
            d.post_rev_short,
            times,
            preflight_tag
        );
        let diff =
            if d.unified_diff_excerpt.is_empty() { None } else { Some(format!("  diff: {}", d.unified_diff_excerpt)) };
        let head_len = head.chars().count() + 1;
        let diff_len = diff.as_ref().map_or(0, |s| s.chars().count() + 1);
        if used_chars + head_len > SQUASH_FILE_SECTION_MAX_CHARS {
            break;
        }
        used_chars += head_len;
        out.push(head);
        if let Some(diff) = diff {
            if excerpt_chars + diff_len <= SQUASH_EXCERPT_BUDGET_CHARS {
                excerpt_chars += diff_len;
                out.push(diff);
            }
        }
        listed += 1;
    }
    if total > listed {
        out.push(format!("- 另有 {} 个文件变更未逐条列出 (共 {} 个文件)", total - listed, total));
    }
    out
}
