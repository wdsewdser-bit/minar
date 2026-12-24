//! What happens when the provider's safety classifier blocks a reply.

use super::*;

pub(super) const SAFETY_RETRY_CODE: &str = "SAFETY_BLOCK_RETRY";
pub(super) const SAFETY_RETRY_EXHAUSTED_CODE: &str = "SAFETY_BLOCK_RETRY_EXHAUSTED";
pub(super) const SAFETY_BLOCK_NOTICE_WINDOW: &str = "上一次请求被提供方安全策略拦截，已切换到新窗口，请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";
pub(super) const SAFETY_BLOCK_NOTICE_API: &str = "上一次请求被提供方安全策略拦截，被拦的那一步已丢弃。请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Prepare a safety retry. The caller must discard the blocked output before launching the next step.
    /// `bridge_error`: the block surfaced as a transport error of the Claude bridge, whose classifier judges the whole
    /// native window, so the retry first moves to a fresh native window (the manual window-switch path).
    /// Otherwise (API refusal / content_filter) the blocked step is simply dropped from the next request.
    /// Continue the current turn, never restart it: completed tools stay in the API history or bridge ledger.
    pub(super) fn safety_retry_or_stop(&mut self, turn: &mut ActiveTurn, bridge_error: bool) -> bool {
        let stop = |turn: &mut ActiveTurn, code: &str, message: String| {
            turn.events.push(PersistentEvent::ProviderWarning { code: code.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: code.into(), message });
        };
        if self.safety_window_switched {
            stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "新窗口仍被拦截，已停止；建议检查任务内容或开新会话 / Still blocked in the new window; stopped. Review the task or start a new session".into());
            return false;
        }
        if !self.auto_retry_safety_block || turn.cancel.is_cancelled() || !self.pending_turns.is_empty() {
            stop(turn, "SAFETY_BLOCK_STOPPED", "回复被拦截，未自动重试。".into());
            return false;
        }
        if turn.safety_retries < MAX_SAFETY_RETRIES {
            let k = turn.safety_retries + 1;
            if bridge_error {
                let can_switch = self.features.enable_claude_in_turn_handoff
                    && self.features.enable_skeletal_handoff
                    && self.tower_engine.is_some();
                if !can_switch || !self.backend.arm_safety_window_switch(&self.session_id) {
                    stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "回复被安全分类器拦截，且当前无法切换新窗口，已停止自动重试 / Reply blocked by the safety classifier and a new window is unavailable; automatic retry stopped".into());
                    return false;
                }
                self.safety_switch_pending = true;
            }
            turn.safety_retries = k;
            self.safety_retry_count = k;
            let (notice, message) = if bridge_error {
                (SAFETY_BLOCK_NOTICE_WINDOW, format!("回复被安全分类器拦截，已切换新窗口后重试（第 {k} 次） / Reply blocked by the safety classifier; retrying in a new window (attempt {k})"))
            } else {
                (SAFETY_BLOCK_NOTICE_API, format!("回复被安全分类器拦截，已丢弃被拦步骤并重试（第 {k} 次） / Reply blocked by the safety classifier; blocked step dropped, retrying (attempt {k})"))
            };
            turn.messages.push(self.make_message(
                Role::User,
                vec![Block::HarnessNote { source: "safety_block".into(), text: notice.into() }],
                Provenance::CoreSynthetic,
            ));
            turn.events
                .push(PersistentEvent::ProviderWarning { code: SAFETY_RETRY_CODE.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: SAFETY_RETRY_CODE.into(), message });
            return true;
        }
        let n = turn.safety_retries + 1;
        stop(
            turn,
            SAFETY_RETRY_EXHAUSTED_CODE,
            format!("连续被拦截 {n} 次，已停止自动重试 / Blocked {n} times in a row; automatic retry stopped"),
        );
        false
    }
}
