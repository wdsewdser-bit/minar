//! Subagent rollovers are checkpoints, not a budget to spend.
//! Continue while windows progress; interrupt on a stall or the hard cap.

/// Stable prefix telling an interruption from a failure.
pub const ROLLOVER_PAUSE_PREFIX: &str = "被程序中断，不是做完了";
/// Consecutive windows without progress that interrupt a subagent.
pub const ROLLOVER_STALL_WINDOWS: u64 = 2;

/// A subagent ended its turn because it expected a new window, and none came.
pub fn lost_window_message(reason: &str) -> String {
    format!("{ROLLOVER_PAUSE_PREFIX}：子代理要求换新窗口后结束了这一轮，但窗口没有换成（{reason}）；任务未完成，续派它即可接着做")
}

pub fn rollover_pause_message(rollovers: u64, limit: u64) -> String {
    if rollovers >= limit {
        format!("{ROLLOVER_PAUSE_PREFIX}：子代理换窗预算已用尽（{limit} 次）；任务未完成，由主代理决定追加、换法或停止")
    } else {
        format!("{ROLLOVER_PAUSE_PREFIX}：子代理连续 {ROLLOVER_STALL_WINDOWS} 个窗口没有记录到进展（已换窗 {rollovers} 次）；任务未完成，由主代理决定换法、追加或停止")
    }
}
