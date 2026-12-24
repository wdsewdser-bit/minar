//! Why a run ended: the reasons stored with `run.finished`.

pub const RUN_FINISHED_REASON_TRUNCATED: &str = "truncated";
pub const RUN_FINISHED_REASON_SUCCEEDED: &str = "succeeded";
/// The wrap-up succeeded, but the original task is waiting for quota recovery.
pub const RUN_FINISHED_REASON_QUOTA_PAUSED: &str = "quota_paused";
/// `run.finished.reason` 常量：模型返回空响应（无有效文本且无工具调用）/ `run.finished.reason` for empty model response.
pub const RUN_FINISHED_REASON_EMPTY_RESPONSE: &str = "empty_model_response";
/// `run.finished.reason` 常量：回合被取消 / `run.finished.reason` for cancelled turn.
pub const RUN_FINISHED_REASON_CANCELLED: &str = "cancelled";
/// `run.finished.reason` 常量：回合失败默认原因 / Default `run.finished.reason` for failed turn.
pub const RUN_FINISHED_REASON_FAILED: &str = "failed";
/// Prefix for a model-reported blocker in the durable run.finished reason.
pub const RUN_FINISHED_REASON_BLOCKER_PREFIX: &str = "needs_human: ";
/// Prefix for a model-confirmed safety block (report_safety_block) in the durable run.finished reason.
pub const RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX: &str = "safety_block: ";
