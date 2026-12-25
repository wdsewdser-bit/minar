//! Starting a command inside its Job Object: it is created suspended, so that nothing of it runs outside.

use super::*;
use std::os::windows::io::AsRawHandle;
use std::process::Command;

use windows_sys::Win32::Foundation::{RtlNtStatusToDosError, HANDLE, NTSTATUS};
use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_SUSPENDED};

impl ThreadResumer for SystemThreadResumer {
    fn resume_threads(&self, process_handle: usize) -> io::Result<()> {
        resume_process(process_handle as HANDLE)
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtResumeProcess(process: HANDLE) -> NTSTATUS;
}

/// Lets a process run that was created suspended. `ResumeThread` needs the main thread, which std keeps to itself:
/// to find it takes a snapshot of all threads of the machine, a third of a second for each command on a busy one.
fn resume_process(process: HANDLE) -> io::Result<()> {
    let status = unsafe { NtResumeProcess(process) };
    if status < 0 {
        return Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32));
    }
    Ok(())
}

/// Starts `cmd` in a job of its own. When the system refuses that (a job around this process may forbid it), the command
/// still runs, and its tree is ended by the process list.
pub fn spawn_tree_with_hooks(cmd: &mut Command, hooks: &ProcessControlHooks) -> io::Result<SpawnTreeOutcome> {
    spawn_tree(cmd, hooks, Arc::new(JobObject::new()?), false)
}

pub(crate) fn spawn_tree(
    cmd: &mut Command,
    hooks: &ProcessControlHooks,
    job: Arc<JobObject>,
    breakaway: bool,
) -> io::Result<SpawnTreeOutcome> {
    let child = spawn_suspended(cmd, breakaway)?;
    let process = child.as_raw_handle() as usize;
    let refused = hooks.job_assigner.assign_process(&job, process, child.id()).err();
    if let Err(error) = hooks.thread_resumer.resume_threads(process) {
        end_suspended(child);
        return Err(error);
    }
    Ok(match refused {
        None => SpawnTreeOutcome::InJob { child, job },
        Some(error) => SpawnTreeOutcome::DegradedToolHelp {
            child,
            warning: format!(
                "Windows Job Object assignment failed ({error}); degraded to ToolHelp recursive PID-tree termination"
            ),
        },
    })
}

/// Starts `cmd` in `job`, or not at all.
pub fn spawn_in_job(cmd: &mut Command, job: &JobObject) -> io::Result<Child> {
    spawn_in_job_with_breakaway(cmd, job, false)
}

pub(crate) fn spawn_in_job_with_breakaway(cmd: &mut Command, job: &JobObject, breakaway: bool) -> io::Result<Child> {
    let child = spawn_suspended(cmd, breakaway)?;
    let process = child.as_raw_handle() as HANDLE;
    match job.assign_process(process).and_then(|()| resume_process(process)) {
        Ok(()) => Ok(child),
        Err(error) => {
            end_suspended(child);
            Err(error)
        }
    }
}

fn spawn_suspended(cmd: &mut Command, breakaway: bool) -> io::Result<Child> {
    let breakaway = if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 };
    harness_process::set_windows_flags(cmd, CREATE_SUSPENDED | breakaway);
    cmd.spawn()
}

/// Ends a child that never ran, so that there is nothing below it.
fn end_suspended(mut child: Child) {
    if !crate::process_guard::kill_child_bounded(&mut child, Instant::now() + DEFAULT_CLEANUP_TIMEOUT) {
        spawn_reaper_thread(Some(child), None, 0);
    }
}
