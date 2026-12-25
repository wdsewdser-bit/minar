//! h.daemon_start, h.daemon_logs and h.daemon_stop: services that run on while the session works. They belong to this
//! process, to the keeper, or, as persistent services, to nobody but the data directory.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use harness_process::keeper::KeeperProcesses;
use harness_store::{AppendEventRequest, IdempotentCommand, Store};
use harness_types::events::{DaemonState, JobNotificationPayload, PersistentEvent};
use harness_types::{CommandId, DaemonId, DeviceId, EventId, SessionId, StreamId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::exec::{build_shell_command, resolve_workspace_cwd, BashShell};
use crate::files::compute_blake3;
use crate::jobs::now_unix_ms;
use crate::process_tree::{ProcessControlHooks, DEFAULT_CLEANUP_TIMEOUT, UNTRACKED_DESCENDANTS};
use crate::ToolsError;

mod events;
mod keeper;
mod log_buffer;
mod runtime;

use keeper::KeeperDaemons;
pub use keeper::{DaemonHandoff, KeeperDaemonJobs};
use log_buffer::{copy_to_ring, feed_log_bytes, finish_log_bytes, read_log_tail, RingBufferInner};
pub use log_buffer::{
    utf8_safe_split_index, LogLine, LogRingBuffer, LogStream, DEFAULT_DAEMON_LOG_LINES, DEFAULT_DAEMON_LOG_TAIL,
    DEFAULT_DAEMON_MAX_LINE_BYTES,
};
use runtime::{DaemonRuntime, ExitWatch, TeardownReport};

static DAEMON_GEN_SEQ: AtomicU64 = AtomicU64::new(1);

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

impl DaemonLogs {
    fn tail(status: &DaemonStatus, ring: &LogRingBuffer, count: Option<usize>) -> Self {
        let (lines, total_lines, dropped_lines, truncated) = ring.tail(count);
        Self {
            daemon_id: status.daemon_id.clone(),
            state: status.state,
            pid: status.pid,
            text: lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>().join("\n"),
            lines,
            total_lines,
            dropped_lines,
            truncated,
        }
    }
}

#[derive(Clone, Debug)]
struct DaemonSessionContext {
    workspace_id: WorkspaceId,
    session_id: SessionId,
    device_id: Option<DeviceId>,
}

struct ManagedDaemon {
    /// Tells this launch from another one with the same name.
    generation: u64,
    notification_id: String,
    status: DaemonStatus,
    ring: LogRingBuffer,
    /// Gone once somebody has begun to end the daemon.
    runtime: Option<DaemonRuntime>,
}

impl ManagedDaemon {
    /// The processes have been ended. `exit_code`: the daemon had ended by itself.
    fn finish(&mut self, exit_code: Option<i32>, teardown: TeardownReport) {
        let failed = exit_code.is_some_and(|code| code != 0);
        self.status.state = if failed { DaemonState::Failed } else { DaemonState::Stopped };
        self.status.exit_code = exit_code;
        self.status.pid = None;
        self.status.stopped_at_ms = Some(now_unix_ms());
        self.status.cleanup_incomplete |= teardown.deadline_overrun || teardown.untracked;
        if teardown.deadline_overrun {
            let warning = "daemon cleanup incomplete before deadline; background reaper continuing";
            self.status.warnings.push(warning.to_owned());
        }
        if teardown.untracked {
            self.status.warnings.push(UNTRACKED_DESCENDANTS.to_owned());
        }
    }
}

struct DaemonManagerShared {
    workspace_root: PathBuf,
    store: Option<Store>,
    session_ctx: Mutex<Option<DaemonSessionContext>>,
    watched: Mutex<HashMap<String, (String, i64)>>,
    registry: Mutex<HashMap<String, ManagedDaemon>>,
    wake_notify: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl DaemonManagerShared {
    /// Never wait for a process with this lock held.
    fn registry(&self) -> MutexGuard<'_, HashMap<String, ManagedDaemon>> {
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The daemons of one session.
pub struct DaemonManager {
    /// Names that are being started.
    starts: Mutex<HashSet<String>>,
    keeper: std::sync::OnceLock<KeeperDaemons>,
    background_breakaway: std::sync::atomic::AtomicBool,
    shared: Arc<DaemonManagerShared>,
}

/// A name that nobody else can start until this is dropped.
struct StartingName<'a>(&'a DaemonManager, &'a str);

impl Drop for StartingName<'_> {
    fn drop(&mut self) {
        self.0.starts().remove(self.1);
    }
}

impl DaemonManager {
    /// 创建守护进程管理器 / Create a new DaemonManager rooted at workspace_root.
    pub fn new(workspace_root: impl Into<PathBuf>, store: Option<Store>) -> Self {
        Self {
            starts: Mutex::default(),
            keeper: std::sync::OnceLock::new(),
            background_breakaway: Default::default(),
            shared: Arc::new(DaemonManagerShared {
                workspace_root: workspace_root.into(),
                store,
                session_ctx: Mutex::new(None),
                watched: Mutex::default(),
                registry: Mutex::default(),
                wake_notify: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn configure_background_breakaway(&self, enabled: bool) {
        self.background_breakaway.store(enabled, Ordering::Release);
    }

    /// Persistent services belong to a session and are found through the data directory.
    fn persistent_owner(&self) -> Option<crate::BackgroundOwner> {
        let session = self.shared.session_ctx.lock().unwrap().as_ref()?.session_id.to_string();
        Some(crate::BackgroundOwner {
            root: self.shared.store.as_ref()?.root_dir().to_owned(),
            session,
            policy: crate::BackgroundOnSessionEnd::Keep,
            breakaway: self.background_breakaway.load(Ordering::Acquire),
        })
    }

    /// Set before this gateway is used. The default path keeps its existing local manager.
    pub fn set_keeper(&self, processes: Arc<dyn KeeperProcesses>) -> KeeperDaemonJobs {
        assert!(
            self.keeper.set(KeeperDaemons::new(processes, Arc::clone(&self.shared))).is_ok(),
            "daemon keeper must be set only once"
        );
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

    /// 绑定会话上下文以同步写入 daemon.changed 持久化事件 / Attach workspace/session for daemon.changed events.
    pub fn attach_session(&self, workspace_id: WorkspaceId, session_id: SessionId, device_id: Option<DeviceId>) {
        let mut ctx = self.shared.session_ctx.lock().unwrap_or_else(|e| e.into_inner());
        *ctx = Some(DaemonSessionContext { workspace_id, session_id, device_id });
        drop(ctx);
        if let Some(owner) = self.persistent_owner() {
            if let Ok(statuses) = owner.list_daemons() {
                for status in statuses.into_iter().filter(|s| s.state == DaemonState::Running) {
                    self.watch_persistent(owner.clone(), &status);
                }
            }
        }
    }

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
                let Some(shared) = weak.upgrade() else {
                    return;
                };
                if shared.watched.lock().unwrap().get(&name) != Some(&key) {
                    return;
                }
                if refresh == 0 {
                    let Ok(Some((current, log))) = owner.daemon(&name, false) else {
                        break;
                    };
                    if current.started_at_ms != key.1 {
                        break;
                    }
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
                if watched.get(&name) == Some(&key) {
                    watched.remove(&name);
                }
            }
        });
    }

    fn starts(&self) -> MutexGuard<'_, HashSet<String>> {
        self.starts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn not_found(&self, id: &str) -> ToolsError {
        if self.starts().contains(id) {
            return ToolsError::InvalidArgument(format!("daemon '{id}' is currently starting"));
        }
        ToolsError::DaemonNotFound { id: id.to_owned() }
    }

    /// h.daemon_start. A name can run once, whoever owns the daemon.
    pub fn start(&self, id: &str, cmd_str: &str, opts: DaemonStartOptions) -> Result<DaemonStatus, ToolsError> {
        if id.trim().is_empty() || id.contains('\0') {
            return Err(ToolsError::InvalidArgument("daemon id must be non-empty and free of NUL bytes".to_owned()));
        }
        let already_running = || ToolsError::DaemonAlreadyRunning { id: id.to_owned() };
        let ring = LogRingBuffer::new(opts.max_log_lines.unwrap_or(DEFAULT_DAEMON_LOG_LINES))?;
        // Reserve the name for all owners, without a lock across process I/O.
        if !self.starts().insert(id.to_owned()) {
            return Err(already_running());
        }
        let _starting = StartingName(self, id);
        if let Some(owner) = self.persistent_owner() {
            if opts.persist {
                if self.status(id).is_ok_and(|d| d.state == DaemonState::Running) {
                    return Err(already_running());
                }
                let cwd = resolve_workspace_cwd(&self.shared.workspace_root, opts.cwd.as_deref())?;
                let command = build_shell_command(cmd_str, &cwd, opts.shell)?;
                let status = owner.start_daemon(id, cmd_str, &opts, command)?;
                self.shared.emit_daemon_changed(&status);
                self.watch_persistent(owner, &status);
                return Ok(status);
            }
            if !owner.discard_stopped_daemon(id)? {
                return Err(already_running());
            }
        } else if opts.persist {
            return Err(ToolsError::CapabilityUnsupported(
                "persistent daemons require a data store and attached session".into(),
            ));
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.start(id, cmd_str, opts, ring);
        }

        let earlier = self.shared.registry().get_mut(id).map(|entry| {
            // It may have ended without its watch having noticed yet.
            let ended = entry.runtime.as_mut().and_then(|runtime| runtime.child.try_wait().ok().flatten());
            if entry.status.state == DaemonState::Running && ended.is_none() {
                return Err(already_running());
            }
            Ok(entry.runtime.take().zip(ended))
        });
        if let Some((runtime, exit)) = earlier.transpose()?.flatten() {
            let teardown = runtime.teardown(0);
            // This stays under the name if the new daemon does not start.
            if let Some(entry) = self.shared.registry().get_mut(id) {
                entry.finish(Some(exit.code().unwrap_or(-1)), teardown);
            }
        }
        self.start_here(id, cmd_str, opts, ring)
    }

    /// Starts a daemon that belongs to this process.
    fn start_here(
        &self,
        id: &str,
        cmd_str: &str,
        opts: DaemonStartOptions,
        ring: LogRingBuffer,
    ) -> Result<DaemonStatus, ToolsError> {
        let cwd = resolve_workspace_cwd(&self.shared.workspace_root, opts.cwd.as_deref())?;
        let command = build_shell_command(cmd_str, &cwd, opts.shell)?;
        let (mut runtime, warnings) = DaemonRuntime::spawn(command, &opts, &ring)?;
        let generation = DAEMON_GEN_SEQ.fetch_add(1, Ordering::Relaxed);
        let status = DaemonStatus {
            job_id: None,
            daemon_id: DaemonId::new(id),
            cmd: cmd_str.to_owned(),
            state: DaemonState::Running,
            pid: Some(runtime.child.id()),
            port: opts.port,
            exit_code: None,
            cleanup_incomplete: false,
            warnings,
            started_at_ms: now_unix_ms(),
            stopped_at_ms: None,
        };
        // Without a watch the daemon still runs; its end is noticed by the next start of the same name.
        runtime.watch = ExitWatch::new(&self.shared, id, generation, &runtime.child).ok();
        let begin = runtime.watch.as_ref().map(ExitWatch::begin);
        let entry = ManagedDaemon {
            generation,
            notification_id: crate::journal::persistent_id("notif-daemon"),
            status: status.clone(),
            ring,
            runtime: Some(runtime),
        };
        self.shared.registry().insert(id.to_owned(), entry);
        self.shared.emit_daemon_changed(&status);
        if let Some(begin) = begin {
            let _ = begin.send(());
        }
        Ok(status)
    }

    /// h.daemon_logs: the last lines of a daemon.
    pub fn logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        if id.trim().is_empty() {
            return Err(ToolsError::InvalidArgument("daemon id must not be empty".to_owned()));
        }

        if let Some(owner) = self.persistent_owner() {
            if let Some((status, path)) = owner.daemon(id, false)? {
                // A persistent service has one log file for both streams and no pipes to the brain.
                let ring = LogRingBuffer::new(DEFAULT_DAEMON_LOG_LINES)?;
                let begins_earlier = read_log_tail(&path, &ring)?;
                let mut logs = DaemonLogs::tail(&status, &ring, opts.lines);
                if begins_earlier {
                    // How many lines came before is not known; at least one did.
                    logs.total_lines += 1;
                    logs.dropped_lines += 1;
                    logs.truncated = true;
                }
                return Ok(logs);
            }
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.logs(id, opts);
        }
        let logs = self.shared.registry().get(id).map(|entry| DaemonLogs::tail(&entry.status, &entry.ring, opts.lines));
        logs.ok_or_else(|| self.not_found(id))
    }

    /// h.daemon_stop: ends a daemon with everything it has started.
    pub fn stop(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        if id.trim().is_empty() {
            return Err(ToolsError::InvalidArgument("daemon id must not be empty".to_owned()));
        }

        if let Some(owner) = self.persistent_owner() {
            if let Some((status, _)) = owner.daemon(id, true)? {
                self.shared.emit_daemon_changed(&status);
                return Ok(status);
            }
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.stop(id);
        }
        let (generation, runtime, status) = self
            .shared
            .registry()
            .get_mut(id)
            .map(|entry| (entry.generation, entry.runtime.take(), entry.status.clone()))
            .ok_or_else(|| self.not_found(id))?;
        // Without a runtime it has ended, or somebody else is ending it.
        let Some(runtime) = runtime else { return Ok(status) };
        let teardown = runtime.teardown(1);
        let status = match self.shared.registry().get_mut(id) {
            Some(entry) if entry.generation == generation => {
                entry.finish(None, teardown);
                entry.status.clone()
            }
            // Started again in the meantime.
            Some(entry) => return Ok(entry.status.clone()),
            None => return Err(ToolsError::DaemonNotFound { id: id.to_owned() }),
        };
        // The caller asked for this stop and gets the final status as its result: update the page, send no notice.
        self.shared.emit_daemon_changed(&status);
        Ok(status)
    }

    pub fn status(&self, id: &str) -> Result<DaemonStatus, ToolsError> {
        if let Some(owner) = self.persistent_owner() {
            if let Some((status, _)) = owner.daemon(id, false)? {
                return Ok(status);
            }
        }
        if let Some(keeper) = self.keeper.get() {
            return keeper.status(id);
        }
        let status = self.shared.registry().get(id).map(|entry| entry.status.clone());
        status.ok_or_else(|| self.not_found(id))
    }

    /// All daemons, the oldest first.
    pub fn list(&self) -> Vec<DaemonStatus> {
        let mut out = self.list_session_daemons();
        if let Some(owner) = self.persistent_owner() {
            match owner.list_daemons() {
                Ok(daemons) => {
                    // A stopped local entry may predate an explicit same-ID replacement.
                    out.retain(|entry| !daemons.iter().any(|d| d.daemon_id == entry.daemon_id));
                    out.extend(daemons);
                }
                Err(error) => eprintln!("persistent daemon listing failed: {error}"),
            }
        }
        out.sort_by_key(|s| s.started_at_ms);
        out
    }

    pub fn list_session_daemons(&self) -> Vec<DaemonStatus> {
        if let Some(keeper) = self.keeper.get() {
            return keeper.list();
        }
        let mut out: Vec<_> = self.shared.registry().values().map(|entry| entry.status.clone()).collect();
        out.sort_by_key(|s| s.started_at_ms);
        out
    }

    /// Ends all daemons of this process or of the keeper.
    pub fn stop_all(&self) {
        if let Some(keeper) = self.keeper.get() {
            keeper.stop_all();
            return;
        }
        let running: Vec<_> = self
            .shared
            .registry()
            .iter_mut()
            .filter_map(|(id, entry)| Some((id.clone(), entry.generation, entry.runtime.take()?)))
            .collect();
        for (id, generation, runtime) in running {
            let teardown = runtime.teardown(1);
            let status =
                self.shared.registry().get_mut(&id).filter(|entry| entry.generation == generation).map(|entry| {
                    entry.finish(None, teardown);
                    entry.status.clone()
                });
            if let Some(status) = status {
                self.shared.emit_daemon_changed(&status);
            }
        }
    }
}

impl Drop for DaemonManager {
    fn drop(&mut self) {
        if self.keeper.get().is_some_and(|keeper| keeper.on_drop()) {
            return;
        }
        self.stop_all();
    }
}
