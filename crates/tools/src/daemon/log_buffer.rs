//! The last lines of what a daemon has written.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::process_tree::decode_raw_output;
use crate::ToolsError;
use harness_types::clock::now_ms;

/// Default ring-buffer capacity in lines.
pub const DEFAULT_DAEMON_LOG_LINES: usize = 2000;

/// Per-line byte cap (64 KiB); splits preserve trailing incomplete UTF-8 sequences across chunks.
pub const DEFAULT_DAEMON_MAX_LINE_BYTES: usize = 64 * 1024;

/// Default number of tail lines returned by h.daemon_logs.
pub const DEFAULT_DAEMON_LOG_TAIL: usize = 100;

/// Log stream origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
}

/// Single log entry retained in a daemon's ring buffer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub seq: u64,
    pub stream: LogStream,
    pub text: String,
    pub lossy: bool,
    pub timestamp_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct RingBufferInner {
    capacity: usize,
    next_seq: u64,
    total_lines: u64,
    dropped_lines: u64,
    lines: VecDeque<LogLine>,
}

/// Thread-safe bounded log ring buffer with lossy UTF-8 decoding and eviction counters.
#[derive(Clone, Debug)]
pub struct LogRingBuffer {
    pub(super) inner: Arc<Mutex<RingBufferInner>>,
}

impl LogRingBuffer {
    /// Create a bounded ring buffer with max line capacity.
    pub fn new(capacity: usize) -> Result<Self, ToolsError> {
        if capacity == 0 {
            return Err(ToolsError::InvalidArgument("max_log_lines must be >= 1".to_owned()));
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(RingBufferInner {
                capacity,
                next_seq: 1,
                total_lines: 0,
                dropped_lines: 0,
                lines: VecDeque::with_capacity(capacity.min(256)),
            })),
        })
    }

    /// Push a raw-byte log line, evicting oldest when full.
    pub fn push_raw_line(&self, stream: LogStream, raw_line: &[u8]) {
        let decoded = decode_raw_output(raw_line);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_seq;
        guard.next_seq += 1;
        guard.total_lines += 1;

        if guard.lines.len() >= guard.capacity {
            guard.lines.pop_front();
            guard.dropped_lines += 1;
        }
        guard.lines.push_back(LogLine {
            seq,
            stream,
            text: decoded.text,
            lossy: decoded.lossy,
            timestamp_ms: now_ms(),
        });
    }

    /// Fetch trailing lines and eviction stats.
    pub fn tail(&self, count: Option<usize>) -> (Vec<LogLine>, u64, u64, bool) {
        let limit = count.unwrap_or(DEFAULT_DAEMON_LOG_TAIL);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let len = guard.lines.len();
        let take = limit.min(len);
        let start = len.saturating_sub(take);
        let items: Vec<LogLine> = guard.lines.iter().skip(start).cloned().collect();
        let truncated = guard.dropped_lines > 0 || len > take;
        (items, guard.total_lines, guard.dropped_lines, truncated)
    }

    /// Current number of retained lines in the ring buffer.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).lines.len()
    }

    /// Whether the ring buffer currently holds zero lines.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Compute a UTF-8 boundary split <= max_len so trailing incomplete multi-byte sequences stay buffered.
pub fn utf8_safe_split_index(buf: &[u8], max_len: usize) -> usize {
    if buf.is_empty() || max_len == 0 {
        return 0;
    }
    let end = buf.len().min(max_len);

    // Go back at most 3 continuation bytes (10xx_xxxx) to the start of the last character, also when buf.len() == max_len:
    // a read that ends inside a character must not cut it.
    let mut back = 0usize;
    while back < 3 && back < end {
        let idx = end - 1 - back;
        if (buf[idx] & 0xC0) == 0x80 {
            back += 1;
        } else {
            break;
        }
    }
    let lead_idx = end - 1 - back;
    if (buf[lead_idx] & 0xC0) == 0x80 {
        // 4 or more continuation bytes in a row are no UTF-8 anyway: split at `end`, so that the loop goes on.
        return end;
    }

    let b = buf[lead_idx];
    let expected_len = if b < 0x80 {
        1
    } else if (0xC2..=0xDF).contains(&b) {
        2
    } else if (0xE0..=0xEF).contains(&b) {
        3
    } else if (0xF0..=0xF4).contains(&b) {
        4
    } else {
        1
    };

    if lead_idx + expected_len <= end {
        end
    } else if lead_idx > 0 {
        lead_idx
    } else {
        end
    }
}

pub(super) fn feed_log_bytes(
    pending: &mut Vec<u8>,
    bytes: &[u8],
    stream: LogStream,
    ring: &LogRingBuffer,
    chunk_cap: usize,
) {
    pending.extend_from_slice(bytes);
    while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
        let mut line = pending.drain(..=pos).collect::<Vec<u8>>();
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        // A single line above the limit is split at a character as well.
        while line.len() > chunk_cap {
            let split_at = utf8_safe_split_index(&line, chunk_cap);
            let part: Vec<u8> = line.drain(..split_at).collect();
            ring.push_raw_line(stream, &part);
        }
        ring.push_raw_line(stream, &line);
    }
    while pending.len() >= chunk_cap {
        let split_at = utf8_safe_split_index(pending, chunk_cap);
        let chunk: Vec<u8> = pending.drain(..split_at).collect();
        ring.push_raw_line(stream, &chunk);
    }
}

pub(super) fn finish_log_bytes(pending: &mut Vec<u8>, stream: LogStream, ring: &LogRingBuffer, chunk_cap: usize) {
    if !pending.is_empty() {
        if pending.last() == Some(&b'\r') {
            pending.pop();
        }
        while pending.len() > chunk_cap {
            let split_at = utf8_safe_split_index(pending, chunk_cap);
            let part: Vec<u8> = pending.drain(..split_at).collect();
            ring.push_raw_line(stream, &part);
        }
        ring.push_raw_line(stream, pending);
    }
    pending.clear();
}

/// A log file that has grown to this size is cut back to its end.
const FILE_LIMIT: u64 = 8 * 1024 * 1024;
/// The end of a log file: what is kept of a large one and what is shown.
const TAIL_BYTES: u64 = 128 * 1024;

pub(super) fn keep_log_small(path: &std::path::Path) {
    let _ = crate::process_guard::trim_log_tail(path, FILE_LIMIT, TAIL_BYTES as usize);
}

/// Puts the end of a log file into `ring` and tells whether the file begins earlier. Only this much is read, even when a
/// service has written a large log on its own.
pub(super) fn read_log_tail(path: &std::path::Path, ring: &LogRingBuffer) -> std::io::Result<bool> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    let mut window = bytes.as_slice();
    if start > 0 {
        // The window begins inside a line: show what comes after it, or at least whole characters of it.
        let cut = window.iter().position(|byte| *byte == b'\n').map(|end| end + 1);
        window = &window[cut.unwrap_or_else(|| window.iter().take(3).take_while(|b| **b & 0xC0 == 0x80).count())..];
    }
    let mut pending = Vec::new();
    for chunk in window.chunks(4096) {
        feed_log_bytes(&mut pending, chunk, LogStream::Stdout, ring, DEFAULT_DAEMON_MAX_LINE_BYTES);
    }
    finish_log_bytes(&mut pending, LogStream::Stdout, ring, DEFAULT_DAEMON_MAX_LINE_BYTES);
    Ok(start > 0)
}

/// Puts everything that `pipe` gives into `ring`.
pub(super) fn copy_to_ring(pipe: &mut dyn Read, stream: LogStream, ring: &LogRingBuffer, max_line_bytes: usize) {
    let mut pending = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut buf) {
        feed_log_bytes(&mut pending, &buf[..n], stream, ring, max_line_bytes);
    }
    finish_log_bytes(&mut pending, stream, ring, max_line_bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is kept of this output when a line may have `max_line_bytes`.
    fn kept(output: &[u8], capacity: usize, max_line_bytes: usize) -> LogRingBuffer {
        let ring = LogRingBuffer::new(capacity).unwrap();
        copy_to_ring(&mut &output[..], LogStream::Stdout, &ring, max_line_bytes);
        ring
    }

    #[test]
    fn the_last_lines_are_kept_and_the_others_counted() {
        let output: String = (1..=45).map(|n| format!("line {n}\r\n")).collect();
        let (lines, total, dropped, truncated) = kept(output.as_bytes(), 10, 1000).tail(Some(50));
        assert_eq!((lines.len(), total, dropped, truncated), (10, 45, 35, true));
        assert_eq!((lines[0].text.as_str(), lines[9].text.as_str()), ("line 36", "line 45"));
        assert!(LogRingBuffer::new(0).is_err());
    }

    #[test]
    fn a_long_line_is_split_between_characters() {
        let max = DEFAULT_DAEMON_MAX_LINE_BYTES;
        // Characters of 1 to 4 bytes over the border, with an end of the line and without.
        for text in ["x", "é", "中", "🚀"].map(|c| "a".repeat(max - 1) + c + "TAIL") {
            for output in [text.clone(), format!("{text}\n")] {
                let (lines, ..) = kept(output.as_bytes(), 10, max).tail(None);
                assert!(lines.len() == 2 && lines.iter().all(|line| !line.lossy && line.text.len() <= max));
                assert_eq!(lines.iter().map(|line| line.text.as_str()).collect::<String>(), text);
            }
        }
        // A byte that is no character must not stop the splitting.
        assert_eq!(utf8_safe_split_index(b"bbb\xffz", 4), 4);
        assert_eq!(utf8_safe_split_index(&[0x80; 9], 4), 4);
    }
}
