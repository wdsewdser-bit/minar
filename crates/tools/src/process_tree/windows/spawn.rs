//! Starting a command inside its Job Object: it is created suspended, so that nothing of it runs outside.

use super::*;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::{RtlNtStatusToDosError, HANDLE, NTSTATUS};
use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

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

/// 带可注入钩子的安全派生：先挂起创建 -> 尝试绑入 Job（失败则降级 ToolHelp + 告警，不致命退出）
/// -> 恢复运行（失败立即终止回收并返回 Err）。
/// Spawn suspended -> try Job assignment (degrades to ToolHelp with warning on failure) -> resume threads.
pub fn spawn_tree_with_hooks(cmd: &mut Command, hooks: &ProcessControlHooks) -> io::Result<SpawnTreeOutcome> {
    spawn_tree(cmd, hooks, Arc::new(JobObject::new()?), false)
}

pub(super) fn spawn_tree(
    cmd: &mut Command,
    hooks: &ProcessControlHooks,
    job: Arc<JobObject>,
    breakaway: bool,
) -> io::Result<SpawnTreeOutcome> {
    set_spawn_flags(cmd, breakaway);
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let proc_handle = child.as_raw_handle() as usize;

    let assign_res = hooks.job_assigner.assign_process(&job, proc_handle, pid);
    let degraded_warning = match assign_res {
        Ok(()) => None,
        Err(err) => Some(format!(
            "Windows Job Object assignment failed ({err}); degraded to ToolHelp recursive PID-tree termination"
        )),
    };

    if let Err(err) = hooks.thread_resumer.resume_threads(proc_handle) {
        // It never ran: end it, and collect it within the time for cleaning up.
        let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
        if degraded_warning.is_none() {
            let _ = job.terminate(1);
            let _ = job.wait_until_empty_deadline(deadline);
        } else {
            let _ = terminate_process_tree_toolhelp(pid, 1, deadline);
        }
        let _ = child.kill();
        if bounded_wait_child(&mut child, deadline).is_none() {
            spawn_reaper_thread(
                Some(child),
                if degraded_warning.is_none() { Some(job) } else { None },
                None,
                None,
                pid,
            );
        }
        return Err(err);
    }

    match degraded_warning {
        None => Ok(SpawnTreeOutcome::InJob { child, job }),
        Some(warning) => {
            drop(job);
            Ok(SpawnTreeOutcome::DegradedToolHelp { child, warning })
        }
    }
}

/// 兼容原有 API：要求必须成功加入 Job Object（失败时清理挂起进程并返回错误）。
pub fn spawn_in_job(cmd: &mut Command, job: &JobObject) -> io::Result<Child> {
    spawn_in_job_with_breakaway(cmd, job, false)
}

fn set_spawn_flags(cmd: &mut Command, breakaway: bool) {
    use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
    harness_process::set_windows_flags(cmd, CREATE_SUSPENDED | if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 });
}

pub(crate) fn spawn_in_job_with_breakaway(cmd: &mut Command, job: &JobObject, breakaway: bool) -> io::Result<Child> {
    set_spawn_flags(cmd, breakaway);
    let mut child = cmd.spawn()?;
    let proc_handle = child.as_raw_handle() as HANDLE;

    if let Err(err) = job.assign_process(proc_handle) {
        let _ = child.kill();
        let _ = bounded_wait_child(&mut child, Instant::now() + DEFAULT_CLEANUP_TIMEOUT);
        return Err(err);
    }
    if let Err(err) = resume_process(proc_handle) {
        let _ = job.terminate(1);
        let _ = child.kill();
        let _ = bounded_wait_child(&mut child, Instant::now() + DEFAULT_CLEANUP_TIMEOUT);
        return Err(err);
    }
    Ok(child)
}
