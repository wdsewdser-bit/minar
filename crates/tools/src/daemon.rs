//! h.daemon_start / h.daemon_logs / h.daemon_stop 后台开发服务托管：
//! 启动前原子 Starting 占位、主动退出监视线程、UTF-8 安全切块环形缓冲、
//! 有界清理（绝不持全局锁等待）及 Job Object / ToolHelp 降级整树清理（W10）。
//! Managed background dev-service daemons: atomic Starting reservation, active exit watcher,
//! UTF-8-safe chunked ring buffer, lock-free bounded cleanup, and Job/ToolHelp tree teardown (W10).

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use harness_store::{AppendEventRequest, IdempotentCommand, Store};
use harness_types::events::{DaemonState, JobNotificationPayload, PersistentEvent};
use harness_types::{
    CommandId, DaemonId, DeviceId, EventId, SessionId, StreamId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::exec::{build_shell_command, resolve_workspace_cwd, BashShell};
use crate::files::compute_blake3;
use crate::jobs::now_unix_ms;
use crate::windows_process::{
    decode_raw_output, spawn_tree_with_hooks, JobObject,
    ProcessControlHooks, SpawnTreeOutcome, DEFAULT_CLEANUP_TIMEOUT,
};
use crate::ToolsError;

mod keeper;
pub use keeper::{DaemonHandoff, KeeperDaemonJobs};
use keeper::KeeperDaemons;
use harness_process::keeper::KeeperProcesses;

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

#[cfg(windows)]
use crate::windows_process::{
    open_process_sync_handle, wait_process_or_stop_event, WinEvent,
};

static DAEMON_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);
static DAEMON_GEN_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// 在不超过 max_len 的位置寻找 UTF-8 安全切分点，保留末尾不完整的多字节 UTF-8 序列到下一块。
/// Compute a UTF-8 boundary split <= max_len so trailing incomplete multi-byte sequences stay buffered.
pub fn utf8_safe_split_index(buf: &[u8], max_len: usize) -> usize {
    if buf.is_empty() || max_len == 0 {
        return 0;
    }
    let end = buf.len().min(max_len);

    // 最多回退 3 个续字节（10xx_xxxx）寻找尾部字符的起始字节（即使 buf.len() == max_len 也必须检查，避免恰好在读缓冲边界切碎多字节字符）。
    let mut back = 0usize;
    while back < 3 && back + 1 <= end {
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

fn feed_log_bytes(pending: &mut Vec<u8>, bytes: &[u8], stream: LogStream, ring: &LogRingBuffer, chunk_cap: usize) {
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

fn finish_log_bytes(pending: &mut Vec<u8>, stream: LogStream, ring: &LogRingBuffer, chunk_cap: usize) {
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

fn pump_stream_to_ring<R: Read>(
    mut pipe: R,
    stream: LogStream,
    ring: LogRingBuffer,
    max_line_bytes: usize,
    #[cfg(windows)] cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(windows)] handle_slot: Option<Arc<Mutex<Option<usize>>>>,
) {
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let chunk_cap = max_line_bytes.max(4);

    loop {
        #[cfg(windows)]
        if let Some(c) = cancelled.as_ref() {
            if c.load(Ordering::Acquire) {
                break;
            }
        }
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                feed_log_bytes(&mut pending, &buf[..n], stream, &ring, chunk_cap);
            }
            Err(_) => break,
        }
    }
    finish_log_bytes(&mut pending, stream, &ring, chunk_cap);

    #[cfg(windows)]
    if let Some(slot) = handle_slot {
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
    }
    drop(pipe);
}

/// h.daemon_start 参数 / Options for h.daemon_start.
#[derive(Clone, Debug, Default)]
pub struct DaemonStartOptions {
    pub persist: bool,
    pub cwd: Option<String>,
    pub shell: BashShell,
    pub max_log_lines: Option<usize>,
    pub max_line_bytes: Option<usize>,
    pub port: Option<u16>,
    pub cleanup_timeout: Option<Duration>,
    pub hooks: ProcessControlHooks,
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
    /// Only keeper-backed launches expose a top-level job(wait) handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub cmd: String,
    pub state: DaemonState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub cleanup_incomplete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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

#[cfg(windows)]
struct DaemonPipeTask {
    rx: mpsc::Receiver<()>,
    join: Option<JoinHandle<()>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    handle_slot: Arc<Mutex<Option<usize>>>,
}

#[cfg(windows)]
impl DaemonPipeTask {
    fn cancel_io(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        if let Ok(guard) = self.handle_slot.lock() {
            if let Some(raw) = *guard {
                unsafe {
                    windows_sys::Win32::System::IO::CancelIoEx(
                        raw as windows_sys::Win32::Foundation::HANDLE,
                        std::ptr::null(),
                    );
                }
            }
        }
    }

    fn wait_until(mut self, deadline: Instant) -> Result<(), Self> {
        let rem = deadline.saturating_duration_since(Instant::now());
        if self.rx.recv_timeout(rem).is_ok() {
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            return Ok(());
        }
        self.cancel_io();
        if self.rx.recv_timeout(Duration::from_millis(60)).is_ok() {
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
            return Ok(());
        }
        Err(self)
    }
}

#[cfg(not(windows))]
struct DaemonPipeTask {
    join: Option<JoinHandle<()>>,
}

struct DaemonRuntime {
    root_pid: u32,
    cleanup_timeout: Duration,
    job: Option<Arc<JobObject>>,
    child: Option<Child>,
    stdout_task: Option<DaemonPipeTask>,
    stderr_task: Option<DaemonPipeTask>,
    #[cfg(windows)]
    stop_ev: Arc<WinEvent>,
    monitor_done_rx: Option<mpsc::Receiver<()>>,
    monitor_thread: Option<JoinHandle<()>>,
}

struct ManagedDaemon {
    generation: u64,
    notification_id: String,
    status: DaemonStatus,
    ring: LogRingBuffer,
    runtime: Option<DaemonRuntime>,
}

enum DaemonSlot {
    Starting,
    Managed(ManagedDaemon),
}

struct DaemonRegistryInner {
    slots: HashMap<String, DaemonSlot>,
}

struct TeardownReport {
    cleanup_incomplete: bool,
    deadline_overrun: bool,
    degraded_toolhelp: bool,
}

/// 停止或监控触发的锁外有界进程树清理（绝不持全局 map 锁阻塞）。
/// Lock-free bounded teardown of a daemon's runtime handles; spawns background reaper on overrun.
fn teardown_daemon_runtime(mut rt: DaemonRuntime, exit_code_for_job: u32) -> TeardownReport {
    let deadline = Instant::now() + rt.cleanup_timeout;
    let degraded_toolhelp = cfg!(windows) && rt.job.is_none();
    let mut deadline_overrun = false;

    #[cfg(windows)]
    {
        rt.stop_ev.signal();
        if let Some(rx) = rt.monitor_done_rx.take() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rx.recv_timeout(rem.min(Duration::from_millis(250))).is_ok() {
                if let Some(j) = rt.monitor_thread.take() {
                    let _ = j.join();
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(j) = rt.monitor_thread.take() {
            deadline_overrun |= crate::windows_process::join_until(j, deadline).is_none();
        }
    }

    if !crate::process_guard::terminate_tree(rt.job.as_deref(), rt.root_pid, exit_code_for_job, deadline) {
        deadline_overrun = true;
    }

    if let Some(mut child) = rt.child.take() {
        if !crate::process_guard::kill_child_bounded(&mut child, deadline) {
            deadline_overrun = true;
            crate::windows_process::spawn_reaper_thread(Some(child), rt.job.take(), None, None, rt.root_pid);
        }
    }

    #[cfg(windows)]
    {
        let leftover_out = rt.stdout_task.take().and_then(|t| t.wait_until(deadline).err());
        let leftover_err = rt.stderr_task.take().and_then(|t| t.wait_until(deadline).err());
        if leftover_out.is_some() || leftover_err.is_some() {
            deadline_overrun = true;
            if let Some(t) = leftover_out {
                t.cancel_io();
                let _ = std::thread::Builder::new()
                    .name("harness-daemon-pipe-reaper".to_owned())
                    .spawn(move || {
                        if let Some(j) = t.join {
                            let _ = j.join();
                        }
                    });
            }
            if let Some(t) = leftover_err {
                t.cancel_io();
                let _ = std::thread::Builder::new()
                    .name("harness-daemon-pipe-reaper".to_owned())
                    .spawn(move || {
                        if let Some(j) = t.join {
                            let _ = j.join();
                        }
                    });
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(mut t) = rt.stdout_task.take() {
            if let Some(j) = t.join.take() {
                deadline_overrun |= crate::windows_process::join_until(j, deadline).is_none();
            }
        }
        if let Some(mut t) = rt.stderr_task.take() {
            if let Some(j) = t.join.take() {
                deadline_overrun |= crate::windows_process::join_until(j, deadline).is_none();
            }
        }
    }

    drop(rt.job);
    TeardownReport {
        cleanup_incomplete: deadline_overrun || degraded_toolhelp,
        deadline_overrun,
        degraded_toolhelp,
    }
}

struct StartingReservation<'a> {
    shared: &'a Arc<DaemonManagerShared>,
    id: &'a str,
    committed: bool,
}

impl<'a> Drop for StartingReservation<'a> {
    fn drop(&mut self) {
        if !self.committed {
            let mut inner = self.shared.registry.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(inner.slots.get(self.id), Some(DaemonSlot::Starting)) {
                inner.slots.remove(self.id);
            }
        }
    }
}

struct DaemonManagerShared {
    workspace_root: PathBuf,
    default_max_log_lines: usize,
    default_cleanup_timeout: Duration,
    store: Option<Store>,
    session_ctx: Mutex<Option<DaemonSessionContext>>,
    #[cfg(any(windows, target_os = "linux"))]
    watched: Mutex<HashMap<String, (String, i64)>>,
    registry: Mutex<DaemonRegistryInner>,
    wake_notify: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl DaemonManagerShared {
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
        let Ok(device_id) = crate::journal::audit_device(store, ctx.device_id.as_ref(), &ctx.session_id, now_ms) else {
            return;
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
                command_id: CommandId::new(crate::journal::persistent_id(&format!(
                    "cmd-daemon-{}-{seq}",
                    status.daemon_id.as_str()
                ),seq)),
                method: "daemon.changed".to_owned(),
                params_hash,
                expected_seq: None,
                created_at_ms: now_ms,
            },
            AppendEventRequest {
                event_id: EventId::new(crate::journal::persistent_id(&format!(
                    "ev-daemon-{}-{seq}",
                    status.daemon_id.as_str()
                ),seq)),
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

    fn enqueue_completion_notification(&self, status: &DaemonStatus, notif_id: &str) -> bool {
        let now_ms = status.stopped_at_ms.unwrap_or_else(now_unix_ms);
        let Some(store) = &self.store else { return false; };
        let ctx = self
            .session_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(ctx) = ctx else {
            return false;
        };
        let status_str = match status.state {
            DaemonState::Stopped => "succeeded",
            DaemonState::Failed => "failed",
            DaemonState::Running => "running",
        };
        let summary = format!(
            "后台守护命令 {} 已结束，状态：{}{}。",
            status.daemon_id.as_str(),
            status_str,
            status
                .exit_code
                .map(|c| format!("，退出码 {c}"))
                .unwrap_or_default()
        );
        let payload = JobNotificationPayload {
            version: 1,
            job_id: status.daemon_id.as_str().to_owned(),
            job_kind: "daemon".to_owned(),
            status: status_str.to_owned(),
            command: Some(status.cmd.clone()),
            exit_code: status.exit_code,
            summary: Some(summary),
            error: if status.state == DaemonState::Failed {
                Some(format!(
                    "daemon '{}' exited with code {:?}",
                    status.daemon_id.as_str(),
                    status.exit_code
                ))
            } else {
                None
            },
            daemon_id: Some(status.daemon_id.as_str().to_owned()),
            port: status.port,
            output_refs: None,
        };
        let mut payload = json!(payload);
        payload["origin_started_at_ms"] = json!(status.started_at_ms);
        let payload_json = payload.to_string();
        match store.enqueue_job_notification(
            notif_id,
            ctx.session_id.as_str(),
            "daemon",
            &payload_json,
            now_ms,
        ) {
            Ok(inserted) => inserted,
            Err(error) => {
                eprintln!("could not persist completion {notif_id}: {error}");
                false
            }
        }
    }

    fn complete_daemon(&self, status: &DaemonStatus, notification_id: &str) {
        let notify = self.enqueue_completion_notification(status, notification_id);
        self.emit_daemon_changed(status);
        if notify {
            if let Some(wake) = &*self.wake_notify.lock().unwrap_or_else(|e| e.into_inner()) {
                wake.notify_one();
            }
        }
    }
}

/// 后台开发服务管理器：支持原子占位启动、主动退出监视、环形缓冲拉取日志、锁外有界整树停止与 Drop 清理。
/// Managed daemon supervisor with atomic Starting slot, active exit watcher, UTF-8-safe ring buffer,
/// lock-free bounded teardown, and zero-orphan Drop cleanup.
pub struct DaemonManager {
    #[cfg(target_os = "linux")]
    starts: Mutex<std::collections::HashSet<String>>,
    keeper: std::sync::OnceLock<KeeperDaemons>,
    background_breakaway: std::sync::atomic::AtomicBool,
    shared: Arc<DaemonManagerShared>,
}

impl DaemonManager {
    /// 创建守护进程管理器 / Create a new DaemonManager rooted at workspace_root.
    pub fn new(workspace_root: impl Into<PathBuf>, store: Option<Store>) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            starts: Mutex::default(),
            keeper: std::sync::OnceLock::new(),
            background_breakaway: Default::default(),
            shared: Arc::new(DaemonManagerShared {
                workspace_root: workspace_root.into(),
                default_max_log_lines: DEFAULT_DAEMON_LOG_LINES,
                default_cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
                store,
                session_ctx: Mutex::new(None),
                #[cfg(any(windows, target_os = "linux"))]
                watched: Mutex::default(),
                registry: Mutex::new(DaemonRegistryInner {
                    slots: HashMap::new(),
                }),
                wake_notify: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn configure_background_breakaway(&self, enabled: bool) {
        self.background_breakaway.store(enabled, Ordering::Release);
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn persistent_owner(&self) -> Option<crate::BackgroundOwner> {
        let owner = crate::BackgroundOwner {
            root: self.shared.store.as_ref()?.root_dir().to_owned(),
            session: self.shared.session_ctx.lock().unwrap().as_ref().map(|ctx| ctx.session_id.to_string()).unwrap_or_default(),
            policy: crate::BackgroundOnSessionEnd::Keep,
            breakaway: self.background_breakaway.load(Ordering::Acquire),
        };
        #[cfg(target_os = "linux")]
        if owner.session.trim().is_empty() { return None; }
        Some(owner)
    }

    /// Set before this gateway is used. The default path keeps its existing local manager.
    pub fn set_keeper(&self, processes: Arc<dyn KeeperProcesses>) -> KeeperDaemonJobs {
        assert!(self.keeper.set(KeeperDaemons::new(processes, Arc::clone(&self.shared))).is_ok(),
                "daemon keeper must be set only once");
        self.keeper.get().unwrap().job_source()
    }

    pub fn keeper_owned(&self) -> bool {
        self.keeper.get().is_some()
    }

    /// Called after tool admission has closed and outstanding starts/stops have settled.
    pub fn detach_for_handoff(&self) -> Result<DaemonHandoff, ToolsError> {
        match self.keeper.get() {
            Some(keeper) => keeper.detach(),
            None if self.list_session_daemons().is_empty() => Ok(DaemonHandoff::default()),
            None => Err(ToolsError::InvalidArgument("brain-owned daemons cannot hand off".into())),
        }
    }

    /// Restore the same raw streams and cursor positions; never issue another spawn.
    pub fn attach_after_go(&self, handoff: DaemonHandoff) -> Result<(), ToolsError> {
        match self.keeper.get() {
            Some(keeper) => keeper.attach(handoff),
            None if handoff.is_empty() => Ok(()),
            None => Err(ToolsError::InvalidArgument("daemon handoff requires keeper".into())),
        }
    }

    /// 注入会话空闲唤醒通知器 / Attach a session wake notifier signaled when a daemon exits.
    pub fn set_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        let mut guard = self.shared.wake_notify.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(notify);
    }

    /// 配置默认日志环形缓冲行数上限 / Override default max ring-buffer lines for new daemons.
    pub fn with_default_max_log_lines(mut self, max_lines: usize) -> Result<Self, ToolsError> {
        if max_lines == 0 {
            return Err(ToolsError::InvalidArgument(
                "max_log_lines must be >= 1".to_owned(),
            ));
        }
        Arc::get_mut(&mut self.shared)
            .expect("DaemonManager shared uniquely owned during builder")
            .default_max_log_lines = max_lines;
        Ok(self)
    }

    /// 绑定会话上下文以同步写入 daemon.changed 持久化事件 / Attach workspace/session for daemon.changed events.
    pub fn attach_session(
        &self,
        workspace_id: WorkspaceId,
        session_id: SessionId,
        device_id: Option<DeviceId>,
    ) {
        let mut ctx = self
            .shared
            .session_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *ctx = Some(DaemonSessionContext {
            workspace_id,
            session_id,
            device_id,
        });
        drop(ctx);
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(owner) = self.persistent_owner() {
            if let Ok(statuses) = owner.list_daemons() {
                for status in statuses.into_iter().filter(|s| s.state == DaemonState::Running) {
                    self.watch_persistent(owner.clone(), &status);
                }
            }
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn watch_persistent(&self, owner: crate::BackgroundOwner, status: &DaemonStatus) {
        let name = status.daemon_id.as_str().to_owned();
        let key = (owner.session.clone(), status.started_at_ms);
        if self.shared.watched.lock().unwrap().insert(name.clone(), key.clone()).as_ref() == Some(&key) {
            return;
        }
        let weak = Arc::downgrade(&self.shared);
        std::thread::spawn(move || {
            // Log files are per launch. Keep trimming promptly, but only take
            // the persistent registry lock every five seconds to check liveness.
            let mut path = None;
            let mut refresh = 0;
            loop {
                let Some(shared) = weak.upgrade() else { return; };
                if shared.watched.lock().unwrap().get(&name) != Some(&key) { return; }
                if refresh == 0 {
                    let Ok(Some((current, log))) = owner.daemon(&name, false) else { break; };
                    if current.started_at_ms != key.1 { break; }
                    if current.state != DaemonState::Running {
                        let _ = crate::process_guard::trim_log_tail(&log, 8 * 1024 * 1024, 128 * 1024);
                        shared.emit_daemon_changed(&current);
                        break;
                    }
                    path = Some(log);
                }
                drop(shared);
                if let Some(log) = &path {
                    let _ = crate::process_guard::trim_log_tail(log, 8 * 1024 * 1024, 128 * 1024);
                }
                refresh = (refresh + 1) % 20;
                std::thread::sleep(Duration::from_millis(250));
            }
            if let Some(shared) = weak.upgrade() {
                let mut watched = shared.watched.lock().unwrap();
                if watched.get(&name) == Some(&key) { watched.remove(&name); }
            }
        });
    }

    /// h.daemon_start：启动前按 ID 原子登记 Starting 占位，并发同名立即拒绝；失败回滚占位。
    /// h.daemon_start: atomically reserve Starting slot before spawning, rejecting concurrent duplicates.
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
        let capacity = opts
            .max_log_lines
            .unwrap_or(self.shared.default_max_log_lines);
        let ring = LogRingBuffer::new(capacity)?;
        // A session and an explicit persistent launch use different registries.
        // Reserve one name across both paths without locking across process I/O.
        #[cfg(target_os = "linux")]
        let _starting = if self.shared.store.is_some() {
            struct Starting<'a>(&'a DaemonManager, &'a str);
            impl Drop for Starting<'_> {
                fn drop(&mut self) {
                    self.0.starts.lock().unwrap_or_else(|e| e.into_inner()).remove(self.1);
                }
            }
            if !self.starts.lock().unwrap_or_else(|e| e.into_inner()).insert(id.to_owned()) {
                return Err(ToolsError::DaemonAlreadyRunning { id: id.into() });
            }
            Some(Starting(self, id))
        } else { None };
        #[cfg(not(any(windows, target_os = "linux")))]
        if opts.persist {
            return Err(ToolsError::CapabilityUnsupported("persistent daemons require Windows Job Objects or Linux with GNU timeout".into()));
        }
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(owner) = self.persistent_owner() {
            if opts.persist {
                if self.status(id).is_ok_and(|d| d.state == DaemonState::Running) {
                    return Err(ToolsError::DaemonAlreadyRunning { id: id.into() });
                }
                let cwd = resolve_workspace_cwd(&self.shared.workspace_root, opts.cwd.as_deref())?;
                let command = build_shell_command(cmd_str, &cwd, opts.shell)?;
                let status = owner.start_daemon(id, cmd_str, &opts, command)?;
                self.shared.emit_daemon_changed(&status);
                self.watch_persistent(owner, &status);
                return Ok(status);
            }
            if !owner.discard_stopped_daemon(id)? {
                return Err(ToolsError::DaemonAlreadyRunning { id: id.into() });
            }
        } else if opts.persist {
            #[cfg(target_os = "linux")]
            return Err(ToolsError::CapabilityUnsupported("persistent daemons require a data store and attached session".into()));
            #[cfg(not(target_os = "linux"))]
            return Err(ToolsError::CapabilityUnsupported("persistent daemons require a data store".into()));
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.start(id, cmd_str, opts, ring);
        }
        let max_line_bytes = opts
            .max_line_bytes
            .unwrap_or(DEFAULT_DAEMON_MAX_LINE_BYTES)
            .max(4);
        let cleanup_timeout = opts
            .cleanup_timeout
            .unwrap_or(self.shared.default_cleanup_timeout);

        // 1. 原子占位 Starting：防止两个并发请求同时启动并各自执行一次命令。
        let old_runtime_to_clean = {
            let mut inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match inner.slots.get_mut(id) {
                Some(DaemonSlot::Starting) => {
                    return Err(ToolsError::DaemonAlreadyRunning { id: id.to_owned() });
                }
                Some(DaemonSlot::Managed(existing)) => {
                    if existing.status.state == DaemonState::Running {
                        // 快速非阻塞检查一次根进程是否恰好已退出但监视线程还未切换。
                        let exited_now = existing
                            .runtime
                            .as_mut()
                            .and_then(|rt| rt.child.as_mut())
                            .and_then(|c| c.try_wait().ok().flatten());
                        if let Some(exit) = exited_now {
                            existing.status.state = if exit.success() {
                                DaemonState::Stopped
                            } else {
                                DaemonState::Failed
                            };
                            existing.status.exit_code = exit.code();
                            existing.status.pid = None;
                            existing.status.stopped_at_ms = Some(now_unix_ms());
                            let old_rt = existing.runtime.take();
                            inner.slots.insert(id.to_owned(), DaemonSlot::Starting);
                            old_rt
                        } else {
                            return Err(ToolsError::DaemonAlreadyRunning { id: id.to_owned() });
                        }
                    } else {
                        let old_rt = existing.runtime.take();
                        inner.slots.insert(id.to_owned(), DaemonSlot::Starting);
                        old_rt
                    }
                }
                None => {
                    inner.slots.insert(id.to_owned(), DaemonSlot::Starting);
                    None
                }
            }
        };

        let mut reservation = StartingReservation {
            shared: &self.shared,
            id,
            committed: false,
        };

        if let Some(old_rt) = old_runtime_to_clean {
            let _ = teardown_daemon_runtime(old_rt, 0);
        }

        // 2. 校验工作目录并构造命令（失败时 Drop StartingReservation 自动回滚占位）。
        let cwd = resolve_workspace_cwd(&self.shared.workspace_root, opts.cwd.as_deref())?;
        let mut command = build_shell_command(cmd_str, &cwd, opts.shell)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let (mut child, job, warnings) =
            match spawn_tree_with_hooks(&mut command, &opts.hooks)? {
                SpawnTreeOutcome::InJob { child, job } => (child, Some(job), Vec::new()),
                SpawnTreeOutcome::DegradedToolHelp { child, warning } => {
                    (child, None, vec![warning])
                }
            };
        let pid = child.id();
        let generation = DAEMON_GEN_SEQ.fetch_add(1, Ordering::Relaxed);

        let stdout_task = child.stdout.take().map(|pipe| {
            let r = ring.clone();
            #[cfg(windows)]
            {
                let raw = pipe.as_raw_handle() as usize;
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let slot = Arc::new(Mutex::new(Some(raw)));
                let (tx, rx) = mpsc::sync_channel(1);
                let c_flag = Arc::clone(&cancelled);
                let h_slot = Arc::clone(&slot);
                let join = std::thread::spawn(move || {
                    pump_stream_to_ring(
                        pipe,
                        LogStream::Stdout,
                        r,
                        max_line_bytes,
                        Some(c_flag),
                        Some(h_slot),
                    );
                    let _ = tx.send(());
                });
                DaemonPipeTask {
                    rx,
                    join: Some(join),
                    cancelled,
                    handle_slot: slot,
                }
            }
            #[cfg(not(windows))]
            {
                let join = std::thread::spawn(move || {
                    pump_stream_to_ring(pipe, LogStream::Stdout, r, max_line_bytes);
                });
                DaemonPipeTask { join: Some(join) }
            }
        });
        let stderr_task = child.stderr.take().map(|pipe| {
            let r = ring.clone();
            #[cfg(windows)]
            {
                let raw = pipe.as_raw_handle() as usize;
                let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let slot = Arc::new(Mutex::new(Some(raw)));
                let (tx, rx) = mpsc::sync_channel(1);
                let c_flag = Arc::clone(&cancelled);
                let h_slot = Arc::clone(&slot);
                let join = std::thread::spawn(move || {
                    pump_stream_to_ring(
                        pipe,
                        LogStream::Stderr,
                        r,
                        max_line_bytes,
                        Some(c_flag),
                        Some(h_slot),
                    );
                    let _ = tx.send(());
                });
                DaemonPipeTask {
                    rx,
                    join: Some(join),
                    cancelled,
                    handle_slot: slot,
                }
            }
            #[cfg(not(windows))]
            {
                let join = std::thread::spawn(move || {
                    pump_stream_to_ring(pipe, LogStream::Stderr, r, max_line_bytes);
                });
                DaemonPipeTask { join: Some(join) }
            }
        });

        #[cfg(windows)]
        let stop_ev = Arc::new(WinEvent::new_manual_reset()?);
        #[cfg(windows)]
        let (ready_tx, monitor_done_rx, monitor_thread) = {
            if let Some(proc_h) = open_process_sync_handle(pid) {
                let proc_h_addr = proc_h as usize;
                let shared = Arc::clone(&self.shared);
                let daemon_id = id.to_owned();
                let ev = Arc::clone(&stop_ev);
                let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
                let (done_tx, done_rx) = mpsc::sync_channel(1);
                let handle = std::thread::Builder::new()
                    .name(format!("daemon-watch-{id}"))
                    .spawn(move || {
                        // 等待 Managed 安装与启动事件 emit 完成后再放行退出监控，防止快速退出竞态丢事件。
                        // Wait until Managed slot installation and startup Running event emission complete.
                        if ready_rx.recv().is_err() {
                            unsafe {
                                windows_sys::Win32::Foundation::CloseHandle(
                                    proc_h_addr as windows_sys::Win32::Foundation::HANDLE,
                                );
                            }
                            let _ = done_tx.send(());
                            return;
                        }
                        let code_opt = wait_process_or_stop_event(
                            proc_h_addr as windows_sys::Win32::Foundation::HANDLE,
                            &ev,
                        );
                        let _ = done_tx.send(());
                        if let Some(exit_code) = code_opt {
                            on_daemon_process_exited(&shared, &daemon_id, generation, exit_code);
                        }
                    })
                    .ok();
                if handle.is_some() {
                    (Some(ready_tx), Some(done_rx), handle)
                } else {
                    unsafe {
                        windows_sys::Win32::Foundation::CloseHandle(
                            proc_h_addr as windows_sys::Win32::Foundation::HANDLE,
                        );
                    }
                    (None, None, None)
                }
            } else {
                (None, None, None)
            }
        };
        #[cfg(not(windows))]
        let (ready_tx, monitor_done_rx, monitor_thread) = {
            let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
            let shared = self.shared.clone();
            let name = id.to_owned();
            let handle = std::thread::spawn(move || {
                if ready_rx.recv().is_err() { return; }
                loop {
                    // stop takes runtime out of the registry before waiting for us.
                    let exit = {
                        let mut registry = shared.registry.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(DaemonSlot::Managed(entry)) = registry.slots.get_mut(&name) else { return; };
                        if entry.generation != generation { return; }
                        let Some(child) = entry.runtime.as_mut().and_then(|rt| rt.child.as_mut()) else { return; };
                        child.try_wait()
                    };
                    match exit {
                        Ok(None) => std::thread::sleep(Duration::from_millis(40)),
                        Ok(Some(status)) => {
                            on_daemon_process_exited(&shared, &name, generation, status.code().unwrap_or(-1));
                            return;
                        }
                        Err(_) => return,
                    }
                }
            });
            (Some(ready_tx), None, Some(handle))
        };

        let status = DaemonStatus {
            job_id: None,
            daemon_id: DaemonId::new(id),
            cmd: cmd_str.to_owned(),
            state: DaemonState::Running,
            pid: Some(pid),
            port: opts.port,
            exit_code: None,
            cleanup_incomplete: false,
            warnings,
            started_at_ms: now_unix_ms(),
            stopped_at_ms: None,
        };

        let runtime = DaemonRuntime {
            root_pid: pid,
            cleanup_timeout,
            job,
            child: Some(child),
            stdout_task,
            stderr_task,
            #[cfg(windows)]
            stop_ev,
            monitor_done_rx,
            monitor_thread,
        };

        {
            let mut inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            inner.slots.insert(
                id.to_owned(),
                DaemonSlot::Managed(ManagedDaemon {
                    generation,
                    notification_id: crate::journal::persistent_id("notif-daemon", generation),
                    status: status.clone(),
                    ring,
                    runtime: Some(runtime),
                }),
            );
            reservation.committed = true;
        }

        self.shared.emit_daemon_changed(&status);
        if let Some(tx) = ready_tx {
            let _ = tx.send(());
        }
        Ok(status)
    }

    /// h.daemon_logs：从环形缓冲拉取守护进程末尾日志 / Fetch trailing logs from a daemon's ring buffer.
    pub fn logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        if id.trim().is_empty() {
            return Err(ToolsError::InvalidArgument(
                "daemon id must not be empty".to_owned(),
            ));
        }

        #[cfg(any(windows, target_os = "linux"))]
        if let Some(owner) = self.persistent_owner() {
            if let Some((status, path)) = owner.daemon(id, false)? {
                use std::io::{Seek, SeekFrom};
                // Only the requested tail is read, even when an offline daemon wrote a large log.
                const TAIL_BYTES: u64 = 128 * 1024;
                let mut file = std::fs::File::open(path)?;
                let start = file.metadata()?.len().saturating_sub(TAIL_BYTES);
                file.seek(SeekFrom::Start(start))?;
                let mut bytes = Vec::new();
                file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
                let ring = LogRingBuffer::new(self.shared.default_max_log_lines)?;
                // Persistent output is a single combined disk log, with no pipes to the brain.
                for line in bytes.split_inclusive(|byte| *byte == b'\n') {
                    ring.push_raw_line(LogStream::Stdout, line.strip_suffix(b"\n").unwrap_or(line));
                }
                let (lines, total_lines, dropped_lines, truncated) = ring.tail(opts.lines);
                let text = lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>().join("\n");
                return Ok(DaemonLogs { daemon_id: status.daemon_id, state: status.state, pid: status.pid,
                    lines, text, total_lines, dropped_lines, truncated: truncated || start > 0 });
            }
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.logs(id, opts);
        }
        let (status, ring) = {
            let inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match inner.slots.get(id) {
                Some(DaemonSlot::Managed(entry)) => (entry.status.clone(), entry.ring.clone()),
                Some(DaemonSlot::Starting) => {
                    return Err(ToolsError::InvalidArgument(format!(
                        "daemon '{id}' is still starting"
                    )));
                }
                None => return Err(ToolsError::DaemonNotFound { id: id.to_owned() }),
            }
        };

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

    /// h.daemon_stop：锁外有界强杀守护进程整棵进程树（父、子、孙）并更新状态。
    /// h.daemon_stop: bounded lock-free process-tree termination and transition to Stopped.
    pub fn stop(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        if id.trim().is_empty() {
            return Err(ToolsError::InvalidArgument(
                "daemon id must not be empty".to_owned(),
            ));
        }

        #[cfg(any(windows, target_os = "linux"))]
        if let Some(owner) = self.persistent_owner() {
            if let Some((status, _)) = owner.daemon(id, true)? {
                self.shared.emit_daemon_changed(&status);
                return Ok(status);
            }
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.stop(id);
        }
        // 1. 仅在持锁瞬间提取运行时句柄并标记状态，绝不持全局锁等待！
        let (rt_opt, gen_tag, snapshot_if_already_stopped) = {
            let mut inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match inner.slots.get_mut(id) {
                Some(DaemonSlot::Managed(entry)) => {
                    let rt = entry.runtime.take();
                    if rt.is_none() {
                        (None, entry.generation, Some(entry.status.clone()))
                    } else {
                        (rt, entry.generation, None)
                    }
                }
                Some(DaemonSlot::Starting) => {
                    return Err(ToolsError::InvalidArgument(format!(
                        "daemon '{id}' is currently starting"
                    )));
                }
                None => return Err(ToolsError::DaemonNotFound { id: id.to_owned() }),
            }
        };

        if let Some(st) = snapshot_if_already_stopped {
            return Ok(st);
        }

        // 2. 锁外执行有界整树终止与管道收尾。
        let teardown = rt_opt.map(|rt| teardown_daemon_runtime(rt, 1));

        // 3. 重新加锁更新终态（校验 generation 防止覆盖同名重启实例）。
        let final_status = {
            let mut inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match inner.slots.get_mut(id) {
                Some(DaemonSlot::Managed(entry)) if entry.generation == gen_tag => {
                    entry.status.state = DaemonState::Stopped;
                    entry.status.pid = None;
                    entry.status.stopped_at_ms = Some(now_unix_ms());
                    if let Some(rep) = teardown {
                        if rep.cleanup_incomplete {
                            entry.status.cleanup_incomplete = true;
                        }
                        if rep.deadline_overrun {
                            entry.status.warnings.push(
                                "daemon cleanup incomplete before deadline; background reaper continuing"
                                    .to_owned(),
                            );
                        }
                        if rep.degraded_toolhelp {
                            entry.status.warnings.push(
                                "ToolHelp fallback cannot track detached descendants (降级模式进程树追踪不完整)"
                                    .to_owned(),
                            );
                        }
                    }
                    (entry.status.clone(), Some(entry.notification_id.clone()))
                }
                Some(DaemonSlot::Managed(entry)) => (entry.status.clone(), None),
                _ => return Err(ToolsError::DaemonNotFound { id: id.to_owned() }),
            }
        };

        let (status, notification_id) = final_status;
        if notification_id.is_some() {
            // 这次停止是调用方要求的，终态就是这次调用的返回值：只更新界面，不再给模型发结束通知。
            // The caller asked for this stop and gets the final status as its result: update the UI, send the model no completion notice.
            self.shared.emit_daemon_changed(&status);
        }
        Ok(status)
    }

    /// 查询单个守护进程状态 / Query status of a daemon.
    pub fn status(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(owner) = self.persistent_owner() {
            if let Some((status, _)) = owner.daemon(id, false)? { return Ok(status); }
        }
        if let Some(keeper) = self.keeper.get() { return keeper.status(id); }
        let inner = self
            .shared
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match inner.slots.get(id) {
            Some(DaemonSlot::Managed(entry)) => Ok(entry.status.clone()),
            Some(DaemonSlot::Starting) => Err(ToolsError::InvalidArgument(format!(
                "daemon '{id}' is currently starting"
            ))),
            None => Err(ToolsError::DaemonNotFound { id: id.to_owned() }),
        }
    }

    /// 列出全部已登记守护进程 / List all managed daemons ordered by start time.
    pub fn list(&self) -> Vec<DaemonStatus> {
        let mut out = self.list_session_daemons();
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(owner) = self.persistent_owner() {
            match owner.list_daemons() {
                Ok(daemons) => {
                    // A stopped local entry may predate an explicit same-ID replacement.
                    #[cfg(target_os = "linux")]
                    if !daemons.is_empty() {
                        out.retain(|entry| !daemons.iter().any(|d| d.daemon_id == entry.daemon_id));
                    }
                    out.extend(daemons);
                }
                Err(error) => eprintln!("persistent daemon listing failed: {error}"),
            }
        }
        out.sort_by_key(|s| s.started_at_ms);
        out
    }

    pub fn list_session_daemons(&self) -> Vec<DaemonStatus> {
        if let Some(keeper) = self.keeper.get() { return keeper.list(); }
        let inner = self
            .shared
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<DaemonStatus> = inner
            .slots
            .values()
            .filter_map(|slot| match slot {
                DaemonSlot::Managed(entry) => Some(entry.status.clone()),
                DaemonSlot::Starting => None,
            })
            .collect();
        out.sort_by_key(|s| s.started_at_ms);
        out
    }

    /// 停止并清理全部正在运行的守护进程树（锁外逐个有界回收）/ Stop all running daemons without holding global lock.
    pub fn stop_all(&self) {
        if let Some(keeper) = self.keeper.get() { keeper.stop_all(); return; }
        let pending: Vec<(String, u64, DaemonRuntime)> = {
            let mut inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut list = Vec::new();
            for (id, slot) in inner.slots.iter_mut() {
                if let DaemonSlot::Managed(entry) = slot {
                    if let Some(rt) = entry.runtime.take() {
                        list.push((id.clone(), entry.generation, rt));
                    }
                }
            }
            list
        };

        let mut emitted = Vec::with_capacity(pending.len());
        for (id, gen_tag, rt) in pending {
            let rep = teardown_daemon_runtime(rt, 1);
            let mut inner = self
                .shared
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(DaemonSlot::Managed(entry)) = inner.slots.get_mut(&id) {
                if entry.generation == gen_tag {
                    entry.status.state = DaemonState::Stopped;
                    entry.status.pid = None;
                    entry.status.stopped_at_ms = Some(now_unix_ms());
                    if rep.cleanup_incomplete {
                        entry.status.cleanup_incomplete = true;
                    }
                    if rep.degraded_toolhelp {
                        entry.status.warnings.push(
                            "ToolHelp fallback cannot track detached descendants (降级模式进程树追踪不完整)"
                                .to_owned(),
                        );
                    }
                    emitted.push(entry.status.clone());
                }
            }
        }
        for st in emitted {
            self.shared.emit_daemon_changed(&st);
        }
    }
}

/// 独立退出监视回调：根进程意外或自然退出后主动清理残余树、更新状态并发布 daemon.changed 终态事件。
fn on_daemon_process_exited(
    shared: &Arc<DaemonManagerShared>,
    id: &str,
    generation: u64,
    exit_code: i32,
) {
    let rt_opt = {
        let mut inner = shared.registry.lock().unwrap_or_else(|e| e.into_inner());
        match inner.slots.get_mut(id) {
            Some(DaemonSlot::Managed(entry)) if entry.generation == generation => {
                // 在监视线程自己身上不可 join 自己，先 take 掉 monitor_thread。
                if let Some(mut rt) = entry.runtime.take() {
                    let _ = rt.monitor_thread.take();
                    let _ = rt.monitor_done_rx.take();
                    Some(rt)
                } else {
                    None
                }
            }
            _ => None,
        }
    };

    let Some(rt) = rt_opt else {
        // stop()/stop_all() 已经接管该实例的收尾工作。
        return;
    };

    let rep = teardown_daemon_runtime(rt, exit_code as u32);

    let final_status = {
        let mut inner = shared.registry.lock().unwrap_or_else(|e| e.into_inner());
        match inner.slots.get_mut(id) {
            Some(DaemonSlot::Managed(entry)) if entry.generation == generation => {
                entry.status.state = if exit_code == 0 {
                    DaemonState::Stopped
                } else {
                    DaemonState::Failed
                };
                entry.status.exit_code = Some(exit_code);
                entry.status.pid = None;
                entry.status.stopped_at_ms = Some(now_unix_ms());
                if rep.cleanup_incomplete {
                    entry.status.cleanup_incomplete = true;
                }
                if rep.deadline_overrun {
                    entry.status.warnings.push(
                        "daemon residual cleanup incomplete before deadline; background reaper continuing"
                            .to_owned(),
                    );
                }
                if rep.degraded_toolhelp {
                    entry.status.warnings.push(
                        "ToolHelp fallback cannot track detached descendants (降级模式进程树追踪不完整)"
                            .to_owned(),
                    );
                }
                Some((entry.status.clone(), entry.notification_id.clone()))
            }
            _ => None,
        }
    };

    if let Some((status, notification_id)) = final_status {
        shared.complete_daemon(&status, &notification_id);
    }
}

impl Drop for DaemonManager {
    fn drop(&mut self) {
        if self.keeper.get().is_some_and(|keeper| keeper.on_drop()) { return; }
        self.stop_all();
    }
}
