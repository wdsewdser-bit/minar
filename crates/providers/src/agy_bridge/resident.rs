//! AGY resident options and incremental transcript reasoning.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::AgyMcpSessionEnv;

/// How long to wait for the structured `user_input` confirmation; a turn that was accepted has no such limit.
pub const DEFAULT_TRANSCRIPT_STALL_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEFAULT_TRANSCRIPT_POLL_INTERVAL: Duration = Duration::from_millis(80);

/// Options of a single turn.
#[derive(Clone, Default)]
pub struct AgyTurnOptions {
    pub mcp_env: Option<AgyMcpSessionEnv>,
    /// Keeps one NDJSON process for all turns instead of one `--print=` call per turn. Off by default.
    pub resident: bool,
}

pub fn transcript_file_path(brain_dir: &Path, conv_id: &str) -> PathBuf {
    brain_dir.join(conv_id).join(".system_generated").join("logs").join("transcript_full.jsonl")
}

#[cfg(windows)]
fn transcript_identity(file: &std::fs::File) -> Option<(u64, u128)> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[repr(C)]
    struct FileIdInfo {
        volume: u64,
        id: [u8; 16],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(handle: RawHandle, class: i32, info: *mut FileIdInfo, size: u32) -> i32;
    }
    let mut info = FileIdInfo { volume: 0, id: [0; 16] };
    // SAFETY: the file handle remains open and info has the FILE_ID_INFO layout.
    let ok =
        unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), 18, &mut info, size_of::<FileIdInfo>() as u32) };
    (ok != 0).then(|| (info.volume, u128::from_ne_bytes(info.id)))
}

#[cfg(unix)]
fn transcript_identity(file: &std::fs::File) -> Option<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata().ok()?;
    Some((m.dev(), m.ino().into()))
}

#[cfg(not(any(unix, windows)))]
fn transcript_identity(_: &std::fs::File) -> Option<(u64, u128)> {
    None
}

/// Reads only the new lines of `transcript_full.jsonl`, from the last file offset on.
#[derive(Default)]
pub struct IncrementalTranscriptReader {
    offset: u64,
    pub(super) steps: Vec<Value>,
    snapshot: Option<((u64, u128), u64)>,
    pub(super) generation: u64,
}

impl IncrementalTranscriptReader {
    pub fn new() -> Self {
        Self::default()
    }

    // Resumed turns must start after a readable, complete baseline. Starting
    // from zero if the existing transcript is temporarily inaccessible could
    // emit an old response for an identical prompt when it reappears.
    pub(super) fn turn_start(&mut self, brain_dir: &Path, cid: &str) -> Option<usize> {
        self.refresh(brain_dir, cid);
        self.snapshot.filter(|(_, len)| self.offset >= *len).map(|_| self.steps.len())
    }

    fn invalidate(&mut self) {
        self.offset = 0;
        self.steps.clear();
        self.generation += 1;
    }

    pub fn refresh(&mut self, brain_dir: &Path, conv_id: &str) -> &[Value] {
        use std::io::{Seek, SeekFrom};
        if conv_id.trim().is_empty() {
            return &self.steps;
        }
        let path = transcript_file_path(brain_dir, conv_id);
        let Ok(mut file) = std::fs::File::open(&path) else {
            if self.snapshot.take().is_some() {
                self.invalidate();
            }
            return &self.steps;
        };
        let Some(identity) = transcript_identity(&file) else {
            self.invalidate();
            return &self.steps;
        };
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if self.snapshot.is_some_and(|(id, len)| id != identity || file_len < len) {
            self.invalidate();
        }
        self.snapshot = Some((identity, file_len));
        if file_len == self.offset {
            return &self.steps;
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return &self.steps;
        }
        let mut chunk = Vec::new();
        if file.read_to_end(&mut chunk).is_err() || chunk.is_empty() {
            return &self.steps;
        }
        let mut consumed = 0usize;
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            if part.ends_with(b"\n") {
                consumed += part.len();
                if let Ok(text) = std::str::from_utf8(part) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                            self.steps.push(v);
                        }
                    }
                }
            } else if let Ok(text) = std::str::from_utf8(part) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        consumed += part.len();
                        self.steps.push(v);
                    }
                }
            }
        }
        self.offset += consumed as u64;
        &self.steps
    }
}

fn is_user_input(step: &Value) -> bool {
    step.get("type").and_then(Value::as_str) == Some("USER_INPUT")
}

fn is_submitted_prompt(content: &str, prompt: &str) -> bool {
    if content == prompt {
        return true;
    }
    // The CLI wraps the full user request and appends its own metadata; do
    // not use substring matching (including inside another prompt or metadata).
    content
        .strip_prefix("<USER_REQUEST>\n")
        .and_then(|rest| rest.strip_prefix(prompt))
        .and_then(|rest| rest.strip_prefix("\n</USER_REQUEST>"))
        .is_some_and(|tail| tail.is_empty() || tail.starts_with("\n<ADDITIONAL_METADATA>\n"))
}

pub(super) fn submitted_steps<'a>(steps: &'a [Value], prompt: &str) -> &'a [Value] {
    let Some(start) = steps.iter().position(|step| {
        is_user_input(step)
            && step.get("content").and_then(Value::as_str).is_some_and(|content| is_submitted_prompt(content, prompt))
    }) else {
        return &[];
    };
    let rest = &steps[start..];
    let end = rest.iter().skip(1).position(is_user_input).map_or(rest.len(), |i| i + 1);
    &rest[..end]
}

pub(super) enum ResidentTurnOutcome {
    Completed,
    Cancelled,
    RateLimited { message: String, had_side_effects: bool, last_tool: Option<String> },
    FallbackToPrint(String), // Only before delivery is possible.
    FailedAfterDispatch(String),
}
