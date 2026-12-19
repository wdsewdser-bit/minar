//! AGY resident options and incremental transcript reasoning.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::{BackendEvent, ProviderError};
use serde_json::Value;
use tokio::sync::mpsc;

use super::{
    bucket_for_model, AgyMcpSessionEnv, AgySessionState,
};

/// 默认交互回合静默收尾窗口（1.5 秒内无新步判定回合结束）。
pub const DEFAULT_INTERACTIVE_QUIET_PERIOD: Duration = Duration::from_millis(1500);
/// 默认交互错误停滞超时（ERROR_MESSAGE 后 15 秒无恢复步则判败）。
pub const DEFAULT_INTERACTIVE_ERROR_STALL_TIMEOUT: Duration = Duration::from_secs(15);
/// 等待结构化 user_input 确认的上限；已接单的回合不受此时限影响。
pub const DEFAULT_TRANSCRIPT_STALL_TIMEOUT: Duration = Duration::from_secs(45);
/// 默认 /model 切换日志确认等待窗口。
pub const DEFAULT_MODEL_SWITCH_TIMEOUT: Duration = Duration::from_millis(2000);
/// 默认续跑加载就绪等待上限（防 --conversation 启动竞态）。
pub const DEFAULT_RESUME_READY_TIMEOUT: Duration = Duration::from_secs(5);
/// 默认 Esc 中断确认等待窗口。
pub const DEFAULT_ESC_INTERRUPT_TIMEOUT: Duration = Duration::from_millis(1500);
/// 默认转录轮询间隔。
pub const DEFAULT_TRANSCRIPT_POLL_INTERVAL: Duration = Duration::from_millis(80);

/// 单回合可选参数（保持旧 `run_turn` 签名兼容）。
#[derive(Clone, Default)]
pub struct AgyTurnOptions {
    pub mcp_env: Option<AgyMcpSessionEnv>,
    /// 是否启用持续 NDJSON（默认关闭，走单次 `--print=` 模式）。
    pub resident: bool,
}

/// 查找仓库内置的 `bridge/agy/agy-pty.py` 脚本路径。
pub fn default_pty_script() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("bridge/agy/agy-pty.py"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bridge/agy/agy-pty.py"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(std::fs::canonicalize(&c).unwrap_or(c));
        }
    }
    None
}

/// 默认 `~/.gemini/antigravity-cli/settings.json` 路径。
pub fn default_agy_settings_path() -> Option<PathBuf> {
    super::user_home_dir().map(|h| h.join(".gemini").join("antigravity-cli").join("settings.json"))
}

pub fn transcript_file_path(brain_dir: &Path, conv_id: &str) -> PathBuf {
    brain_dir
        .join(conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript_full.jsonl")
}

/// 只读解析会话 `transcript_full.jsonl` 的全部完整步骤行。
pub fn read_transcript_steps(brain_dir: &Path, conv_id: &str) -> Vec<Value> {
    if conv_id.trim().is_empty() {
        return Vec::new();
    }
    let path = transcript_file_path(brain_dir, conv_id);
    let Ok(file) = std::fs::OpenOptions::new().read(true).open(&path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            out.push(v);
        }
    }
    out
}

#[cfg(windows)]
fn transcript_identity(file: &std::fs::File) -> Option<(u64, u128)> {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    #[repr(C)]
    struct FileIdInfo { volume: u64, id: [u8; 16] }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(handle: RawHandle, class: i32, info: *mut FileIdInfo, size: u32) -> i32;
    }
    let mut info = FileIdInfo { volume: 0, id: [0; 16] };
    // SAFETY: the file handle remains open and info has the FILE_ID_INFO layout.
    let ok = unsafe { GetFileInformationByHandleEx(file.as_raw_handle(), 18, &mut info, std::mem::size_of::<FileIdInfo>() as u32) };
    (ok != 0).then(|| (info.volume, u128::from_ne_bytes(info.id)))
}

#[cfg(unix)]
fn transcript_identity(file: &std::fs::File) -> Option<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata().ok()?;
    Some((m.dev(), m.ino().into()))
}

#[cfg(not(any(unix, windows)))]
fn transcript_identity(_: &std::fs::File) -> Option<(u64, u128)> { None }

/// 增量读取 `transcript_full.jsonl`（按文件偏移只解析新增行，避免长会话重复全量解析）。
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
            if self.snapshot.take().is_some() { self.invalidate(); }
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

pub fn is_transcript_error_step(step: &Value) -> bool {
    step.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.contains("ERROR"))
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
    content.strip_prefix("<USER_REQUEST>\n")
        .and_then(|rest| rest.strip_prefix(prompt))
        .and_then(|rest| rest.strip_prefix("\n</USER_REQUEST>"))
        .is_some_and(|tail| tail.is_empty() || tail.starts_with("\n<ADDITIONAL_METADATA>\n"))
}

pub(super) fn submitted_steps<'a>(steps: &'a [Value], prompt: &str) -> &'a [Value] {
    let Some(start) = steps.iter().position(|step| {
        is_user_input(step) && step.get("content").and_then(Value::as_str).is_some_and(|content| is_submitted_prompt(content, prompt))
    }) else { return &[]; };
    let rest = &steps[start..];
    let end = rest.iter().skip(1).position(is_user_input).map_or(rest.len(), |i| i + 1);
    &rest[..end]
}

pub(super) enum ResidentTurnOutcome {
    Completed,
    Cancelled,
    RateLimited {
        message: String,
        conv_id: Option<String>,
        had_side_effects: bool,
        last_tool: Option<String>,
    },
    FallbackToPrint(String), // Only before delivery is possible.
    FailedAfterDispatch(String),
}

pub(super) fn warn_resident_fallback(
    reason: &str,
    session_id: &str,
    ev_tx: &mpsc::UnboundedSender<Result<BackendEvent, ProviderError>>,
) {
    eprintln!("warning: [agy_resident] session={session_id} falling back to -p mode: {reason}");
    let _ = ev_tx.send(Ok(BackendEvent::Warning {
        message: format!("AGY_RESIDENT_FALLBACK: 常驻交互模式尚未投递消息（{reason}），回退至 -p 单次模式"),
    }));
}

pub(super) async fn emit_resident_rate_limited(
    model_id: &str,
    rl_msg: String,
    conv_id: Option<String>,
    had_side_effects: bool,
    last_tool: Option<String>,
    usage_probe: &Arc<crate::agy_usage::UsageProbe>,
    session_state: &Arc<Mutex<AgySessionState>>,
    ev_tx: &mpsc::UnboundedSender<Result<BackendEvent, ProviderError>>,
) {
    if let Some(cid) = conv_id {
        session_state.lock().expect("session_state").conversation_id = Some(cid);
    }
    let bucket_id = bucket_for_model(model_id);
    let snap = usage_probe.query().await.ok();
    let reset_time = snap
        .as_ref()
        .and_then(|s| s.bucket_for_model(model_id).earliest_reset_time().map(str::to_owned));
    let continuation_hint = if had_side_effects {
        let mut g = session_state.lock().expect("session_state");
        g.was_interrupted = true;
        g.last_active_tool = last_tool;
        let tool = g.last_active_tool.clone().unwrap_or_else(|| "无".to_owned());
        format!(
            "；本回合已执行工具步骤（最后活跃工具 {tool}），未自动重放原任务，下一回合将按「上一回合被中断」续接"
        )
    } else {
        String::new()
    };
    let _ = ev_tx.send(Err(ProviderError::RateLimited {
        message: format!(
            "RESOURCE_EXHAUSTED for {} (reset_time={:?}): {}{continuation_hint}",
            bucket_id.as_str(),
            reset_time,
            rl_msg
        ),
        retry_after_ms: None,
    }));
}
