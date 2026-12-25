//! Waiting for the end of a process or for an event, whichever comes first.

use std::io;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE, TRUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, OpenProcess, SetEvent, WaitForMultipleObjects, INFINITE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

/// Win32 手动重置事件对象（用于即时取消等待与守护退出监视）/ Win32 manual-reset event.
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

/// 打开一个独立等待句柄供守护进程退出监视线程使用（WaitForMultipleObjects）。
pub(crate) fn open_process_sync_handle(pid: u32) -> Option<HANDLE> {
    if pid == 0 {
        return None;
    }
    let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if h.is_null() {
        None
    } else {
        Some(h)
    }
}

pub(crate) fn wait_process_or_stop_event(proc_handle: HANDLE, stop_ev: &WinEvent) -> Option<i32> {
    let handles = [proc_handle, stop_ev.raw()];
    let res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };
    if res == WAIT_OBJECT_0 {
        let mut code: u32 = 1;
        let ok = unsafe { GetExitCodeProcess(proc_handle, &mut code) } != 0;
        unsafe {
            CloseHandle(proc_handle);
        }
        Some(if ok { code as i32 } else { 1 })
    } else {
        unsafe {
            CloseHandle(proc_handle);
        }
        None
    }
}
