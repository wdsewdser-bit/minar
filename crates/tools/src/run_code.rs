//! 常驻预热 Node.js `run_code` 执行器与 IPC 宿主桥接（W12）。
//! Persistent pre-warmed Node.js `run_code` runner lifecycle, cancellation/process-tree teardown,
//! and NDJSON IPC host callback bridge (W12).

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::jobs::CancelToken;
use crate::windows_process::{
    bounded_wait_child, spawn_reaper_thread, spawn_tree_with_hooks,
    terminate_process_tree_toolhelp, ProcessControlHooks, SpawnTreeOutcome,
    DEFAULT_CLEANUP_TIMEOUT,
};
use crate::{ToolGateway, ToolsError};

#[cfg(windows)]
use crate::windows_process::JobObject;

static PING_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_STDERR_TAIL: usize = 32;

/// 常驻 Node Runner 配置 / Configuration for the persistent Node `run_code` runner.
#[derive(Clone, Debug)]
pub struct RunCodeConfig {
    /// Node.js 可执行文件路径（默认读取 `HARNESS_NODE_BIN` 或 `node`）。
    pub node_binary: PathBuf,
    /// `runners/run-code/runner.mjs` 路径；为 None 时自动发现。
    pub runner_script: Option<PathBuf>,
    /// 单次 `run_code` 默认执行超时 / Default execution timeout.
    pub default_timeout: Duration,
    /// 启动等待 `ready` 握手超时 / Startup timeout awaiting `ready` handshake.
    pub startup_timeout: Duration,
    /// 杀进程树与回收子进程的有界等待 / Bounded cleanup timeout for tree teardown.
    pub cleanup_timeout: Duration,
    /// 超出 JS 超时后 Rust 强杀失控进程树的宽限期 / Grace period before Rust force-kills wedged runner.
    pub extra_grace_timeout: Duration,
}

impl Default for RunCodeConfig {
    fn default() -> Self {
        let node_binary = std::env::var_os("HARNESS_NODE_BIN")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("node"));
        Self {
            node_binary,
            runner_script: None,
            default_timeout: Duration::from_secs(30),
            startup_timeout: Duration::from_secs(10),
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            extra_grace_timeout: Duration::from_millis(1500),
        }
    }
}

/// JS 沙箱返回的结构化错误 / Structured error returned from the Node sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCodeErrorInfo {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// 单次 `run_code` 执行结果 / Outcome of a single `run_code` invocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunCodeExecOutcome {
    pub ok: bool,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RunCodeErrorInfo>,
    #[serde(default)]
    pub logs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_log_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_error_calls: Option<u64>,
    pub duration_ms: u64,
    pub wall_ms: u64,
    pub revoked_late_timers: u64,
    pub reused_warm_process: bool,
    pub runner_pid: u32,
}

/// `globalThis.h.*` 回调 Rust 宿主接口 / Host callback interface for `globalThis.h.*` IPC calls.
pub trait RunCodeHost: Send {
    fn call_tool(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
    ) -> Result<Value, ToolsError>;

    /// 打印 h.grep 结果时是否投影为紧凑文本 / Whether printed h.grep results use the compact view.
    fn compact_grep_view(&self) -> bool {
        false
    }
}

impl RunCodeHost for ToolGateway {
    fn call_tool(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
    ) -> Result<Value, ToolsError> {
        let val = self.call_tool_with_cancel(tool, args, cancel)?;
        let feat = self.features().clone();
        if feat.compact_edit_ack && matches!(tool, "edit" | "h.edit" | "write" | "h.write") {
            Ok(crate::project_file_mutation_ack(tool, &val).into_owned())
        } else if (feat.pytest_summary || feat.trace_bundling || feat.receipt_facts)
            && matches!(tool, "bash" | "h.bash" | "verify_targets" | "h.verify_targets")
        {
            Ok(
                crate::project_tool_result_js_additive(
                    tool,
                    &val,
                    &feat,
                    Some(self.workspace_root()),
                )
                .into_owned(),
            )
        } else {
            Ok(val)
        }
    }

    fn compact_grep_view(&self) -> bool {
        self.features().compact_grep_view
    }
}

/// 仅拒绝所有 `h.*` 调用的空宿主（用于纯 JS 隔离/基准测试）。
/// No-op host that rejects all `h.*` callbacks with `CapabilityUnsupported`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopRunCodeHost;

impl RunCodeHost for NoopRunCodeHost {
    fn call_tool(
        &mut self,
        tool: &str,
        _args: Value,
        _cancel: Option<CancelToken>,
    ) -> Result<Value, ToolsError> {
        Err(ToolsError::CapabilityUnsupported(format!(
            "tool '{tool}' is not enabled on NoopRunCodeHost"
        )))
    }
}

enum RunnerEvent {
    Message(Value),
    Eof(Vec<String>),
    Cancelled,
}

struct KillHandle {
    root_pid: u32,
    #[cfg(windows)]
    job: Option<Arc<JobObject>>,
    cleanup_timeout: Duration,
    killed: AtomicBool,
    event_tx: mpsc::Sender<RunnerEvent>,
}

impl KillHandle {
    fn kill_tree(&self) {
        if self.killed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.event_tx.send(RunnerEvent::Cancelled);
        let deadline = Instant::now() + self.cleanup_timeout;
        #[cfg(windows)]
        {
            if let Some(job) = &self.job {
                let _ = job.terminate(1);
                let _ = job.wait_until_empty_deadline(deadline);
            } else {
                let _ = terminate_process_tree_toolhelp(self.root_pid, 1, deadline);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = terminate_process_tree_toolhelp(self.root_pid, 1, deadline);
        }
    }
}

struct CancelHookGuard {
    cancel: Option<CancelToken>,
    hook_id: Option<u64>,
}

impl Drop for CancelHookGuard {
    fn drop(&mut self) {
        if let (Some(c), Some(id)) = (self.cancel.as_ref(), self.hook_id.take()) {
            c.unregister_abort_hook(id);
        }
    }
}

struct WatchdogGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for WatchdogGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.done;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveRunnerProcess {
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    root_pid: u32,
    #[cfg(windows)]
    job: Option<Arc<JobObject>>,
    event_rx: mpsc::Receiver<RunnerEvent>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    kill_handle: Arc<KillHandle>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl ActiveRunnerProcess {
    fn is_alive(&mut self) -> bool {
        if self.kill_handle.killed.load(Ordering::Acquire) {
            return false;
        }
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        matches!(child.try_wait(), Ok(None))
    }

    fn write_json_line(&mut self, value: &Value) -> Result<(), ToolsError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(ToolsError::RunCode {
                code: "RUNNER_NOT_READY".to_owned(),
                message: "runner stdin is closed".to_owned(),
            });
        };
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        stdin.write_all(&line)?;
        stdin.flush()?;
        Ok(())
    }

    fn stderr_summary(&self) -> String {
        let guard = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            String::new()
        } else {
            guard.iter().cloned().collect::<Vec<_>>().join(" | ")
        }
    }

    fn terminate_and_reap(mut self) {
        self.stdin.take();
        self.kill_handle.kill_tree();

        let deadline = Instant::now() + self.kill_handle.cleanup_timeout;
        let mut child = self.child.take();
        if let Some(ref mut c) = child {
            let _ = c.kill();
            if bounded_wait_child(c, deadline).is_some() {
                child = None;
            }
        }
        if child.is_some() {
            #[cfg(windows)]
            let job = self.job.take();
            #[cfg(not(windows))]
            let job = None;
            spawn_reaper_thread(child, job, None, None, self.root_pid);
        }

        if let Some(t) = self.stdout_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.stderr_thread.take() {
            let _ = t.join();
        }
    }

    fn shutdown_gracefully(mut self) {
        let _ = self.write_json_line(&json!({ "type": "shutdown" }));
        self.stdin.take();

        let deadline = Instant::now() + Duration::from_millis(250);
        if let Some(ref mut c) = self.child {
            if bounded_wait_child(c, deadline).is_some() {
                self.child = None;
                if let Some(t) = self.stdout_thread.take() {
                    let _ = t.join();
                }
                if let Some(t) = self.stderr_thread.take() {
                    let _ = t.join();
                }
                return;
            }
        }
        self.terminate_and_reap();
    }
}

/// 常驻预热 Node.js `run_code` 管理器（懒启动、复用、崩溃重启、取消杀进程树）。
/// Persistent pre-warmed Node.js `run_code` runner manager.
pub struct RunCodeRunner {
    config: RunCodeConfig,
    process: Option<ActiveRunnerProcess>,
    spawn_count: u64,
    exec_count: u64,
}

impl RunCodeRunner {
    /// 创建懒启动执行器（不立即拉起 Node 子进程）。
    /// Create a lazy-start runner (does not spawn Node until first `exec` or `warm_up`).
    pub fn new(config: RunCodeConfig) -> Self {
        Self {
            config,
            process: None,
            spawn_count: 0,
            exec_count: 0,
        }
    }

    /// 获取累计拉起的 Runner 进程次数 / Total number of spawned runner processes.
    pub fn spawn_count(&self) -> u64 {
        self.spawn_count
    }

    /// 获取累计执行的 `run_code` 次数 / Total number of `run_code` executions.
    pub fn exec_count(&self) -> u64 {
        self.exec_count
    }

    /// 若当前已有常驻进程，返回其 PID / Return current runner PID if active.
    pub fn runner_pid(&mut self) -> Option<u32> {
        if self.is_running() {
            self.process.as_ref().map(|p| p.root_pid)
        } else {
            None
        }
    }

    /// 检查常驻进程是否存活 / Check whether the persistent runner is currently alive.
    pub fn is_running(&mut self) -> bool {
        let alive = self.process.as_mut().is_some_and(ActiveRunnerProcess::is_alive);
        if !alive {
            self.clear_dead_process();
        }
        alive
    }

    /// 预热启动常驻 Node Runner（若已运行则直接复用）。
    /// Pre-warm (or reuse) the persistent Node runner and return its PID.
    pub fn warm_up(&mut self) -> Result<u32, ToolsError> {
        self.ensure_started()?;
        Ok(self.process.as_ref().map(|p| p.root_pid).unwrap_or(0))
    }

    /// 发送 `ping` 并测量常驻进程往返延迟（微秒）。
    /// Send a `ping` over NDJSON IPC and measure round-trip wakeup latency in microseconds.
    pub fn ping_micros(&mut self) -> Result<u128, ToolsError> {
        self.ensure_started()?;
        let ping_id = format!("p_{}", PING_SEQ.fetch_add(1, Ordering::Relaxed));
        let proc = self.process.as_mut().expect("runner started");
        let start = Instant::now();
        proc.write_json_line(&json!({ "type": "ping", "id": ping_id }))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                self.force_kill_process();
                return Err(ToolsError::RunCode {
                    code: "PING_TIMEOUT".to_owned(),
                    message: "runner ping timed out".to_owned(),
                });
            }
            match proc.event_rx.recv_timeout(rem) {
                Ok(RunnerEvent::Message(val)) => {
                    if val["type"].as_str() == Some("pong")
                        && val["id"].as_str() == Some(ping_id.as_str())
                    {
                        return Ok(start.elapsed().as_micros());
                    }
                }
                Ok(RunnerEvent::Eof(tail)) => {
                    self.force_kill_process();
                    return Err(ToolsError::RunCode {
                        code: "RUNNER_CRASHED".to_owned(),
                        message: format!("runner exited during ping: {}", tail.join(" | ")),
                    });
                }
                Ok(RunnerEvent::Cancelled) => {
                    self.force_kill_process();
                    return Err(ToolsError::Cancelled("ping cancelled".to_owned()));
                }
                Err(_) => {
                    self.force_kill_process();
                    return Err(ToolsError::RunCode {
                        code: "PING_TIMEOUT".to_owned(),
                        message: "runner ping timed out".to_owned(),
                    });
                }
            }
        }
    }

    /// 在独立 `vm.createContext` 中执行 JS，并将 `h.*` IPC 回调到 `host`。
    /// Execute JS inside a fresh `vm.createContext` sandbox and dispatch `h.*` IPC via `host`.
    pub fn exec(
        &mut self,
        call_id: &str,
        code: &str,
        timeout_ms: Option<u64>,
        cancel: Option<CancelToken>,
        host: &mut dyn RunCodeHost,
    ) -> Result<RunCodeExecOutcome, ToolsError> {
        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(ToolsError::Cancelled(
                "CANCELLED: run_code cancelled before start".to_owned(),
            ));
        }

        let was_alive = self.is_running();
        self.ensure_started()?;
        self.exec_count += 1;

        let js_timeout_ms = timeout_ms
            .filter(|&v| v > 0)
            .unwrap_or_else(|| self.config.default_timeout.as_millis() as u64);
        let exec_msg = json!({
            "type": "exec",
            "call_id": call_id,
            "code": code,
            "timeout_ms": js_timeout_ms,
            "live_logs": cancel.as_ref().is_some_and(|token| token.job_output.is_some()),
            "compact_grep": host.compact_grep_view(),
        });

        let mut reused_warm_process = was_alive;
        if let Err(_err) = self
            .process
            .as_mut()
            .expect("runner started")
            .write_json_line(&exec_msg)
        {
            // Pipe broke before child processed the message -> transparent crash recovery respawn once.
            self.force_kill_process();
            self.ensure_started()?;
            reused_warm_process = false;
            self.process
                .as_mut()
                .expect("runner started")
                .write_json_line(&exec_msg)?;
        }

        let proc = self.process.as_mut().expect("runner started");
        let runner_pid = proc.root_pid;
        let kill_handle = Arc::clone(&proc.kill_handle);
        let exec_cancel = match cancel.as_ref().and_then(|token| token.job_output.clone()) {
            Some(tail) => CancelToken::new().with_job_output(tail, None),
            None => CancelToken::new(),
        };
        let timed_out_by_watchdog = Arc::new(AtomicBool::new(false));
        let hook_id = cancel.as_ref().and_then(|c| {
            let kh = Arc::clone(&kill_handle);
            let ec = exec_cancel.clone();
            c.register_abort_hook(move || {
                ec.cancel();
                kh.kill_tree();
            })
        });
        let _cancel_guard = CancelHookGuard {
            cancel: cancel.clone(),
            hook_id,
        };

        let call_start = Instant::now();
        let js_deadline = call_start + Duration::from_millis(js_timeout_ms);
        let outer_deadline = js_deadline + self.config.extra_grace_timeout;

        let watchdog_done = Arc::new((Mutex::new(false), Condvar::new()));
        let watchdog_handle = {
            let done_pair = Arc::clone(&watchdog_done);
            let ec = exec_cancel.clone();
            let kh = Arc::clone(&kill_handle);
            let caller_cancel = cancel.clone();
            let to_flag = Arc::clone(&timed_out_by_watchdog);
            std::thread::Builder::new()
                .name("harness-runcode-watchdog".to_owned())
                .spawn(move || {
                    let (lock, cvar) = &*done_pair;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*guard {
                        let rem = js_deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (g, _) = cvar
                            .wait_timeout(guard, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = g;
                    }
                    if *guard {
                        return;
                    }
                    if !caller_cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                        to_flag.store(true, Ordering::Release);
                    }
                    ec.cancel();

                    while !*guard {
                        let rem = outer_deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let (g, _) = cvar
                            .wait_timeout(guard, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = g;
                    }
                    if !*guard {
                        kh.kill_tree();
                    }
                })?
        };
        let _watchdog_guard = WatchdogGuard {
            done: watchdog_done,
            handle: Some(watchdog_handle),
        };

        loop {
            if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                self.force_kill_process();
                return Err(ToolsError::Cancelled(
                    "CANCELLED: run_code cancelled; runner process tree terminated".to_owned(),
                ));
            }
            let remaining = outer_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.force_kill_process();
                return Err(ToolsError::RunCode {
                    code: "TIMEOUT".to_owned(),
                    message: format!(
                        "TIMEOUT: run_code exceeded outer deadline ({js_timeout_ms}ms) and runner was terminated"
                    ),
                });
            }

            let event = {
                let proc_ref = self.process.as_ref().expect("runner active");
                proc_ref.event_rx.recv_timeout(remaining)
            };

            match event {
                Ok(RunnerEvent::Message(msg)) => match msg["type"].as_str() {
                    Some("exec_log") if msg["call_id"].as_str() == Some(call_id) => {
                        if let (Some(tail), Some(text)) = (cancel.as_ref().and_then(|token| token.job_output.as_ref()), msg["text"].as_str()) {
                            tail.push(text.as_bytes());
                            tail.push(b"\n");
                        }
                    }
                    Some("rpc_call") => {
                        let msg_call_id = msg["call_id"].as_str().unwrap_or("");
                        if msg_call_id != call_id {
                            continue;
                        }
                        let req_id = msg["req_id"].as_str().unwrap_or("").to_owned();
                        let tool = msg["tool"].as_str().unwrap_or("").to_owned();
                        let args = msg.get("args").cloned().unwrap_or_else(|| json!({}));

                        if timed_out_by_watchdog.load(Ordering::Acquire) {
                            if let Some(proc_mut) = self.process.as_mut() {
                                let _ = proc_mut.write_json_line(&json!({
                                    "type": "cancel",
                                    "call_id": call_id,
                                    "code": "TIMEOUT",
                                    "reason": format!("run_code exceeded timeout of {js_timeout_ms}ms"),
                                }));
                            }
                            continue;
                        }

                        let call_res = host.call_tool(&tool, args, Some(exec_cancel.clone()));
                        if cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                            self.force_kill_process();
                            return Err(ToolsError::Cancelled(
                                "CANCELLED: run_code cancelled during host tool callback"
                                    .to_owned(),
                            ));
                        }
                        if timed_out_by_watchdog.load(Ordering::Acquire) {
                            if let Some(proc_mut) = self.process.as_mut() {
                                let _ = proc_mut.write_json_line(&json!({
                                    "type": "cancel",
                                    "call_id": call_id,
                                    "code": "TIMEOUT",
                                    "reason": format!("run_code exceeded timeout of {js_timeout_ms}ms"),
                                }));
                            }
                            continue;
                        }

                        let reply = match call_res {
                            Ok(val) => json!({
                                "type": "rpc_result",
                                "req_id": req_id,
                                "call_id": call_id,
                                "ok": true,
                                "value": val,
                            }),
                            Err(err) => {
                                let (code, message, detail) = encode_tools_error(&err);
                                json!({
                                    "type": "rpc_result",
                                    "req_id": req_id,
                                    "call_id": call_id,
                                    "ok": false,
                                    "error": {
                                        "code": code,
                                        "message": message,
                                        "detail": detail,
                                    },
                                })
                            }
                        };

                        if let Some(proc_mut) = self.process.as_mut() {
                            if let Err(io_err) = proc_mut.write_json_line(&reply) {
                                let tail = proc_mut.stderr_summary();
                                self.force_kill_process();
                                return Err(ToolsError::RunCode {
                                    code: "RUNNER_CRASHED".to_owned(),
                                    message: format!(
                                        "failed writing rpc_result to runner: {io_err} ({tail})"
                                    ),
                                });
                            }
                        }
                    }
                    Some("exec_result") => {
                        if msg["call_id"].as_str() != Some(call_id) {
                            continue;
                        }
                        let wall_ms = call_start.elapsed().as_millis() as u64;
                        let ok = msg["ok"].as_bool().unwrap_or(false);
                        let value = msg.get("value").cloned().unwrap_or(Value::Null);
                        let error = if ok {
                            None
                        } else {
                            let err_obj = &msg["error"];
                            Some(RunCodeErrorInfo {
                                code: err_obj["code"]
                                    .as_str()
                                    .unwrap_or("EXEC_ERROR")
                                    .to_owned(),
                                message: err_obj["message"]
                                    .as_str()
                                    .unwrap_or("run_code failed")
                                    .to_owned(),
                                stack: err_obj["stack"].as_str().map(str::to_owned),
                                detail: err_obj.get("detail").cloned().filter(|v| !v.is_null()),
                            })
                        };
                        let logs = msg["logs"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let logs_truncated = msg.get("logs_truncated").and_then(Value::as_bool);
                        let dropped_log_calls = msg.get("dropped_log_calls").and_then(Value::as_u64);
                        let dropped_error_calls = msg.get("dropped_error_calls").and_then(Value::as_u64);
                        let duration_ms = msg["duration_ms"].as_u64().unwrap_or(wall_ms);
                        let revoked_late_timers = msg["revoked_late_timers"].as_u64().unwrap_or(0);

                        return Ok(RunCodeExecOutcome {
                            ok,
                            value,
                            error,
                            logs,
                            logs_truncated,
                            dropped_log_calls,
                            dropped_error_calls,
                            duration_ms,
                            wall_ms,
                            revoked_late_timers,
                            reused_warm_process,
                            runner_pid,
                        });
                    }
                    _ => {}
                },
                Ok(RunnerEvent::Cancelled) => {
                    self.force_kill_process();
                    if !cancel.as_ref().is_some_and(CancelToken::is_cancelled)
                        && timed_out_by_watchdog.load(Ordering::Acquire)
                    {
                        return Err(ToolsError::RunCode {
                            code: "TIMEOUT".to_owned(),
                            message: format!(
                                "TIMEOUT: run_code exceeded outer deadline ({js_timeout_ms}ms) and runner was terminated"
                            ),
                        });
                    }
                    return Err(ToolsError::Cancelled(
                        "CANCELLED: run_code cancelled; runner process tree terminated".to_owned(),
                    ));
                }
                Ok(RunnerEvent::Eof(tail)) => {
                    self.force_kill_process();
                    return Err(ToolsError::RunCode {
                        code: "RUNNER_CRASHED".to_owned(),
                        message: format!(
                            "run_code runner exited unexpectedly{}",
                            if tail.is_empty() {
                                String::new()
                            } else {
                                format!(": {}", tail.join(" | "))
                            }
                        ),
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.force_kill_process();
                    return Err(ToolsError::RunCode {
                        code: "TIMEOUT".to_owned(),
                        message: format!(
                            "TIMEOUT: run_code exceeded outer deadline ({js_timeout_ms}ms) and runner was terminated"
                        ),
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.force_kill_process();
                    return Err(ToolsError::RunCode {
                        code: "RUNNER_CRASHED".to_owned(),
                        message: "runner stdout channel disconnected".to_owned(),
                    });
                }
            }
        }
    }

    /// 优雅停止常驻 Node Runner（若超时则强杀进程树）。
    pub fn shutdown(&mut self) {
        if let Some(proc) = self.process.take() {
            proc.shutdown_gracefully();
        }
    }

    fn force_kill_process(&mut self) {
        if let Some(proc) = self.process.take() {
            proc.terminate_and_reap();
        }
    }

    fn clear_dead_process(&mut self) {
        if let Some(proc) = self.process.take() {
            proc.terminate_and_reap();
        }
    }

    fn ensure_started(&mut self) -> Result<(), ToolsError> {
        if self.process.as_mut().is_some_and(ActiveRunnerProcess::is_alive) {
            return Ok(());
        }
        self.clear_dead_process();

        let script_path = resolve_runner_script(self.config.runner_script.as_deref())?;
        let mut cmd = harness_process::command(&self.config.node_binary);
        cmd.arg(&script_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let (mut child, job_opt) = spawn_runner_process(&mut cmd)?;
        let root_pid = child.id();

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| ToolsError::Io(std::io::Error::other("missing runner stdin")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolsError::Io(std::io::Error::other("missing runner stdout")))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolsError::Io(std::io::Error::other("missing runner stderr")))?;

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_TAIL)));
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let stderr_thread = std::thread::Builder::new()
            .name("harness-runcode-stderr".to_owned())
            .spawn(move || drain_stderr_lines(stderr, stderr_tail_clone))?;

        let (event_tx, event_rx) = mpsc::channel();
        let event_tx_stdout = event_tx.clone();
        let stderr_tail_stdout = Arc::clone(&stderr_tail);
        let stdout_thread = std::thread::Builder::new()
            .name("harness-runcode-stdout".to_owned())
            .spawn(move || read_stdout_ndjson(stdout, event_tx_stdout, stderr_tail_stdout))?;

        let kill_handle = Arc::new(KillHandle {
            root_pid,
            #[cfg(windows)]
            job: job_opt.clone(),
            cleanup_timeout: self.config.cleanup_timeout,
            killed: AtomicBool::new(false),
            event_tx,
        });

        let active = ActiveRunnerProcess {
            child: Some(child),
            stdin: Some(BufWriter::new(stdin)),
            root_pid,
            #[cfg(windows)]
            job: job_opt,
            event_rx,
            stderr_tail,
            kill_handle,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        };

        let ready_deadline = Instant::now() + self.config.startup_timeout;
        loop {
            let rem = ready_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                active.terminate_and_reap();
                return Err(ToolsError::RunCode {
                    code: "STARTUP_TIMEOUT".to_owned(),
                    message: "timed out waiting for node run_code runner ready handshake".to_owned(),
                });
            }
            match active.event_rx.recv_timeout(rem) {
                Ok(RunnerEvent::Message(msg)) => {
                    if msg["type"].as_str() == Some("ready") {
                        self.process = Some(active);
                        self.spawn_count += 1;
                        return Ok(());
                    }
                }
                Ok(RunnerEvent::Eof(tail)) => {
                    active.terminate_and_reap();
                    return Err(ToolsError::RunCode {
                        code: "STARTUP_FAILED".to_owned(),
                        message: format!(
                            "node run_code runner exited before ready: {}",
                            tail.join(" | ")
                        ),
                    });
                }
                Ok(RunnerEvent::Cancelled) => {
                    active.terminate_and_reap();
                    return Err(ToolsError::Cancelled(
                        "runner startup cancelled".to_owned(),
                    ));
                }
                Err(_) => {
                    active.terminate_and_reap();
                    return Err(ToolsError::RunCode {
                        code: "STARTUP_TIMEOUT".to_owned(),
                        message: "timed out waiting for node run_code runner ready handshake"
                            .to_owned(),
                    });
                }
            }
        }
    }
}

impl Drop for RunCodeRunner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_runner_process(
    cmd: &mut Command,
) -> Result<(Child, Option<Arc<crate::windows_process::JobObject>>), ToolsError> {
    #[cfg(windows)]
    {
        match spawn_tree_with_hooks(cmd, &ProcessControlHooks::default())? {
            SpawnTreeOutcome::InJob { child, job } => Ok((child, Some(job))),
            SpawnTreeOutcome::DegradedToolHelp { child, .. } => Ok((child, None)),
        }
    }
    #[cfg(not(windows))]
    {
        let child = cmd.spawn()?;
        Ok((child, None))
    }
}

fn read_stdout_ndjson<R: Read>(
    stdout: R,
    tx: mpsc::Sender<RunnerEvent>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
) {
    let reader = BufReader::new(stdout);
    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if tx.send(RunnerEvent::Message(val)).is_err() {
                return;
            }
        }
    }
    let tail = stderr_tail
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect();
    let _ = tx.send(RunnerEvent::Eof(tail));
}

fn drain_stderr_lines<R: Read>(stderr: R, tail: Arc<Mutex<VecDeque<String>>>) {
    let reader = BufReader::new(stderr);
    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            break;
        };
        let mut guard = tail.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_STDERR_TAIL {
            guard.pop_front();
        }
        guard.push_back(line);
    }
}

/// Encode ToolsError into structured RunCodeErrorInfo preserving code, message, and detail.
pub fn encode_tools_error_info(err: &ToolsError) -> RunCodeErrorInfo {
    let (code, message, detail) = encode_tools_error(err);
    RunCodeErrorInfo {
        code,
        message,
        stack: None,
        detail: if detail.is_null() { None } else { Some(detail) },
    }
}

fn encode_tools_error(err: &ToolsError) -> (String, String, Value) {
    if let Some(code) = err.rejection_code() {
        return (
            code.code_name().to_owned(),
            err.to_string(),
            err.rejection_detail().cloned().unwrap_or(Value::Null),
        );
    }
    match err {
        ToolsError::PermissionDenied(msg) => {
            ("PERMISSION_DENIED".to_owned(), msg.clone(), Value::Null)
        }
        ToolsError::Cancelled(msg) => ("CANCELLED".to_owned(), msg.clone(), Value::Null),
        ToolsError::CapabilityUnsupported(msg) => (
            "CAPABILITY_UNSUPPORTED".to_owned(),
            msg.clone(),
            Value::Null,
        ),
        ToolsError::PathEscape { path } => (
            "PATH_ESCAPE".to_owned(),
            err.to_string(),
            json!({ "path": path }),
        ),
        ToolsError::NotFound { path } => (
            "NOT_FOUND".to_owned(),
            err.to_string(),
            json!({ "path": path }),
        ),
        ToolsError::InvalidArgument(msg) => {
            ("INVALID_ARGUMENT".to_owned(), msg.clone(), Value::Null)
        }
        ToolsError::DaemonNotFound { id } => (
            "DAEMON_NOT_FOUND".to_owned(),
            err.to_string(),
            json!({ "id": id }),
        ),
        ToolsError::DaemonAlreadyRunning { id } => (
            "DAEMON_ALREADY_RUNNING".to_owned(),
            err.to_string(),
            json!({ "id": id }),
        ),
        ToolsError::RunCode { code, message } => {
            (code.clone(), message.clone(), Value::Null)
        }
        _ => ("TOOL_ERROR".to_owned(), err.to_string(), Value::Null),
    }
}

/// 解析 `runners/run-code/runner.mjs` 路径 / Resolve `runners/run-code/runner.mjs` path.
pub fn resolve_runner_script(explicit: Option<&Path>) -> Result<PathBuf, ToolsError> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(ToolsError::NotFound {
            path: p.display().to_string(),
        });
    }
    if let Some(env_path) = std::env::var_os("HARNESS_RUN_CODE_RUNNER").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Ok(p);
        }
        return Err(ToolsError::NotFound {
            path: p.display().to_string(),
        });
    }

    let rel = Path::new("runners").join("run-code").join("runner.mjs");
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(5) {
            let candidate = ancestor.join(&rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(6) {
            let candidate = ancestor.join(&rel);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    let manifest_fallback = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(&rel);
    if manifest_fallback.is_file() {
        return Ok(manifest_fallback);
    }

    Err(ToolsError::NotFound {
        path: rel.display().to_string(),
    })
}
