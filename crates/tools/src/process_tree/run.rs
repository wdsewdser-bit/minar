//! One command from its start to the collected output, the same on every platform.

use std::io::Write;
use std::process::{Command, Stdio};

use super::output::{OutputReaders, OPEN_PIPE_LIMIT};
use super::*;
use crate::process_guard::{kill_child_bounded, terminate_tree};

/// When the time of a command is over, by the real clock or by one that a test moves by hand.
pub(super) struct TimeLimit {
    pub(super) clock: Arc<dyn Clock>,
    started: Instant,
    started_ms: u64,
    pub(super) deadline: Instant,
}

impl TimeLimit {
    fn new(config: &ProcessTreeRunConfig) -> Self {
        let clock = Arc::clone(&config.hooks.clock);
        let started = Instant::now();
        let deadline = config.deadline.unwrap_or_else(|| started + config.timeout);
        Self { started_ms: clock.monotonic_ms(), clock, started, deadline }
    }

    pub(super) fn elapsed(&self) -> Duration {
        if self.clock.is_manual() {
            Duration::from_millis(self.clock.monotonic_ms().saturating_sub(self.started_ms))
        } else {
            self.started.elapsed()
        }
    }

    pub(super) fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(self.started + self.elapsed())
    }
}

/// Runs `cmd` until it ends, its time is over or it is cancelled, and ends whatever it has started, except what a
/// `background` owner may keep. The time for cleaning up is limited; the rest of it goes on in the background.
pub fn run_command_in_job(
    mut cmd: Command,
    mut config: ProcessTreeRunConfig,
    cancel: &CancelToken,
    on_pid: Option<&dyn Fn(u32)>,
) -> io::Result<ProcessTreeOutcome> {
    let limit = TimeLimit::new(&config);
    let _job_execution = cancel.start_job_execution(limit.deadline);
    if cancel.is_cancelled() {
        return Ok(ProcessTreeOutcome::not_started(ProcessTreeStatus::Cancelled));
    }
    if limit.left().is_zero() {
        return Ok(ProcessTreeOutcome::not_started(ProcessTreeStatus::TimedOut));
    }

    cmd.stdin(if config.stdin_bytes.is_some() { Stdio::piped() } else { Stdio::null() });
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let tree = match &config.background {
        Some(owner) => {
            spawn_tree(&mut cmd, &config.hooks, Arc::new(JobObject::retention_candidate()?), owner.breakaway)?
        }
        None => spawn_tree_with_hooks(&mut cmd, &config.hooks)?,
    };
    let SpawnedTree { mut child, mut job, warning } = tree;
    let mut warnings = Vec::from_iter(warning);
    // Without a job, descendants that have detached themselves are not found: that is never a complete cleanup.
    let untracked = job.is_none();
    let root_pid = child.id();
    if let Some(report) = on_pid {
        report(root_pid);
    }
    if let (Some(bytes), Some(mut stdin)) = (config.stdin_bytes.take(), child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let readers =
        OutputReaders::of(&mut child, config.max_capture_bytes, config.background.is_some(), cancel.job_output.clone());

    let mut status = wait_for_end(&mut child, job.as_ref(), &limit, cancel)?;

    // From here on nothing waits without a limit.
    let keeping = config.background.is_some() && status == ProcessTreeStatus::Completed;
    let cleanup_started = Instant::now();
    let cleanup_deadline =
        cleanup_started + if keeping { config.cleanup_timeout.min(OPEN_PIPE_LIMIT) } else { config.cleanup_timeout };
    let mut exit_status = None;
    let mut clean = if status == ProcessTreeStatus::Completed {
        exit_status = bounded_wait_child(&mut child, cleanup_deadline);
        exit_status.is_some() && (keeping || terminate_tree(job.as_deref(), root_pid, 0, cleanup_deadline))
    } else {
        let tree_ended = terminate_tree(job.as_deref(), root_pid, 1, cleanup_deadline);
        kill_child_bounded(&mut child, cleanup_deadline) && tree_ended
    };

    // With nobody left to hold the pipes open, the rest of the output only has to be read.
    let more_time = || {
        let nobody_left = job.as_ref().is_some_and(|job| job.wait_until_empty(Duration::ZERO));
        (keeping && nobody_left).then_some(cleanup_started + config.cleanup_timeout)
    };
    let (stdout, stderr, reader_stuck) = readers.collect(cleanup_deadline, more_time);

    if keeping && cancel.is_cancelled() {
        status = ProcessTreeStatus::Cancelled;
        exit_status = None;
        clean &= terminate_tree(job.as_deref(), root_pid, 1, Instant::now() + config.cleanup_timeout);
    } else if keeping {
        if let (Some(owner), Some(group)) = (&config.background, &job) {
            match owner.retain_child(group, &child) {
                Ok(()) => job = None,
                Err(error) => warnings.push(format!("background group could not be retained: {error}")),
            }
        }
    }

    if !clean || reader_stuck {
        warnings.push("process-tree cleanup incomplete before deadline; handed off to background reaper".to_owned());
    }
    if !clean {
        spawn_reaper_thread(
            Some(child),
            job,
            if status == ProcessTreeStatus::Completed && keeping { 0 } else { root_pid },
        );
    }
    if untracked {
        warnings.push(UNTRACKED_DESCENDANTS.to_owned());
    }
    if let Some(by_signal) = exit_status.filter(|status| status.code().is_none()) {
        warnings.push(format!("the command was ended by {by_signal}"));
    }
    Ok(ProcessTreeOutcome {
        status,
        exit_code: exit_status.and_then(harness_process::exit_code),
        exit_status,
        stdout: stdout.text,
        stderr: stderr.text,
        stdout_truncated: stdout.truncated,
        stderr_truncated: stderr.truncated,
        cleanup_incomplete: !clean || reader_stuck || untracked,
        warnings,
        duration_ms: limit.elapsed().as_millis() as u64,
        root_pid,
    })
}

/// Goes on with a cleanup that took too long, on a thread of its own.
pub(crate) fn spawn_reaper_thread(child: Option<Child>, job: Option<Arc<JobObject>>, root_pid: u32) {
    let _ = std::thread::Builder::new().name("harness-process-reaper".to_owned()).spawn(move || {
        if job.is_some() || root_pid != 0 {
            terminate_tree(job.as_deref(), root_pid, 1, Instant::now() + Duration::from_secs(5));
        }
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    });
}

/// The result of a thread that ends by `deadline`.
pub(crate) fn join_until<T>(thread: JoinHandle<T>, deadline: Instant) -> Option<T> {
    while !thread.is_finished() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        std::thread::sleep(left.min(Duration::from_millis(5)));
    }
    thread.join().ok()
}
