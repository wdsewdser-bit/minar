//! What happens when the provider's safety classifier blocks a reply.

use super::window::Boundary;
use super::*;
use harness_types::WindowMode;

pub(super) const SAFETY_RETRY_CODE: &str = "SAFETY_BLOCK_RETRY";
pub(super) const SAFETY_RETRY_EXHAUSTED_CODE: &str = "SAFETY_BLOCK_RETRY_EXHAUSTED";
pub(super) const SAFETY_BLOCK_NOTICE_WINDOW: &str = "The previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";
pub(super) const SAFETY_BLOCK_NOTICE_API: &str = "The previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";

/// What the filter saw, for a warning. Empty when it did not say.
fn category_note(category: Option<&str>) -> String {
    category.map_or_else(String::new, |name| format!(" (category: {name})"))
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
        let seen = category_note(category);
        if self.safety_window_switched {
            turn.warn(
                SAFETY_RETRY_EXHAUSTED_CODE,
                format!("Still blocked in the new window{seen}; stopped. Check the task or start a new session"),
            );
            return false;
        }
        if !self.auto_retry_safety_block || turn.cancel.is_cancelled() || !self.pending_turns.is_empty() {
            turn.warn("SAFETY_BLOCK_STOPPED", format!("The reply was blocked{seen}; it is not tried again"));
            return false;
        }
        let k = turn.safety_retries + 1;
        if turn.safety_retries >= MAX_SAFETY_RETRIES {
            turn.warn(
                SAFETY_RETRY_EXHAUSTED_CODE,
                format!("Blocked {k} times in a row{seen}; it is not tried again by itself"),
            );
            return false;
        }
        let (notice, message) = match self.leave_refused_step(turn).await {
            Some(Leave::Step) => (SAFETY_BLOCK_NOTICE_API, format!("The reply was blocked by the safety classifier{seen}; that step was dropped and is tried again (attempt {k})")),
            Some(Leave::Window) => (SAFETY_BLOCK_NOTICE_WINDOW, format!("The reply was blocked by the safety classifier{seen}; it is tried again in a new window (attempt {k})")),
            None => {
                turn.warn(SAFETY_RETRY_EXHAUSTED_CODE, format!("The reply was blocked by the safety classifier{seen}, and no new window can be opened; it is not tried again"));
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
