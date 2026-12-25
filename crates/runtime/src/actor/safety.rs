//! What happens when the provider's safety classifier blocks a reply.

use super::window::Boundary;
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
    /// end. The turn goes on and never starts again: what its tools did stays in the history or in the ledger of the
    /// bridge. The warnings name the `category` that the provider gave for the refusal.
    pub(super) async fn safety_retry_or_stop(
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
        let (notice, message) = match self.leave_refused_step(turn).await {
            Some(Leave::Step) => (SAFETY_BLOCK_NOTICE_API, format!("回复被安全分类器拦截{zh}，已丢弃被拦步骤并重试（第 {k} 次） / Reply blocked by the safety classifier{en}; blocked step dropped, retrying (attempt {k})")),
            Some(Leave::Window) => (SAFETY_BLOCK_NOTICE_WINDOW, format!("回复被安全分类器拦截{zh}，已切换新窗口后重试（第 {k} 次） / Reply blocked by the safety classifier{en}; retrying in a new window (attempt {k})")),
            None => {
                turn.warn(SAFETY_RETRY_EXHAUSTED_CODE, format!("回复被安全分类器拦截{zh}，且当前无法切换新窗口，已停止自动重试 / Reply blocked by the safety classifier{en} and a new window is unavailable; automatic retry stopped"));
                return false;
            }
        };
        self.backend.discard_step_output(&turn.run_id, text, reasoning);
        turn.safety_retries = k;
        self.safety_retry_count = k;
        self.push_note(turn, "safety_block", notice.into());
        turn.warn(SAFETY_RETRY_CODE, message);
        true
    }

    /// The classifier judges the whole window. Where the actor calls the tools, its next request leaves the refused step
    /// out. A client keeps the step in its conversation, so the next try needs a new window. `None`: there is none.
    async fn leave_refused_step(&mut self, turn: &mut ActiveTurn) -> Option<Leave> {
        let channel = self.backend.channel(&self.session_id, &turn.step_provider_id);
        let Some(channel) = channel.filter(|channel| channel.calls_tools_itself()) else {
            return Some(Leave::Step);
        };
        self.tower_engine.as_ref()?;
        if channel.window_mode(self.features.changes_window_in_turn()) == WindowMode::ClaudeSdk {
            self.backend.arm_safety_window_switch(&self.session_id);
            self.safety_switch_pending = true;
            return Some(Leave::Window);
        }
        match self.maybe_roll_over(turn, Boundary::Refused).await {
            Ok(changed) => self.safety_window_switched = changed,
            Err(error) => turn.notify("HANDOFF_PERSIST_ERROR", error.to_string()),
        }
        self.safety_window_switched.then_some(Leave::Window)
    }
}

/// What the next try after a refusal leaves behind.
enum Leave {
    /// The refused step.
    Step,
    /// The whole window.
    Window,
}
