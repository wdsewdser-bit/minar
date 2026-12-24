//! When a micro-transaction starts, and whether it may be squashed.

use harness_types::events::PreflightCompileStatus;
use harness_types::features::HarnessFeatures;
use harness_types::ids::CheckpointId;
use serde::{Deserialize, Serialize};

/// Exploration output and thinking above this many tokens start a transaction.
pub const DEFAULT_TX_START_THRESHOLD_TOKENS: u64 = 2_500;

/// The checkpoint a transaction starts from: the last sealed one, once enough was read and thought to be worth
/// squashing and no transaction is open yet.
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

/// Result of the silent check that runs after a batch of file writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PreflightGateStatus {
    NotRun,
    Passed,
    /// Real syntax or type errors: the transaction must not be squashed.
    Failed {
        diagnostics: Vec<String>,
    },
    /// The check did not finish. That says nothing about the code, so it does not block a squash.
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

/// Why a transaction keeps its messages although the backend could squash it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SquashVeto {
    /// Nothing was written and nobody asked for the squash: it would only cost the hot cache.
    ReadOnly,
    /// The model still needs the messages to repair its change.
    PreflightFailed,
}

/// The rules every squash has to pass, whether the end of a turn or a caller asks for it.
pub fn squash_veto(
    features: &HarnessFeatures,
    wrote_files: bool,
    explicitly_requested: bool,
    preflight_failed: bool,
) -> Option<SquashVeto> {
    if !wrote_files && !explicitly_requested {
        Some(SquashVeto::ReadOnly)
    } else if features.enable_silent_preflight && preflight_failed {
        Some(SquashVeto::PreflightFailed)
    } else {
        None
    }
}
