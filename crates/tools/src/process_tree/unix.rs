//! A command as the leader of a process group of its own.

use super::*;
use crate::background::Member;

use std::os::raw::c_int;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

// POSIX process-group calls; use the existing C runtime rather than a new dependency.
#[cfg(unix)]
extern "C" {
    fn setsid() -> c_int;
    fn killpg(pgrp: c_int, sig: c_int) -> c_int;
}
// SIGKILL and ESRCH have these values on the supported Unix systems.
const SIGKILL: c_int = 9;
const ESRCH: c_int = 3;
const WAIT_POLL: Duration = Duration::from_millis(5);

#[derive(Default)]
struct GroupState {
    pgid: Option<c_int>,
    terminated: bool,
    leader: Option<Member>,
    left_running: bool,
}

pub struct JobObject(Mutex<GroupState>);

impl JobObject {
    pub fn new() -> io::Result<Self> {
        Ok(Self(Mutex::new(GroupState::default())))
    }

    pub fn retention_candidate() -> io::Result<Self> {
        Self::new()
    }

    /// A group that somebody else has started. Dropping this does not end it.
    pub(crate) fn existing(pgid: c_int) -> Self {
        Self(Mutex::new(GroupState { pgid: Some(pgid), left_running: true, ..GroupState::default() }))
    }

    /// The first process of the group, as it was at its start.
    pub(crate) fn leader(&self) -> Option<Member> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).leader
    }

    /// Dropping the group no longer ends it.
    pub(crate) fn leave_running(&self) -> io::Result<()> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).left_running = true;
        Ok(())
    }

    pub fn terminate(&self, _exit_code: u32) -> io::Result<()> {
        let mut group = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pgid) = group.pgid.filter(|_| !group.terminated) {
            signal_group(pgid, SIGKILL)?;
            group.terminated = true;
        }
        Ok(())
    }

    pub fn wait_until_empty(&self, timeout: Duration) -> bool {
        self.wait_until_empty_deadline(Instant::now() + timeout)
    }

    pub fn wait_until_empty_deadline(&self, deadline: Instant) -> bool {
        let pgid = self.0.lock().unwrap_or_else(|e| e.into_inner()).pgid;
        pgid.is_none_or(|pgid| wait_group_empty(pgid, deadline))
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        if !self.0.get_mut().unwrap_or_else(|e| e.into_inner()).left_running {
            let _ = self.terminate(1);
        }
    }
}

fn signal_group(pgid: c_int, signal: c_int) -> io::Result<()> {
    debug_assert!(pgid > 0);
    #[cfg(unix)]
    {
        // SAFETY: pgid is positive and identifies the isolated session's process group.
        if unsafe { killpg(pgid, signal) } == -1 {
            let err = io::Error::last_os_error();
            // macOS refuses a signal to a group in which only zombies are left.
            let ended = || crate::background::group_members(pgid as u32, false).is_ok_and(|all| all.is_empty());
            if err.raw_os_error() != Some(ESRCH) && !ended() {
                return Err(err);
            }
        }
    }
    Ok(())
}

pub fn read_available(pipe: &mut (impl Read + std::os::fd::AsRawFd), buf: &mut [u8]) -> io::Result<Option<usize>> {
    use std::os::raw::c_short;
    #[cfg(target_os = "linux")]
    type PipeCount = std::os::raw::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type PipeCount = std::os::raw::c_uint;
    const POLLIN: c_short = 1;
    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: PipeCount, timeout: c_int) -> c_int;
    }
    let mut fd = PollFd { fd: pipe.as_raw_fd(), events: POLLIN, revents: 0 };
    // SAFETY: fd is a valid pollfd for the duration of this call. With a single reader,
    // readiness (including HUP) cannot be consumed by another read on this pipe.
    match unsafe { poll(&mut fd, 1, 0) } {
        0 => Ok(None),
        -1 => match io::Error::last_os_error() {
            err if err.kind() == io::ErrorKind::Interrupted => Ok(None),
            err => Err(err),
        },
        _ => pipe.read(buf).map(Some),
    }
}

struct OutputReader {
    thread: JoinHandle<()>,
    capture: Arc<Mutex<crate::output_limit::Capture>>,
}

impl OutputReader {
    fn spawn(
        pipe: impl Read + std::os::fd::AsRawFd + Send + 'static,
        config: &ProcessTreeRunConfig,
        cancelled: &Arc<AtomicBool>,
        progress: Option<crate::jobs::JobOutputTail>,
    ) -> Self {
        let (poll, max_bytes) = (config.background.is_some(), config.max_capture_bytes);
        let capture = Arc::new(Mutex::new(crate::output_limit::Capture::default()));
        let (sink, cancelled) = (Arc::clone(&capture), Arc::clone(cancelled));
        let thread = std::thread::spawn(move || {
            read_output(&mut OutputPipe::new(pipe, &cancelled, poll), max_bytes, progress, &sink)
        });
        Self { thread, capture }
    }
}

fn wait_group_empty(pgid: c_int, deadline: Instant) -> bool {
    #[cfg(unix)]
    loop {
        // SAFETY: signal zero only queries the group. Its number stays in use while a zombie is left.
        if unsafe { killpg(pgid, 0) } == -1 && io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
            return true;
        }
        if crate::background::group_members(pgid as u32, false).is_ok_and(|members| members.is_empty()) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(WAIT_POLL.min(remaining));
    }
    #[cfg(not(unix))]
    true
}

pub(crate) fn bounded_wait_child(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().ok()? {
            return Some(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(WAIT_POLL.min(remaining));
    }
}

pub(crate) fn join_until<T>(thread: JoinHandle<T>, deadline: Instant) -> Option<T> {
    while !thread.is_finished() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        std::thread::sleep(WAIT_POLL.min(remaining));
    }
    thread.join().ok()
}

pub(crate) fn spawn_reaper_thread(
    child: Option<Child>,
    job: Option<Arc<JobObject>>,
    _stdout_pipe: Option<JoinHandle<()>>,
    _stderr_pipe: Option<JoinHandle<()>>,
    root_pid: u32,
) {
    let _ = std::thread::Builder::new().name("harness-process-reaper".to_owned()).spawn(move || {
        if let Some(job) = job {
            let _ = job.terminate(1);
        } else if let Ok(pgid) = c_int::try_from(root_pid) {
            if pgid > 0 {
                let _ = signal_group(pgid, SIGKILL);
            }
        }
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    });
}

impl JobAssigner for SystemJobAssigner {
    fn assign_process(&self, _job: &JobObject, _process_handle: usize, _pid: u32) -> io::Result<()> {
        Ok(())
    }
}

impl ThreadResumer for SystemThreadResumer {
    fn resume_threads(&self, _process_handle: usize) -> io::Result<()> {
        Ok(())
    }
}

pub fn spawn_in_job(cmd: &mut Command, job: &JobObject) -> io::Result<Child> {
    let mut group = job.0.lock().unwrap_or_else(|e| e.into_inner());
    if group.pgid.is_some() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "process group already started"));
    }
    #[cfg(unix)]
    // SAFETY: this child-side hook only invokes the async-signal-safe setsid and checks errno.
    unsafe {
        cmd.pre_exec(|| if setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    let child = cmd.spawn()?;
    group.pgid = Some(child.id() as c_int);
    // Its PID cannot be used again before the caller has waited for it, even if it has exited already.
    let pid = child.id();
    group.leader = crate::background::read_stat(pid).ok().map(|stat| Member { pid, start: stat.start });
    Ok(child)
}

pub fn spawn_tree_with_hooks(cmd: &mut Command, _hooks: &ProcessControlHooks) -> io::Result<SpawnTreeOutcome> {
    let job = Arc::new(JobObject::new()?);
    let child = spawn_in_job(cmd, &job)?;
    Ok(SpawnTreeOutcome::InJob { child, job })
}

pub fn terminate_process_tree_toolhelp(root_pid: u32, _exit_code: u32, deadline: Instant) -> bool {
    let Ok(pgid) = c_int::try_from(root_pid) else { return false };
    pgid > 0 && signal_group(pgid, SIGKILL).is_ok() && wait_group_empty(pgid, deadline)
}

pub fn is_process_alive(pid: u32) -> bool {
    crate::background::read_stat(pid).is_ok_and(|stat| stat.live)
}

pub fn run_command_in_job(
    mut cmd: Command,
    mut config: ProcessTreeRunConfig,
    cancel: &CancelToken,
    on_pid: Option<&dyn Fn(u32)>,
) -> io::Result<ProcessTreeOutcome> {
    let started = Instant::now();
    let deadline = config.deadline.unwrap_or_else(|| started + config.timeout);
    let _job_execution = cancel.start_job_execution(deadline);
    if cancel.is_cancelled() {
        return Ok(ProcessTreeOutcome {
            status: ProcessTreeStatus::Cancelled,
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
        });
    }
    if Instant::now() >= deadline {
        return Ok(ProcessTreeOutcome {
            status: ProcessTreeStatus::TimedOut,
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
        });
    }
    if config.stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let job = Arc::new(JobObject::new()?);
    let mut child = spawn_in_job(&mut cmd, &job)?;
    let root_pid = child.id();
    if let Some(cb) = on_pid {
        cb(root_pid);
    }

    if let Some(bytes) = config.stdin_bytes.take() {
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }
    }
    let max_bytes = config.max_capture_bytes;
    let cancelled = Arc::new(AtomicBool::new(false));
    let progress = || cancel.job_output.clone();
    let stdout = child.stdout.take().map(|pipe| OutputReader::spawn(pipe, &config, &cancelled, progress()));
    let stderr = child.stderr.take().map(|pipe| OutputReader::spawn(pipe, &config, &cancelled, progress()));

    let (mut status, mut exit_status) = loop {
        if cancel.is_cancelled() {
            break (ProcessTreeStatus::Cancelled, None);
        }
        // The time is read first: a command that has ended is complete, however late this thread is.
        let expired = Instant::now() >= deadline;
        match child.try_wait() {
            Ok(Some(st)) => break (ProcessTreeStatus::Completed, Some(st)),
            Ok(None) if !expired => {
                std::thread::sleep(WAIT_POLL.min(deadline.saturating_duration_since(Instant::now())))
            }
            Ok(None) | Err(_) => break (ProcessTreeStatus::TimedOut, None),
        }
    };
    let keeping = config.background.is_some() && status == ProcessTreeStatus::Completed;
    let cleanup_started = Instant::now();
    let mut cleanup_deadline =
        cleanup_started + if keeping { config.cleanup_timeout.min(OPEN_PIPE_LIMIT) } else { config.cleanup_timeout };
    let mut cleanup_incomplete = !keeping && job.terminate(1).is_err();
    let mut reaper_needed = false;
    if exit_status.is_none() {
        let _ = child.kill();
        reaper_needed = bounded_wait_child(&mut child, cleanup_deadline).is_none();
        cleanup_incomplete |= reaper_needed;
    }

    if keeping {
        let pending = || [&stdout, &stderr].into_iter().flatten().any(|reader| !reader.thread.is_finished());
        while pending() && !cancel.is_cancelled() {
            let remaining = cleanup_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // With nobody left to hold the pipes open, the rest of the output only has to be read.
                let later = cleanup_started + config.cleanup_timeout;
                if cleanup_deadline == later || !job.wait_until_empty(Duration::ZERO) {
                    break;
                }
                cleanup_deadline = later;
            }
            std::thread::sleep(WAIT_POLL.min(remaining));
        }
        if pending() {
            // Stop reading without killing the processes that still have the write ends open.
            cancelled.store(true, Ordering::Release);
            cleanup_deadline = Instant::now() + STOP_READING_LIMIT;
        }
    }

    let mut collect = |reader: Option<OutputReader>| {
        let Some(OutputReader { thread, capture }) = reader else { return (Vec::new(), false) };
        let stuck = join_until(thread, cleanup_deadline).is_none();
        if stuck {
            cleanup_incomplete = true;
            cancelled.store(true, Ordering::Release);
        }
        let (data, truncated) = std::mem::take(&mut *capture.lock().unwrap()).finish(max_bytes);
        (data, truncated || stuck)
    };
    let (raw_stdout, stdout_truncated) = collect(stdout);
    let (raw_stderr, stderr_truncated) = collect(stderr);
    let mut warnings = Vec::new();
    if keeping {
        if !cancel.is_cancelled() {
            if let Some(owner) = &config.background {
                if let Err(error) = owner.retain_child(&job, &child) {
                    warnings.push(format!("background group could not be retained: {error}"));
                }
            }
        }
        if cancel.is_cancelled() {
            status = ProcessTreeStatus::Cancelled;
            exit_status = None;
            cleanup_incomplete |= job.terminate(1).is_err();
        }
    }
    if cleanup_incomplete {
        warnings.push("process-tree cleanup incomplete before deadline".to_owned());
    }
    if reaper_needed {
        spawn_reaper_thread(Some(child), Some(job), None, None, root_pid);
    }
    let exit_code = exit_status.and_then(|s| s.code());

    Ok(ProcessTreeOutcome {
        status,
        exit_code,
        exit_status,
        stdout: decode_raw_output(&raw_stdout),
        stderr: decode_raw_output(&raw_stderr),
        stdout_truncated,
        stderr_truncated,
        cleanup_incomplete,
        warnings,
        duration_ms: started.elapsed().as_millis() as u64,
        root_pid,
    })
}
