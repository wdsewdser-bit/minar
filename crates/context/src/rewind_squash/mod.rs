//! 基于写前快照的事务级 Rewind-Squash 组装器（SPEC 4.4 & DESIGN 5.6）。
//! Transaction-level Rewind-Squash assembler with readonly guard & batch preflight gate (SPEC 4.4 & DESIGN 5.6).

use std::collections::BTreeSet;

use harness_types::backend::{BackendCommand, RequestCapabilities, SquashStrategy};
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::features::HarnessFeatures;
use harness_types::ids::{CheckpointId, MessageId};
use harness_types::message::{Block, Message, NoteTag, Provenance, Role};
use serde::{Deserialize, Serialize};

use self::pairing::{compute_pairing_safe_prefix_cut, compute_pairing_safe_suffix_cut};
use self::summary::{format_system_squash_summary, note_priority};
use crate::normalize_message;
use crate::skeletal_tower::fold_expired_images;

pub use self::gate::{should_mark_tx_start, PreflightGateStatus, DEFAULT_TX_START_THRESHOLD_TOKENS};
pub use self::summary::{SQUASH_EXCERPT_SIDE_CHARS, SQUASH_MAX_FILE_ENTRIES, SQUASH_SUMMARY_MAX_CHARS};

mod gate;
mod pairing;
mod summary;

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
