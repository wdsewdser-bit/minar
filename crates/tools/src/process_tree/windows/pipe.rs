//! Reading a pipe without waiting for it, and ending a read that waits.

use std::io::{self, Read};
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::IO::CancelIoEx;

/// Ends the read that waits on this pipe now. The pipe must still be open.
pub(crate) fn cancel_io(pipe: usize) {
    unsafe {
        CancelIoEx(pipe as HANDLE, ptr::null());
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn PeekNamedPipe(
        pipe: HANDLE,
        buffer: *mut std::ffi::c_void,
        size: u32,
        read: *mut u32,
        available: *mut u32,
        left: *mut u32,
    ) -> i32;
}

/// A polled read permits initially inherited pipes to be closed without killing writers.
pub fn read_available(pipe: &mut (impl Read + AsRawHandle), buf: &mut [u8]) -> io::Result<Option<usize>> {
    let mut available = 0;
    if unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle() as HANDLE,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    } == 0
    {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::BrokenPipe { Ok(Some(0)) } else { Err(err) };
    }
    let len = buf.len().min(available as usize);
    if len == 0 {
        return Ok(None);
    }
    pipe.read(&mut buf[..len]).map(Some)
}
