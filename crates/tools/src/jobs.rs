//! 统一取消令牌与后台作业注册表（W10）。
//! Unified cancellation token and background job registry (W10).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness_store::{AppendEventRequest, IdempotentCommand, Store};
use harness_types::events::{JobNotificationPayload, PersistentEvent};
use harness_types::{
    BlobRef, CallId, CommandId, DeviceId, DeviceScope, EventId, JobId, SessionId, StreamId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::files::compute_blake3;

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

type AbortHook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct CancelWaiters {
    next_id: u64,
    hooks: Vec<(u64, AbortHook)>,
}

struct CancelInner {
    cancelled: AtomicBool,
    waiters: Mutex<CancelWaiters>,
    cv: Condvar,
}

/// 线程安全、支持即时进程树中止回调的取消令牌。
/// Thread-safe cancellation token supporting instant abort hooks for active process trees.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl CancelToken {
    /// 创建未取消的令牌 / Create a new non-cancelled token.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                waiters: Mutex::new(CancelWaiters::default()),
                cv: Condvar::new(),
            }),
        }
    }

    /// 触发取消并立即执行所有已登记的中止回调（幂等）。
    /// Trigger cancellation and immediately invoke all registered abort hooks (idempotent).
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        let hooks: Vec<AbortHook> = {
            let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.hooks.drain(..).map(|(_, h)| h).collect()
        };
        for hook in hooks {
            hook();
        }
        self.inner.cv.notify_all();
    }

    /// 检查是否已被取消 / Return true if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// 阻塞等待取消或超时，返回是否在到期前被取消。
    /// Block until cancelled or timeout elapses; returns true if cancelled.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, res) = self
            .inner
            .cv
            .wait_timeout_while(guard, timeout, |_| !self.is_cancelled())
            .unwrap_or_else(|e| e.into_inner());
        !res.timed_out() || self.is_cancelled()
    }

    /// 注册取消中止回调；若此时已取消则立即同步执行并返回 None。
    /// Register an abort hook; if already cancelled, runs immediately and returns None.
    pub fn register_abort_hook(&self, hook: impl FnOnce() + Send + 'static) -> Option<u64> {
        let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            drop(guard);
            hook();
            return None;
        }
        guard.next_id += 1;
        let id = guard.next_id;
        guard.hooks.push((id, Box::new(hook)));
        Some(id)
    }

    /// 注销之前注册的中止回调 / Unregister a previously registered abort hook.
    pub fn unregister_abort_hook(&self, hook_id: u64) {
        let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.hooks.iter().position(|(id, _)| *id == hook_id) {
            let (_removed_id, _removed_hook) = guard.hooks.swap_remove(pos);
        }
    }
}

/// 后台作业类型（与 SQLite job.kind CHECK 约束对齐）。
/// Background job kind (aligned with SQLite job.kind CHECK constraint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Exec,
    Daemon,
    Subagent,
    RunCode,
    Prefetch,
    Compact,
    Restore,
    Auth,
}

impl JobKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::Daemon => "daemon",
            Self::Subagent => "subagent",
            Self::RunCode => "run_code",
            Self::Prefetch => "prefetch",
            Self::Compact => "compact",
            Self::Restore => "restore",
            Self::Auth => "auth",
        }
    }
}

/// 后台作业状态（与 SQLite job.state CHECK 约束对齐）。
/// Background job state (aligned with SQLite job.state CHECK constraint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Uncertain,
}

impl JobState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Uncertain => "uncertain",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Uncertain
        )
    }
}

/// 内存作业记录 / In-memory tracked job record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: JobId,
    pub kind: JobKind,
    pub state: JobState,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug)]
struct JobSessionContext {
    session_id: SessionId,
    device_id: Option<DeviceId>,
}

struct JobEntry {
    record: JobRecord,
    cancel: CancelToken,
    background: bool,
}

/// 线程安全的后台作业注册表，支持取消、列表查询与 job.changed 持久化事件。
/// Thread-safe job registry supporting cancellation, listing, and optional job.changed event emission.
#[derive(Clone)]
pub struct JobRegistry {
    store: Option<Store>,
    session_ctx: Arc<Mutex<Option<JobSessionContext>>>,
    jobs: Arc<Mutex<HashMap<String, JobEntry>>>,
    wake_notify: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new(None)
    }
}

impl JobRegistry {
    /// 创建作业注册表 / Create a new job registry with optional harness-store backing.
    pub fn new(store: Option<Store>) -> Self {
        Self {
            store,
            session_ctx: Arc::new(Mutex::new(None)),
            jobs: Arc::new(Mutex::new(HashMap::new())),
            wake_notify: Arc::new(Mutex::new(None)),
        }
    }

    /// 注入会话空闲唤醒通知器 / Attach a session wake notifier signaled when background jobs finish.
    pub fn set_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        let mut guard = self.wake_notify.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(notify);
    }

    /// 绑定会话上下文以启用 job.changed 事件落盘 / Attach session context for persistent job.changed events.
    pub fn attach_session(&self, session_id: SessionId, device_id: Option<DeviceId>) {
        let mut ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner());
        *ctx = Some(JobSessionContext {
            session_id,
            device_id,
        });
    }

    /// 注册一个后台作业并分配唯一 JobId（完成时写入 job_notification 并唤醒会话）。
    /// Register a background job and allocate a unique JobId (notifies session on completion).
    pub fn register_job(&self, kind: JobKind, command: impl Into<String>, cancel: CancelToken) -> JobId {
        self.register_job_with_mode(kind, command, cancel, true)
    }

    /// 注册一个同步前台作业（仅记录与发射 job.changed，不额外排队完成通知回合）。
    /// Register a synchronous foreground job (emits job.changed without queueing a follow-up notification turn).
    pub fn register_foreground_job(&self, kind: JobKind, command: impl Into<String>, cancel: CancelToken) -> JobId {
        self.register_job_with_mode(kind, command, cancel, false)
    }

    fn register_job_with_mode(
        &self,
        kind: JobKind,
        command: impl Into<String>,
        cancel: CancelToken,
        background: bool,
    ) -> JobId {
        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let job_id = JobId::new(crate::journal::persistent_id(&format!("job-{}",kind.as_str()),seq));
        let now_ms = now_unix_ms();
        let record = JobRecord {
            job_id: job_id.clone(),
            kind,
            state: JobState::Running,
            command: command.into(),
            pid: None,
            exit_code: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };
        {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                job_id.as_str().to_owned(),
                JobEntry {
                    record: record.clone(),
                    cancel,
                    background,
                },
            );
        }
        self.emit_job_changed(&record, Vec::new(), None);
        job_id
    }

    /// 更新作业 PID / Update the root OS PID associated with a tracked job.
    pub fn set_pid(&self, job_id: &JobId, pid: u32) {
        let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(job_id.as_str()) {
            entry.record.pid = Some(pid);
            entry.record.updated_at_ms = now_unix_ms();
        }
    }

    /// 标记作业进入终态、发送 job.changed 事件并在后台作业时落盘通知与唤醒会话。
    /// Transition job to a terminal state, emit job.changed, and enqueue+wake on background completion.
    pub fn finish_job(
        &self,
        job_id: &JobId,
        state: JobState,
        exit_code: Option<i32>,
        output_refs: Vec<BlobRef>,
        error: Option<Value>,
    ) {
        let now_ms = now_unix_ms();
        let (snapshot, background) = {
            let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(job_id.as_str()) else {
                return;
            };
            if entry.record.state.is_terminal() {
                return;
            }
            entry.record.state = state;
            entry.record.exit_code = exit_code;
            entry.record.updated_at_ms = now_ms;
            (entry.record.clone(), entry.background)
        };
        let notify = background && snapshot.state.is_terminal()
            && self.enqueue_completion_notification(&snapshot, &output_refs, error.as_ref());
        self.emit_job_changed(&snapshot, output_refs, error);
        if notify {
            if let Some(wake) = &*self.wake_notify.lock().unwrap_or_else(|e| e.into_inner()) {
                wake.notify_one();
            }
        }
    }

    /// 查询单个作业记录 / Get a tracked job record by JobId.
    pub fn get(&self, job_id: &JobId) -> Option<JobRecord> {
        let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        map.get(job_id.as_str()).map(|e| e.record.clone())
    }

    /// 列出全部已登记作业（按创建时间升序）/ List all tracked jobs ordered by creation time.
    pub fn list(&self) -> Vec<JobRecord> {
        let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<JobRecord> = map.values().map(|e| e.record.clone()).collect();
        items.sort_by_key(|r| r.created_at_ms);
        items
    }

    /// 请求取消指定作业；若作业仍运行中返回 true，已结束或不存在返回 false。
    /// Request cancellation of a job; returns true if active, false if terminal or unknown.
    pub fn cancel(&self, job_id: &JobId) -> bool {
        let token = {
            let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get(job_id.as_str()) else {
                return false;
            };
            if entry.record.state.is_terminal() {
                return false;
            }
            entry.cancel.clone()
        };
        token.cancel();
        true
    }

    /// 取消全部尚未进入终态的作业 / Cancel all active non-terminal jobs.
    pub fn cancel_all(&self) {
        let tokens: Vec<CancelToken> = {
            let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.values()
                .filter(|e| !e.record.state.is_terminal())
                .map(|e| e.cancel.clone())
                .collect()
        };
        for t in tokens {
            t.cancel();
        }
    }

    fn emit_job_changed(
        &self,
        record: &JobRecord,
        output_refs: Vec<BlobRef>,
        error: Option<Value>,
    ) {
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

        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let device_id = match ctx.device_id.clone().or_else(|| crate::journal::input_device(store,ctx.session_id.as_str())) {
            Some(id) => id,
            None => {
                let fallback = DeviceId::new(crate::journal::persistent_id(&format!("tools-job-dev-{seq}"), seq));
                if store
                    .register_device(
                        fallback.clone(),
                        "harness-tools",
                        "native",
                        crate::journal::persistent_id(&format!("tools-job-tok-{seq}"), seq),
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

        let ev = PersistentEvent::JobChanged {
            job_id: record.job_id.clone(),
            kind: record.kind.as_str().to_owned(),
            state: record.state.as_str().to_owned(),
            session_id: Some(ctx.session_id.clone()),
            call_id: None::<CallId>,
            preset: None,
            tier: None,
            model_id: None,
            output_refs,
            error,
        };
        let payload_json = match serde_json::to_value(&ev) {
            Ok(mut v) => v
                .as_object_mut()
                .and_then(|obj| obj.remove("data"))
                .unwrap_or(Value::Null),
            Err(_) => json!({
                "job_id": record.job_id,
                "kind": record.kind.as_str(),
                "state": record.state.as_str(),
                "output_refs": [],
            }),
        };
        let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
        let _ = store.append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new(crate::journal::persistent_id(&format!("cmd-job-{}-{seq}", record.job_id.as_str()),seq)),
                method: "job.changed".to_owned(),
                params_hash,
                expected_seq: None,
                created_at_ms: now_ms,
            },
            AppendEventRequest {
                event_id: EventId::new(crate::journal::persistent_id(&format!("ev-job-{}-{seq}", record.job_id.as_str()),seq)),
                stream_id: StreamId::new(ctx.session_id.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: now_ms,
                operation_id: None,
                run_id: None,
                payload_json,
            },
        );
    }

    fn enqueue_completion_notification(
        &self,
        record: &JobRecord,
        output_refs: &[BlobRef],
        error: Option<&Value>,
    ) -> bool {
        let Some(store) = &self.store else { return false; };
        let ctx = self
            .session_ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(ctx) = ctx else {
            return false;
        };
        let notif_id = format!("notif-job-{}", record.job_id.as_str());
        let kind = format!("job.{}", record.kind.as_str());
        let err_str = error.map(|v| {
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string())
        });
        let summary = format!(
            "后台作业 {} ({}) 已结束，状态：{}{}。",
            record.job_id.as_str(),
            record.kind.as_str(),
            record.state.as_str(),
            record
                .exit_code
                .map(|c| format!("，退出码 {c}"))
                .unwrap_or_default()
        );
        let payload = JobNotificationPayload {
            version: 1,
            job_id: record.job_id.as_str().to_owned(),
            job_kind: record.kind.as_str().to_owned(),
            status: record.state.as_str().to_owned(),
            command: Some(record.command.clone()),
            exit_code: record.exit_code,
            summary: Some(summary),
            error: err_str,
            daemon_id: None,
            port: None,
            output_refs: if output_refs.is_empty() {
                None
            } else {
                Some(output_refs.to_vec())
            },
        };
        let payload_json =
            serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
        match store.enqueue_job_notification(
            &notif_id,
            ctx.session_id.as_str(),
            &kind,
            &payload_json,
            record.updated_at_ms,
        ) {
            Ok(inserted) => inserted,
            Err(error) => {
                eprintln!("could not persist completion {notif_id}: {error}");
                false
            }
        }
    }
}

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
