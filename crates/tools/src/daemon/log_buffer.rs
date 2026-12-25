//! The last lines of what a daemon has written.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::jobs::now_unix_ms;
use crate::process_tree::decode_raw_output;
use crate::ToolsError;

/// 守护进程默认日志环形缓冲行数上限 / Default ring-buffer capacity in lines.
pub const DEFAULT_DAEMON_LOG_LINES: usize = 2000;

/// 单行日志最大字节数（64 KiB），切块时保留末尾不完整 UTF-8 序列到下一块。
/// Per-line byte cap (64 KiB); splits preserve trailing incomplete UTF-8 sequences across chunks.
pub const DEFAULT_DAEMON_MAX_LINE_BYTES: usize = 64 * 1024;

/// 默认每次 daemon_logs 拉取的末尾行数 / Default number of tail lines returned by h.daemon_logs.
pub const DEFAULT_DAEMON_LOG_TAIL: usize = 100;

/// 日志流来源 / Log stream origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
}

/// 环形缓冲单条日志 / Single log entry retained in a daemon's ring buffer.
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

/// 线程安全有界日志环形缓冲（支持非 UTF-8 安全解码与丢弃计数）。
/// Thread-safe bounded log ring buffer with lossy UTF-8 decoding and eviction counters.
#[derive(Clone, Debug)]
pub struct LogRingBuffer {
    pub(super) inner: Arc<Mutex<RingBufferInner>>,
}

impl LogRingBuffer {
    /// 创建指定行数上限的环形缓冲 / Create a bounded ring buffer with max line capacity.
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

    /// 推入一行原始字节并按环形上限淘汰最旧日志 / Push a raw-byte log line, evicting oldest when full.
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
            timestamp_ms: now_unix_ms(),
        });
    }

    /// 拉取末尾若干行日志并报告缓冲淘汰统计 / Fetch trailing lines and eviction stats.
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

    /// 当前缓冲中保留的行数 / Current number of retained lines in the ring buffer.
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).lines.len()
    }

    /// 缓冲是否为空 / Whether the ring buffer currently holds zero lines.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 在不超过 max_len 的位置寻找 UTF-8 安全切分点，保留末尾不完整的多字节 UTF-8 序列到下一块。
/// Compute a UTF-8 boundary split <= max_len so trailing incomplete multi-byte sequences stay buffered.
pub fn utf8_safe_split_index(buf: &[u8], max_len: usize) -> usize {
    if buf.is_empty() || max_len == 0 {
        return 0;
    }
    let end = buf.len().min(max_len);

    // 最多回退 3 个续字节（10xx_xxxx）寻找尾部字符的起始字节（即使 buf.len() == max_len 也必须检查，避免恰好在读缓冲边界切碎多字节字符）。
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
        // 连续 4 个以上孤立续字节（本身就是非法 UTF-8），按 end 切分以保证前进。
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
        // 单行本身超过上限时同样采用 UTF-8 安全切块。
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

/// Puts the end of a log file into `ring` and tells whether the file begins earlier. Only this much is read, even when a
/// service has written a large log on its own.
pub(super) fn read_log_tail(path: &std::path::Path, ring: &LogRingBuffer) -> std::io::Result<bool> {
    use std::io::{Seek, SeekFrom};
    const TAIL_BYTES: u64 = 128 * 1024;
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
