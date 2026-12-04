//! 子代理换窗是检查点而非预算 / Subagent rollovers are checkpoints, not a budget to spend.
//! 有进展就继续换窗；连续无进展或到硬上限才中断 / Continue while windows progress; interrupt on a stall or the hard cap.

/// 中断原因的固定前缀，服务端据此区分“被中断”和“失败” / Stable prefix telling an interruption from a failure.
pub const ROLLOVER_PAUSE_PREFIX: &str = "被程序中断，不是做完了";
/// 连续这么多个无进展窗口就中断 / Consecutive windows without progress that interrupt a subagent.
pub const ROLLOVER_STALL_WINDOWS: u64 = 2;

pub fn rollover_pause_message(rollovers: u64, limit: u64) -> String {
    if rollovers >= limit {
        format!("{ROLLOVER_PAUSE_PREFIX}：子代理换窗预算已用尽（{limit} 次）；任务未完成，由主代理决定追加、换法或停止")
    } else {
        format!("{ROLLOVER_PAUSE_PREFIX}：子代理连续 {ROLLOVER_STALL_WINDOWS} 个窗口没有记录到进展（已换窗 {rollovers} 次）；任务未完成，由主代理决定换法、追加或停止")
    }
}
