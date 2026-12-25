//! What happens to the window when a session goes idle after a turn.

use harness_context::{squash_veto, SquashVeto};
use harness_types::events::PreflightCompileStatus;
use harness_types::{HarnessFeatures, RejectionCode, RejectionError, RequestCapabilities, SquashStrategy};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// What decides whether the end of a turn squashes the open transaction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleSquashContext {
    pub features: HarnessFeatures,
    pub capabilities: RequestCapabilities,
    pub has_tx_start_checkpoint: bool,
    /// File changes of the transaction that reached the disk.
    pub applied_file_changes: usize,
    /// The model asked for the squash itself (`squash_transaction: true`).
    pub explicit_squash_requested: bool,
    /// Result of the silent check, when one ran.
    pub preflight_status: Option<PreflightCompileStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SquashSkipReason {
    FeatureDisabled,
    /// The backend cannot rewind.
    BackendUnsupported,
    /// Nothing was written, so a squash would only cost the hot cache.
    ReadonlyTxNoAutoSquash,
    /// The model still needs the messages to repair its change.
    PreflightFailedNoSquash,
    NoTxStartCheckpoint,
    /// The turn failed or was cancelled.
    TurnNotSucceeded,
}

/// Part of the stored turn outcome: `keep_hot_cache` is always the opposite of [`Self::should_squash`], but older
/// readers expect the field.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SquashDecision {
    ExecuteSquash {
        keep_hot_cache: bool,
    },
    Skip {
        reason: SquashSkipReason,
        keep_hot_cache: bool,
        /// Told to the model, when a rule forbids the squash.
        rejection: Option<RejectionError>,
    },
}

impl SquashDecision {
    pub(crate) fn skip(reason: SquashSkipReason) -> Self {
        Self::Skip { reason, keep_hot_cache: true, rejection: None }
    }

    fn refuse(reason: SquashSkipReason, rejection: RejectionError) -> Self {
        Self::Skip { reason, keep_hot_cache: true, rejection: Some(rejection) }
    }

    pub fn should_squash(&self) -> bool {
        matches!(self, Self::ExecuteSquash { .. })
    }

    pub fn keep_hot_cache(&self) -> bool {
        !self.should_squash()
    }
}

/// Decides whether a finished turn squashes the open transaction.
pub fn evaluate_idle_squash_policy(ctx: &IdleSquashContext) -> SquashDecision {
    if !ctx.features.enable_rewind_squash {
        return SquashDecision::skip(SquashSkipReason::FeatureDisabled);
    }
    if ctx.capabilities.squash_strategy == SquashStrategy::MicroWindowRebuild || !ctx.capabilities.rewind_available {
        return SquashDecision::skip(SquashSkipReason::BackendUnsupported);
    }

    let wrote_files = ctx.applied_file_changes > 0;
    let preflight_failed = ctx.preflight_status == Some(PreflightCompileStatus::Failed);
    match squash_veto(&ctx.features, wrote_files, ctx.explicit_squash_requested, preflight_failed) {
        Some(SquashVeto::ReadOnly) => {
            let rejection = RejectionError::new(
                RejectionCode::ReadonlyTxNoAutoSquash,
                "A turn that only read has written no file and did not ask for squash_transaction: the warm cache is kept and nothing is folded",
            )
            .with_detail(json!({
                "applied_file_changes": ctx.applied_file_changes,
                "explicit_squash_requested": ctx.explicit_squash_requested,
                "keep_hot_cache": true,
            }));
            return SquashDecision::refuse(SquashSkipReason::ReadonlyTxNoAutoSquash, rejection);
        }
        Some(SquashVeto::PreflightFailed) => {
            let rejection = RejectionError::new(
                RejectionCode::PreflightFailedNoSquash,
                "The quiet check of the batch failed: the written files and the warm cache are kept and nothing is folded",
            )
            .with_detail(json!({
                "applied_file_changes": ctx.applied_file_changes,
                "preflight_status": "failed",
                "keep_hot_cache": true,
            }));
            return SquashDecision::refuse(SquashSkipReason::PreflightFailedNoSquash, rejection);
        }
        None => {}
    }

    if !ctx.has_tx_start_checkpoint {
        return SquashDecision::skip(SquashSkipReason::NoTxStartCheckpoint);
    }
    SquashDecision::ExecuteSquash { keep_hot_cache: false }
}
