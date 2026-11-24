//! AGY resident options, incremental transcript reasoning, and legacy probe helpers.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::{BackendEvent, ProviderError};
use serde_json::{json, Value};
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

/// 解析 Python 可执行文件路径。
pub fn resolve_python_bin(configured: Option<&Path>) -> PathBuf {
    if let Some(p) = configured {
        return p.to_path_buf();
    }
    if let Ok(env_py) = std::env::var("HARNESS_PYTHON_BIN") {
        let trimmed = env_py.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from("python")
}

fn clean_workspace_path(cwd: &Path) -> String {
    let resolved = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|base| base.join(cwd))
            .unwrap_or_else(|_| cwd.to_path_buf())
    };
    let canon = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let raw = canon.to_string_lossy().into_owned();
    #[cfg(windows)]
    let raw = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
    }.replace('/', r"\");
    raw
}

fn same_workspace_path(a: &str, b: &str) -> bool {
    let na = a.trim_end_matches(['/', '\\']);
    let nb = b.trim_end_matches(['/', '\\']);
    #[cfg(windows)]
    {
        na.replace('/', r"\").eq_ignore_ascii_case(&nb.replace('/', r"\"))
    }
    #[cfg(not(windows))]
    {
        na == nb
    }
}

/// 原子更新 `settings.json` 的 `trustedWorkspaces`，保留所有其他键，不重复写入。
pub fn ensure_trusted_workspace(cwd: &Path, settings_path: &Path) -> std::io::Result<bool> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    let norm = clean_workspace_path(cwd);
    let mut cfg: Value = match std::fs::read_to_string(settings_path) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    };
    if !cfg.is_object() {
        cfg = json!({});
    }
    let obj = cfg.as_object_mut().expect("object");
    let mut list: Vec<Value> = obj
        .get("trustedWorkspaces")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if list
        .iter()
        .filter_map(Value::as_str)
        .any(|existing| same_workspace_path(existing, &norm))
    {
        return Ok(false);
    }
    list.push(Value::String(norm));
    obj.insert("trustedWorkspaces".to_owned(), Value::Array(list));

    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = settings_path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    let mut payload = serde_json::to_string_pretty(&cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    std::fs::write(&tmp, payload)?;
    if let Err(rename_err) = std::fs::rename(&tmp, settings_path) {
        std::fs::copy(&tmp, settings_path).map_err(|_| rename_err)?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(true)
}

/// 构造常驻交互模式 `agy` 参数：沿用 `-p` 模式的 `--model`/`--agent`/`--settings`，
/// 去掉 `--print` 与 `stream-json`，加上 `--log-file`；仅在新建会话首轮传 `-i`（续跑不传 `-i` 以防分叉竞态）。
pub fn build_interactive_argv(
    model_id: &str,
    agent_name: &str,
    conversation_id: Option<&str>,
    settings_json: &str,
    log_file: Option<&Path>,
    initial_prompt: Option<&str>,
) -> Result<Vec<String>, ProviderError> {
    if model_id.trim().is_empty() {
        return Err(ProviderError::Protocol {
            message: "agy-bridge requires explicit --model to avoid Argon default".to_owned(),
        });
    }
    let has_conv = conversation_id.is_some_and(|s| !s.trim().is_empty());
    let mut args = vec![
        "--model".to_owned(),
        model_id.to_owned(),
        "--agent".to_owned(),
        agent_name.to_owned(),
    ];
    if let Some(conv) = conversation_id.filter(|s| !s.trim().is_empty()) {
        args.push("--conversation".to_owned());
        args.push(conv.to_owned());
    }
    args.push("--settings".to_owned());
    args.push(settings_json.to_owned());
    if let Some(log) = log_file {
        args.push("--log-file".to_owned());
        args.push(log.to_string_lossy().into_owned());
    }
    if !has_conv {
        if let Some(prompt) = initial_prompt.filter(|p| !p.is_empty() && p.len() <= 8000 && !p.contains('\0')) {
            args.push("-i".to_owned());
            args.push(prompt.to_owned());
        }
    }
    Ok(args)
}

pub fn encode_pty_input(text: &str, paste: bool) -> String {
    let mut s = serde_json::to_string(&json!({
        "type": "input",
        "text": text,
        "paste": paste,
    }))
    .unwrap_or_else(|_| "{\"type\":\"input\",\"text\":\"\"}".to_owned());
    s.push('\n');
    s
}

pub fn encode_pty_esc() -> String {
    "{\"type\":\"esc\"}\n".to_owned()
}

pub fn encode_pty_kill() -> String {
    "{\"type\":\"kill\"}\n".to_owned()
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

/// 旧诊断工具：按提示词前缀查找目录。不能用作常驻进程的归属或投递证据。
pub fn match_new_conversation(
    brain_dir: &Path,
    known_dirs: &HashSet<String>,
    prompt_needle: &str,
) -> Option<String> {
    let needle: String = prompt_needle.trim().chars().take(200).collect();
    let entries = std::fs::read_dir(brain_dir).ok()?;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if known_dirs.contains(&name) {
            continue;
        }
        let steps = read_transcript_steps(brain_dir, &name);
        let Some(user_step) = steps
            .iter()
            .find(|st| st.get("type").and_then(Value::as_str) == Some("USER_INPUT"))
        else {
            continue;
        };
        if needle.is_empty() {
            return Some(name);
        }
        if let Some(content) = user_step.get("content").and_then(Value::as_str) {
            if content.contains(&needle) {
                return Some(name);
            }
        }
    }
    None
}

/// 旧诊断工具：对比目录发现结果。常驻续跑只接受实例实际报告的 ID。
pub fn detect_resume_fork(
    requested_conv: &str,
    brain_dir: &Path,
    known_dirs: &HashSet<String>,
    prompt_needle: &str,
) -> Option<String> {
    if requested_conv.trim().is_empty() {
        return None;
    }
    let found = match_new_conversation(brain_dir, known_dirs, prompt_needle)?;
    if found != requested_conv {
        Some(found)
    } else {
        None
    }
}

/// 判断 `--conversation <id>` 续跑模式下的 `agy` 日志是否已完成会话流订阅与首次重绘。
pub fn is_agy_resume_ready(log_text: &str, conv_id: &str) -> bool {
    if conv_id.trim().is_empty() {
        return false;
    }
    let subscription = format!("Starting conversation update stream for {conv_id}");
    log_text.lines().skip_while(|line| !line.trim_end().ends_with(&subscription))
        .skip(1).any(|line| {
            if let Some((_, redraw_id)) = line.split_once("Full redraw completed (RerenderAll) for conversation ") {
                redraw_id.split_ascii_whitespace().next() == Some(conv_id)
            } else {
                line.trim() == "Full redraw completed" || line.trim() == "CLI ready for user input"
            }
        })
}

/// 判断无会话首轮（超长 prompt 未走 `-i` 时）TUI 是否完成首次重绘。
pub fn is_agy_initial_tui_ready(log_text: &str) -> bool {
    log_text.lines().any(|line| line.trim() == "CLI ready for user input" || line.contains("Full redraw completed"))
}

fn cap_word(s: &str) -> String {
    match s {
        "xhigh" => "XHigh".to_owned(),
        "oss" => "OSS".to_owned(),
        "gpt" => "GPT".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// 将模型 ID 映射为 `agy` 日志中的 `Propagating selected model override to backend: label="..."` 标签。
pub fn expected_agy_backend_label(model_id: &str) -> Option<String> {
    let m = model_id.trim();
    if let Some(rest) = m.strip_prefix("gemini-pro-orchestrator") {
        return match rest {
            "" => Some("Orchestrator (Carbon)".to_owned()),
            "-neon" => Some("Orchestrator (Neon)".to_owned()),
            "-argon" => Some("Orchestrator (Argon)".to_owned()),
            _ => None,
        };
    }
    if let Some(rest) = m.strip_prefix("gemini-") {
        let parts: Vec<&str> = rest.split('-').collect();
        if parts.len() == 3
            && parts[0].chars().all(|c| c.is_ascii_digit() || c == '.')
            && matches!(parts[2], "low" | "medium" | "high" | "xhigh")
        {
            return Some(format!(
                "Gemini {} {} ({})",
                parts[0],
                cap_word(parts[1]),
                cap_word(parts[2])
            ));
        }
    }
    if let Some(rest) = m.strip_prefix("claude-") {
        let parts: Vec<&str> = rest.split('-').collect();
        if parts.len() == 4
            && parts[1].chars().all(|c| c.is_ascii_digit())
            && parts[2].chars().all(|c| c.is_ascii_digit())
            && matches!(parts[3], "low" | "medium" | "high" | "xhigh")
        {
            return Some(format!(
                "Claude {} {}.{} ({})",
                cap_word(parts[0]),
                parts[1],
                parts[2],
                cap_word(parts[3])
            ));
        }
    }
    if m == "gpt-oss-120b-medium" {
        return Some("GPT-OSS 120B (Medium)".to_owned());
    }
    None
}

/// 检查 `/model <id>` 发送后的增量日志是否确认新模型已生效。
/// - `Some(true)`：日志明确确认切换成功；
/// - `Some(false)`：日志明确报错（如未知模型）或落到了错误的后端标签；
/// - `None`：日志尚未写入结果，继续等待。
pub fn confirm_model_switch_in_log(log_delta: &str, target_model_id: &str) -> Option<bool> {
    if log_delta.contains("Unknown model ID")
        || log_delta.contains("Please use the /model command to select a valid model")
        || log_delta.contains("couldn't save its planner")
    {
        return Some(false);
    }
    let marker = "Propagating selected model override to backend: label=\"";
    let resolve_marker = format!("Resolving model {}", target_model_id.trim());
    let search_slice = match log_delta.find(&resolve_marker) {
        Some(idx) => &log_delta[idx..],
        None => {
            if let Some(expected) = expected_agy_backend_label(target_model_id) {
                let exact = format!("{marker}{expected}\"");
                if log_delta.contains(&exact) {
                    return Some(true);
                }
            }
            return None;
        }
    };
    let mut last_label: Option<&str> = None;
    let mut rest = search_slice;
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        if let Some(end) = after.find('"') {
            last_label = Some(&after[..end]);
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    let label = last_label?;
    if let Some(expected) = expected_agy_backend_label(target_model_id) {
        Some(label == expected)
    } else {
        Some(!label.trim().is_empty())
    }
}

pub fn is_transcript_error_step(step: &Value) -> bool {
    step.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.contains("ERROR"))
}

fn extract_step_error_text(step: &Value) -> String {
    if let Some(s) = step.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return s.to_owned();
    }
    if let Some(s) = step
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return s.to_owned();
    }
    if let Some(s) = step.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return s.to_owned();
    }
    "agy interactive error".to_owned()
}

/// 交互回合状态判定结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InteractiveTurnVerdict {
    Pending,
    Completed { text: String, interrupts: usize },
    Failed { error: String },
}

/// 分类转录结果；调用方还必须确认交互终端可接单，不能把静默当成就绪。
pub fn evaluate_interactive_turn(
    turn_steps: &[Value],
    quiet_elapsed: Duration,
    quiet_period: Duration,
    error_stall_timeout: Duration,
    pty_exited: bool,
    host_tool_active: bool,
) -> InteractiveTurnVerdict {
    let Some(user_pos) = turn_steps
        .iter()
        .position(|st| st.get("type").and_then(Value::as_str) == Some("USER_INPUT"))
    else {
        return if pty_exited {
            InteractiveTurnVerdict::Failed {
                error: "agy interactive exited before recording user input".to_owned(),
            }
        } else {
            InteractiveTurnVerdict::Pending
        };
    };
    let since_user = &turn_steps[user_pos + 1..];
    if since_user.is_empty() {
        return if pty_exited {
            InteractiveTurnVerdict::Failed {
                error: "agy interactive exited without model response".to_owned(),
            }
        } else {
            InteractiveTurnVerdict::Pending
        };
    }
    let last = &since_user[since_user.len() - 1];
    let has_tool_calls = last
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    let is_final_candidate = last.get("source").and_then(Value::as_str) == Some("MODEL")
        && last.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
        && last.get("status").and_then(Value::as_str) == Some("DONE")
        && !has_tool_calls;

    if is_final_candidate {
        if !host_tool_active && (pty_exited || quiet_elapsed >= quiet_period) {
            let text = last
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let interrupts = since_user
                .iter()
                .filter(|st| is_transcript_error_step(st))
                .count();
            return InteractiveTurnVerdict::Completed { text, interrupts };
        }
        return InteractiveTurnVerdict::Pending;
    }

    if is_transcript_error_step(last) {
        if pty_exited || quiet_elapsed >= error_stall_timeout {
            return InteractiveTurnVerdict::Failed {
                error: extract_step_error_text(last),
            };
        }
        return InteractiveTurnVerdict::Pending;
    }

    if pty_exited {
        InteractiveTurnVerdict::Failed {
            error: "agy interactive exited before turn completed".to_owned(),
        }
    } else {
        InteractiveTurnVerdict::Pending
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
