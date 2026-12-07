//! 防降智滑坡熔断器（SPEC 1.8 & 3.1）。
//! Anti-slump escalation guard (SPEC 1.8 & 3.1).
//!
//! 规则：当 `enable_anti_slump == true` 且当前处于 `Tier::Low` 档位时，
//! 连续 2 次触发 `STALE_REVISION`、`ANCHOR_MISMATCH` 或 `h.bash` 非零退出，
//! 自动提档至 `Tier::Med`，生成 `SLUMP_GUARD_ESCALATED` 拒绝码与标准注入头。
//! 连续报错计数仅在被计数的操作（`h.edit`、`h.bash` 及其经典模式别名 `edit`、`bash`）成功时清零；
//! `h.read`、`h.grep` 等只读调用成功不清零。
//!
//! Rule: When `enable_anti_slump == true` and active tier is `Tier::Low`,
//! 2 consecutive failures of `STALE_REVISION`, `ANCHOR_MISMATCH`, or non-zero `h.bash` exit
//! escalate the session to `Tier::Med` with `SLUMP_GUARD_ESCALATED` and the injection header.
//! Only successes on tracked operations (`h.edit`, `h.bash`) reset the streak; read-only calls do not.

use harness_types::{HarnessFeatures, RejectionCode, RejectionError, Tier};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// 触发防滑坡提档时注入工具返回头的标准提示文本（SPEC 1.8）。
/// Standard injection header prepended to tool output on anti-slump escalation (SPEC 1.8).
pub const SLUMP_HEADER: &str = "[ANTI-SLUMP: 已安排下一完整回合使用 med，本回合不切换模型]";

/// 默认连续失败提档阈值 / Default consecutive failure threshold before escalating to med.
pub const DEFAULT_SLUMP_THRESHOLD: u32 = 2;

/// 计入防滑坡熔断器的失败信号类型 / Failure signals tracked by the anti-slump guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SlumpSignal {
    /// `h.edit` 修订哈希不匹配 / `STALE_REVISION` from `h.edit`.
    StaleRevision,
    /// `h.edit` 锚点行范围不匹配或不唯一 / `ANCHOR_MISMATCH` from `h.edit`.
    AnchorMismatch,
    /// `h.bash` 返回非零退出码 / Non-zero exit code from `h.bash`.
    BashNonZeroExit { exit_code: i32 },
}

impl SlumpSignal {
    /// 判断指定拒绝码是否属于防滑坡触发信号 / Convert a `RejectionCode` into a `SlumpSignal` if applicable.
    pub fn from_rejection_code(code: RejectionCode) -> Option<Self> {
        match code {
            RejectionCode::StaleRevision => Some(Self::StaleRevision),
            RejectionCode::AnchorMismatch => Some(Self::AnchorMismatch),
            _ => None,
        }
    }

    /// 规范信号名（用于日志与结构化明细）/ Canonical signal name for diagnostics.
    pub fn label(&self) -> &'static str {
        match self {
            Self::StaleRevision => "STALE_REVISION",
            Self::AnchorMismatch => "ANCHOR_MISMATCH",
            Self::BashNonZeroExit { .. } => "BASH_NON_ZERO_EXIT",
        }
    }
}

/// 触发防滑坡提档后的结构化结果 / Structured escalation result emitted when slump guard fires.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlumpEscalation {
    /// 确定性拒绝码 `SLUMP_GUARD_ESCALATED` / Deterministic rejection payload.
    pub rejection: RejectionError,
    /// 提档前档位（固定为 `Low`）/ Tier before escalation (`Tier::Low`).
    pub from_tier: Tier,
    /// 提档后档位（固定为 `Med`）/ Tier after escalation (`Tier::Med`).
    pub to_tier: Tier,
    /// 注入工具返回头的文本 / Injection header string.
    pub header: String,
    /// 触发提档的最后一次失败信号 / Triggering failure signal.
    pub trigger: SlumpSignal,
    /// 触发时的连续失败次数 / Consecutive failure count that triggered escalation.
    pub consecutive_failures: u32,
}

/// 防降智滑坡熔断器状态机 / Anti-slump consecutive-failure tracker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlumpGuard {
    threshold: u32,
    consecutive_failures: u32,
}

impl Default for SlumpGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl SlumpGuard {
    /// 使用默认阈值（2 次）创建熔断器 / Create an anti-slump guard with threshold = 2.
    pub fn new() -> Self {
        Self {
            threshold: DEFAULT_SLUMP_THRESHOLD,
            consecutive_failures: 0,
        }
    }

    /// 返回当前连续失败计数 / Return the current consecutive failure streak.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// 重置连续失败计数 / Reset the consecutive failure streak to zero.
    pub fn reset(&mut self) {
        self.consecutive_failures = 0;
    }

    /// 判断工具名是否属于防滑坡计数追踪的写/执行操作（`h.edit` / `h.bash`）。
    /// Return `true` if `tool_name` is a tracked edit/bash operation whose success resets the streak.
    pub fn is_tracked_tool(tool_name: &str) -> bool {
        matches!(tool_name, "h.edit" | "h.bash" | "edit" | "bash")
    }

    /// 工具调用成功时调用：仅当 `tool_name` 为被计数操作（`h.edit` / `h.bash`）时清零连续失败计数；
    /// `h.read` / `h.grep` 等只读调用成功不清零。
    /// Record a tool success: resets streak only for tracked ops (`h.edit`, `h.bash`), not readonly tools.
    pub fn record_tool_success(&mut self, tool_name: &str) {
        if Self::is_tracked_tool(tool_name) {
            self.consecutive_failures = 0;
        }
    }

    /// 当工具内部（如 `Compact2` 下的 `run_code`）确认执行了成功的 `h.edit`/`h.bash` 操作时清零连续失败计数。
    /// Reset streak when a composite tool (e.g. `run_code` in `Compact2`) executed a successful tracked op.
    pub fn record_tracked_success(&mut self) {
        self.consecutive_failures = 0;
    }

    /// 观察一次合格的失败信号；仅在 `enable_anti_slump == true` 且当前为 `Tier::Low` 时计数。
    /// Observe a qualifying failure signal; active only when `enable_anti_slump == true` and tier is `Tier::Low`.
    pub fn observe_failure(
        &mut self,
        features: &HarnessFeatures,
        active_tier: Tier,
        signal: SlumpSignal,
    ) -> Option<SlumpEscalation> {
        if !features.enable_anti_slump || active_tier != Tier::Low {
            self.consecutive_failures = 0;
            return None;
        }

        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= self.threshold {
            let count = self.consecutive_failures;
            self.consecutive_failures = 0;
            let rejection = RejectionError::new(RejectionCode::SlumpGuardEscalated, SLUMP_HEADER)
                .with_detail(json!({
                    "from_tier": Tier::Low,
                    "to_tier": Tier::Med,
                    "trigger": signal,
                    "consecutive_failures": count,
                    "header": SLUMP_HEADER,
                }));
            Some(SlumpEscalation {
                rejection,
                from_tier: Tier::Low,
                to_tier: Tier::Med,
                header: SLUMP_HEADER.to_string(),
                trigger: signal,
                consecutive_failures: count,
            })
        } else {
            None
        }
    }

    /// 将提档注入头前置拼接到工具输出文本中 / Prepend the escalation header to a tool output string.
    pub fn inject_header(header: &str, tool_output: &str) -> String {
        if tool_output.is_empty() {
            header.to_string()
        } else {
            format!("{header}\n{tool_output}")
        }
    }
}
