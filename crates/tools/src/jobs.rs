//! 统一取消令牌与后台作业注册表（W10）。
//! Unified cancellation token and background job registry (W10).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness_store::{AppendEventRequest, IdempotentCommand, Store};
use harness_types::events::{JobNotificationPayload, PersistentEvent};
use harness_types::{BlobRef, CallId, CommandId, DeviceId, EventId, JobId, SessionId, StreamId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::files::compute_blake3;

mod keeper_bash;
pub use keeper_bash::{AdoptedBash, KeeperBashHandoff, KeeperRunCodeJob};

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

/// Bounded recent output shared by a running command and its promotion response.
#[derive(Clone, Debug, Default)]
pub struct JobOutputTail(Arc<Mutex<Vec<u8>>>);

impl JobOutputTail {
    pub fn push(&self, bytes: &[u8]) {
        const LIMIT: usize = 2048;
        let bytes = &bytes[bytes.len().saturating_sub(LIMIT)..];
        let mut tail = self.0.lock().unwrap();
        let trim = (tail.len() + bytes.len()).saturating_sub(LIMIT);
        tail.drain(..trim);
        tail.extend_from_slice(bytes);
    }

    pub fn summary(&self) -> Option<String> {
        let state = self.0.lock().unwrap();
        (!state.is_empty()).then(|| String::from_utf8_lossy(&state).into_owned())
    }
}

/// The underlying execution stops being promotable once it returns or its hard
/// clock runs out, even if process cleanup or tool settlement is still in flight.
#[derive(Clone, Default)]
pub struct JobExecution(Arc<Mutex<Execution>>);

#[derive(Default)]
struct Execution {
    phase: ExecutionPhase,
    steer_blocked: bool,
    protection: usize,
    steered: bool,
    promoted: bool,
    slot: Option<tokio::sync::OwnedMutexGuard<()>>,
}

pub struct SteerProtection(JobExecution);
impl Drop for SteerProtection {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().protection -= 1;
    }
}

pub struct ForegroundSlot(JobExecution);
impl Drop for ForegroundSlot {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().slot.take();
    }
}

impl Execution {
    /// The job runs, has time left, and is in no approval and no file transaction.
    fn can_change_hands(&self) -> bool {
        !self.steer_blocked
            && self.protection == 0
            && matches!(self.phase, ExecutionPhase::RunningUntil(deadline) if Instant::now() < deadline)
    }
}

impl JobExecution {
    pub fn start_until(&self, deadline: Instant) -> JobExecutionGuard {
        self.0.lock().unwrap().phase = ExecutionPhase::RunningUntil(deadline);
        JobExecutionGuard(self.clone())
    }

    /// Whether the program or command itself has begun; until then the job is queued or starts its process.
    pub fn has_begun(&self) -> bool {
        !matches!(self.0.lock().unwrap().phase, ExecutionPhase::Waiting)
    }

    pub fn resumed_steer() -> Self {
        let state = Execution { promoted: true, steered: true, ..Default::default() };
        Self(Arc::new(Mutex::new(state)))
    }

    pub fn hold_slot(&self, slot: tokio::sync::OwnedMutexGuard<()>) -> ForegroundSlot {
        let mut state = self.0.lock().unwrap();
        if !state.promoted {
            state.slot = Some(slot);
        }
        ForegroundSlot(self.clone())
    }
    pub fn protect_from_steer(&self) -> SteerProtection {
        self.0.lock().unwrap().protection += 1;
        SteerProtection(self.clone())
    }
    pub fn block_steer(&self) {
        self.0.lock().unwrap().steer_blocked = true;
    }
    pub fn was_steered(&self) -> bool {
        self.0.lock().unwrap().steered
    }
}

#[derive(Default)]
enum ExecutionPhase {
    #[default]
    Waiting,
    RunningUntil(Instant),
    Finished,
}

pub struct JobExecutionGuard(JobExecution);

impl Drop for JobExecutionGuard {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().phase = ExecutionPhase::Finished;
    }
}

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
    pub(crate) job_output: Option<JobOutputTail>,
    pub(crate) managed_bash: Option<JobId>,
    execution: Option<JobExecution>,
    parent_execution: Option<JobExecution>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken").field("cancelled", &self.is_cancelled()).finish()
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
            job_output: None,
            managed_bash: None,
            execution: None,
            parent_execution: None,
        }
    }

    pub fn with_job_output(mut self, tail: JobOutputTail, bash: Option<JobId>) -> Self {
        self.job_output = Some(tail);
        self.managed_bash = bash;
        self
    }

    pub(crate) fn nested(&self) -> Self {
        // The child has its own deadline/cancel hooks but follows the durable
        // ownership of the outer script, even when promotion races its launch.
        Self { job_output: self.job_output.clone(), parent_execution: self.execution.clone(), ..Self::new() }
    }

    pub fn with_job_execution(mut self, execution: JobExecution) -> Self {
        self.execution = Some(execution);
        self
    }

    pub(crate) fn start_job_execution(&self, deadline: Instant) -> Option<JobExecutionGuard> {
        Some(self.execution.as_ref()?.start_until(deadline))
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
    TimedOut,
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
            Self::TimedOut => "timed_out",
            Self::Uncertain => "uncertain",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled | Self::TimedOut | Self::Uncertain)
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

// One registry is owned by each session. All settled terminal jobs enter this LRU.
const TERMINAL_BRIDGE_CACHE_LIMIT: usize = 128;
const ACTIVE_BRIDGE_SESSION_LIMIT: usize = 32;
const ACTIVE_BRIDGE_WORKSPACE_LIMIT: usize = 128;

#[derive(PartialEq)]
enum RunCodeOwner {
    Worker,
    Frozen,
    Watchdog,
}

struct JobEntry {
    record: JobRecord,
    cancel: CancelToken,
    background: bool,
    /// Its call is frozen for a hot switch. The job goes on, and the call comes back for the result.
    held: bool,
    explicit_background: bool,
    result: Option<String>,
    result_ref: Option<BlobRef>,
    origin_run: Option<String>,
    call_id: Option<CallId>,
    settled: bool,
    keeper_bash: Option<crate::exec::keeper::BashSlot>,
    run_code_owner: RunCodeOwner,
}

impl JobEntry {
    /// No open call of this process waits for the job, so the next process can take it over.
    fn detached(&self) -> bool {
        self.background || self.held
    }

    fn can_hold(&self) -> bool {
        !self.settled
            && !self.record.state.is_terminal()
            && (self.held
                || self
                    .cancel
                    .execution
                    .as_ref()
                    .is_some_and(|execution| execution.0.lock().unwrap().can_change_hands()))
    }
}

/// In the hot manifest only: the launch is immutable (the user-facing daemon name is not).
/// Bound the waiting budget to the original invocation, not when an adapter reattaches.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeeperJobWait {
    pub job_id: String,
    pub deadline_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<crate::daemon::DaemonStatus>,
}

type DaemonChanges = tokio::sync::watch::Receiver<crate::daemon::DaemonStatus>;
type JobWaits = Arc<Mutex<HashMap<CallId, (KeeperJobWait, Option<DaemonChanges>)>>>;

pub struct KeeperWaitRegistration(JobRegistry, CallId);
impl Drop for KeeperWaitRegistration {
    fn drop(&mut self) {
        let removed = self.0.keeper_waits.lock().unwrap().remove(&self.1);
        // A completion notice may have been deferred while this wait was active.
        if removed.is_some() {
            self.0.wake_notifications();
        }
    }
}

/// 线程安全的后台作业注册表，支持取消、列表查询与 job.changed 持久化事件。
/// Thread-safe job registry supporting cancellation, listing, and optional job.changed event emission.
#[derive(Clone)]
pub struct JobRegistry {
    store: Option<Store>,
    session_ctx: Arc<Mutex<Option<JobSessionContext>>>,
    background_policy: Arc<Mutex<(crate::BackgroundOnSessionEnd, bool)>>,
    jobs: Arc<Mutex<HashMap<String, JobEntry>>>,
    // Always lock `jobs` before this queue so lookup, touch and eviction agree.
    terminal_lru: Arc<Mutex<VecDeque<JobId>>>,
    wake_notify: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    updates: tokio::sync::watch::Sender<()>,
    keeper_daemons: Arc<std::sync::OnceLock<crate::daemon::KeeperDaemonJobs>>,
    keeper_waits: JobWaits,
    keeper_processes: Arc<std::sync::OnceLock<Arc<dyn harness_process::keeper::KeeperProcesses>>>,
    hot_drain: Arc<std::sync::OnceLock<HotDrainSignal>>,
}

/// 热部署排空信号：flag 为 true 表示正在排空，started 在排空开始时唤醒阻塞中的 wait。
#[derive(Clone)]
pub struct HotDrainSignal {
    pub flag: Arc<AtomicBool>,
    pub started: Arc<tokio::sync::Notify>,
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
            background_policy: Default::default(),
            jobs: Arc::new(Mutex::new(HashMap::new())),
            terminal_lru: Arc::new(Mutex::new(VecDeque::new())),
            wake_notify: Arc::new(Mutex::new(None)),
            updates: tokio::sync::watch::channel(()).0,
            keeper_daemons: Default::default(),
            keeper_waits: Default::default(),
            keeper_processes: Default::default(),
            hot_drain: Default::default(),
        }
    }

    /// 挂接服务级热部署排空信号（只能设置一次，重复调用忽略）。
    pub fn attach_hot_drain(&self, signal: HotDrainSignal) {
        let _ = self.hot_drain.set(signal);
    }

    /// 热部署排空开始后返回；未挂接信号则永不返回。已在排空时立即返回。
    pub async fn hot_drain_started(&self) {
        let Some(signal) = self.hot_drain.get() else { return std::future::pending().await };
        loop {
            let notified = signal.started.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if signal.flag.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    pub fn configure_background(&self, policy: crate::BackgroundOnSessionEnd, breakaway: bool) {
        *self.background_policy.lock().unwrap() = (policy, breakaway);
    }

    pub fn background_owner(&self) -> Option<crate::BackgroundOwner> {
        if !cfg!(any(windows, target_os = "linux")) {
            return None;
        }
        let (policy, breakaway) = *self.background_policy.lock().unwrap();
        Some(crate::BackgroundOwner {
            // The keeper and brain can have different working directories.
            root: std::path::absolute(self.store.as_ref()?.root_dir()).ok()?,
            session: self
                .session_ctx
                .lock()
                .unwrap()
                .as_ref()
                .map(|ctx| ctx.session_id.to_string())
                .unwrap_or_default(),
            policy,
            breakaway,
        })
    }

    pub fn set_keeper_daemons(&self, source: crate::daemon::KeeperDaemonJobs) {
        assert!(self.keeper_daemons.set(source).is_ok(), "keeper daemons configured twice");
    }
    pub fn supports_keeper_jobs(&self) -> bool {
        self.keeper_daemons.get().is_some()
    }
    pub fn keeper_daemon(&self, id: &str) -> Option<DaemonChanges> {
        self.keeper_daemons.get()?.subscribe(id)
    }
    pub fn track_keeper_wait(
        &self,
        call: &CallId,
        wait: KeeperJobWait,
        changes: &DaemonChanges,
    ) -> KeeperWaitRegistration {
        self.keeper_waits.lock().unwrap().insert(call.clone(), (wait, Some(changes.clone())));
        KeeperWaitRegistration(self.clone(), call.clone())
    }
    pub fn hot_keeper_wait(&self, call: &CallId) -> Option<KeeperJobWait> {
        let waits = self.keeper_waits.lock().unwrap();
        let (wait, changes) = waits.get(call)?;
        let mut saved = wait.clone();
        if let Some(changes) = changes {
            let status = changes.borrow();
            if status.state != harness_types::events::DaemonState::Running {
                saved.finished = Some(status.clone());
            }
        }
        Some(saved)
    }
    pub fn restore_keeper_wait(&self, call: &CallId, wait: KeeperJobWait) {
        self.keeper_waits.lock().unwrap().insert(call.clone(), (wait, None));
    }
    pub fn claim_restored_keeper_wait(&self, call: &CallId) -> Option<(KeeperJobWait, KeeperWaitRegistration)> {
        let waits = self.keeper_waits.lock().unwrap();
        let (wait, changes) = waits.get(call)?;
        changes.is_none().then(|| (wait.clone(), KeeperWaitRegistration(self.clone(), call.clone())))
    }

    /// Read the notification queue while a wait cannot disappear between reading
    /// its durable receipt and deciding whether the owner should be woken.
    pub fn with_keeper_wait_jobs<R>(&self, f: impl FnOnce(&dyn Fn(&str) -> bool) -> R) -> R {
        let waits = self.keeper_waits.lock().unwrap();
        f(&|id| waits.values().any(|(wait, _)| wait.job_id == id))
    }

    /// 注入会话空闲唤醒通知器 / Attach a session wake notifier signaled when background jobs finish.
    pub fn set_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        let mut guard = self.wake_notify.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(notify);
    }

    /// 绑定会话上下文以启用 job.changed 事件落盘 / Attach session context for persistent job.changed events.
    pub fn attach_session(&self, session_id: SessionId, device_id: Option<DeviceId>) {
        let mut ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner());
        *ctx = Some(JobSessionContext { session_id, device_id });
    }

    /// 注册一个后台作业并分配唯一 JobId（完成时写入 job_notification 并唤醒会话）。
    /// Register a background job and allocate a unique JobId (notifies session on completion).
    pub fn register_job(&self, kind: JobKind, command: impl Into<String>, cancel: CancelToken) -> JobId {
        self.register_job_with_mode(kind, command, cancel, true, None, None).expect("unmanaged registration")
    }

    /// 注册一个同步前台作业（仅记录与发射 job.changed，不额外排队完成通知回合）。
    /// Register a synchronous foreground job (emits job.changed without queueing a follow-up notification turn).
    pub fn register_foreground_job(&self, kind: JobKind, command: impl Into<String>, cancel: CancelToken) -> JobId {
        self.register_job_with_mode(kind, command, cancel, false, None, None).expect("unmanaged registration")
    }

    fn register_job_with_mode(
        &self,
        kind: JobKind,
        command: impl Into<String>,
        cancel: CancelToken,
        background: bool,
        origin_run: Option<&str>,
        call_id: Option<&CallId>,
    ) -> Option<JobId> {
        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let job_id = JobId::new(crate::journal::persistent_id(&format!("job-{}", kind.as_str()), seq));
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
            if let (Some(run), Some(call)) = (origin_run, call_id) {
                let mut active = map.values().filter(|entry| !entry.settled && entry.origin_run.is_some());
                let mut count = 0;
                if active.any(|entry| {
                    count += 1;
                    count >= ACTIVE_BRIDGE_SESSION_LIMIT
                        || (entry.origin_run.as_deref() == Some(run) && entry.call_id.as_ref() == Some(call))
                }) {
                    return None;
                }
            }
            map.insert(
                job_id.as_str().to_owned(),
                JobEntry {
                    record: record.clone(),
                    cancel,
                    background,
                    held: false,
                    explicit_background: false,
                    result: None,
                    result_ref: None,
                    origin_run: origin_run.map(str::to_owned),
                    call_id: call_id.cloned(),
                    settled: false,
                    keeper_bash: None,
                    run_code_owner: RunCodeOwner::Worker,
                },
            );
        }
        self.emit_job_changed(&record, Vec::new(), None);
        Some(job_id)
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
        self.finish_job_with_result(job_id, state, exit_code, output_refs, error, None, 0);
    }

    /// Allocate the stable identity before launching. Promotion never restarts the worker.
    pub fn register_bridge_job(&self, kind: JobKind, summary: String, cancel: CancelToken, run: &str) -> JobId {
        self.register_job_with_mode(kind, summary, cancel, false, Some(run), None).expect("internal registration")
    }

    pub fn admit_bridge_call(
        &self,
        kind: JobKind,
        summary: String,
        cancel: CancelToken,
        run: &str,
        call: &CallId,
    ) -> Option<JobId> {
        self.register_job_with_mode(kind, summary, cancel, false, Some(run), Some(call))
    }

    pub fn promote(&self, id: &JobId) -> Result<bool, harness_store::StoreError> {
        self.promote_with_reason(id, "foreground_timeout")
    }

    pub fn has_durable_owner(&self) -> bool {
        self.store.is_some() && self.session_ctx.lock().unwrap().is_some()
    }

    pub fn owns_session(&self, session: &str) -> bool {
        self.session_ctx.lock().unwrap().as_ref().is_some_and(|ctx| ctx.session_id.as_str() == session)
    }

    pub fn promote_with_reason(&self, id: &JobId, reason: &str) -> Result<bool, harness_store::StoreError> {
        let mut jobs = self.jobs.lock().unwrap();
        let Some(entry) = jobs.get_mut(id.as_str()) else {
            return Ok(false);
        };
        if entry.background {
            return Ok(true);
        }
        let Some(run) = entry.origin_run.as_ref() else {
            return Ok(false);
        };
        if entry.record.state.is_terminal() || entry.cancel.is_cancelled() {
            return Ok(false);
        }
        let execution = entry.cancel.execution.clone();
        let mut execution = execution.as_ref().map(|e| e.0.lock().unwrap());
        if matches!(reason, "user_steer" | "hot_update") && execution.as_ref().is_none_or(|e| !e.can_change_hands()) {
            return Ok(false);
        }
        if let Some(execution) = &execution {
            match execution.phase {
                ExecutionPhase::Finished => return Ok(false),
                ExecutionPhase::RunningUntil(deadline) if Instant::now() >= deadline => return Ok(false),
                _ => {}
            }
        }
        // The user-steer / hot-update safety check shares a lock with nested permission and
        // file-transaction admission until ownership is durable.
        if !matches!(reason, "user_steer" | "hot_update") {
            execution = None;
        }
        let (Some(store), Some(ctx)) = (&self.store, self.session_ctx.lock().unwrap().clone()) else {
            return Ok(false);
        };
        {
            let sid = ctx.session_id.to_string();
            let run = run.clone();
            let r = entry.record.clone();
            let reason = reason.to_owned();
            let call = entry.call_id.clone();
            let persisted = store.write_with(move |tx, _| {
                let inserted = tx.execute("INSERT INTO job(id,session_id,parent_run_id,kind,state,spec_json,created_at_ms,updated_at_ms)
                     SELECT ?1,?2,?3,?4,'running',?5,?6,?7 FROM run
                     JOIN session owner ON owner.id=run.session_id WHERE run.id=?3 AND owner.id=?2 AND owner.state<>'deleted'
                     AND (SELECT COUNT(*) FROM job j JOIN session s ON s.id=j.session_id
                       WHERE s.workspace_id=owner.workspace_id AND j.state IN ('queued','running')
                         AND json_extract(j.spec_json,'$.bridge_background')=1) < ?8",
                    (r.job_id.as_str(), sid, run, r.kind.as_str(), json!({"bridge_background":true,"command":r.command,"detach_reason":reason,"call_id":call}).to_string(), r.created_at_ms, now_unix_ms(), ACTIVE_BRIDGE_WORKSPACE_LIMIT))?;
                Ok(inserted != 0)
            })?;
            if !persisted {
                return Ok(false);
            }
        }
        if reason == "user_steer" {
            if let Some(execution) = execution.as_mut() {
                execution.steered = true;
            }
        }
        drop(execution);
        if let Some(execution) = &entry.cancel.execution {
            let mut state = execution.0.lock().unwrap();
            state.promoted = true;
            state.slot.take();
        }
        entry.background = true;
        entry.explicit_background = reason == "explicit";
        let snapshot = entry.record.clone();
        let run = run.clone();
        let call = entry.call_id.clone();
        self.emit_job_changed_inner(&snapshot, Vec::new(), None, Some(&run), true, None, call.as_ref());
        Ok(true)
    }

    /// Serialize interrupt with promotion: whichever wins determines whether the job survives.
    pub fn cancel_if_foreground(&self, id: &JobId) {
        let mut jobs = self.jobs.lock().unwrap();
        if let Some(entry) = jobs.get_mut(id.as_str()).filter(|e| !e.background && !e.record.state.is_terminal()) {
            entry.cancel.cancel();
        }
    }

    /// The call of a running job is about to be frozen for a hot switch: from now on the job goes on without it.
    /// `None` if the job cannot change hands at this instant.
    pub fn hold_call(&self, call: &CallId) -> Option<JobId> {
        let mut jobs = self.jobs.lock().unwrap();
        let entry = jobs.values_mut().find(|e| e.call_id.as_ref() == Some(call) && e.can_hold())?;
        entry.held = true;
        Some(entry.record.job_id.clone())
    }

    /// Whether [`Self::hold_call`] would succeed for the call of this job.
    pub fn can_hold(&self, id: &JobId) -> bool {
        self.jobs.lock().unwrap().get(id.as_str()).is_some_and(JobEntry::can_hold)
    }

    /// Stop the jobs of a call that nobody waits for any more.
    pub fn cancel_call(&self, call: &CallId) {
        let jobs = self.jobs.lock().unwrap();
        let open = jobs.values().filter(|e| e.call_id.as_ref() == Some(call) && !e.record.state.is_terminal());
        let tokens: Vec<_> = open.map(|e| e.cancel.clone()).collect();
        drop(jobs);
        tokens.iter().for_each(CancelToken::cancel);
    }

    /// Whether a job of this call is running or about to settle.
    pub fn has_call(&self, call: &CallId) -> bool {
        self.jobs.lock().unwrap().values().any(|e| e.call_id.as_ref() == Some(call) && !e.settled)
    }

    /// The job can go to the next process: it runs in the background, or its call is frozen.
    pub fn is_detached_call(&self, id: &JobId) -> bool {
        self.jobs.lock().unwrap().get(id.as_str()).is_some_and(|e| e.detached() && e.origin_run.is_some())
    }

    pub fn is_settled(&self, id: &JobId) -> bool {
        self.jobs.lock().unwrap().get(id.as_str()).is_none_or(|entry| entry.settled)
    }

    pub fn blocks_handoff(&self) -> bool {
        self.handoff_block_reason().is_some()
    }

    pub fn handoff_block_reason(&self) -> Option<String> {
        let jobs = self.jobs.lock().unwrap();
        let mut blocking: Vec<String> = jobs
            .values()
            .filter(|e| {
                let durable = (e.background && e.origin_run.is_some())
                    || e.cancel.parent_execution.as_ref().is_some_and(|parent| parent.0.lock().unwrap().promoted);
                !e.settled && (!durable || e.cancel.is_cancelled())
            })
            .map(|e| {
                let suffix = if e.cancel.is_cancelled() { "cancelling" } else { "foreground/non-durable" };
                format!("{} ({suffix})", e.record.job_id.as_str())
            })
            .collect();
        if blocking.is_empty() {
            return None;
        }
        blocking.sort();
        let total = blocking.len();
        blocking.truncate(3);
        let more = if total > 3 { format!(" (+{} more)", total - 3) } else { String::new() };
        Some(format!("unsettled job(s) still active: {}{more}", blocking.join(", ")))
    }

    pub fn is_bridge_background(&self, id: &JobId) -> bool {
        self.jobs.lock().unwrap().get(id.as_str()).is_some_and(|e| e.background && e.origin_run.is_some())
    }

    pub fn bridge_jobs_after(&self, runs: Option<&std::collections::HashSet<String>>) -> Vec<JobId> {
        self.jobs
            .lock()
            .unwrap()
            .values()
            .filter(|entry| {
                entry.background
                    && !entry.settled
                    && entry.origin_run.as_ref().is_some_and(|run| runs.is_none_or(|set| set.contains(run)))
            })
            .map(|entry| entry.record.job_id.clone())
            .collect()
    }

    pub fn finish_job_with_result(
        &self,
        job_id: &JobId,
        state: JobState,
        exit_code: Option<i32>,
        mut output_refs: Vec<BlobRef>,
        error: Option<Value>,
        result: Option<String>,
        applied_file_changes: usize,
    ) {
        let now_ms = now_unix_ms();
        let (snapshot, background, origin_run) = {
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

            (entry.record.clone(), entry.background, entry.origin_run.clone())
        };
        let mut publish_terminal = true;
        let notify = if background && snapshot.state.is_terminal() {
            if let Some(run) = origin_run.as_deref() {
                let result_ref =
                    self.store.as_ref().zip(result.as_deref()).and_then(|(store, output)| {
                        store.put_blob(output.as_bytes(), "text/plain; charset=utf-8").ok()
                    });
                if let Some(blob) = &result_ref {
                    output_refs.retain(|r| r.blake3 != blob.blake3);
                    output_refs.insert(0, blob.clone());
                }
                if let Some(entry) = self.jobs.lock().unwrap().get_mut(job_id.as_str()) {
                    entry.result_ref = result_ref;
                    if entry.result_ref.is_none() {
                        entry.result = result.as_ref().map(|output| {
                            if output.len() <= 2048 {
                                output.clone()
                            } else {
                                format!(
                                    "{}… [output truncated: blob unavailable]",
                                    &output[..output.floor_char_boundary(2048)]
                                )
                            }
                        });
                    }
                }
                let (persisted, notify) =
                    self.finish_bridge_job(&snapshot, run, &output_refs, result.as_deref(), applied_file_changes);
                publish_terminal = persisted;
                notify
            } else {
                self.enqueue_completion_notification(&snapshot, &output_refs, error.as_ref())
            }
        } else {
            false
        };
        if publish_terminal {
            let call = self.jobs.lock().unwrap().get(job_id.as_str()).and_then(|entry| entry.call_id.clone());
            self.emit_job_changed_inner(
                &snapshot,
                output_refs,
                error,
                origin_run.as_deref(),
                background && origin_run.is_some(),
                result.as_deref(),
                call.as_ref(),
            );
        }
        {
            let mut jobs = self.jobs.lock().unwrap();
            if !background && origin_run.is_some() && snapshot.state.is_terminal() {
                jobs.remove(job_id.as_str());
            } else if let Some(entry) = jobs.get_mut(job_id.as_str()) {
                entry.settled = true;
                if snapshot.state.is_terminal() {
                    let mut lru = self.terminal_lru.lock().unwrap();
                    if let Some(pos) = lru.iter().position(|id| id == job_id) {
                        lru.remove(pos);
                    }
                    lru.push_back(job_id.clone());
                    while lru.len() > TERMINAL_BRIDGE_CACHE_LIMIT {
                        if let Some(oldest) = lru.pop_front() {
                            jobs.remove(oldest.as_str());
                        }
                    }
                }
            }
        }
        self.updates.send_replace(());
        if notify {
            if let Some(wake) = &*self.wake_notify.lock().unwrap_or_else(|e| e.into_inner()) {
                wake.notify_one();
            }
        }
    }

    // Called with the job map locked; running and undurable jobs are not in the queue.
    fn touch_terminal(&self, job_id: &JobId) {
        let mut lru = self.terminal_lru.lock().unwrap();
        if let Some(index) = lru.iter().position(|id| id == job_id) {
            lru.remove(index);
            lru.push_back(job_id.clone());
        }
    }

    pub fn result(&self, job_id: &JobId) -> Option<(JobRecord, Option<String>)> {
        let (record, reference, fallback) = {
            let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = jobs.get(job_id.as_str())?;
            if entry.settled {
                self.touch_terminal(job_id);
            }
            (entry.record.clone(), entry.result_ref.clone(), entry.result.clone())
        };
        let output = reference
            .and_then(|r| self.store.as_ref()?.get_blob(&r.blake3).ok().flatten())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .or(fallback);
        Some((record, output))
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.updates.subscribe()
    }

    /// 查询单个作业记录 / Get a tracked job record by JobId.
    pub fn get(&self, job_id: &JobId) -> Option<JobRecord> {
        let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(job_id.as_str())?;
        if entry.settled {
            self.touch_terminal(job_id);
        }
        Some(entry.record.clone())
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

    pub fn wake_notifications(&self) {
        if let Some(wake) = &*self.wake_notify.lock().unwrap() {
            wake.notify_one();
        }
    }

    /// 取消全部尚未进入终态的作业 / Cancel all active non-terminal jobs.
    pub fn cancel_all(&self) {
        let tokens: Vec<CancelToken> = {
            let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.values().filter(|e| !e.record.state.is_terminal()).map(|e| e.cancel.clone()).collect()
        };
        for t in tokens {
            t.cancel();
        }
    }

    fn emit_job_changed(&self, record: &JobRecord, output_refs: Vec<BlobRef>, error: Option<Value>) {
        self.emit_job_changed_inner(record, output_refs, error, None, false, None, None);
    }

    fn emit_job_changed_inner(
        &self,
        record: &JobRecord,
        output_refs: Vec<BlobRef>,
        error: Option<Value>,
        origin_run: Option<&str>,
        detached: bool,
        output: Option<&str>,
        call_id: Option<&CallId>,
    ) {
        let Some(store) = &self.store else {
            return;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return;
        };

        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let Ok(device_id) = crate::journal::audit_device(store, ctx.device_id.as_ref(), &ctx.session_id, now_ms) else {
            return;
        };

        let ev = PersistentEvent::JobChanged {
            job_id: record.job_id.clone(),
            kind: record.kind.as_str().to_owned(),
            state: record.state.as_str().to_owned(),
            session_id: Some(ctx.session_id.clone()),
            // 转入后台的作业带上它来自哪次工具调用，界面据此显示“后台运行”而不是“已中断”。
            // A detached job names the tool call it came from, so the UI shows it as running in
            // the background instead of interrupted.
            call_id: call_id.filter(|_| detached).cloned(),
            preset: None,
            tier: None,
            model_id: None,
            output_refs,
            error,
        };
        let mut payload_json = match serde_json::to_value(&ev) {
            Ok(mut v) => v.as_object_mut().and_then(|obj| obj.remove("data")).unwrap_or(Value::Null),
            Err(_) => json!({
                "job_id": record.job_id,
                "kind": record.kind.as_str(),
                "state": record.state.as_str(),
                "output_refs": [],
            }),
        };
        if let Some(run) = origin_run {
            payload_json["origin_run_id"] = json!(run);
            payload_json["background"] = json!(detached);
            payload_json["command_summary"] = json!(record.command);
            payload_json["started_at_ms"] = json!(record.created_at_ms);
            payload_json["exit_code"] = json!(record.exit_code);
            if detached {
                payload_json["output_summary"] = json!(output.map(|text| text.chars().take(600).collect::<String>()));
            }
        }
        let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
        let _ = store.append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new(crate::journal::persistent_id(
                    &format!("cmd-job-{}-{seq}", record.job_id.as_str()),
                    seq,
                )),
                method: "job.changed".to_owned(),
                params_hash,
                expected_seq: None,
                created_at_ms: now_ms,
            },
            AppendEventRequest {
                event_id: EventId::new(crate::journal::persistent_id(
                    &format!("ev-job-{}-{seq}", record.job_id.as_str()),
                    seq,
                )),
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

    // Returns (terminal result committed, pending notification inserted).
    fn finish_bridge_job(
        &self,
        record: &JobRecord,
        run: &str,
        refs: &[BlobRef],
        output: Option<&str>,
        changes: usize,
    ) -> (bool, bool) {
        let (Some(store), Some(ctx)) = (&self.store, self.session_ctx.lock().unwrap().clone()) else {
            return (false, false);
        };
        let summary: String = output.unwrap_or_default().chars().take(600).collect();
        let payload = json!({"version":1,"job_id":record.job_id,"job_kind":record.kind.as_str(),"status":record.state.as_str(),
            "command":record.command,"exit_code":record.exit_code,"summary":summary,"output_refs":refs,
            "origin_run_id":run,"origin_started_at_ms":record.created_at_ms,"applied_file_changes":changes});
        let record_json = json!(record).to_string();
        let id = record.job_id.to_string();
        let sid = ctx.session_id.to_string();
        let state = if record.state == JobState::TimedOut { "failed" } else { record.state.as_str() };
        let now = now_unix_ms();
        match store.write_with(move |tx, _| {
            let data = payload.to_string();
            if tx.execute("UPDATE job SET state=?2,result_json=json_set(?3,'$.attribution','pending','$.job',json(?5)),updated_at_ms=?4 WHERE id=?1 AND state='running'", (&id, state, &data, now, &record_json))? == 0 { return Ok((false, false)); }
            // Only a committed context removal can set this marker.
            let reverted: bool = tx.query_row("SELECT COALESCE(json_extract(spec_json,'$.rollback_cancel'),0) FROM job WHERE id=?1", [&id], |r| r.get(0))?;
            if reverted { return Ok((true, false)); }
            let notified = harness_store::enqueue_job_notification_in_tx(tx, &format!("notif-job-{id}"), &sid, "job.bridge", &data, now)?;
            Ok((true, notified))
        }) {
            Ok(outcome) => outcome,
            Err(error) => { eprintln!("bridge job completion could not be persisted: {error}"); (false, false) }
        }
    }

    fn enqueue_completion_notification(
        &self,
        record: &JobRecord,
        output_refs: &[BlobRef],
        error: Option<&Value>,
    ) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return false;
        };
        let notif_id = format!("notif-job-{}", record.job_id.as_str());
        let kind = format!("job.{}", record.kind.as_str());
        let err_str = error.map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()));
        let summary = format!(
            "后台作业 {} ({}) 已结束，状态：{}{}。",
            record.job_id.as_str(),
            record.kind.as_str(),
            record.state.as_str(),
            record.exit_code.map(|c| format!("，退出码 {c}")).unwrap_or_default()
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
            output_refs: if output_refs.is_empty() { None } else { Some(output_refs.to_vec()) },
        };
        let mut payload = json!(payload);
        payload["origin_started_at_ms"] = json!(record.created_at_ms);
        let payload_json = payload.to_string();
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

#[cfg(test)]
#[test]
fn durable_job_releases_large_text_but_wait_can_reload_it() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(temp.path())).unwrap();
    store.write_with(|tx, _| {
            tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('work','.','.',0);
                INSERT INTO stream(id,kind) VALUES('jobs','session');
                INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                    VALUES('jobs','work','Jobs','test','m','{}','{}','{}','idle',0,0);
                INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                    VALUES('test','jobs',1,'med','test','m','medium','succeeded','{}','{}',0);")?;
        Ok(())
    }).unwrap();
    let registry = JobRegistry::new(Some(store));
    registry.attach_session(SessionId::new("jobs"), None);
    let execution = JobExecution::default();
    let slot = Arc::new(tokio::sync::Mutex::new(()));
    let _foreground = execution.hold_slot(slot.clone().try_lock_owned().unwrap());
    let token = CancelToken::new().with_job_execution(execution);
    let outer = registry.register_bridge_job(JobKind::RunCode, "script".into(), token.clone(), "test");
    let inner = registry.register_foreground_job(JobKind::Exec, "nested", token.nested());
    assert!(registry.blocks_handoff() && slot.try_lock().is_err());
    assert!(registry.handoff_block_reason().unwrap().contains(outer.as_str()));
    assert!(registry.promote(&outer).unwrap());
    assert!(!registry.blocks_handoff() && slot.try_lock().is_ok());
    assert!(registry.handoff_block_reason().is_none());
    assert!(registry.cancel(&outer));
    assert!(registry.blocks_handoff());
    assert!(registry.handoff_block_reason().unwrap().contains("cancelling"));
    registry.finish_job(&inner, JobState::Cancelled, None, vec![], None);
    registry.finish_job(&outer, JobState::Cancelled, None, vec![], None);
    assert!(!registry.blocks_handoff());
    assert!(registry.handoff_block_reason().is_none());
    let id = registry.register_bridge_job(JobKind::RunCode, "large output".into(), CancelToken::new(), "test");
    assert!(registry.promote(&id).unwrap());
    let output = "中".repeat(60_000);
    registry.finish_job_with_result(&id, JobState::Succeeded, None, vec![], None, Some(output.clone()), 0);
    {
        let entries = registry.jobs.lock().unwrap();
        let entry = &entries[id.as_str()];
        assert!(entry.result.is_none());
        assert!(entry.result_ref.is_some());
    }
    assert_eq!(registry.result(&id).unwrap().1.as_deref(), Some(output.as_str()));

    // A hard deadline can win even while the worker has not yet reported a
    // terminal result (for example while a child process tree is cleaning up).
    let execution = JobExecution::default();
    let cancel = CancelToken::new().with_job_execution(execution);
    let raced = registry.register_bridge_job(JobKind::RunCode, "hard deadline".into(), cancel.clone(), "test");
    let running = cancel.start_job_execution(Instant::now());
    assert!(!registry.promote(&raced).unwrap());
    drop(running);
    registry.finish_job(&raced, JobState::TimedOut, None, vec![], None);
    assert!(!registry.promote(&raced).unwrap());
    assert!(registry.get(&raced).is_none());

    // Promotion wins before successful completion; a later foreground interrupt
    // or a repeated terminal callback must not alter that result.
    let cancel = CancelToken::new();
    let raced = registry.register_bridge_job(JobKind::RunCode, "promote first".into(), cancel.clone(), "test");
    assert!(registry.promote(&raced).unwrap());
    registry.cancel_if_foreground(&raced);
    assert!(!cancel.is_cancelled());
    registry.finish_job(&raced, JobState::Succeeded, None, vec![], None);
    registry.finish_job(&raced, JobState::Cancelled, None, vec![], None);
    assert_eq!(registry.get(&raced).unwrap().state, JobState::Succeeded);
}

#[cfg(test)]
#[test]
fn terminal_lru_evicts_all_finished_jobs_while_preserving_running_and_mru() {
    let registry = JobRegistry::new(None);
    let running_fg = registry.register_foreground_job(JobKind::Exec, "running-fg", CancelToken::new());
    let running_bg = registry.register_job(JobKind::Exec, "running-bg", CancelToken::new());

    let mut finished = Vec::new();
    for i in 0..(TERMINAL_BRIDGE_CACHE_LIMIT + 30) {
        let id = if i % 2 == 0 {
            registry.register_foreground_job(JobKind::Exec, format!("fg-{i}"), CancelToken::new())
        } else {
            registry.register_job(JobKind::Exec, format!("bg-{i}"), CancelToken::new())
        };
        registry.finish_job(&id, JobState::Succeeded, Some(0), vec![], None);
        // Touch job #0 right before the limit overflows so it moves to MRU and survives eviction.
        if i == TERMINAL_BRIDGE_CACHE_LIMIT - 1 {
            assert!(registry.get(&finished[0]).is_some());
        }
        finished.push(id);
    }

    assert_eq!(
        registry.list().len(),
        TERMINAL_BRIDGE_CACHE_LIMIT + 2,
        "all terminal jobs must be bounded by LRU limit while active running jobs remain"
    );
    assert!(registry.get(&running_fg).is_some());
    assert!(registry.get(&running_bg).is_some());
    assert!(registry.get(&finished[0]).is_some(), "recently accessed job #0 should survive LRU eviction");
    assert!(registry.get(&finished[1]).is_none(), "oldest untouched job #1 must be evicted");
    assert!(registry.get(&finished[2]).is_none(), "oldest untouched job #2 must be evicted");
    assert!(registry.get(finished.last().unwrap()).is_some(), "newest finished job must remain");
}

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
