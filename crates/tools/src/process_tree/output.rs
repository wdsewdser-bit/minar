//! The output of a command: reading it from a pipe that somebody may keep open, and turning its bytes into text.

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[cfg(unix)]
use std::os::fd::AsRawFd as RawPipe;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as RawPipe;

use super::read_available;

/// The text of one stream of a process; `lossy` when bytes that no code page knows became U+FFFD.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedOutput {
    pub text: String,
    pub lossy: bool,
}

/// 将任意原始字节安全解码为 UTF-8（遇到非 UTF-8 字节使用 U+FFFD 替换并标记 lossy=true，绝不报错崩溃）。
/// Decode arbitrary raw bytes into UTF-8 safely (replaces invalid sequences with U+FFFD and flags lossy=true).
pub fn decode_raw_output(raw: &[u8]) -> DecodedOutput {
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
pub(super) const PIPE_POLL: Duration = Duration::from_millis(5);
/// How long a reader that was told to stop may take, also when the machine is busy.
pub(super) const STOP_READING_LIMIT: Duration = Duration::from_secs(1);
/// How long a finished command waits for pipes that a process it left behind may hold open.
pub(super) const OPEN_PIPE_LIMIT: Duration = Duration::from_millis(150);

/// One output stream of a command, read until its end or until `cancelled`.
pub(super) struct OutputPipe<'a, R> {
    pipe: R,
    cancelled: &'a AtomicBool,
    /// A process that the command left behind may keep the other end open for hours: look instead of waiting.
    poll: bool,
    left_after_cancel: usize,
}

impl<'a, R: Read + RawPipe> OutputPipe<'a, R> {
    pub(super) fn new(pipe: R, cancelled: &'a AtomicBool, poll: bool) -> Self {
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
pub(super) fn read_output(
    pipe: &mut impl Read,
    max_bytes: usize,
    progress: Option<crate::jobs::JobOutputTail>,
    capture: &Mutex<crate::output_limit::Capture>,
) {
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
        let endless = std::thread::spawn(move || while writer.write_all(&[b'x'; 4096]).is_ok() {});
        let stop = AtomicBool::new(true);
        let mut data = Vec::new();
        OutputPipe::new(reader, &stop, true).read_to_end(&mut data).unwrap();
        assert!(data.len() <= PIPE_CAPACITY, "{}", data.len());
        endless.join().unwrap();
    }
}
