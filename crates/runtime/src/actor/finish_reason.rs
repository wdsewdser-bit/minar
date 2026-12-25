//! Why a run ended: the reasons stored with `run.finished`.

pub const RUN_FINISHED_REASON_TRUNCATED: &str = "truncated";
pub const RUN_FINISHED_REASON_SUCCEEDED: &str = "succeeded";
/// The wrap-up succeeded, but the original task is waiting for quota recovery.
pub const RUN_FINISHED_REASON_QUOTA_PAUSED: &str = "quota_paused";
/// `run.finished.reason` for empty model response.
pub const RUN_FINISHED_REASON_EMPTY_RESPONSE: &str = "empty_model_response";
/// `run.finished.reason` for cancelled turn.
pub const RUN_FINISHED_REASON_CANCELLED: &str = "cancelled";
/// Default `run.finished.reason` for failed turn.
pub const RUN_FINISHED_REASON_FAILED: &str = "failed";
/// Prefix for a model-reported blocker in the durable run.finished reason.
pub const RUN_FINISHED_REASON_BLOCKER_PREFIX: &str = "needs_human: ";
/// Prefix for a model-confirmed safety block (report_safety_block) in the durable run.finished reason.
pub const RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX: &str = "safety_block: ";
/// Prefix for the question of a subagent that waits for the answer of the session that dispatched it.
pub const RUN_FINISHED_REASON_ASK_PREFIX: &str = "asks_parent: ";

/// Whether the model ended the run itself, through a tool.
pub fn stopped_by_model(reason: &str) -> bool {
    [RUN_FINISHED_REASON_BLOCKER_PREFIX, RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX, RUN_FINISHED_REASON_ASK_PREFIX]
        .iter()
        .any(|prefix| reason.starts_with(prefix))
}

/// A failed request whose error text is the provider's safety-classifier block
/// (Claude Code CLI bridge: "API Error: ... safeguards flagged this message (https://www.anthropic.com/legal/aup)").
pub(super) fn is_safety_block_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("safeguards flagged") || m.contains("anthropic.com/legal/aup")
}

/// A provider stop that means the safety classifier blocked the reply
/// (Anthropic stop_reason "refusal"; OpenAI finish_reason / incomplete_details.reason "content_filter").
pub(super) fn is_safety_block(finish_reason: &str, native: Option<&str>) -> bool {
    [finish_reason, native.unwrap_or("")]
        .iter()
        .any(|raw| matches!(raw.to_ascii_lowercase().as_str(), "refusal" | "content_filter"))
}

/// Maps a provider stop/finish reason that means "output limit hit" to a stable label.
pub(super) fn truncation_reason(finish_reason: &str, native: Option<&str>) -> Option<String> {
    for raw in [finish_reason, native.unwrap_or("")] {
        match raw.to_ascii_lowercase().as_str() {
            "length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded" => {
                return Some(raw.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    None
}
