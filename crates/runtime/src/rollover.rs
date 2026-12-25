//! Subagent rollovers are checkpoints, not a budget to spend.
//! Continue while windows progress; interrupt on a stall or the hard cap.

/// Stable prefix telling an interruption from a failure.
pub const ROLLOVER_PAUSE_PREFIX: &str = "Stopped by the program, not finished";
/// Consecutive windows without progress that interrupt a subagent.
pub const ROLLOVER_STALL_WINDOWS: u64 = 2;

/// A subagent ended its turn because it expected a new window, and none came.
pub fn lost_window_message(reason: &str) -> String {
    format!("{ROLLOVER_PAUSE_PREFIX}: the subagent asked for a new window and ended its turn, but the window did not come ({reason}). Resume it to go on")
}

pub fn rollover_pause_message(rollovers: u64, limit: u64) -> String {
    if rollovers >= limit {
        format!("{ROLLOVER_PAUSE_PREFIX}: the subagent has used up its windows ({limit}). The main agent decides whether to allow more, to change the approach or to stop")
    } else {
        format!("{ROLLOVER_PAUSE_PREFIX}: the subagent recorded no progress in {ROLLOVER_STALL_WINDOWS} windows in a row ({rollovers} window changes so far). The main agent decides whether to change the approach, to allow more or to stop")
    }
}
