//! One command from its start to the collected output.

use super::*;
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::{FALSE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject, INFINITE};

/// 有限等待 Child 进程退出（绝不无期限阻塞 child.wait()）/ Bounded wait for Child exit.
pub(crate) fn bounded_wait_child(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    let h = child.as_raw_handle() as HANDLE;
    let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128) as u32;
    let wait_res = unsafe { WaitForSingleObject(h, rem_ms) };
    if wait_res == WAIT_OBJECT_0 {
        child.wait().ok()
    } else {
        None
    }
}

/// 后台兜底回收线程：当清理超时仍未完成时接管残留进程句柄与读线程，防止阻塞主路径同时保留回收责任。
/// Background reaper taking over lingering child/job/pipe handles after cleanup deadline expires.
pub(crate) fn spawn_reaper_thread(
    mut child: Option<Child>,
    job: Option<Arc<JobObject>>,
    stdout_pipe: Option<PipeReaderHandle>,
    stderr_pipe: Option<PipeReaderHandle>,
    root_pid: u32,
) {
    let _ = std::thread::Builder::new().name("harness-process-reaper".to_owned()).spawn(move || {
        if let Some(j) = job.as_ref() {
            let _ = j.terminate(1);
            let _ = j.wait_until_empty(Duration::from_secs(5));
        } else if root_pid != 0 {
            let _ = terminate_process_tree_toolhelp(root_pid, 1, Instant::now() + Duration::from_secs(5));
        }
        if let Some(mut c) = child.take() {
            let _ = c.kill();
            let _ = bounded_wait_child(&mut c, Instant::now() + Duration::from_secs(5));
        }
        drop(job);
        if let Some(p) = stdout_pipe {
            p.cancel_io();
            if let Some(j) = p.join {
                let _ = j.join();
            }
        }
        if let Some(p) = stderr_pipe {
            p.cancel_io();
            if let Some(j) = p.join {
                let _ = j.join();
            }
        }
    });
}

/// 在 Windows Job Object（或降级 ToolHelp）中运行命令，支持绝对 deadline、即时取消与有界清理。
/// Run a command inside a Windows Job Object (with ToolHelp fallback), supporting absolute deadline,
/// instant cancellation, and bounded cleanup with background reaper.
pub fn run_command_in_job(
    mut cmd: Command,
    config: ProcessTreeRunConfig,
    cancel: &CancelToken,
    on_pid: Option<&dyn Fn(u32)>,
) -> io::Result<ProcessTreeOutcome> {
    let clock = Arc::clone(&config.hooks.clock);
    let manual_clock = clock.is_manual();
    let started = Instant::now();
    let started_mono_ms = clock.monotonic_ms();
    let deadline = config.deadline.unwrap_or_else(|| started + config.timeout);
    let _job_execution = cancel.start_job_execution(deadline);
    let deadline_mono_ms = started_mono_ms.saturating_add(if config.deadline.is_some() {
        deadline.saturating_duration_since(started).as_millis() as u64
    } else {
        config.timeout.as_millis() as u64
    });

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
    let initial_expired =
        if manual_clock { clock.monotonic_ms() >= deadline_mono_ms } else { Instant::now() >= deadline };
    if initial_expired {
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

    let clock_ev = if manual_clock { Some(Arc::new(WinEvent::new_auto_reset()?)) } else { None };
    if config.stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let tree = if let Some(owner) = config.background.as_ref() {
        spawn_tree(&mut cmd, &config.hooks, Arc::new(JobObject::retention_candidate()?), owner.breakaway)?
    } else {
        spawn_tree_with_hooks(&mut cmd, &config.hooks)?
    };
    let (mut child, mut job, mut warnings) = match tree {
        SpawnTreeOutcome::InJob { child, job } => (child, Some(job), Vec::new()),
        SpawnTreeOutcome::DegradedToolHelp { child, warning } => (child, None, vec![warning]),
    };

    let root_pid = child.id();
    if let Some(cb) = on_pid {
        cb(root_pid);
    }

    if let Some(bytes) = config.stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }
    }

    let max_bytes = config.max_capture_bytes;
    let poll = config.background.is_some();
    let stdout_pipe =
        child.stdout.take().map(|p| PipeReaderHandle::spawn_with_mode(p, max_bytes, cancel.job_output.clone(), poll));
    let stderr_pipe =
        child.stderr.take().map(|p| PipeReaderHandle::spawn_with_mode(p, max_bytes, cancel.job_output.clone(), poll));

    let cancel_ev = Arc::new(WinEvent::new_manual_reset()?);
    let hook_id = {
        let job_hook = job.as_ref().map(Arc::clone);
        let ev_hook = Arc::clone(&cancel_ev);
        cancel.register_abort_hook(move || {
            if let Some(j) = job_hook {
                let _ = j.terminate(1);
            } else {
                let _ = terminate_process_tree_toolhelp(root_pid, 1, Instant::now() + Duration::from_millis(500));
            }
            ev_hook.signal();
        })
    };

    let clock_waker_id = clock_ev.as_ref().and_then(|ev| {
        let ev_waker = Arc::clone(ev);
        clock.register_waker(Arc::new(move || ev_waker.signal()))
    });
    let handles =
        [child.as_raw_handle() as HANDLE, cancel_ev.raw(), clock_ev.as_ref().map_or(ptr::null_mut(), |ev| ev.raw())];
    let handle_count = if manual_clock { 3 } else { 2 };
    let mut outcome_status = loop {
        if cancel.is_cancelled() {
            break ProcessTreeStatus::Cancelled;
        }
        // Past the deadline the wait only looks: a command that has ended is complete, however late this thread is.
        let now = Instant::now();
        let expired = if manual_clock { clock.monotonic_ms() >= deadline_mono_ms } else { now >= deadline };
        let wait_ms = if expired {
            0
        } else if manual_clock {
            INFINITE
        } else {
            deadline.duration_since(now).as_millis().clamp(1, 60_000) as u32
        };
        let res = unsafe { WaitForMultipleObjects(handle_count, handles.as_ptr(), FALSE, wait_ms) };
        if res == WAIT_OBJECT_0 {
            if cancel.is_cancelled() {
                break ProcessTreeStatus::Cancelled;
            }
            break ProcessTreeStatus::Completed;
        } else if res == WAIT_OBJECT_0 + 1 {
            break ProcessTreeStatus::Cancelled;
        } else if res == WAIT_TIMEOUT {
            if expired {
                break ProcessTreeStatus::TimedOut;
            }
        } else if !(manual_clock && res == WAIT_OBJECT_0 + 2) {
            if cancel.is_cancelled() {
                break ProcessTreeStatus::Cancelled;
            }
            break ProcessTreeStatus::TimedOut;
        }
    };

    if let Some(id) = clock_waker_id {
        clock.unregister_waker(id);
    }
    if let Some(id) = hook_id {
        cancel.unregister_abort_hook(id);
    }

    // 统一有界清理阶段：绝不无限 wait/join。
    let degraded_toolhelp = job.is_none();
    let may_leave_processes = config.background.is_some() && outcome_status == ProcessTreeStatus::Completed;
    let cleanup_started = Instant::now();
    let cleanup_deadline = cleanup_started
        + if may_leave_processes { config.cleanup_timeout.min(OPEN_PIPE_LIMIT) } else { config.cleanup_timeout };
    let mut cleanup_incomplete = false;
    let mut reaper_needed = false;
    let exit_status;

    match outcome_status {
        ProcessTreeStatus::Completed => {
            exit_status = bounded_wait_child(&mut child, cleanup_deadline);
            if exit_status.is_none() {
                cleanup_incomplete = true;
                reaper_needed = true;
            }
            if config.background.is_some() {
                // Bounded pipe collection is independent of process teardown.
            } else if let Some(j) = job.as_ref() {
                let _ = j.terminate(0);
                if !j.wait_until_empty_deadline(cleanup_deadline) {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
            } else if !terminate_process_tree_toolhelp(root_pid, 0, cleanup_deadline) {
                cleanup_incomplete = true;
                reaper_needed = true;
            }
        }
        ProcessTreeStatus::TimedOut | ProcessTreeStatus::Cancelled => {
            if let Some(j) = job.as_ref() {
                let _ = j.terminate(1);
                if !j.wait_until_empty_deadline(cleanup_deadline) {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
            } else if !terminate_process_tree_toolhelp(root_pid, 1, cleanup_deadline) {
                cleanup_incomplete = true;
                reaper_needed = true;
            }
            let _ = child.kill();
            if bounded_wait_child(&mut child, cleanup_deadline).is_none() {
                cleanup_incomplete = true;
                reaper_needed = true;
            }
            exit_status = None;
        }
    }

    // With nobody left to hold the pipes open, the rest of the output only has to be read.
    let more_time = || {
        let nobody_left = job.as_ref().is_some_and(|job| job.wait_until_empty(Duration::ZERO));
        (may_leave_processes && nobody_left).then_some(cleanup_started + config.cleanup_timeout)
    };
    let mut collect = |pipe: Option<PipeReaderHandle>| match pipe.map(|p| p.collect_until(cleanup_deadline, more_time))
    {
        None => (Vec::new(), false, None),
        Some(Ok((raw, truncated))) => (raw, truncated, None),
        Some(Err(stuck)) => {
            cleanup_incomplete = true;
            reaper_needed = true;
            (stuck.snapshot().0, true, Some(stuck))
        }
    };
    let (raw_stdout, stdout_truncated, leftover_stdout) = collect(stdout_pipe);
    let (raw_stderr, stderr_truncated, leftover_stderr) = collect(stderr_pipe);

    if outcome_status == ProcessTreeStatus::Completed && config.background.is_some() && cancel.is_cancelled() {
        outcome_status = ProcessTreeStatus::Cancelled;
        if let Some(group) = job.as_ref() {
            let _ = group.terminate(1);
            if !group.wait_until_empty_deadline(cleanup_deadline) {
                cleanup_incomplete = true;
                reaper_needed = true;
            }
        }
    }
    if outcome_status == ProcessTreeStatus::Completed {
        if let (Some(owner), Some(group)) = (config.background.as_ref(), job.as_ref()) {
            match owner.retain_child(group, &child) {
                Ok(()) => {
                    job.take();
                }
                Err(error) => warnings.push(format!("background group could not be retained: {error}")),
            }
        }
    }

    if reaper_needed {
        warnings.push("process-tree cleanup incomplete before deadline; handed off to background reaper".to_owned());
        spawn_reaper_thread(
            if exit_status.is_none() { Some(child) } else { None },
            job,
            leftover_stdout,
            leftover_stderr,
            if outcome_status == ProcessTreeStatus::Completed && config.background.is_some() { 0 } else { root_pid },
        );
    } else {
        drop(job);
    }

    if degraded_toolhelp {
        // ToolHelp 快照无法追踪已断链的孙进程，降级模式终止后不得报告清理完成。
        // ToolHelp snapshots cannot track detached grandchildren; never report clean completion in fallback mode.
        cleanup_incomplete = true;
        warnings.push(UNTRACKED_DESCENDANTS.to_owned());
    }

    let exit_status = if outcome_status == ProcessTreeStatus::Completed { exit_status } else { None };
    let exit_code = exit_status.and_then(|s| s.code());

    Ok(ProcessTreeOutcome {
        status: outcome_status,
        exit_code,
        exit_status,
        stdout: decode_raw_output(&raw_stdout),
        stderr: decode_raw_output(&raw_stderr),
        stdout_truncated,
        stderr_truncated,
        cleanup_incomplete,
        warnings,
        duration_ms: if manual_clock {
            clock.monotonic_ms().saturating_sub(started_mono_ms)
        } else {
            started.elapsed().as_millis() as u64
        },
        root_pid,
    })
}
