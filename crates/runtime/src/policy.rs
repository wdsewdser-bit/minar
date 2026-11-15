//! 运行时策略门控：只读探查不自动 Squash 保护与能力裁剪策略（SPEC 1.8 & 4.4）。
//! Runtime policies: readonly exploration squash guard and capability trimming policies (SPEC 1.8 & 4.4).

use harness_types::events::PreflightCompileStatus;
use harness_types::{
    HarnessFeatures, RejectionCode, RejectionError, RequestCapabilities, SquashStrategy,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// 回合进入 `Idle` 边界时评估是否执行 `Rewind-Squash` 的输入上下文。
/// Evaluation input for deciding whether `Rewind-Squash` should run at an `Idle` turn boundary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleSquashContext {
    /// 当前会话特性开关 / Active feature flags for the session.
    pub features: HarnessFeatures,
    /// 当前后端能力声明 / Active backend request capabilities.
    pub capabilities: RequestCapabilities,
    /// 自上次封口以来是否已存在有效的 `tx_start` 检查点 / Whether a `tx_start` checkpoint exists.
    pub has_tx_start_checkpoint: bool,
    /// 本微事务内已落盘（`phase = 'applied'`）的文件修改次数 / Count of applied file writes in this tx.
    pub applied_file_changes: usize,
    /// 模型是否显式声明了 `squash_transaction: true` / Whether model explicitly requested `squash_transaction: true`.
    pub explicit_squash_requested: bool,
    /// 批次级静默预检状态（若已运行）/ Batch silent preflight result if executed.
    pub preflight_status: Option<PreflightCompileStatus>,
}

/// 跳过 `Rewind-Squash` 的原因分类 / Reason why `Rewind-Squash` was skipped at `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SquashSkipReason {
    /// `enable_rewind_squash == false` / Feature flag disabled.
    FeatureDisabled,
    /// 后端不支持或 `rewind_available == false`（如 `agy-bridge` 或降级 `claude-bridge`）/ Backend cannot rewind.
    BackendUnsupported,
    /// 只读探查回合（无 `applied` 写入且未显式声明 `squash_transaction`），保持热缓存 / Readonly tx protection.
    ReadonlyTxNoAutoSquash,
    /// 批次预检报真实编译/语法错误，禁止折叠并保留热缓存以供修复 / Preflight failed; keep writes & hot cache.
    PreflightFailedNoSquash,
    /// 尚无 `tx_start` 检查点 / No `tx_start` checkpoint to rewind to.
    NoTxStartCheckpoint,
    /// 回合未成功完成（失败或取消），跳过自动折叠并保持热缓存 / Turn failed or cancelled.
    TurnNotSucceeded,
}

/// `Idle` 边界 `Rewind-Squash` 策略裁决结果 / Policy decision for `Idle`-boundary `Rewind-Squash`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SquashDecision {
    /// 允许执行 `Rewind-Squash` 折叠当前微事务 / Execute `Rewind-Squash` to fold the transaction.
    ExecuteSquash {
        /// 折叠后会改写检查点前后的热历史 / Whether hot cache is preserved as-is (`false` when squashed).
        keep_hot_cache: bool,
    },
    /// 跳过 `Rewind-Squash` / Skip `Rewind-Squash`.
    Skip {
        reason: SquashSkipReason,
        /// 是否保持热缓存不被清除（只读探查与预检失败均为 `true`）/ Whether hot cache must remain intact.
        keep_hot_cache: bool,
        /// 对应的 SPEC 1.8 确定性拒绝载荷（若有）/ Deterministic SPEC 1.8 rejection payload if applicable.
        rejection: Option<RejectionError>,
    },
}

impl SquashDecision {
    /// 是否触发了 Squash / Return `true` if squash should execute.
    pub fn should_squash(&self) -> bool {
        matches!(self, Self::ExecuteSquash { .. })
    }

    /// 是否必须保持热缓存不被删除 / Return `true` if hot cache must be kept untouched.
    pub fn keep_hot_cache(&self) -> bool {
        match self {
            Self::ExecuteSquash { keep_hot_cache } => *keep_hot_cache,
            Self::Skip { keep_hot_cache, .. } => *keep_hot_cache,
        }
    }
}

/// 评估回合结束进入 `Idle` 时是否触发 `Rewind-Squash`（SPEC 1.8 & 4.4）。
/// Evaluate whether `Rewind-Squash` may execute at an `Idle` boundary (SPEC 1.8 & 4.4).
pub fn evaluate_idle_squash_policy(ctx: &IdleSquashContext) -> SquashDecision {
    if !ctx.features.enable_rewind_squash {
        return SquashDecision::Skip {
            reason: SquashSkipReason::FeatureDisabled,
            keep_hot_cache: true,
            rejection: None,
        };
    }

    if ctx.capabilities.squash_strategy == SquashStrategy::MicroWindowRebuild
        || !ctx.capabilities.rewind_available
    {
        return SquashDecision::Skip {
            reason: SquashSkipReason::BackendUnsupported,
            keep_hot_cache: true,
            rejection: None,
        };
    }

    // 只读探查保护铁律（SPEC 1.8 & 4.4）：无 applied 写入且未显式声明 squash_transaction: true，
    // 在 Idle 时保持热缓存不触发自动闪回折叠。
    if ctx.applied_file_changes == 0 && !ctx.explicit_squash_requested {
        let rejection = RejectionError::new(
            RejectionCode::ReadonlyTxNoAutoSquash,
            "只读探查回合无 applied 文件写入且未显式声明 squash_transaction，保持热缓存不触发自动折叠",
        )
        .with_detail(json!({
            "applied_file_changes": ctx.applied_file_changes,
            "explicit_squash_requested": ctx.explicit_squash_requested,
            "keep_hot_cache": true,
        }));
        return SquashDecision::Skip {
            reason: SquashSkipReason::ReadonlyTxNoAutoSquash,
            keep_hot_cache: true,
            rejection: Some(rejection),
        };
    }

    if ctx.features.enable_silent_preflight
        && ctx.preflight_status == Some(PreflightCompileStatus::Failed)
    {
        let rejection = RejectionError::new(
            RejectionCode::PreflightFailedNoSquash,
            "批次静默预检未通过：保留文件写入与热缓存，禁止触发 Rewind-Squash",
        )
        .with_detail(json!({
            "applied_file_changes": ctx.applied_file_changes,
            "preflight_status": "failed",
            "keep_hot_cache": true,
        }));
        return SquashDecision::Skip {
            reason: SquashSkipReason::PreflightFailedNoSquash,
            keep_hot_cache: true,
            rejection: Some(rejection),
        };
    }

    if !ctx.has_tx_start_checkpoint {
        return SquashDecision::Skip {
            reason: SquashSkipReason::NoTxStartCheckpoint,
            keep_hot_cache: true,
            rejection: None,
        };
    }

    SquashDecision::ExecuteSquash {
        keep_hot_cache: false,
    }
}

/// 判断当前回合后是否允许在窗口内原地剥离历史 `thinking`（SPEC 0.9 & 3.2）。
/// Whether in-window thinking stripping is permitted after a turn.
pub fn should_strip_thinking_in_window(
    features: &HarnessFeatures,
    capabilities: &RequestCapabilities,
) -> bool {
    features.enable_rationale && capabilities.can_strip_thinking_in_window
}

/// 判断在 `Idle` 边界是否允许通过尾部改写剥离转写思考块（SPEC 0.9 & 3.2）。
/// Whether Idle-boundary transcript tail-stripping is permitted.
pub fn should_tail_strip_thinking(
    features: &HarnessFeatures,
    capabilities: &RequestCapabilities,
) -> bool {
    features.enable_thinking_tail_strip && capabilities.can_tail_strip_thinking
}
