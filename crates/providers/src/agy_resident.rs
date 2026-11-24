//! AGY 后台常驻交互模式（ConPTY 宿主 + transcript_full.jsonl 增量流）
//! Background resident interactive mode for AGY bridge.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::{BackendEvent, ProviderError};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    bucket_for_model, is_rate_limit_text, AgyBridgeConfig, AgyCommandRunner, AgyMcpSessionEnv,
    AgySessionState, AgyStreamParser,
};

/// 默认交互回合静默收尾窗口（1.5 秒内无新步判定回合结束）。
pub const DEFAULT_INTERACTIVE_QUIET_PERIOD: Duration = Duration::from_millis(1500);
/// 默认交互错误停滞超时（ERROR_MESSAGE 后 15 秒无恢复步则判败）。
pub const DEFAULT_INTERACTIVE_ERROR_STALL_TIMEOUT: Duration = Duration::from_secs(15);
/// 默认已投递回合的转录停滞时限；超时结束回合，不重发。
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
    /// 是否启用后台常驻交互模式（默认关闭，走单次 `--print=` 模式）。
    pub resident: bool,
}

/// `agy-pty.py` stdout 输出的事件行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PtyHostEvent {
    Started { pid: u32 },
    Exit { code: Option<i32> },
    Error { message: String },
    NotStarted { message: String },
}

/// 向常驻 `agy-pty.py` stdin 写入控制 JSON 行的抽象接口（便于单测替身注入）。
pub trait ResidentPtyStdin: Send + Sync {
    fn write_line(&self, json_line: &str) -> Result<(), ProviderError>;
}

struct SystemPtyStdin {
    inner: Mutex<Option<ChildStdin>>,
}

impl ResidentPtyStdin for SystemPtyStdin {
    fn write_line(&self, json_line: &str) -> Result<(), ProviderError> {
        let mut guard = self.inner.lock().expect("pty_stdin");
        let Some(stdin) = guard.as_mut() else {
            return Err(ProviderError::Transport {
                message: "resident PTY stdin already closed".to_owned(),
                retryable: true,
            });
        };
        stdin
            .write_all(json_line.as_bytes())
            .and_then(|_| {
                if !json_line.ends_with('\n') {
                    stdin.write_all(b"\n")
                } else {
                    Ok(())
                }
            })
            .and_then(|_| stdin.flush())
            .map_err(|e| ProviderError::Transport {
                message: format!("failed writing to resident PTY stdin: {e}"),
                retryable: true,
            })
    }
}

/// 启动后的常驻交互进程句柄。
pub struct SpawnedAgyResident {
    pub host_pid: u32,
    pub stdin: Arc<dyn ResidentPtyStdin>,
    pub events: mpsc::UnboundedReceiver<PtyHostEvent>,
    pub stderr_buf: Arc<Mutex<String>>,
    pub kill_fn: Arc<dyn Fn(u32) + Send + Sync>,
}

// Move this owner through the oneshot itself: successful send does not imply
// that receiving the child won the cancellation race.
struct ResidentProcess {
    pid: u32,
    log_file: PathBuf,
    kill: Arc<dyn Fn(u32) + Send + Sync>,
}

impl Drop for ResidentProcess {
    fn drop(&mut self) {
        (self.kill)(self.pid);
        let _ = std::fs::remove_file(&self.log_file);
        let _ = std::fs::remove_file(self.log_file.with_extension("screen"));
    }
}

pub(super) struct ResidentSessionEntry {
    host_pid: u32,
    model_id: Option<String>,
    conversation_id: Option<String>,
    cwd: PathBuf,
    settings_json: String,
    mcp_catalog_id: Option<String>,
    log_file: PathBuf,
    stdin: Arc<dyn ResidentPtyStdin>,
    events: Option<mpsc::UnboundedReceiver<PtyHostEvent>>,
    stderr_buf: Arc<Mutex<String>>,
    _process: ResidentProcess,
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

pub fn parse_pty_host_line(line: &str) -> Option<PtyHostEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let v: Value = serde_json::from_str(trimmed).ok()?;
    match v.get("event").and_then(Value::as_str)? {
        "started" => {
            let pid = v.get("pid").and_then(Value::as_u64)? as u32;
            Some(PtyHostEvent::Started { pid })
        }
        "exit" => {
            let code = v.get("code").and_then(Value::as_i64).map(|c| c as i32);
            Some(PtyHostEvent::Exit { code })
        }
        event @ ("error" | "not_started") => {
            let message = v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown pty error")
                .to_owned();
            Some(if event == "not_started" { PtyHostEvent::NotStarted { message } } else { PtyHostEvent::Error { message } })
        }
        _ => None,
    }
}

pub(super) fn spawn_system_resident(
    python_bin: &Path,
    pty_script: &Path,
    agy_bin: &Path,
    args: &[String],
    cwd: &Path,
    screen_log: Option<&Path>,
    env_vars: &[(String, String)],
) -> Result<SpawnedAgyResident, ProviderError> {
    if !pty_script.is_file() {
        return Err(ProviderError::Transport {
            message: format!("agy-pty.py not found at {}", pty_script.display()),
            retryable: false,
        });
    }
    let cwd = clean_workspace_path(cwd);
    let build_cmd = || {
        let mut cmd = harness_process::command(python_bin);
        cmd.arg("-I")
            .arg(pty_script)
            .arg("--cwd")
            .arg(&cwd);
        if let Some(screen) = screen_log {
            cmd.arg("--screen").arg(screen);
        }
        cmd.arg("--").arg(agy_bin).args(args);
        cmd.current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env_vars {
            cmd.env(k, v);
        }
        cmd
    };
    #[cfg(windows)]
    let launch = harness_tools::JobObject::new().and_then(|job| {
        let child = harness_tools::spawn_in_job(&mut build_cmd(), &job)?;
        Ok((child, job))
    });
    #[cfg(not(windows))]
    let launch: std::io::Result<(Child, harness_tools::JobObject)> = {
        let _ = build_cmd;
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "ConPTY requires Windows"))
    };
    let (mut child, job): (Child, _) = launch.map_err(|e| {
        ProviderError::Transport {
            message: format!(
                "failed to spawn resident agy-pty ({} {}): {e}",
                python_bin.display(),
                pty_script.display()
            ),
            retryable: true,
        }
    })?;
    let host_pid = child.id();
    let stdin = Arc::new(SystemPtyStdin {
        inner: Mutex::new(child.stdin.take()),
    });
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_buf_writer = Arc::clone(&stderr_buf);

    std::thread::spawn(move || {
        if let Some(mut err) = stderr {
            let mut raw = Vec::new();
            let _ = err.read_to_end(&mut raw);
            let text = String::from_utf8_lossy(&raw);
            let mut g = stderr_buf_writer.lock().expect("pty_stderr");
            g.push_str(&text);
            if g.len() > 8192 {
                let cut = g.len() - 8192;
                let boundary = g.char_indices().map(|(i, _)| i).find(|&i| i >= cut).unwrap_or(0);
                *g = g[boundary..].to_owned();
            }
        }
    });

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let job = Arc::new(Mutex::new(Some(job)));
    let wait_job = Arc::downgrade(&job);
    std::thread::spawn(move || {
        let mut saw_exit_event = false;
        if let Some(out) = stdout {
            let mut reader = BufReader::new(out);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(ev) = parse_pty_host_line(&line) {
                            if matches!(ev, PtyHostEvent::Exit { .. }) {
                                saw_exit_event = true;
                            }
                            if ev_tx.send(ev).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        let code = child.wait().ok().and_then(|st| st.code());
        if let Some(job) = wait_job.upgrade() {
            close_resident_job(&job);
        }
        if !saw_exit_event {
            let _ = ev_tx.send(PtyHostEvent::Exit { code });
        }
    });

    Ok(SpawnedAgyResident {
        host_pid,
        stdin,
        events: ev_rx,
        stderr_buf,
        kill_fn: Arc::new(move |_| close_resident_job(&job)),
    })
}

fn close_resident_job(job: &Mutex<Option<harness_tools::JobObject>>) {
    if let Some(job) = job.lock().expect("resident_job").take() {
        let _ = job.terminate(1);
    }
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
    steps: Vec<Value>,
    snapshot: Option<((u64, u128), u64)>,
    generation: u64,
}

impl IncrementalTranscriptReader {
    pub fn new() -> Self {
        Self::default()
    }

    // Resumed turns must start after a readable, complete baseline. Starting
    // from zero if the existing transcript is temporarily inaccessible could
    // emit an old response for an identical prompt when it reappears.
    fn turn_start(&mut self, brain_dir: &Path, cid: &str) -> Option<usize> {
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

pub(super) fn kill_and_remove_resident(
    resident_sessions: &Mutex<HashMap<String, ResidentSessionEntry>>,
    session_id: &str,
) -> bool {
    let removed = resident_sessions.lock().expect("resident_sessions").remove(session_id);
    let Some(entry) = removed else {
        return false;
    };
    drop(entry);
    true
}

fn read_file_from_offset(path: &Path, offset: u64) -> String {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = std::fs::OpenOptions::new().read(true).open(path) else {
        return String::new();
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn file_byte_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

// Startup subscriptions can point to a previous conversation. Use the
// send event written to this instance's private --log-file, not a scan of
// the shared brain directory or the conversation shown during startup.
const SEND_LOG: &str = "SEND_USER_CASCADE_MESSAGE_LATENCY latency breakdown: map[";

fn reported_turn(log: &str) -> Option<(&str, &str)> {
    let mut rest = log;
    while let Some((line, after)) = rest.split_once('\n') {
        rest = after;
        let Some((prefix, fields)) = line.split_once(SEND_LOG) else { continue; };
        if !prefix.split_ascii_whitespace().last().is_some_and(|site| site.starts_with("latency_breakdown.go:") && site.ends_with(']')) {
            continue;
        }
        let id = fields.split_ascii_whitespace().find_map(|field| field.strip_prefix("cascade_id:"))?;
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Some((id, after));
        }
    }
    None
}

fn input_ready(log: &str, cid: &str) -> bool {
    let completed = format!("Stream completed for {cid}, clearing ResponsePending");
    log.lines().any(|line| {
        line.trim() == "CLI ready for user input"
            || (line.contains("conversation_manager.go:") && line.ends_with(&completed))
    })
}

// The console paints these status hints in gray, on the footer line. A
// READY render counts only after a BUSY render from the same turn (the
// initial TUI also shows the shortcuts hint). Unknown layouts fail closed.
const BUSY_FOOTER: &str = "\x1b[90mesc to cancel";
const READY_FOOTER: &str = "\x1b[90m? for shortcuts";
const SCREEN_OVERLAP: usize = READY_FOOTER.len() + b"\r\x1b[m".len() - 1;

// A render patch can return the carriage before resetting the footer style.
// Require the entire exact styled label, not an unstyled substring or silence.
fn footer_len(paint: &[u8], label: &str) -> Option<usize> {
    let tail = paint.strip_prefix(label.as_bytes())?;
    let reset = tail.strip_prefix(b"\r").unwrap_or(tail);
    reset.starts_with(b"\x1b[m").then(|| label.len() + tail.len() - reset.len() + 3)
}

struct ResidentScreen {
    offset: u64,
    tail: Vec<u8>,
    busy: Option<bool>,
}

impl ResidentScreen {
    fn new(offset: u64) -> Self {
        Self { offset, tail: Vec::new(), busy: None }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let old_len = self.tail.len();
        self.tail.extend_from_slice(bytes);
        for (idx, &byte) in self.tail.iter().enumerate() {
            if byte != 0x1b { continue; }
            let paint = &self.tail[idx..];
            if footer_len(paint, BUSY_FOOTER).is_some_and(|len| idx + len > old_len) {
                self.busy = Some(true);
            } else if self.busy.is_some() && footer_len(paint, READY_FOOTER).is_some_and(|len| idx + len > old_len) {
                self.busy = Some(false);
            }
        }
        self.tail.drain(..self.tail.len().saturating_sub(SCREEN_OVERLAP));
    }

    fn refresh(&mut self, path: &Path) {
        use std::io::{Seek, SeekFrom};
        let Ok(mut file) = std::fs::File::open(path) else { return; };
        let Ok(len) = file.metadata().map(|m| m.len()) else { return; };
        if len < self.offset {
            // Do not recover readiness from a different render history.
            *self = Self::new(len);
        }
        if len == self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() { return; }
        let mut bytes = [0; 8192];
        while self.offset < len {
            let limit = (len - self.offset).min(bytes.len() as u64) as usize;
            let Ok(n) = file.read(&mut bytes[..limit]) else { break; };
            if n == 0 { break; }
            self.offset += n as u64;
            self.feed(&bytes[..n]);
        }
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

fn submitted_steps<'a>(steps: &'a [Value], prompt: &str) -> &'a [Value] {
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

fn delivery_failure(reason: String, possibly_dispatched: bool) -> ResidentTurnOutcome {
    if possibly_dispatched { ResidentTurnOutcome::FailedAfterDispatch(reason) }
    else { ResidentTurnOutcome::FallbackToPrint(reason) }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_resident_turn_attempt(
    config: &AgyBridgeConfig,
    runner: &Arc<dyn AgyCommandRunner>,
    resident_sessions: &Arc<Mutex<HashMap<String, ResidentSessionEntry>>>,
    session_state: &Arc<Mutex<AgySessionState>>,
    session_id: &str,
    model_id: &str,
    agent_name: &str,
    agy_version: &str,
    cwd: &Path,
    settings_json: &str,
    env_vars: &[(String, String)],
    mcp_env: &Option<AgyMcpSessionEnv>,
    effective_prompt: &str,
    initial_conv: Option<String>,
    turn_tool_cancel: &CancellationToken,
    cancel: &CancellationToken,
    cancel_rx: &mut mpsc::UnboundedReceiver<()>,
    cancel_started_flag: &Arc<std::sync::atomic::AtomicBool>,
    ev_tx: &mpsc::UnboundedSender<Result<BackendEvent, ProviderError>>,
) -> ResidentTurnOutcome {
    static LOG_SEQ: AtomicU64 = AtomicU64::new(1);

    let Some(brain_dir) = config.brain_dir.clone() else {
        return ResidentTurnOutcome::FallbackToPrint("brain_dir is not configured for transcript polling".to_owned());
    };

    let activity = mcp_env
        .as_ref()
        .map(|m| m.tool_activity.clone())
        .unwrap_or_default();
    let host_generation = activity.generation();
    let mcp_catalog_id = mcp_env.as_ref().and_then(|m| m.catalog_id.clone());

    let mut current_conv = initial_conv;
    let mut reused_ready: Option<(
        u32,
        Arc<dyn ResidentPtyStdin>,
        mpsc::UnboundedReceiver<PtyHostEvent>,
        PathBuf,
        Arc<Mutex<String>>,
    )> = None;

    // 1) Check if this session already has a live resident process.
    let existing = {
        let mut map = resident_sessions.lock().expect("resident_sessions");
        map.get_mut(session_id).map(|entry| {
            (
                entry.host_pid,
                entry.model_id.clone(),
                entry.cwd.clone(),
                entry.settings_json.clone(),
                entry.mcp_catalog_id.clone(),
                entry.log_file.clone(),
                Arc::clone(&entry.stdin),
                entry.events.take(),
                Arc::clone(&entry.stderr_buf),
            )
        })
    };

    if let Some((
        host_pid,
        prev_model,
        prev_cwd,
        prev_settings,
        prev_catalog,
        log_file,
        stdin,
        Some(mut events),
        stderr_buf,
    )) = existing
    {
        // Drain any pending host events to verify the process did not exit while idle.
        let mut died_detail: Option<String> = None;
        while let Ok(ev) = events.try_recv() {
            match ev {
                PtyHostEvent::Started { .. } => {}
                PtyHostEvent::Exit { code } => {
                    died_detail = Some(format!("exit code={code:?}"));
                }
                PtyHostEvent::Error { message } | PtyHostEvent::NotStarted { message } => {
                    died_detail = Some(message);
                }
            }
        }
        if events.is_closed() && died_detail.is_none() {
            died_detail = Some("PTY event stream closed".to_owned());
        }
        if let Some(detail) = died_detail {
            kill_and_remove_resident(resident_sessions, session_id);
            return ResidentTurnOutcome::FallbackToPrint(format!("resident process exited while idle ({detail})"));
        }

        let env_changed = prev_cwd != cwd
            || prev_settings != settings_json
            || prev_catalog != mcp_catalog_id;
        if env_changed {
            kill_and_remove_resident(resident_sessions, session_id);
        } else if prev_model.as_deref() != Some(model_id) {
            // Requirement 3: Try /model <id> first; if unconfirmed, kill & restart with same conversation id.
            let log_offset = file_byte_len(&log_file);
            if let Some(e) = resident_sessions.lock().expect("resident_sessions").get_mut(session_id) {
                e.model_id = None;
            }
            if stdin
                .write_line(&encode_pty_input(&format!("/model {model_id}"), false))
                .is_ok()
            {
                let deadline = tokio::time::Instant::now() + config.model_switch_timeout;
                let mut confirmed = false;
                let mut crashed_in_switch: Option<String> = None;
                loop {
                    if cancel.is_cancelled() || cancel_rx.try_recv().is_ok() {
                        kill_and_remove_resident(resident_sessions, session_id);
                        let _ = ev_tx.send(Err(ProviderError::Cancelled));
                        return ResidentTurnOutcome::Cancelled;
                    }
                    let delta = read_file_from_offset(&log_file, log_offset);
                    match confirm_model_switch_in_log(&delta, model_id) {
                        Some(true) => {
                            confirmed = true;
                            break;
                        }
                        Some(false) => break,
                        None => {}
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            kill_and_remove_resident(resident_sessions, session_id);
                            let _ = ev_tx.send(Err(ProviderError::Cancelled));
                            return ResidentTurnOutcome::Cancelled;
                        }
                        Some(()) = cancel_rx.recv() => {
                            kill_and_remove_resident(resident_sessions, session_id);
                            let _ = ev_tx.send(Err(ProviderError::Cancelled));
                            return ResidentTurnOutcome::Cancelled;
                        }
                        maybe_ev = events.recv() => {
                            match maybe_ev {
                                Some(PtyHostEvent::Started { .. }) => {}
                                Some(PtyHostEvent::Exit { code }) => {
                                    crashed_in_switch = Some(format!("exit code={code:?}"));
                                    break;
                                }
                                Some(PtyHostEvent::Error { message } | PtyHostEvent::NotStarted { message }) => {
                                    crashed_in_switch = Some(message);
                                    break;
                                }
                                None => {
                                    crashed_in_switch = Some("pty event stream closed".to_owned());
                                    break;
                                }
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(40)) => {}
                    }
                }
                if let Some(crash_msg) = crashed_in_switch {
                    kill_and_remove_resident(resident_sessions, session_id);
                    return ResidentTurnOutcome::FallbackToPrint(format!("resident crashed during /model switch ({crash_msg})"));
                }
                if confirmed {
                    if let Some(e) = resident_sessions.lock().expect("resident_sessions").get_mut(session_id) {
                        if e.host_pid == host_pid {
                            e.model_id = Some(model_id.to_owned());
                        }
                    }
                    reused_ready = Some((host_pid, stdin, events, log_file, stderr_buf));
                } else {
                    kill_and_remove_resident(resident_sessions, session_id);
                }
            } else {
                kill_and_remove_resident(resident_sessions, session_id);
            }
        } else {
            reused_ready = Some((host_pid, stdin, events, log_file, stderr_buf));
        }
    } else if existing.is_some() {
        kill_and_remove_resident(resident_sessions, session_id);
    }

    let requested_conv = current_conv.clone();
    let mut preexisting_conversations = HashSet::new();
    let mut transcript_reader = IncrementalTranscriptReader::new();
    let mut start_line = 0;
    let submit_log_offset;
    let submit_screen_offset;

    // 2) Either dispatch into the reused resident process or spawn a fresh resident process.
    let (host_pid, stdin, mut events, log_file, stderr_buf) = if let Some((
        hpid,
        stdin,
        events,
        log_file,
        stderr_buf,
    )) = reused_ready
    {
        if let Some(cid) = current_conv.as_deref() {
            let Some(line) = transcript_reader.turn_start(&brain_dir, cid) else {
                kill_and_remove_resident(resident_sessions, session_id);
                return ResidentTurnOutcome::FallbackToPrint("cannot establish a transcript baseline before submission".to_owned());
            };
            start_line = line;
        }
        submit_log_offset = file_byte_len(&log_file);
        submit_screen_offset = file_byte_len(&log_file.with_extension("screen"));
        if cancel.is_cancelled() || cancel_rx.try_recv().is_ok() {
            kill_and_remove_resident(resident_sessions, session_id);
            let _ = ev_tx.send(Err(ProviderError::Cancelled));
            return ResidentTurnOutcome::Cancelled;
        }
        if let Err(e) = stdin.write_line(&encode_pty_input(effective_prompt, true)) {
            kill_and_remove_resident(resident_sessions, session_id);
            return ResidentTurnOutcome::FailedAfterDispatch(format!("failed writing turn prompt to resident PTY: {e}"));
        }
        (hpid, stdin, events, log_file, stderr_buf)
    } else {
        if let Some(ref settings_path) = config.settings_path {
            if let Err(e) = ensure_trusted_workspace(cwd, settings_path) {
                return ResidentTurnOutcome::FallbackToPrint(format!("failed updating trustedWorkspaces ({}): {e}", settings_path.display()));
            }
        }
        if current_conv.is_none() {
            // This is only a veto for IDs that existed before startup. No directory
            // or prompt match serves as evidence of PTY ownership.
            match std::fs::read_dir(&brain_dir) {
                Ok(entries) => for entry in entries {
                    let Ok(entry) = entry else {
                        return ResidentTurnOutcome::FallbackToPrint("cannot snapshot existing conversation IDs".to_owned());
                    };
                    if let Ok(name) = entry.file_name().into_string() {
                        preexisting_conversations.insert(name);
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return ResidentTurnOutcome::FallbackToPrint(format!("cannot read existing conversation IDs: {e}")),
            }
        }
        let log_dir = config.log_dir.clone().unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&log_dir);
        let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
        let log_file = log_dir.join(format!(
            "harness-agy-resident-{}-{seq}.log",
            std::process::id()
        ));
        if let Err(e) = std::fs::OpenOptions::new().write(true).create_new(true).open(&log_file) {
            return ResidentTurnOutcome::FallbackToPrint(format!("cannot create private PTY log: {e}"));
        }
        let interactive_args = match build_interactive_argv(
            model_id,
            agent_name,
            current_conv.as_deref(),
            settings_json,
            Some(&log_file),
            Some(effective_prompt),
        ) {
            Ok(a) => a,
            Err(e) => {
                let _ = std::fs::remove_file(&log_file);
                return ResidentTurnOutcome::FallbackToPrint(format!("invalid interactive argv: {e}"));
            }
        };
        let prompt_sent_via_cli = interactive_args.iter().any(|a| a == "-i");
        let pty_script = config
            .pty_script
            .clone()
            .or_else(default_pty_script)
            .unwrap_or_else(|| PathBuf::from("bridge/agy/agy-pty.py"));
        let agy_bin = super::resolve_agy_bin(config.agy_bin.as_deref());
        let spawn_runner = Arc::clone(runner);
        let spawn_cwd = cwd.to_path_buf();
        let spawn_env = env_vars.to_vec();
        let spawn_log = log_file.clone();
        let spawn_screen = log_file.with_extension("screen");
        let (spawn_tx, spawn_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let res = spawn_runner.spawn_resident(
                &pty_script,
                &agy_bin,
                &interactive_args,
                &spawn_cwd,
                Some(&spawn_screen),
                &spawn_env,
            );
            let res = res.map(|child| {
                let owner = ResidentProcess {
                    pid: child.host_pid,
                    log_file: spawn_log,
                    kill: Arc::clone(&child.kill_fn),
                };
                (child, owner)
            });
            let _ = spawn_tx.send(res);
        });

        let (spawned, process) = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = std::fs::remove_file(&log_file);
                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                return ResidentTurnOutcome::Cancelled;
            }
            Some(()) = cancel_rx.recv() => {
                let _ = std::fs::remove_file(&log_file);
                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                return ResidentTurnOutcome::Cancelled;
            }
            res = tokio::time::timeout(config.startup_timeout, spawn_rx) => match res {
                Ok(Ok(Ok(child))) => child,
                Ok(Ok(Err(err))) => {
                    let _ = std::fs::remove_file(&log_file);
                    return ResidentTurnOutcome::FallbackToPrint(format!("PTY spawn failed: {err}"));
                }
                _ => {
                    let _ = std::fs::remove_file(&log_file);
                    return delivery_failure("PTY spawn deadline exceeded".to_owned(), prompt_sent_via_cli);
                }
            }
        };

        let host_pid = spawned.host_pid;
        let stdin = spawned.stdin;
        let mut events = spawned.events;
        let stderr_buf = spawned.stderr_buf;
        resident_sessions.lock().expect("resident_sessions").insert(
            session_id.to_owned(),
            ResidentSessionEntry {
                host_pid,
                model_id: Some(model_id.to_owned()),
                conversation_id: current_conv.clone(),
                cwd: cwd.to_path_buf(),
                settings_json: settings_json.to_owned(),
                mcp_catalog_id: mcp_catalog_id.clone(),
                log_file: log_file.clone(),
                stdin: Arc::clone(&stdin),
                events: None,
                stderr_buf: Arc::clone(&stderr_buf),
                _process: process,
            },
        );

        // Wait for {"event":"started","pid":...} from agy-pty.py.
        let started_res = tokio::select! {
            _ = cancel.cancelled() => {
                kill_and_remove_resident(resident_sessions, session_id);
                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                return ResidentTurnOutcome::Cancelled;
            }
            Some(()) = cancel_rx.recv() => {
                kill_and_remove_resident(resident_sessions, session_id);
                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                return ResidentTurnOutcome::Cancelled;
            }
            ev = tokio::time::timeout(config.startup_timeout, events.recv()) => ev,
        };
        match started_res {
            Ok(Some(PtyHostEvent::Started { .. })) => {}
            Ok(Some(PtyHostEvent::NotStarted { message })) => {
                kill_and_remove_resident(resident_sessions, session_id);
                return ResidentTurnOutcome::FallbackToPrint(format!("PTY did not launch AGY: {message}"));
            }
            Ok(Some(PtyHostEvent::Error { message })) => {
                kill_and_remove_resident(resident_sessions, session_id);
                return delivery_failure(format!("PTY host error on startup: {message}"), prompt_sent_via_cli);
            }
            Ok(Some(PtyHostEvent::Exit { code })) => {
                let err_tail = stderr_buf.lock().expect("pty_stderr").clone();
                kill_and_remove_resident(resident_sessions, session_id);
                return delivery_failure(format!("PTY host exited before start (code={code:?}): {err_tail}"), prompt_sent_via_cli);
            }
            Ok(None) => {
                let err_tail = stderr_buf.lock().expect("pty_stderr").clone();
                kill_and_remove_resident(resident_sessions, session_id);
                return delivery_failure(format!("PTY host closed stdout before started event: {err_tail}"), prompt_sent_via_cli);
            }
            Err(_) => {
                kill_and_remove_resident(resident_sessions, session_id);
                return delivery_failure("PTY host startup timed out waiting for started event".to_owned(), prompt_sent_via_cli);
            }
        }

        // If prompt was omitted from CLI (e.g. resuming --conversation <id>), wait for conversation stream ready then send via PTY stdin.
        if !prompt_sent_via_cli {
            let ready_deadline = tokio::time::Instant::now() + config.resume_ready_timeout;
            loop {
                let log_text = read_file_from_offset(&log_file, 0);
                let ready = match current_conv.as_deref() {
                    Some(cid) => is_agy_resume_ready(&log_text, cid),
                    None => is_agy_initial_tui_ready(&log_text),
                };
                if ready { break; }
                if tokio::time::Instant::now() >= ready_deadline {
                    kill_and_remove_resident(resident_sessions, session_id);
                    return ResidentTurnOutcome::FallbackToPrint("PTY did not confirm startup input readiness".to_owned());
                }
                tokio::select! {
                    _ = cancel.cancelled() => {
                        kill_and_remove_resident(resident_sessions, session_id);
                        let _ = ev_tx.send(Err(ProviderError::Cancelled));
                        return ResidentTurnOutcome::Cancelled;
                    }
                    Some(()) = cancel_rx.recv() => {
                        kill_and_remove_resident(resident_sessions, session_id);
                        let _ = ev_tx.send(Err(ProviderError::Cancelled));
                        return ResidentTurnOutcome::Cancelled;
                    }
                    maybe_ev = events.recv() => {
                        match maybe_ev {
                            Some(PtyHostEvent::Started { .. }) => {}
                            Some(PtyHostEvent::Exit { code }) => {
                                kill_and_remove_resident(resident_sessions, session_id);
                                return ResidentTurnOutcome::FallbackToPrint(format!("agy exited ({code:?}) before resume ready"));
                            }
                            Some(PtyHostEvent::Error { message } | PtyHostEvent::NotStarted { message }) => {
                                kill_and_remove_resident(resident_sessions, session_id);
                                return ResidentTurnOutcome::FallbackToPrint(format!("PTY error before resume ready: {message}"));
                            }
                            None => {
                                kill_and_remove_resident(resident_sessions, session_id);
                                return ResidentTurnOutcome::FallbackToPrint("PTY event stream closed before resume ready".to_owned());
                            }
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(40)) => {}
                }
            }
            if let Some(cid) = current_conv.as_deref() {
                let Some(line) = transcript_reader.turn_start(&brain_dir, cid) else {
                    kill_and_remove_resident(resident_sessions, session_id);
                    return ResidentTurnOutcome::FallbackToPrint("cannot establish a transcript baseline before submission".to_owned());
                };
                start_line = line;
            }
            submit_log_offset = file_byte_len(&log_file);
            submit_screen_offset = file_byte_len(&log_file.with_extension("screen"));
            if cancel.is_cancelled() || cancel_rx.try_recv().is_ok() {
                kill_and_remove_resident(resident_sessions, session_id);
                let _ = ev_tx.send(Err(ProviderError::Cancelled));
                return ResidentTurnOutcome::Cancelled;
            }
            if let Err(e) = stdin.write_line(&encode_pty_input(effective_prompt, true)) {
                kill_and_remove_resident(resident_sessions, session_id);
                return ResidentTurnOutcome::FailedAfterDispatch(format!("failed sending prompt to PTY: {e}"));
            }
        } else {
            submit_log_offset = 0;
            submit_screen_offset = 0;
        }
        (host_pid, stdin, events, log_file, stderr_buf)
    };

    // 3) Poll transcript_full.jsonl incrementally until turn completes, cancels, crashes, or stalls.
    let mut parser = AgyStreamParser::new(model_id.to_owned(), agy_version.to_owned(), Some(brain_dir.clone()));
    parser.conversation_id = current_conv.clone();

    let screen_file = log_file.with_extension("screen");
    let transcript_generation = transcript_reader.generation;
    let mut bound = false;
    let mut emitted_rel_indices: HashSet<usize> = HashSet::new();
    let mut last_sig = String::new();
    let mut last_progress_at = tokio::time::Instant::now();
    let turn_deadline = tokio::time::Instant::now() + config.turn_timeout;
    let mut pty_exited = false;
    let mut pty_exit_detail = String::new();
    let mut cancel_signal_count = 0usize;
    let mut ready_wait_started = None;
    let mut screen = ResidentScreen::new(submit_screen_offset);
    let mut grace_deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut poll_tick = tokio::time::interval(config.transcript_poll_interval.max(Duration::from_millis(10)));

    loop {
        screen.refresh(&screen_file);
        let log_delta = read_file_from_offset(&log_file, submit_log_offset);
        let report = reported_turn(&log_delta);
        if !bound {
            if let Some((reported, _)) = report {
                if requested_conv.as_deref().is_some_and(|cid| cid != reported) {
                    kill_and_remove_resident(resident_sessions, session_id);
                    return ResidentTurnOutcome::FailedAfterDispatch(format!("PTY reported conversation {reported} instead of the requested conversation"));
                }
                let claimed = {
                    let mut residents = resident_sessions.lock().expect("resident_sessions");
                    if preexisting_conversations.contains(reported) || residents.iter().any(|(sid, entry)| {
                        sid != session_id && entry.conversation_id.as_deref() == Some(reported)
                    }) {
                        false
                    } else if let Some(entry) = residents.get_mut(session_id).filter(|entry| entry.host_pid == host_pid) {
                        entry.conversation_id = Some(reported.to_owned());
                        true
                    } else { false }
                };
                if !claimed {
                    kill_and_remove_resident(resident_sessions, session_id);
                    return ResidentTurnOutcome::FailedAfterDispatch("PTY reported an already claimed conversation or closed before binding".to_owned());
                }
                bound = true;
                last_progress_at = tokio::time::Instant::now();
                if current_conv.is_none() {
                    current_conv = Some(reported.to_owned());
                    session_state.lock().expect("session_state").conversation_id = current_conv.clone();
                    let mut init_evs = Vec::new();
                    parser.maybe_capture_conv(Some(reported), &mut init_evs);
                    for item in init_evs { let _ = ev_tx.send(item); }
                }
            }
        }

        if cancel_signal_count == 0 && cancel.is_cancelled() {
            cancel_signal_count = 1;
        }
        while cancel_rx.try_recv().is_ok() {
            cancel_signal_count += 1;
        }
        if cancel_signal_count > 0 {
            cancel_started_flag.store(true, Ordering::Release);
            if cancel_signal_count == 1 && activity.is_active() && grace_deadline.is_none() {
                grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
            }
        }
        // Check if graceful tool wait completed after a single cancel signal.
        if cancel_signal_count > 0 && (!activity.is_active() || cancel_signal_count >= 2) {
            return interrupt_resident_turn(
                config,
                resident_sessions,
                session_state,
                session_id,
                host_pid,
                &stdin,
                events,
                &log_file,
                current_conv.as_deref().filter(|_| bound),
                screen,
                pty_exited,
                cancel_signal_count >= 2,
                turn_tool_cancel,
                mcp_env,
                parser.last_active_tool.clone(),
                cancel_rx,
                ev_tx,
            )
            .await;
        }

        if let Some(cid) = current_conv.as_deref().filter(|_| bound) {
            transcript_reader.refresh(&brain_dir, cid);
            if transcript_reader.generation != transcript_generation {
                // Cannot reliably relocate this turn: prompts can repeat in history.
                kill_and_remove_resident(resident_sessions, session_id);
                return ResidentTurnOutcome::FailedAfterDispatch("transcript changed; cannot locate submitted input safely".to_owned());
            }
            let turn_steps = submitted_steps(transcript_reader.steps.get(start_line..).unwrap_or_default(), effective_prompt);
            let sig = match turn_steps.last() {
                Some(last) => format!(
                    "{}:{}:{}:{}",
                    turn_steps.len(),
                    last.get("step_index").and_then(Value::as_u64).unwrap_or(u64::MAX),
                    last.get("status").and_then(Value::as_str).unwrap_or(""),
                    last.get("type").and_then(Value::as_str).unwrap_or("")
                ),
                None => String::new(),
            };
            if sig != last_sig {
                last_sig = sig;
                last_progress_at = tokio::time::Instant::now();
            }

            {
                for (rel_idx, step) in turn_steps.iter().enumerate().skip(1) {
                    if emitted_rel_indices.contains(&rel_idx) {
                        continue;
                    }
                    let is_done_model = step.get("source").and_then(Value::as_str) == Some("MODEL")
                        && step.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
                        && step.get("status").and_then(Value::as_str) == Some("DONE");
                    let is_err = is_transcript_error_step(step);
                    if is_done_model || is_err {
                        emitted_rel_indices.insert(rel_idx);
                        for item in parser.feed_transcript_step(Some(cid), step) {
                            let _ = ev_tx.send(item);
                        }
                    }
                }
            }

            if activity.is_active() {
                last_progress_at = tokio::time::Instant::now();
            }

            let verdict = evaluate_interactive_turn(
                turn_steps,
                last_progress_at.elapsed(),
                config.interactive_quiet_period,
                config.interactive_error_stall_timeout,
                pty_exited,
                activity.is_active(),
            );
            if !matches!(verdict, InteractiveTurnVerdict::Completed { .. }) {
                ready_wait_started = None;
            }
            match verdict {
                InteractiveTurnVerdict::Completed { text, .. } => {
                    let ready = report.is_some_and(|(_, tail)| input_ready(tail, cid))
                        || screen.busy == Some(false);
                    let waited = ready_wait_started.get_or_insert_with(tokio::time::Instant::now).elapsed();
                    if ready || pty_exited || waited >= config.esc_interrupt_timeout || tokio::time::Instant::now() >= turn_deadline {
                        // A matched final transcript is a valid result. Unknown CLI
                        // readiness is a reason to retire the PTY, not fail the answer.
                        if !ready || pty_exited {
                            kill_and_remove_resident(resident_sessions, session_id);
                        } else if let Some(entry) = resident_sessions.lock().expect("resident_sessions").get_mut(session_id).filter(|entry| entry.host_pid == host_pid) {
                            entry.events = Some(events);
                        }
                        for item in parser.finish_transcript_turn(Some(cid), Some(&text)) {
                            let _ = ev_tx.send(item);
                        }
                        return ResidentTurnOutcome::Completed;
                    }
                }
                InteractiveTurnVerdict::Failed { error } => {
                    let stderr_tail = stderr_buf.lock().expect("pty_stderr").clone();
                    kill_and_remove_resident(resident_sessions, session_id);
                    let had_side_effects =
                        parser.had_tool_step || activity.generation() != host_generation;
                    let rl = parser
                        .rate_limited_message
                        .take()
                        .or_else(|| is_rate_limit_text(&error).then(|| error.clone()));
                    if let Some(rl_msg) = rl {
                        return ResidentTurnOutcome::RateLimited {
                            message: rl_msg,
                            conv_id: current_conv,
                            had_side_effects,
                            last_tool: parser.last_active_tool.clone(),
                        };
                    }
                    let detail = if pty_exit_detail.is_empty() && stderr_tail.is_empty() {
                        error
                    } else {
                        format!("{error} ({pty_exit_detail} {stderr_tail})").trim().to_owned()
                    };
                    return ResidentTurnOutcome::FailedAfterDispatch(detail);
                }
                InteractiveTurnVerdict::Pending => {}
            }
        } else if pty_exited {
            let stderr_tail = stderr_buf.lock().expect("pty_stderr").clone();
            kill_and_remove_resident(resident_sessions, session_id);
            return ResidentTurnOutcome::FailedAfterDispatch(format!("PTY exited before reporting a conversation ({pty_exit_detail} {stderr_tail})"));
        }


        // A bound CLI can be generating for minutes before writing a response
        // step. An observed Busy state lasts until the CLI itself paints Ready.
        let working = (bound && screen.busy == Some(true)) || activity.is_active();
        if working {
            last_progress_at = tokio::time::Instant::now();
        }
        if ready_wait_started.is_none() && !working && last_progress_at.elapsed() >= config.transcript_stall_timeout {
            kill_and_remove_resident(resident_sessions, session_id);
            return ResidentTurnOutcome::FailedAfterDispatch(format!(
                    "transcript no progress for {:?}",
                    config.transcript_stall_timeout
                ));
        }
        // After a positively observed busy period, allow the terminal's
        // final transcript to catch up; a previously elapsed hard deadline
        // must not kill the turn on its first Ready paint.
        if !working && !(bound && screen.busy.is_some()) && tokio::time::Instant::now() >= turn_deadline {
            kill_and_remove_resident(resident_sessions, session_id);
            return ResidentTurnOutcome::FailedAfterDispatch("turn deadline exceeded in resident mode".to_owned());
        }

        tokio::select! {
            _ = poll_tick.tick() => {}
            maybe_ev = events.recv(), if !pty_exited => {
                match maybe_ev {
                    Some(PtyHostEvent::Started { .. }) => {}
                    Some(PtyHostEvent::Exit { code }) => {
                        pty_exited = true;
                        pty_exit_detail = format!("exit={code:?}");
                    }
                    Some(PtyHostEvent::Error { message } | PtyHostEvent::NotStarted { message }) => {
                        pty_exited = true;
                        pty_exit_detail = message;
                    }
                    None => {
                        pty_exited = true;
                        pty_exit_detail = "pty stdout closed".to_owned();
                    }
                }
            }
            _ = cancel.cancelled(), if cancel_signal_count == 0 => {
                cancel_signal_count = 1;
                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                if activity.is_active() {
                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                }
            }
            Some(()) = cancel_rx.recv() => {
                cancel_signal_count += 1;
                cancel_started_flag.store(true, std::sync::atomic::Ordering::Release);
                if cancel_signal_count < 2 && activity.is_active() && grace_deadline.is_none() {
                    grace_deadline = Some(Box::pin(tokio::time::sleep(config.tool_grace_period)));
                }
            }
            _ = async {
                if let Some(ref mut g) = grace_deadline {
                    g.as_mut().await;
                }
            }, if grace_deadline.is_some() => {
                grace_deadline = None;
                cancel_signal_count = cancel_signal_count.max(2);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn interrupt_resident_turn(
    config: &AgyBridgeConfig,
    resident_sessions: &Arc<Mutex<HashMap<String, ResidentSessionEntry>>>,
    session_state: &Arc<Mutex<AgySessionState>>,
    session_id: &str,
    host_pid: u32,
    stdin: &Arc<dyn ResidentPtyStdin>,
    mut events: mpsc::UnboundedReceiver<PtyHostEvent>,
    log_file: &Path,
    conversation_id: Option<&str>,
    mut screen: ResidentScreen,
    mut pty_exited: bool,
    force_kill: bool,
    turn_tool_cancel: &CancellationToken,
    mcp_env: &Option<AgyMcpSessionEnv>,
    last_active_tool: Option<String>,
    cancel_rx: &mut mpsc::UnboundedReceiver<()>,
    ev_tx: &mpsc::UnboundedSender<Result<BackendEvent, ProviderError>>,
) -> ResidentTurnOutcome {
    turn_tool_cancel.cancel();
    if let Some(ref mcp) = mcp_env {
        if let Some(ref tc) = mcp.tool_cancel {
            tc.cancel();
        }
    }

    let mut keep_alive = false;
    if !force_kill && !pty_exited {
        let log_offset = file_byte_len(log_file);
        let screen_file = log_file.with_extension("screen");
        screen.refresh(&screen_file);
        let screen_was_busy = screen.busy == Some(true);
        if stdin.write_line(&encode_pty_esc()).is_ok() {
            let esc_deadline = tokio::time::Instant::now() + config.esc_interrupt_timeout;
            loop {
                let delta = read_file_from_offset(log_file, log_offset);
                screen.refresh(&screen_file);
                if conversation_id.is_some_and(|cid| {
                    input_ready(&delta, cid)
                        || (screen_was_busy && screen.busy == Some(false))
                }) {
                    keep_alive = true;
                    break;
                }
                if pty_exited || tokio::time::Instant::now() >= esc_deadline {
                    break;
                }
                tokio::select! {
                    Some(()) = cancel_rx.recv() => {
                        keep_alive = false;
                        break;
                    }
                    maybe_ev = events.recv() => {
                        if matches!(maybe_ev, Some(PtyHostEvent::Exit { .. }) | Some(PtyHostEvent::Error { .. } | PtyHostEvent::NotStarted { .. }) | None) {
                            pty_exited = true;
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(30)) => {}
                }
            }
        }
    }

    if keep_alive && !pty_exited {
        if let Some(entry) = resident_sessions.lock().expect("resident_sessions").get_mut(session_id) {
            if entry.host_pid == host_pid { entry.events = Some(events); }
        }
    } else {
        kill_and_remove_resident(resident_sessions, session_id);
    }

    {
        let mut g = session_state.lock().expect("session_state");
        g.was_interrupted = true;
        g.last_active_tool = last_active_tool;
    }
    let _ = ev_tx.send(Ok(BackendEvent::StateChanged {
        state: "interrupted".to_owned(),
    }));
    let _ = ev_tx.send(Err(ProviderError::Cancelled));
    ResidentTurnOutcome::Cancelled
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_spawn_receiver_drops_process_tree_even_after_successful_send() {
        for abandon_before_send in [false, true] {
            let closes = Arc::new(AtomicU64::new(0));
            let observed = Arc::clone(&closes);
            let owner = ResidentProcess {
                pid: 42,
                log_file: PathBuf::new(),
                kill: Arc::new(move |pid| {
                    assert_eq!(pid, 42);
                    observed.fetch_add(1, Ordering::SeqCst);
                }),
            };
            let (tx, rx) = tokio::sync::oneshot::channel();
            if abandon_before_send {
                drop(rx);
                assert!(tx.send(owner).is_err());
            } else {
                assert!(tx.send(owner).is_ok());
                assert_eq!(closes.load(Ordering::SeqCst), 0);
                drop(rx);
            }
            assert_eq!(closes.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn shortcut_footer_confirms_ready_only_after_current_busy_footer() {
        let mut screen = ResidentScreen::new(0);
        screen.feed(b"\x1b[90m? for shortcuts\x1b[m\x1b[2A");
        assert_eq!(screen.busy, None);
        screen.feed(b"\x1b[13;1H\x1b[90mesc to cancel\r");
        assert_eq!(screen.busy, None);
        screen.feed(b"\x1b[m\x1b[2A\x1b[2C\x1b[?25h");
        assert_eq!(screen.busy, Some(true));
        screen.feed(b"\r\n  ? for shortcuts\r\n");
        assert_eq!(screen.busy, Some(true));
        screen.feed(b"\x1b[90m? for shortcuts\x1b[m\x1b[2A\x1b[13D\x1b[?25h");
        assert_eq!(screen.busy, Some(false));
    }

    #[test]
    fn output_belongs_to_exact_input_and_stops_at_next_user_step() {
        let prompt = format!("{} target", "x".repeat(200));
        let steps = [
            json!({"type": "USER_INPUT", "content": format!("{prompt} with extra text")}),
            json!({"type": "PLANNER_RESPONSE", "content": "unrelated"}),
            json!({"type": "USER_INPUT", "content": format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nclock\n</ADDITIONAL_METADATA>")}),
            json!({"type": "PLANNER_RESPONSE", "content": "right"}),
            json!({"type": "USER_INPUT", "content": "later"}),
            json!({"type": "PLANNER_RESPONSE", "content": "too late"}),
        ];
        assert_eq!(submitted_steps(&steps, &prompt), &steps[2..4]);
        assert!(submitted_steps(&steps, "target").is_empty());
    }
}
