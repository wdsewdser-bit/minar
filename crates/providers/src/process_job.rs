//! 桥接子进程 Job Object 兜底（W14 r1 第 6 项）
//! Kill-on-close Job Object guard for bridge child processes.
//!
//! Windows 上所有桥接子进程（agy / node MCP 及其全部子孙）都被放进同一个
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object：即使服务被强杀、Tokio runtime
//! 直接被丢弃（不会执行 `taskkill`），操作系统在进程终止时关闭 Job 句柄，
//! 仍会连带终止整棵进程树，杜绝残留进程。

use std::process::{Child, Command};

#[cfg(windows)]
use std::sync::{Arc, OnceLock};

#[cfg(windows)]
fn shared_job() -> Option<Arc<harness_tools::JobObject>> {
    static JOB: OnceLock<Option<Arc<harness_tools::JobObject>>> = OnceLock::new();
    JOB.get_or_init(|| match harness_tools::JobObject::new() {
        Ok(job) => Some(Arc::new(job)),
        Err(e) => {
            eprintln!("warning: failed to create kill-on-close job object: {e}");
            None
        }
    })
    .clone()
}

/// 在共享 Job Object 内启动子进程；Job 不可用（或分配失败）时退化为普通无窗口启动。
/// Spawn a child inside the shared kill-on-close Job Object, degrading to a plain hidden spawn.
pub(crate) fn spawn_child(build: impl Fn() -> Command) -> std::io::Result<Child> {
    #[cfg(windows)]
    {
        if let Some(job) = shared_job() {
            let mut cmd = build();
            match harness_tools::spawn_in_job(&mut cmd, &job) {
                Ok(child) => return Ok(child),
                Err(e) => eprintln!(
                    "warning: process job assignment failed, falling back to plain spawn: {e}"
                ),
            }
        }
        build().spawn()
    }
    #[cfg(not(windows))]
    {
        build().spawn()
    }
}

/// Keeper-owned trees must not escape the keeper's Windows Job.
pub(crate) fn spawn_child_required(build: impl Fn() -> Command) -> std::io::Result<Child> {
    #[cfg(windows)]
    {
        let job =
            shared_job().ok_or_else(|| std::io::Error::other("keeper Job Object unavailable"))?;
        harness_tools::spawn_in_job(&mut build(), &job)
    }
    #[cfg(not(windows))]
    {
        build().spawn()
    }
}
