//! The slump guard: a cheap model that is stuck gets a better one for the next turn.
//!
//! On the low tier, two failures in a row (a stale revision or a missing anchor of an edit, or a command that exits
//! with an error) ask for the medium tier. Only a successful edit or command ends the count: reading nearly always
//! works and says nothing about whether the model is stuck.

use harness_types::{HarnessFeatures, RejectionCode, RejectionError, Tier};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Put in front of the output of the call that failed.
pub const SLUMP_HEADER: &str = "[ANTI-SLUMP: 已安排下一完整回合使用 med，本回合不切换模型]";

/// So many failures in a row ask for the medium tier.
pub const DEFAULT_SLUMP_THRESHOLD: u32 = 2;

/// A failure that counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SlumpSignal {
    /// `STALE_REVISION` from `h.edit`.
    StaleRevision,
    /// `ANCHOR_MISMATCH` from `h.edit`.
    AnchorMismatch,
    /// Non-zero exit code from `h.bash`.
    BashNonZeroExit { exit_code: i32 },
}

impl SlumpSignal {
    pub fn from_rejection_code(code: RejectionCode) -> Option<Self> {
        match code {
            RejectionCode::StaleRevision => Some(Self::StaleRevision),
            RejectionCode::AnchorMismatch => Some(Self::AnchorMismatch),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::StaleRevision => "STALE_REVISION",
            Self::AnchorMismatch => "ANCHOR_MISMATCH",
            Self::BashNonZeroExit { .. } => "BASH_NON_ZERO_EXIT",
        }
    }
}

/// What the guard reports when it asks for a better model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlumpEscalation {
    pub rejection: RejectionError,
    pub from_tier: Tier,
    pub to_tier: Tier,
    pub header: String,
    /// The failure that reached the limit.
    pub trigger: SlumpSignal,
    pub consecutive_failures: u32,
}

/// Counts failures in a row.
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
    pub fn new() -> Self {
        Self { threshold: DEFAULT_SLUMP_THRESHOLD, consecutive_failures: 0 }
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn reset(&mut self) {
        self.consecutive_failures = 0;
    }

    /// Tools whose success ends the count.
    pub fn is_tracked_tool(tool_name: &str) -> bool {
        matches!(tool_name, "h.edit" | "h.bash" | "edit" | "bash")
    }

    /// For a tool such as `run_code` that ran a successful edit or command inside.
    pub fn record_tracked_success(&mut self) {
        self.consecutive_failures = 0;
    }

    /// Counts a failure. Only the low tier has a better model to ask for.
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
            let rejection = RejectionError::new(RejectionCode::SlumpGuardEscalated, SLUMP_HEADER).with_detail(json!({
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

    pub fn inject_header(header: &str, tool_output: &str) -> String {
        if tool_output.is_empty() {
            header.to_string()
        } else {
            format!("{header}\n{tool_output}")
        }
    }
}
