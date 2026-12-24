//! 桥接子进程 Job Object 兜底（W14 r1 第 6 项）
//! Kill-on-close Job Object guard for bridge child processes.
//!
//! Windows 上所有桥接子进程（agy / node MCP 及其全部子孙）都被放进同一个
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object：即使服务被强杀、Tokio runtime
//! 直接被丢弃（不会执行 `taskkill`），操作系统在进程终止时关闭 Job 句柄，
//! 仍会连带终止整棵进程树，杜绝残留进程。keeper 持有的 Claude 桥接各用独立 Job，
//! 停止时直接终止该 Job，不再启动 `taskkill`。

use std::process::{Child, Command};
use std::time::Duration;

#[cfg(windows)]
use std::sync::{Arc, OnceLock};

/// Until a model process has started and answered. Two seconds as a rule, but on a machine under full load it can take
/// half a minute, and to give up then fails the whole turn.
pub(crate) const START_LIMIT: Duration = Duration::from_secs(90);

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
                Err(e) => eprintln!("warning: process job assignment failed, falling back to plain spawn: {e}"),
            }
        }
        build().spawn()
    }
    #[cfg(not(windows))]
    {
        // `kill_process_tree` signals the process group, so every child must lead its own.
        let mut cmd = build();
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd.spawn()
    }
}

#[cfg(all(test, unix))]
#[test]
fn a_spawned_child_and_its_descendants_can_be_killed() {
    use std::io::Read;
    let mut child = spawn_child(|| {
        let mut cmd = harness_process::command("sh");
        cmd.args(["-c", "sleep 60 & echo ready; wait"]).stdout(std::process::Stdio::piped());
        cmd
    })
    .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut [0; 6]).unwrap();
    harness_process::kill_process_tree(child.id());
    assert!(!child.wait().unwrap().success());
    // EOF: the background sleep, which shares this pipe, is gone as well.
    assert_eq!(stdout.read_to_end(&mut Vec::new()).unwrap(), 0);
}

/// Each keeper-owned tree gets a kill-on-close Job of its own, so stopping one
/// bridge terminates exactly its tree in-process. `taskkill.exe` stalled for
/// 7–32 s under concurrent process load, holding up bridge_stop and hot switches.
#[cfg(windows)]
pub(crate) fn spawn_child_own_job(build: impl Fn() -> Command) -> std::io::Result<(Child, harness_tools::JobObject)> {
    let job = harness_tools::JobObject::new()?;
    let child = harness_tools::spawn_in_job(&mut build(), &job)?;
    Ok((child, job))
}
