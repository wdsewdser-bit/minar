//! Subagent rollovers are checkpoints, not a budget to spend.
//! Continue while windows progress; interrupt on a stall or the hard cap.

/// Stable prefix telling an interruption from a failure.
pub const ROLLOVER_PAUSE_PREFIX: &str = "Stopped by the program, not finished";
/// The same prefix before 1.0: a subagent may end in the older version and be settled in this one.
const OLDER_PAUSE_PREFIX: &str = "被程序中断，不是做完了";
/// Consecutive windows without progress that interrupt a subagent.
pub const ROLLOVER_STALL_WINDOWS: u64 = 2;

/// The words of an interruption in an error, without the type of the error in front of them.
pub fn rollover_pause(error: &str) -> Option<&str> {
    [ROLLOVER_PAUSE_PREFIX, OLDER_PAUSE_PREFIX].iter().find_map(|prefix| error.find(prefix)).map(|at| &error[at..])
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interruption_is_known_in_the_words_of_both_versions() {
        let now = lost_window_message("busy");
        assert_eq!(rollover_pause(&format!("transport error: {now}")), Some(now.as_str()));
        let before = "被程序中断，不是做完了：子代理换窗预算已用尽（12 次）";
        assert_eq!(rollover_pause(&format!("transport error: {before}")), Some(before));
        assert_eq!(rollover_pause("transport error: 502"), None);
    }
}
