//! Runs a command together with everything it starts: a Job Object on Windows (or, when that is refused, the process
//! list), a process group elsewhere. The time to clean up is limited; what is left then goes to a thread in the background.

use harness_types::{Clock, SystemClock};
use std::io;
use std::process::{Child, ExitStatus};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::jobs::CancelToken;

mod output;
mod run;
#[cfg(not(windows))]
mod unix;
#[cfg(windows)]
mod windows;

pub(crate) use output::PipeThread;
pub(crate) use output::{decode_raw_output, DecodedOutput};
pub use run::run_command_in_job;
pub(crate) use run::{join_until, spawn_reaper_thread};

#[cfg(not(windows))]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(crate) use platform::bounded_wait_child;
pub(crate) use platform::spawn_tree_with_hooks;
pub use platform::{is_process_alive, read_available, spawn_in_job, terminate_process_tree_toolhelp, JobObject};
use platform::{spawn_tree, wait_for_end};
#[cfg(windows)]
use windows::cancel_io;
#[cfg(windows)]
pub(crate) use windows::{process_creation_time, spawn_in_job_with_breakaway, wait_process_or_stop_event, WinEvent};

/// Default per-stream capture limit (4 MiB); excess bytes are drained without blocking the child.
pub(crate) const DEFAULT_MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// Default hard deadline for cleanup phase (1.5s); hands off to background reaper on overrun.
pub(crate) const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_millis(1500);

/// Added when a tree was ended by walking the process list, not by its job object.
pub(crate) const UNTRACKED_DESCENDANTS: &str =
    "ToolHelp fallback: detached descendants could not be tracked and may still run";

/// Injectable Job Object assignment trait (enables testing fallback when nested-job assignment fails).
pub trait JobAssigner: Send + Sync {
    fn assign_process(&self, job: &JobObject, process_handle: usize, pid: u32) -> io::Result<()>;
}

/// Default OS Job Object assigner.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemJobAssigner;

/// Lets a child run that was created suspended. Tests inject one that fails.
pub trait ThreadResumer: Send + Sync {
    fn resume_threads(&self, process_handle: usize) -> io::Result<()>;
}

/// The resumer that asks the system.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemThreadResumer;

/// Process spawn hooks.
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

/// A command that has started, and the group that ends with it. Only Windows may refuse the group, and says why.
pub(crate) struct SpawnedTree {
    pub(crate) child: Child,
    pub(crate) job: Option<Arc<JobObject>>,
    pub(crate) warning: Option<String>,
}

/// Terminal execution status of a managed process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessTreeStatus {
    Completed,
    TimedOut,
    Cancelled,
}

/// Configuration for running a command inside an isolated process tree.
#[derive(Clone, Debug)]
pub struct ProcessTreeRunConfig {
    pub timeout: Duration,
    /// Optional absolute deadline.
    pub deadline: Option<Instant>,
    /// Hard deadline for cleanup phase.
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

/// Outcome of a bounded-timeout, cancellable process-tree invocation.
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

impl ProcessTreeOutcome {
    /// Of a command whose time was over, or that was cancelled, before it began.
    fn not_started(status: ProcessTreeStatus) -> Self {
        Self {
            status,
            exit_code: None,
            exit_status: None,
            stdout: decode_raw_output(&[]),
            stderr: decode_raw_output(&[]),
            stdout_truncated: false,
            stderr_truncated: false,
            cleanup_incomplete: false,
            warnings: Vec::new(),
            duration_ms: 0,
            root_pid: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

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

    #[test]
    fn a_thread_is_waited_for_until_the_deadline() {
        let quick = std::thread::spawn(|| std::thread::sleep(Duration::from_millis(20)));
        assert!(join_until(quick, Instant::now() + Duration::from_secs(60)).is_some());
        let (_open, wait) = std::sync::mpsc::channel::<()>();
        let stuck = std::thread::spawn(move || wait.recv());
        assert!(join_until(stuck, Instant::now() + Duration::from_millis(20)).is_none());
    }
}
