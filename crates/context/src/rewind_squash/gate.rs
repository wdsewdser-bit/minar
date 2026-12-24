//! When a micro-transaction starts, and whether it may be squashed.

use harness_types::events::PreflightCompileStatus;
use harness_types::ids::CheckpointId;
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
