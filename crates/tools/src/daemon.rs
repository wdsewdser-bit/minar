//! h.daemon_start / h.daemon_logs / h.daemon_stop 后台开发服务托管：
//! 日志环形缓冲拉取、停止时 Windows Job Object 整树清理，以及宿主退出时不留孤儿（W10）。
//! Managed background dev-service daemons (h.daemon_start / daemon_logs / daemon_stop):
//! bounded ring-buffer logs, full process-tree termination on stop, and zero-orphan Drop cleanup (W10).

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use harness_store::{AppendEventRequest, IdempotentCommand, Store};
use harness_types::events::{DaemonState, PersistentEvent};
use harness_types::{
    CommandId, DaemonId, DeviceId, DeviceScope, EventId, SessionId, StreamId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::exec::{build_shell_command, resolve_workspace_cwd, BashShell};
use crate::files::compute_blake3;
use crate::jobs::now_unix_ms;
use crate::windows_process::{decode_raw_output, spawn_in_job, JobObject};
use crate::ToolsError;

static DAEMON_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

/// 守护进程默认日志环形缓冲行数上限 / Default ring-buffer capacity in lines.
pub const DEFAULT_DAEMON_LOG_LINES: usize = 2000;

/// 单行日志最大字节数（64 KiB），防止无换行符刷爆内存 / Per-line byte cap (64 KiB).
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

#[derive(Debug)]
struct RingBufferInner {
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
    inner: Arc<Mutex<RingBufferInner>>,
}

impl LogRingBuffer {
    /// 创建指定行数上限的环形缓冲 / Create a bounded ring buffer with max line capacity.
    pub fn new(capacity: usize) -> Result<Self, ToolsError> {
        if capacity == 0 {
            return Err(ToolsError::InvalidArgument(
                "max_log_lines must be >= 1".to_owned(),
            ));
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

fn pump_stream_to_ring<R: Read>(mut pipe: R, stream: LogStream, ring: LogRingBuffer) {
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                    let mut line = pending.drain(..=pos).collect::<Vec<u8>>();
                    if line.last() == Some(&b'\n') {
                        line.pop();
                    }
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    ring.push_raw_line(stream, &line);
                }
                while pending.len() >= DEFAULT_DAEMON_MAX_LINE_BYTES {
                    let chunk: Vec<u8> = pending.drain(..DEFAULT_DAEMON_MAX_LINE_BYTES).collect();
                    ring.push_raw_line(stream, &chunk);
                }
            }
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        if pending.last() == Some(&b'\r') {
            pending.pop();
        }
        ring.push_raw_line(stream, &pending);
    }
}

/// h.daemon_start 参数 / Options for h.daemon_start.
#[derive(Clone, Debug, Default)]
pub struct DaemonStartOptions {
    pub cwd: Option<String>,
    pub shell: BashShell,
    pub max_log_lines: Option<usize>,
    pub port: Option<u16>,
}

/// h.daemon_logs 参数 / Options for h.daemon_logs.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DaemonLogsOptions {
    #[serde(default)]
    pub lines: Option<usize>,
}

/// 守护进程状态摘要 / Status snapshot of a managed daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub daemon_id: DaemonId,
    pub cmd: String,
    pub state: DaemonState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at_ms: Option<i64>,
}

/// h.daemon_logs 返回结构 / Return payload of h.daemon_logs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonLogs {
    pub daemon_id: DaemonId,
    pub state: DaemonState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub lines: Vec<LogLine>,
    /// 拼接后的纯文本日志视图（每行以 \n 分隔）/ Joined plain-text log tail view.
    pub text: String,
    pub total_lines: u64,
    pub dropped_lines: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
struct DaemonSessionContext {
    workspace_id: WorkspaceId,
    session_id: SessionId,
    device_id: Option<DeviceId>,
}

struct ManagedDaemon {
    status: DaemonStatus,
    ring: LogRingBuffer,
    job: Option<JobObject>,
    child: Option<Child>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl ManagedDaemon {
    fn refresh_liveness(&mut self) -> bool {
        if self.status.state != DaemonState::Running {
            return false;
        }
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(exit)) => {
                let code = exit.code();
                self.status.state = if exit.success() {
                    DaemonState::Stopped
                } else {
                    DaemonState::Failed
                };
                self.status.exit_code = code;
                self.status.pid = None;
                self.status.stopped_at_ms = Some(now_unix_ms());
                self.cleanup_handles();
                true
            }
            Ok(None) => false,
            Err(_) => {
                self.status.state = DaemonState::Failed;
                self.status.pid = None;
                self.status.stopped_at_ms = Some(now_unix_ms());
                self.cleanup_handles();
                true
            }
        }
    }

    fn stop_tree(&mut self) {
        if let Some(job) = self.job.as_ref() {
            let _ = job.terminate(1);
            let _ = job.wait_until_empty(Duration::from_secs(2));
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.job.take();
        if let Some(h) = self.stdout_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_thread.take() {
            let _ = h.join();
        }
        if self.status.state == DaemonState::Running {
            self.status.state = DaemonState::Stopped;
            self.status.pid = None;
            self.status.stopped_at_ms = Some(now_unix_ms());
        }
    }

    fn cleanup_handles(&mut self) {
        if let Some(job) = self.job.take() {
            let _ = job.terminate(0);
            let _ = job.wait_until_empty(Duration::from_millis(500));
            drop(job);
        }
        self.child.take();
        if let Some(h) = self.stdout_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.stderr_thread.take() {
            let _ = h.join();
        }
    }
}

/// 后台开发服务管理器：支持启动、环形缓冲拉取日志、整树停止，并在 Drop 时自动清理全部进程树。
/// Managed daemon supervisor with ring-buffer logs, full tree termination, and zero-orphan Drop cleanup.
pub struct DaemonManager {
    workspace_root: PathBuf,
    default_max_log_lines: usize,
    store: Option<Store>,
    session_ctx: Mutex<Option<DaemonSessionContext>>,
    daemons: Mutex<HashMap<String, ManagedDaemon>>,
}

impl DaemonManager {
    /// 创建守护进程管理器 / Create a new DaemonManager rooted at workspace_root.
    pub fn new(workspace_root: impl Into<PathBuf>, store: Option<Store>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            default_max_log_lines: DEFAULT_DAEMON_LOG_LINES,
            store,
            session_ctx: Mutex::new(None),
            daemons: Mutex::new(HashMap::new()),
        }
    }

    /// 配置默认日志环形缓冲行数上限 / Override default max ring-buffer lines for new daemons.
    pub fn with_default_max_log_lines(mut self, max_lines: usize) -> Result<Self, ToolsError> {
        if max_lines == 0 {
            return Err(ToolsError::InvalidArgument(
                "max_log_lines must be >= 1".to_owned(),
            ));
        }
        self.default_max_log_lines = max_lines;
        Ok(self)
    }

    /// 绑定会话上下文以同步写入 daemon.changed 持久化事件 / Attach workspace/session for daemon.changed events.
    pub fn attach_session(
        &self,
        workspace_id: WorkspaceId,
        session_id: SessionId,
        device_id: Option<DeviceId>,
    ) {
        let mut ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner());
        *ctx = Some(DaemonSessionContext {
            workspace_id,
            session_id,
            device_id,
        });
    }

    /// h.daemon_start：启动后台开发服务并绑入独立 Windows Job Object。
    /// h.daemon_start: start a long-lived background daemon isolated in a Windows Job Object.
    pub fn start(
        &self,
        id: &str,
        cmd_str: &str,
        opts: DaemonStartOptions,
    ) -> Result<DaemonStatus, ToolsError> {
        if id.trim().is_empty() || id.contains('\0') {
            return Err(ToolsError::InvalidArgument(
                "daemon id must be non-empty and free of NUL bytes".to_owned(),
            ));
        }
        let capacity = opts.max_log_lines.unwrap_or(self.default_max_log_lines);
        let ring = LogRingBuffer::new(capacity)?;
        let cwd = resolve_workspace_cwd(&self.workspace_root, opts.cwd.as_deref())?;
        let mut command = build_shell_command(cmd_str, &cwd, opts.shell)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get_mut(id) {
                let changed = existing.refresh_liveness();
                if changed {
                    let st = existing.status.clone();
                    drop(map);
                    self.emit_daemon_changed(&st);
                    let mut map2 = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(ex2) = map2.get_mut(id) {
                        if ex2.status.state == DaemonState::Running {
                            return Err(ToolsError::DaemonAlreadyRunning { id: id.to_owned() });
                        }
                        ex2.stop_tree();
                    }
                } else if existing.status.state == DaemonState::Running {
                    return Err(ToolsError::DaemonAlreadyRunning { id: id.to_owned() });
                } else {
                    existing.stop_tree();
                }
            }
        }

        let job = JobObject::new()?;
        let mut child = spawn_in_job(&mut command, &job)?;
        let pid = child.id();

        let stdout_thread = child.stdout.take().map(|pipe| {
            let r = ring.clone();
            std::thread::spawn(move || pump_stream_to_ring(pipe, LogStream::Stdout, r))
        });
        let stderr_thread = child.stderr.take().map(|pipe| {
            let r = ring.clone();
            std::thread::spawn(move || pump_stream_to_ring(pipe, LogStream::Stderr, r))
        });

        let status = DaemonStatus {
            daemon_id: DaemonId::new(id),
            cmd: cmd_str.to_owned(),
            state: DaemonState::Running,
            pid: Some(pid),
            port: opts.port,
            exit_code: None,
            started_at_ms: now_unix_ms(),
            stopped_at_ms: None,
        };

        {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get_mut(id) {
                if existing.status.state == DaemonState::Running {
                    // 并发竞争兜底：若同时有另一个线程抢先启动了同名守护，立即清理本次刚拉起的进程树。
                    // Concurrent start race guard: clean up newly spawned process tree and reject.
                    let _ = job.terminate(1);
                    let _ = job.wait_until_empty(Duration::from_secs(1));
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(job);
                    if let Some(h) = stdout_thread {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_thread {
                        let _ = h.join();
                    }
                    return Err(ToolsError::DaemonAlreadyRunning { id: id.to_owned() });
                }
            }
            map.insert(
                id.to_owned(),
                ManagedDaemon {
                    status: status.clone(),
                    ring,
                    job: Some(job),
                    child: Some(child),
                    stdout_thread,
                    stderr_thread,
                },
            );
        }

        self.emit_daemon_changed(&status);
        Ok(status)
    }

    /// h.daemon_logs：从环形缓冲拉取守护进程末尾日志 / Fetch trailing logs from a daemon's ring buffer.
    pub fn logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        if id.trim().is_empty() {
            return Err(ToolsError::InvalidArgument(
                "daemon id must not be empty".to_owned(),
            ));
        }

        let (status, ring, state_changed) = {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(id) else {
                return Err(ToolsError::DaemonNotFound { id: id.to_owned() });
            };
            let changed = entry.refresh_liveness();
            (entry.status.clone(), entry.ring.clone(), changed)
        };

        if state_changed {
            self.emit_daemon_changed(&status);
        }

        let (lines, total_lines, dropped_lines, truncated) = ring.tail(opts.lines);
        let text = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        Ok(DaemonLogs {
            daemon_id: status.daemon_id,
            state: status.state,
            pid: status.pid,
            lines,
            text,
            total_lines,
            dropped_lines,
            truncated,
        })
    }

    /// h.daemon_stop：强杀守护进程整棵进程树（父、子、孙）并更新状态。
    /// h.daemon_stop: terminate the daemon's entire process tree and transition to Stopped.
    pub fn stop(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        if id.trim().is_empty() {
            return Err(ToolsError::InvalidArgument(
                "daemon id must not be empty".to_owned(),
            ));
        }

        let status = {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(id) else {
                return Err(ToolsError::DaemonNotFound { id: id.to_owned() });
            };
            entry.stop_tree();
            entry.status.clone()
        };

        self.emit_daemon_changed(&status);
        Ok(status)
    }

    /// 查询单个守护进程状态（刷新存活性）/ Query status of a daemon, refreshing liveness.
    pub fn status(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        let (status, changed) = {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(id) else {
                return Err(ToolsError::DaemonNotFound { id: id.to_owned() });
            };
            let changed = entry.refresh_liveness();
            (entry.status.clone(), changed)
        };
        if changed {
            self.emit_daemon_changed(&status);
        }
        Ok(status)
    }

    /// 列出全部已登记守护进程 / List all managed daemons ordered by start time.
    pub fn list(&self) -> Vec<DaemonStatus> {
        let (items, changed_statuses) = {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = Vec::new();
            let mut out = Vec::with_capacity(map.len());
            for entry in map.values_mut() {
                if entry.refresh_liveness() {
                    changed.push(entry.status.clone());
                }
                out.push(entry.status.clone());
            }
            out.sort_by_key(|s| s.started_at_ms);
            (out, changed)
        };
        for st in changed_statuses {
            self.emit_daemon_changed(&st);
        }
        items
    }

    /// 停止并清理全部正在运行的守护进程树 / Stop and clean up all managed daemon process trees.
    pub fn stop_all(&self) {
        let stopped = {
            let mut map = self.daemons.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for entry in map.values_mut() {
                let was_running = entry.status.state == DaemonState::Running;
                entry.stop_tree();
                if was_running {
                    out.push(entry.status.clone());
                }
            }
            out
        };
        for st in stopped {
            self.emit_daemon_changed(&st);
        }
    }

    fn emit_daemon_changed(&self, status: &DaemonStatus) {
        let Some(store) = &self.store else {
            return;
        };
        let ctx = self
            .session_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(ctx) = ctx else {
            return;
        };

        let seq = DAEMON_EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let device_id = match ctx.device_id {
            Some(id) => id,
            None => {
                let fallback = DeviceId::new(format!("tools-daemon-dev-{seq}"));
                if store
                    .register_device(
                        fallback.clone(),
                        "harness-tools",
                        "native",
                        format!("tools-daemon-tok-{seq}"),
                        &[DeviceScope::Exec],
                        now_ms,
                    )
                    .is_err()
                {
                    return;
                }
                fallback
            }
        };

        let ev = PersistentEvent::DaemonChanged {
            workspace_id: ctx.workspace_id,
            daemon_id: status.daemon_id.clone(),
            state: status.state,
            pid: status.pid,
            port: status.port,
            cmd: status.cmd.clone(),
        };
        let payload_json = match serde_json::to_value(&ev) {
            Ok(mut v) => v
                .as_object_mut()
                .and_then(|obj| obj.remove("data"))
                .unwrap_or(Value::Null),
            Err(_) => json!({
                "daemon_id": status.daemon_id,
                "state": status.state,
                "cmd": status.cmd,
            }),
        };
        let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
        let _ = store.append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new(format!(
                    "cmd-daemon-{}-{seq}",
                    status.daemon_id.as_str()
                )),
                method: "daemon.changed".to_owned(),
                params_hash,
                expected_seq: None,
                created_at_ms: now_ms,
            },
            AppendEventRequest {
                event_id: EventId::new(format!(
                    "ev-daemon-{}-{seq}",
                    status.daemon_id.as_str()
                )),
                stream_id: StreamId::new(ctx.session_id.as_str()),
                event_type: "daemon.changed".to_owned(),
                event_version: 1,
                at_ms: now_ms,
                operation_id: None,
                run_id: None,
                payload_json,
            },
        );
    }
}

impl Drop for DaemonManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}
