//! 基于写前快照的事务级 Rewind-Squash 组装器（SPEC 4.4 & DESIGN 5.6）。
//! Transaction-level Rewind-Squash assembler with readonly guard & batch preflight gate (SPEC 4.4 & DESIGN 5.6).

use harness_types::backend::{BackendCommand, RequestCapabilities, SquashStrategy};
use harness_types::errors::{RejectionCode, RejectionError};
use harness_types::events::{Block, Message, Provenance, Role};
use harness_types::features::HarnessFeatures;
use harness_types::ids::{CheckpointId, MessageId};
use serde::{Deserialize, Serialize};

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
            warning: "agy-bridge does not support in-window Rewind-Squash; degrading to skeletal handoff compaction".to_string(),
        };
    }
    if !input.capabilities.rewind_available {
        return SquashOutcome::DegradeToHandoffOnly {
            warning: "backend rewind_available is false after self-check; degrading Rewind-Squash to handoff-only compaction".to_string(),
        };
    }

    let backend_checkpoint_ref = match input.capabilities.squash_strategy {
        SquashStrategy::ResumeSessionAt => input.tx_start_native_ref.clone(),
        SquashStrategy::NativeArrayRewind | SquashStrategy::MicroWindowRebuild => None,
    };

    // 4. 确定性生成 system_squash 折叠文本（DESIGN 5.6 标准格式）
    // 4. Deterministically format the system_squash summary.
    let summary = format_system_squash_summary(input, preflight_skipped_timeout);
    let system_squash_block = Block::SystemSquash {
        summary: summary.clone(),
        squashed_through_seq: input.through_seq,
    };

    let command = BackendCommand::RewindTo {
        checkpoint_id: checkpoint_id.clone(),
        backend_checkpoint_ref,
        system_squash: summary.clone(),
    };

    // 5. 生成回退后的消息序列（NativeArrayRewind 直接生效，其余轨道作逻辑参考）
    // 5. Build rewound message list up to tx_start_through_seq plus synthetic SystemSquash.
    let mut rewound_messages: Vec<Message> = input
        .window_messages
        .iter()
        .filter(|m| m.seq <= input.tx_start_through_seq)
        .map(|m| {
            if input.features.enable_rationale && input.capabilities.can_strip_thinking_in_window {
                let mut cloned = m.clone();
                cloned
                    .blocks
                    .retain(|b| !matches!(b, Block::Reasoning { .. }));
                cloned
            } else {
                m.clone()
            }
        })
        .collect();

    rewound_messages.push(Message {
        id: MessageId(format!("squash_{}_{}", input.from_seq, input.through_seq)),
        seq: input.through_seq,
        role: Role::System,
        blocks: vec![system_squash_block.clone()],
        extracted_notes: Vec::new(),
        skeletal_summary: summary.clone(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    });

    SquashOutcome::Executed {
        command,
        system_squash_block,
        summary,
        rewound_messages,
        preflight_skipped_timeout,
    }
}

fn format_system_squash_summary(
    input: &RewindSquashInput,
    preflight_skipped_timeout: bool,
) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "已完成微事务 [#{}~#{}]:",
        input.from_seq, input.through_seq
    ));

    let rationale_text = if input.rationales.is_empty() {
        "无额外思考结晶".to_string()
    } else {
        input
            .rationales
            .iter()
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .collect::<Vec<_>>()
            .join("；")
    };
    lines.push(format!("- 思考结晶 (Rationale): {}", rationale_text));

    let preflight_tag = if preflight_skipped_timeout {
        "preflight_status = skipped (预检超时已跳过)"
    } else {
        match input.preflight_status {
            PreflightGateStatus::Passed => "预检通过",
            PreflightGateStatus::NotRun => "未运行预检",
            PreflightGateStatus::SkippedTimeout => "preflight_status = skipped (预检超时已跳过)",
            PreflightGateStatus::Failed { .. } => "预检失败",
        }
    };

    if input.file_diffs.is_empty() {
        lines.push(format!(
            "- 快照变更摘要 (Snapshot Diff): 无文件写入 ({})",
            preflight_tag
        ));
    } else {
        let mut sorted_diffs = input.file_diffs.clone();
        sorted_diffs.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.pre_rev_short.cmp(&b.pre_rev_short))
                .then_with(|| a.post_rev_short.cmp(&b.post_rev_short))
        });
        for d in sorted_diffs {
            lines.push(format!(
                "- 快照变更摘要 (Snapshot Diff): {} {} (+{}/-{}, pre_rev: {} -> post_rev: {}, {})",
                d.operation,
                d.path,
                d.lines_added,
                d.lines_removed,
                d.pre_rev_short,
                d.post_rev_short,
                preflight_tag
            ));
            if !d.unified_diff_excerpt.trim().is_empty() {
                lines.push(format!("  diff: {}", d.unified_diff_excerpt.trim()));
            }
        }
    }

    lines.join("\n")
}
