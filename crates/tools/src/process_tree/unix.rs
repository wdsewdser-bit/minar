//! A command as the leader of a process group of its own.

use super::run::TimeLimit;
use super::*;
use crate::background::Member;
use std::io::Read;
use std::process::Command;
use std::sync::Mutex;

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
/// Most commands end within a second. For the others an answer 50 ms late is soon enough.
const LONG_WAIT_POLL: Duration = Duration::from_millis(50);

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

    /// How many processes of the group still run.
    pub fn active_process_count(&self) -> io::Result<u32> {
        let pgid = self.0.lock().unwrap_or_else(|e| e.into_inner()).pgid;
        pgid.map_or(Ok(0), |pgid| Ok(crate::background::group_members(pgid as u32, false)?.len() as u32))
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

pub(crate) fn spawn_tree_with_hooks(cmd: &mut Command, hooks: &ProcessControlHooks) -> io::Result<SpawnedTree> {
    spawn_tree(cmd, hooks, Arc::new(JobObject::new()?), false)
}

pub(crate) fn spawn_tree(
    cmd: &mut Command,
    _hooks: &ProcessControlHooks,
    job: Arc<JobObject>,
    _breakaway: bool,
) -> io::Result<SpawnedTree> {
    let child = spawn_in_job(cmd, &job)?;
    Ok(SpawnedTree { child, job: Some(job), warning: None })
}

pub fn terminate_process_tree_toolhelp(root_pid: u32, _exit_code: u32, deadline: Instant) -> bool {
    let Ok(pgid) = c_int::try_from(root_pid) else { return false };
    pgid > 0 && signal_group(pgid, SIGKILL).is_ok() && wait_group_empty(pgid, deadline)
}

pub fn is_process_alive(pid: u32) -> bool {
    crate::background::read_stat(pid).is_ok_and(|stat| stat.live)
}

/// Waits until the command has ended, its time is over or it is cancelled.
pub(crate) fn wait_for_end(
    child: &mut Child,
    _job: Option<&Arc<JobObject>>,
    limit: &TimeLimit,
    cancel: &CancelToken,
) -> io::Result<ProcessTreeStatus> {
    loop {
        if cancel.is_cancelled() {
            return Ok(ProcessTreeStatus::Cancelled);
        }
        // The time is read first: a command that has ended is complete, however late this thread is.
        let left = limit.left();
        match child.try_wait() {
            Ok(Some(_)) => return Ok(ProcessTreeStatus::Completed),
            Ok(None) if !left.is_zero() => {
                let poll = if limit.elapsed() < Duration::from_secs(1) { WAIT_POLL } else { LONG_WAIT_POLL };
                std::thread::sleep(poll.min(left));
            }
            Ok(None) | Err(_) => return Ok(ProcessTreeStatus::TimedOut),
        }
    }
}
