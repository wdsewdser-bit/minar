//! Reading a pipe of a command from a thread that can be told to stop.

use super::*;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::sync::mpsc;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::IO::CancelIoEx;

/// 构造可取消的管道读取任务（支持通过 CancelIoEx 唤醒阻塞 ReadFile）。
/// Spawn a cancellable pipe reader supporting CancelIoEx wakeup.
pub(crate) struct PipeReaderHandle {
    pub(crate) rx: mpsc::Receiver<()>,
    capture: Arc<Mutex<crate::output_limit::Capture>>,
    cap: usize,
    pub(crate) join: Option<JoinHandle<()>>,
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) handle_slot: Arc<Mutex<Option<usize>>>,
}

impl PipeReaderHandle {
    pub(super) fn spawn_with_mode<R: Read + AsRawHandle + Send + 'static>(
        pipe: R,
        max_bytes: usize,
        progress: Option<crate::jobs::JobOutputTail>,
        poll: bool,
    ) -> Self {
        let raw = pipe.as_raw_handle() as usize;
        let cancelled = Arc::new(AtomicBool::new(false));
        let handle_slot = Arc::new(Mutex::new(Some(raw)));
        let (tx, rx) = mpsc::sync_channel(1);

        let capture = Arc::new(Mutex::new(crate::output_limit::Capture::default()));
        let sink = capture.clone();
        let c_flag = Arc::clone(&cancelled);
        let slot = Arc::clone(&handle_slot);
        let join = std::thread::spawn(move || {
            let mut pipe = OutputPipe::new(pipe, &c_flag, poll);
            read_output(&mut pipe, max_bytes, progress, &sink);
            // Before the pipe closes: CancelIoEx must never reach a handle that belongs to somebody else by then.
            if let Ok(mut slot) = slot.lock() {
                *slot = None;
            }
            drop(pipe);
            let _ = tx.send(());
        });

        Self { rx, capture, cap: max_bytes, join: Some(join), cancelled, handle_slot }
    }

    pub(crate) fn cancel_io(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(guard) = self.handle_slot.lock() {
            if let Some(raw) = *guard {
                unsafe {
                    CancelIoEx(raw as HANDLE, ptr::null());
                }
            }
        }
    }

    pub(super) fn snapshot(&self) -> (Vec<u8>, bool) {
        std::mem::take(&mut *self.capture.lock().unwrap()).finish(self.cap)
    }

    fn has_ended_by(&self, deadline: Instant) -> bool {
        // Disconnected: the thread has panicked, which is an end as well.
        self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) != Err(mpsc::RecvTimeoutError::Timeout)
    }

    /// The captured output, once the stream has ended. A stream that is still open at `deadline` gets the time
    /// that `more_time` allows; after that the reader is told to stop. `Err`: the reader is stuck.
    pub(crate) fn collect_until(
        mut self,
        deadline: Instant,
        more_time: impl FnOnce() -> Option<Instant>,
    ) -> Result<(Vec<u8>, bool), Self> {
        if !self.has_ended_by(deadline) && !more_time().is_some_and(|later| self.has_ended_by(later)) {
            let limit = Instant::now() + STOP_READING_LIMIT;
            loop {
                // More than once: a read that begins just after the call is not cancelled by it.
                self.cancel_io();
                if self.has_ended_by(Instant::now() + 10 * PIPE_POLL) {
                    break;
                }
                if Instant::now() >= limit {
                    return Err(self);
                }
            }
        }
        if let Some(thread) = self.join.take() {
            let _ = thread.join();
        }
        Ok(self.snapshot())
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
