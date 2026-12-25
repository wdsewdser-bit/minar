//! Runs a command together with everything it starts: a Job Object on Windows (or, when that is refused, the process
//! list), a process group elsewhere. The time to clean up is limited; what is left then goes to a thread in the background.

use harness_types::{Clock, SystemClock};
use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::jobs::CancelToken;

mod output;
#[cfg(not(windows))]
mod unix;
#[cfg(windows)]
mod windows;

pub use output::{decode_raw_output, DecodedOutput};
use output::{read_output, OutputPipe, OPEN_PIPE_LIMIT, PIPE_POLL, STOP_READING_LIMIT};

#[cfg(windows)]
pub use windows::read_available;
#[cfg(windows)]
pub use windows::{
    is_process_alive, run_command_in_job, spawn_in_job, spawn_tree_with_hooks, terminate_process_tree_toolhelp,
    JobObject,
};
#[cfg(windows)]
pub(crate) use windows::{process_creation_time, spawn_in_job_with_breakaway};

#[cfg(windows)]
pub(crate) use windows::{
    bounded_wait_child, open_process_sync_handle, spawn_reaper_thread, wait_process_or_stop_event, WinEvent,
};

#[cfg(not(windows))]
pub use unix::read_available;
#[cfg(not(windows))]
pub(crate) use unix::{bounded_wait_child, join_until, spawn_reaper_thread};

#[cfg(not(windows))]
pub use unix::{
    is_process_alive, run_command_in_job, spawn_in_job, spawn_tree_with_hooks, terminate_process_tree_toolhelp,
    JobObject,
};

/// 默认单次命令输出最大捕获字节数（4 MiB），超出部分丢弃但继续排空管道防止死锁。
/// Default per-stream capture limit (4 MiB); excess bytes are drained without blocking the child.
pub const DEFAULT_MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// 默认清理阶段硬上限（1.5 秒），超时后转交后台回收线程并返回 cleanup_incomplete=true。
/// Default hard deadline for cleanup phase (1.5s); hands off to background reaper on overrun.
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_millis(1500);

/// Added when a tree was ended by walking the process list, not by its job object.
pub(crate) const UNTRACKED_DESCENDANTS: &str =
    "ToolHelp fallback: detached descendants could not be tracked and may still run";

/// 可注入的 Windows Job Object 加入接口（用于测试模拟父 Job 限制导致加入失败时的降级路径）。
/// Injectable Job Object assignment trait (enables testing fallback when nested-job assignment fails).
pub trait JobAssigner: Send + Sync {
    fn assign_process(&self, job: &JobObject, process_handle: usize, pid: u32) -> io::Result<()>;
}

/// 默认系统 Job Object 加入实现 / Default OS Job Object assigner.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemJobAssigner;

/// Lets a child run that was created suspended. Tests inject one that fails.
pub trait ThreadResumer: Send + Sync {
    fn resume_threads(&self, process_handle: usize) -> io::Result<()>;
}

/// The resumer that asks the system.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemThreadResumer;

/// 进程启动控制钩子（可注入自定义 JobAssigner、ThreadResumer 与 Clock）/ Process spawn hooks.
#[derive(Clone)]
pub struct ProcessControlHooks {
    pub job_assigner: Arc<dyn JobAssigner>,
    pub thread_resumer: Arc<dyn ThreadResumer>,
    pub clock: Arc<dyn Clock>,
}

impl Default for ProcessControlHooks {
    fn default() -> Self {
        Self {
            job_assigner: Arc::new(SystemJobAssigner),
            thread_resumer: Arc::new(SystemThreadResumer),
            clock: Arc::new(SystemClock),
        }
    }
}

impl std::fmt::Debug for ProcessControlHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessControlHooks").finish()
    }
}

/// 进程树启动结果：正常绑入 Job Object，或降级为 ToolHelp 按父 PID 递归管理并附带告警。
/// Result of spawning a child into a process-tree supervisor (Job Object or ToolHelp fallback).
pub enum SpawnTreeOutcome {
    InJob { child: Child, job: Arc<JobObject> },
    DegradedToolHelp { child: Child, warning: String },
}

/// 进程树执行结束状态 / Terminal execution status of a managed process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessTreeStatus {
    Completed,
    TimedOut,
    Cancelled,
}

/// 进程树执行配置 / Configuration for running a command inside an isolated process tree.
#[derive(Clone, Debug)]
pub struct ProcessTreeRunConfig {
    pub timeout: Duration,
    /// 可选绝对截止时间；若提供则优先使用该绝对时间点 / Optional absolute deadline.
    pub deadline: Option<Instant>,
    /// 清理阶段（等待退出、读线程、取消 I/O）的硬时间上限 / Hard deadline for cleanup phase.
    pub cleanup_timeout: Duration,
    pub max_capture_bytes: usize,
    pub stdin_bytes: Option<Vec<u8>>,
    pub hooks: ProcessControlHooks,
    /// Present only for shell calls whose descendants may outlive the command.
    pub background: Option<crate::BackgroundOwner>,
}

impl Default for ProcessTreeRunConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            deadline: None,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            max_capture_bytes: DEFAULT_MAX_CAPTURE_BYTES,
            stdin_bytes: None,
            hooks: ProcessControlHooks::default(),
            background: None,
        }
    }
}

/// 进程树执行结果 / Outcome of a bounded-timeout, cancellable process-tree invocation.
#[derive(Clone, Debug)]
pub struct ProcessTreeOutcome {
    pub status: ProcessTreeStatus,
    pub exit_code: Option<i32>,
    pub exit_status: Option<ExitStatus>,
    pub stdout: DecodedOutput,
    pub stderr: DecodedOutput,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cleanup_incomplete: bool,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
    pub root_pid: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread that wakes up late (a busy machine) must not turn a finished command into one that was cut off.
    #[test]
    fn a_command_that_has_ended_is_complete_even_after_the_deadline() {
        let mut command = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
        command.args([if cfg!(windows) { "/c" } else { "-c" }, "exit 7"]);
        let config = ProcessTreeRunConfig { timeout: Duration::from_secs(1), ..Default::default() };
        let look_late = |pid: u32| {
            while is_process_alive(pid) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_secs(1));
        };
        let outcome = run_command_in_job(command, config, &CancelToken::new(), Some(&look_late)).unwrap();
        assert_eq!((outcome.status, outcome.exit_code), (ProcessTreeStatus::Completed, Some(7)));
    }
}
