//! What happens when the provider's safety classifier blocks a reply.

use super::*;
use harness_types::WindowMode;

pub(super) const SAFETY_RETRY_CODE: &str = "SAFETY_BLOCK_RETRY";
pub(super) const SAFETY_RETRY_EXHAUSTED_CODE: &str = "SAFETY_BLOCK_RETRY_EXHAUSTED";
pub(super) const SAFETY_BLOCK_NOTICE_WINDOW: &str = "上一次请求被提供方安全策略拦截，已切换到新窗口，请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";
pub(super) const SAFETY_BLOCK_NOTICE_API: &str = "上一次请求被提供方安全策略拦截，被拦的那一步已丢弃。请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";

/// What the filter saw, for the Chinese and the English half of a warning. Empty when it did not say.
fn category_notes(category: Option<&str>) -> (String, String) {
    category.map_or_else(Default::default, |name| (format!("（分类：{name}）"), format!(" (category: {name})")))
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Prepares another try after a refused step, which said `text` and `reasoning`. Returns false when the turn must
    /// end. The classifier judges the whole window: where the actor owns it, the next request leaves the refused step
    /// out, but a native conversation keeps it, so the next try needs a new one. The turn goes on and never starts
    /// again: what its tools did stays in the history or in the ledger of the bridge. The warnings name the `category`
    /// that the provider gave for the refusal.
    pub(super) fn safety_retry_or_stop(
        &mut self,
        turn: &mut ActiveTurn,
        text: &str,
        reasoning: &str,
        category: Option<&str>,
    ) -> bool {
        let (zh, en) = category_notes(category);
        if self.safety_window_switched {
            turn.warn(SAFETY_RETRY_EXHAUSTED_CODE, format!("新窗口仍被拦截{zh}，已停止；建议检查任务内容或开新会话 / Still blocked in the new window{en}; stopped. Review the task or start a new session"));
            return false;
        }
        if !self.auto_retry_safety_block || turn.cancel.is_cancelled() || !self.pending_turns.is_empty() {
            turn.warn(
                "SAFETY_BLOCK_STOPPED",
                format!("回复被拦截{zh}，未自动重试 / Reply blocked{en}; not tried again"),
            );
            return false;
        }
        let k = turn.safety_retries + 1;
        if turn.safety_retries >= MAX_SAFETY_RETRIES {
            turn.warn(
                SAFETY_RETRY_EXHAUSTED_CODE,
                format!(
                    "连续被拦截 {k} 次{zh}，已停止自动重试 / Blocked {k} times in a row{en}; automatic retry stopped"
                ),
            );
            return false;
        }
        let window_mode = self
            .backend
            .channel(&self.session_id, &turn.step_provider_id)
            .map_or(WindowMode::Actor, ChannelKind::window_mode);
        let (notice, message) = match window_mode {
            WindowMode::Actor => {
                self.backend.discard_step_output(&turn.run_id, text, reasoning);
                (SAFETY_BLOCK_NOTICE_API, format!("回复被安全分类器拦截{zh}，已丢弃被拦步骤并重试（第 {k} 次） / Reply blocked by the safety classifier{en}; blocked step dropped, retrying (attempt {k})"))
            }
            WindowMode::ClaudeSdk if self.can_switch_native_window() => {
                self.backend.arm_safety_window_switch(&self.session_id);
                self.safety_switch_pending = true;
                (SAFETY_BLOCK_NOTICE_WINDOW, format!("回复被安全分类器拦截{zh}，已切换新窗口后重试（第 {k} 次） / Reply blocked by the safety classifier{en}; retrying in a new window (attempt {k})"))
            }
            WindowMode::ClaudeSdk | WindowMode::BetweenTurns => {
                turn.warn(SAFETY_RETRY_EXHAUSTED_CODE, format!("回复被安全分类器拦截{zh}，且当前无法切换新窗口，已停止自动重试 / Reply blocked by the safety classifier{en} and a new window is unavailable; automatic retry stopped"));
                return false;
            }
        };
        turn.safety_retries = k;
        self.safety_retry_count = k;
        self.push_note(turn, "safety_block", notice.into());
        turn.warn(SAFETY_RETRY_CODE, message);
        true
    }

    fn can_switch_native_window(&self) -> bool {
        self.features.enable_claude_in_turn_handoff
            && self.features.enable_skeletal_handoff
            && self.tower_engine.is_some()
    }
}
