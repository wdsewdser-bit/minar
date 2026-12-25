//! Unified cancellation token and background job registry.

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

mod cancel;
mod events;
mod execution;
mod keeper_bash;
mod keeper_wait;
mod record;
#[cfg(test)]
mod tests;

pub use cancel::CancelToken;
use execution::ExecutionPhase;
pub use execution::{ForegroundSlot, JobExecution, JobExecutionGuard, JobOutputTail, SteerProtection};
pub use keeper_bash::{AdoptedBash, KeeperBashHandoff, KeeperRunCodeJob};
use keeper_wait::JobWaits;
pub use keeper_wait::{KeeperJobWait, KeeperWaitRegistration};
pub use record::{JobKind, JobRecord, JobState};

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

/// The service drains for a hot switch: `flag` is set while it does, `started` wakes the waits that block then.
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
    /// Create a new job registry with optional harness-store backing.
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

    /// Connects the signal of the service; only the first call counts.
    pub fn attach_hot_drain(&self, signal: HotDrainSignal) {
        let _ = self.hot_drain.set(signal);
    }

    /// Returns when a drain begins, at once if one is under way, never without a signal.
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

    /// Attach a session wake notifier signaled when background jobs finish.
    pub fn set_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        let mut guard = self.wake_notify.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(notify);
    }

    /// Attach session context for persistent job.changed events.
    pub fn attach_session(&self, session_id: SessionId, device_id: Option<DeviceId>) {
        let mut ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner());
        *ctx = Some(JobSessionContext { session_id, device_id });
    }

    /// Register a background job and allocate a unique JobId (notifies session on completion).
    pub fn register_job(&self, kind: JobKind, command: impl Into<String>, cancel: CancelToken) -> JobId {
        self.register_job_with_mode(kind, command, cancel, true, None, None).expect("unmanaged registration")
    }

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
        let job_id = JobId::new(crate::journal::persistent_id(&format!("job-{}", kind.as_str())));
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

    /// Update the root OS PID associated with a tracked job.
    pub fn set_pid(&self, job_id: &JobId, pid: u32) {
        let mut map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(job_id.as_str()) {
            entry.record.pid = Some(pid);
            entry.record.updated_at_ms = now_unix_ms();
        }
    }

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

    /// Get a tracked job record by JobId.
    pub fn get(&self, job_id: &JobId) -> Option<JobRecord> {
        let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(job_id.as_str())?;
        if entry.settled {
            self.touch_terminal(job_id);
        }
        Some(entry.record.clone())
    }

    /// List all tracked jobs ordered by creation time.
    pub fn list(&self) -> Vec<JobRecord> {
        let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<JobRecord> = map.values().map(|e| e.record.clone()).collect();
        items.sort_by_key(|r| r.created_at_ms);
        items
    }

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

    /// Cancel all active non-terminal jobs.
    pub fn cancel_all(&self) {
        let tokens: Vec<CancelToken> = {
            let map = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            map.values().filter(|e| !e.record.state.is_terminal()).map(|e| e.cancel.clone()).collect()
        };
        for t in tokens {
            t.cancel();
        }
    }
}

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
