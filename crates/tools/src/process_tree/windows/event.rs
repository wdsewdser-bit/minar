//! Waiting for the end of a process or for an event, whichever comes first.

use std::io;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE, TRUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, SetEvent, WaitForMultipleObjects, INFINITE,
};

/// An event that wakes a thread that waits for it.
pub(crate) struct WinEvent {
    handle: HANDLE,
}

unsafe impl Send for WinEvent {}
unsafe impl Sync for WinEvent {}

impl WinEvent {
    pub(crate) fn new_manual_reset() -> io::Result<Self> {
        let handle = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    pub(crate) fn new_auto_reset() -> io::Result<Self> {
        let handle = unsafe { CreateEventW(ptr::null(), FALSE, FALSE, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle })
    }

    pub(crate) fn signal(&self) {
        unsafe {
            SetEvent(self.handle);
        }
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.handle
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

/// The exit code of a process once it has ended; `None` when the event came first.
pub(crate) fn wait_process_or_stop_event(process: &OwnedHandle, stop: &WinEvent) -> Option<i32> {
    let process = process.as_raw_handle() as HANDLE;
    let handles = [process, stop.raw()];
    if unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) } != WAIT_OBJECT_0 {
        return None;
    }
    let mut code: u32 = 1;
    let known = unsafe { GetExitCodeProcess(process, &mut code) } != 0;
    Some(if known { code as i32 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::AsHandle;
    use std::process::{Command, Stdio};

    #[test]
    fn a_process_that_still_runs_has_no_exit_code() {
        let waits_for_input = "set /p line= & exit 7";
        let mut child = Command::new("cmd").args(["/d", "/c", waits_for_input]).stdin(Stdio::piped()).spawn().unwrap();
        let process = child.as_handle().try_clone_to_owned().unwrap();
        let stop = WinEvent::new_auto_reset().unwrap();
        stop.signal();
        assert_eq!(wait_process_or_stop_event(&process, &stop), None);
        drop(child.stdin.take());
        assert_eq!(wait_process_or_stop_event(&process, &stop), Some(7));
        child.wait().unwrap();
    }
}
