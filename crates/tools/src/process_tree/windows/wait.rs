//! Waiting for the end of a command.

use super::super::run::TimeLimit;
use super::*;
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::{FALSE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject, INFINITE};

/// Waits for the end of a child, never longer than until `deadline`.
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

/// Waits until the command has ended, its time is over or it is cancelled. A cancel ends the tree at once.
pub(crate) fn wait_for_end(
    child: &mut Child,
    job: Option<&Arc<JobObject>>,
    limit: &TimeLimit,
    cancel: &CancelToken,
) -> io::Result<ProcessTreeStatus> {
    let cancelled = Arc::new(WinEvent::new_manual_reset()?);
    let hook = {
        let (job, root_pid, cancelled) = (job.cloned(), child.id(), Arc::clone(&cancelled));
        cancel.register_abort_hook(move || {
            if let Some(job) = job {
                let _ = job.terminate(1);
            } else {
                let _ = terminate_process_tree_toolhelp(root_pid, 1, Instant::now() + Duration::from_millis(500));
            }
            cancelled.signal();
        })
    };
    // A clock that a test moves by hand wakes this thread when it moves.
    let moved = if limit.clock.is_manual() { Some(Arc::new(WinEvent::new_auto_reset()?)) } else { None };
    let waker = moved.clone().and_then(|moved| limit.clock.register_waker(Arc::new(move || moved.signal())));

    let handles =
        [child.as_raw_handle() as HANDLE, cancelled.raw(), moved.as_ref().map_or(ptr::null_mut(), |moved| moved.raw())];
    let count = if moved.is_some() { 3 } else { 2 };
    let status = loop {
        // Past the deadline the wait only looks: a command that has ended is complete, however late this thread is.
        let wait_ms = match limit.left() {
            Duration::ZERO => 0,
            _ if moved.is_some() => INFINITE,
            left => left.as_millis().clamp(1, 60_000) as u32,
        };
        let woken_by = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), FALSE, wait_ms) };
        if cancel.is_cancelled() || woken_by == WAIT_OBJECT_0 + 1 {
            break ProcessTreeStatus::Cancelled;
        }
        match woken_by {
            WAIT_OBJECT_0 => break ProcessTreeStatus::Completed,
            WAIT_TIMEOUT if wait_ms > 0 => {}
            woken_by if moved.is_some() && woken_by == WAIT_OBJECT_0 + 2 => {}
            _ => break ProcessTreeStatus::TimedOut,
        }
    };
    if let Some(waker) = waker {
        limit.clock.unregister_waker(waker);
    }
    if let Some(hook) = hook {
        cancel.unregister_abort_hook(hook);
    }
    Ok(status)
}
