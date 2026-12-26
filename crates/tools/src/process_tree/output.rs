//! The output of a command: reading it from a pipe that somebody may keep open, and turning its bytes into text.

use std::io::{self, Read};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::AsRawFd as RawPipe;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as RawPipe;

use super::read_available;
use crate::jobs::JobOutputTail;
use crate::output_limit::Capture;

/// The text of one stream of a process; `lossy` when bytes that no code page knows became U+FFFD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedOutput {
    pub text: String,
    pub lossy: bool,
}

/// Decode arbitrary raw bytes into UTF-8 safely (replaces invalid sequences with U+FFFD and flags lossy=true).
pub(crate) fn decode_raw_output(raw: &[u8]) -> DecodedOutput {
    // Detached cmd can keep its original OEM page even after chcp. Only try
    // OEM on a line without any valid multibyte UTF-8, never on a whole stream.
    #[cfg(windows)]
    if std::str::from_utf8(raw).is_err() {
        use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP, MB_ERR_INVALID_CHARS};
        let mut text = String::new();
        let mut lossy = false;
        for line in raw.split_inclusive(|b| *b == b'\n') {
            if let Ok(valid) = std::str::from_utf8(line) {
                text.push_str(valid);
                continue;
            }
            if line.utf8_chunks().all(|chunk| chunk.valid().is_ascii()) {
                if let Ok(len) = i32::try_from(line.len()) {
                    let mut wide = vec![0; line.len()];
                    let n = unsafe {
                        MultiByteToWideChar(CP_OEMCP, MB_ERR_INVALID_CHARS, line.as_ptr(), len, wide.as_mut_ptr(), len)
                    };
                    if n > 0 {
                        if let Ok(valid) = String::from_utf16(&wide[..n as usize]) {
                            text.push_str(&valid);
                            continue;
                        }
                    }
                }
            }
            text.push_str(&String::from_utf8_lossy(line));
            lossy = true;
        }
        return DecodedOutput { text, lossy };
    }
    match std::str::from_utf8(raw) {
        Ok(valid) => DecodedOutput { text: valid.to_owned(), lossy: false },
        Err(_) => DecodedOutput { text: String::from_utf8_lossy(raw).into_owned(), lossy: true },
    }
}

/// The most a pipe holds. What comes after that, once the reader has been told to stop, was written later.
const PIPE_CAPACITY: usize = 64 * 1024;
const PIPE_POLL: Duration = Duration::from_millis(5);
/// How long a reader that was told to stop may take, also when the machine is busy.
const STOP_READING_LIMIT: Duration = Duration::from_secs(1);
/// How long a finished command waits for pipes that a process it left behind may hold open.
pub(super) const OPEN_PIPE_LIMIT: Duration = Duration::from_millis(150);

/// One output stream of a command, read until its end or until `cancelled`.
struct OutputPipe<'a, R> {
    pipe: R,
    cancelled: &'a AtomicBool,
    /// A process that the command left behind may keep the other end open for hours: look instead of waiting.
    poll: bool,
    left_after_cancel: usize,
}

impl<'a, R: Read + RawPipe> OutputPipe<'a, R> {
    fn new(pipe: R, cancelled: &'a AtomicBool, poll: bool) -> Self {
        Self { pipe, cancelled, poll, left_after_cancel: PIPE_CAPACITY }
    }
}

impl<R: Read + RawPipe> Read for OutputPipe<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.poll {
            return if self.cancelled.load(Ordering::Acquire) { Ok(0) } else { self.pipe.read(buf) };
        }
        loop {
            // A reader that comes late (a busy machine) still returns what the command had written before it ended.
            let cancelled = self.cancelled.load(Ordering::Acquire);
            let len = if cancelled { buf.len().min(self.left_after_cancel) } else { buf.len() };
            if len == 0 {
                return Ok(0);
            }
            match read_available(&mut self.pipe, &mut buf[..len])? {
                Some(n) => {
                    if cancelled {
                        self.left_after_cancel -= n;
                    }
                    return Ok(n);
                }
                None if cancelled => return Ok(0),
                None => std::thread::sleep(PIPE_POLL),
            }
        }
    }
}

/// Read a stream to its end; keep `max_bytes` of it and drain the rest, or the command would block.
fn read_output(pipe: &mut dyn Read, max_bytes: usize, progress: Option<JobOutputTail>, capture: &Mutex<Capture>) {
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(tail) = &progress {
                    tail.push(&buf[..n]);
                }
                capture.lock().unwrap().push(&buf[..n], max_bytes);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// A thread that reads one pipe to its end and can be told to stop. It is never joined: it reports its end last.
pub(crate) struct PipeThread {
    ended: mpsc::Receiver<()>,
    cancelled: Arc<AtomicBool>,
    /// Only Windows can end a read that waits. Elsewhere a reader that does not poll stays until the pipe closes.
    can_stop: bool,
    /// The pipe while it is open, for `CancelIoEx`.
    #[cfg(windows)]
    handle: Arc<Mutex<Option<usize>>>,
}

impl PipeThread {
    pub(crate) fn spawn<R: Read + RawPipe + Send + 'static>(
        pipe: R,
        poll: bool,
        read: impl FnOnce(&mut dyn Read) + Send + 'static,
    ) -> Self {
        let (tx, ended) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        #[cfg(windows)]
        let handle = Arc::new(Mutex::new(Some(pipe.as_raw_handle() as usize)));
        #[cfg(windows)]
        let open = Arc::clone(&handle);
        std::thread::spawn(move || {
            let mut pipe = OutputPipe::new(pipe, &stop, poll);
            read(&mut pipe);
            // Before the pipe closes: CancelIoEx must never reach a handle that belongs to somebody else by then.
            #[cfg(windows)]
            open.lock().unwrap_or_else(|e| e.into_inner()).take();
            drop(pipe);
            let _ = tx.send(());
        });
        Self {
            ended,
            cancelled,
            can_stop: poll || cfg!(windows),
            #[cfg(windows)]
            handle,
        }
    }

    pub(crate) fn has_ended_by(&self, deadline: Instant) -> bool {
        // Disconnected: the thread has panicked, or it has reported before. Both are an end.
        self.ended.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            != Err(mpsc::RecvTimeoutError::Timeout)
    }

    /// Tells the reader to stop and waits a moment for it. False: it is stuck, and ends when the pipe closes.
    pub(crate) fn stop(&self) -> bool {
        let limit = Instant::now() + if self.can_stop { STOP_READING_LIMIT } else { Duration::ZERO };
        loop {
            self.cancelled.store(true, Ordering::Release);
            // More than once: a read that begins just after the call is not cancelled by it.
            #[cfg(windows)]
            if let Some(raw) = *self.handle.lock().unwrap_or_else(|e| e.into_inner()) {
                super::cancel_io(raw);
            }
            if self.has_ended_by(Instant::now() + 10 * PIPE_POLL) {
                return true;
            }
            if Instant::now() >= limit {
                return false;
            }
        }
    }
}

/// One output stream of a command, captured up to a limit while the command runs.
struct OutputReader {
    thread: PipeThread,
    capture: Arc<Mutex<Capture>>,
}

/// Both output streams of a command.
pub(super) struct OutputReaders {
    streams: [Option<OutputReader>; 2],
    max_bytes: usize,
}

/// What one stream has given; `truncated` when it was more than that.
pub(super) struct Captured {
    pub(super) text: DecodedOutput,
    pub(super) truncated: bool,
}

impl OutputReaders {
    /// `poll`: a process that the command leaves behind may keep the pipes open.
    pub(super) fn of(child: &mut Child, max_bytes: usize, poll: bool, progress: Option<JobOutputTail>) -> Self {
        fn start<R: Read + RawPipe + Send + 'static>(
            pipe: R,
            max_bytes: usize,
            poll: bool,
            progress: Option<JobOutputTail>,
        ) -> OutputReader {
            let capture = Arc::new(Mutex::new(Capture::default()));
            let sink = Arc::clone(&capture);
            let thread = PipeThread::spawn(pipe, poll, move |pipe| read_output(pipe, max_bytes, progress, &sink));
            OutputReader { thread, capture }
        }
        let stdout = child.stdout.take().map(|pipe| start(pipe, max_bytes, poll, progress.clone()));
        let stderr = child.stderr.take().map(|pipe| start(pipe, max_bytes, poll, progress));
        Self { streams: [stdout, stderr], max_bytes }
    }

    /// Stdout and stderr, once they have ended. A stream that is still open at `deadline` gets the time that
    /// `more_time` allows; after that its reader is told to stop. The flag tells that one of them is stuck.
    pub(super) fn collect(
        self,
        deadline: Instant,
        more_time: impl Fn() -> Option<Instant>,
    ) -> (Captured, Captured, bool) {
        let mut stuck = false;
        let [stdout, stderr] = self.streams.map(|stream| {
            let Some(OutputReader { thread, capture }) = stream else {
                return Captured { text: decode_raw_output(&[]), truncated: false };
            };
            let ended = thread.has_ended_by(deadline)
                || more_time().is_some_and(|later| thread.has_ended_by(later))
                || thread.stop();
            stuck |= !ended;
            let (data, truncated) = std::mem::take(&mut *capture.lock().unwrap()).finish(self.max_bytes);
            Captured { text: decode_raw_output(&data), truncated: truncated || !ended }
        });
        (stdout, stderr, stuck)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn bad_byte_keeps_utf8_around_it() {
        let raw = ["中文".as_bytes(), &[0xff], "结尾".as_bytes()].concat();
        let decoded = decode_raw_output(&raw);
        assert!(decoded.lossy);
        assert_eq!(decoded.text, "中文�结尾");
    }

    /// On a busy machine the reader may get its first turn after the command has ended and reading was stopped.
    #[test]
    fn a_reader_that_is_told_to_stop_first_returns_what_was_written() {
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"the end").unwrap();
        let stop = AtomicBool::new(true);
        let mut text = String::new();
        OutputPipe::new(reader, &stop, true).read_to_string(&mut text).unwrap();
        assert_eq!(text, "the end");
        drop(writer);
    }

    #[test]
    fn a_process_that_never_stops_writing_does_not_hold_the_reader() {
        let (reader, mut writer) = io::pipe().unwrap();
        // So much at once that the pipe is never empty.
        let endless = std::thread::spawn(move || while writer.write_all(&vec![b'x'; 1 << 20]).is_ok() {});
        let stop = AtomicBool::new(true);
        let mut data = Vec::new();
        OutputPipe::new(reader, &stop, true).read_to_end(&mut data).unwrap();
        assert!(data.len() <= PIPE_CAPACITY, "{}", data.len());
        endless.join().unwrap();
    }

    #[test]
    fn a_reader_that_waits_for_output_ends_with_the_last_writer_or_when_it_is_told_to() {
        let waiting = |poll| {
            let (reader, writer) = io::pipe().unwrap();
            let (began, wait) = mpsc::channel();
            let thread = PipeThread::spawn(reader, poll, move |pipe| {
                began.send(()).unwrap();
                let _ = pipe.read_to_end(&mut Vec::new());
            });
            wait.recv().unwrap();
            (thread, writer)
        };
        let ended = |thread: &PipeThread| thread.has_ended_by(Instant::now() + Duration::from_secs(60));
        for poll in [true, false] {
            let (thread, writer) = waiting(poll);
            drop(writer);
            assert!(ended(&thread), "poll: {poll}");
            let (thread, writer) = waiting(poll);
            let can_stop = poll || cfg!(windows);
            // On a busy machine the limit of one call may be too short.
            let stopped = (0..if can_stop { 30 } else { 1 }).any(|_| thread.stop());
            // One that is told before its first read stops everywhere.
            assert!(stopped || !can_stop, "poll: {poll}");
            assert!(!stopped || ended(&thread), "poll: {poll}");
            drop(writer);
            assert!(ended(&thread), "poll: {poll}");
        }
    }
}
