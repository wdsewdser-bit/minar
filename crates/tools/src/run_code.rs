//! The resident Node process of a session that runs `run_code` programs, and the loop that serves their `h.*` calls.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::process_tree::DEFAULT_CLEANUP_TIMEOUT;
use crate::{CancelToken, ToolGateway, ToolsError};

mod process;
mod protocol;

pub use process::resolve_runner_script;
use process::{KillHandle, RunnerEvent, RunnerProcess};
pub use protocol::{
    cancelled, decode_exec_result, encode_tools_error_info, exec_frame, frame_line, parse_frame, reply_frame,
    runner_exited, runner_not_started, stderr_summary, timed_out, RunCodeErrorInfo, RunCodeExecOutcome,
};

/// Configuration for the persistent Node `run_code` runner.
#[derive(Clone, Debug)]
pub struct RunCodeConfig {
    /// The node program (`HARNESS_NODE_BIN`, or `node`).
    pub node_binary: PathBuf,
    /// `runners/run-code/runner.mjs`; found by itself if None.
    pub runner_script: Option<PathBuf>,
    /// Default execution timeout.
    pub default_timeout: Duration,
    /// How long the runner may take until it is ready. This is no part of the time of a program: a slow machine must
    /// not look like a slow program.
    pub startup_timeout: Duration,
    /// Bounded cleanup timeout for tree teardown.
    pub cleanup_timeout: Duration,
    /// Grace period before Rust force-kills wedged runner.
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
            startup_timeout: Duration::from_secs(60),
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            extra_grace_timeout: Duration::from_millis(1500),
        }
    }
}

/// Host callback interface for `globalThis.h.*` IPC calls.
pub trait RunCodeHost: Send {
    fn call_tool(&mut self, tool: &str, args: Value, cancel: Option<CancelToken>) -> Result<Value, ToolsError>;
}

impl RunCodeHost for ToolGateway {
    fn call_tool(&mut self, tool: &str, args: Value, cancel: Option<CancelToken>) -> Result<Value, ToolsError> {
        if tool == "h.read_many" {
            return crate::read_many(self.workspace_root(), &args, cancel.as_ref());
        }
        let val = self.call_tool_with_cancel(tool, args, cancel)?;
        let feat = self.features().clone();
        if feat.compact_edit_ack && matches!(tool, "edit" | "h.edit" | "write" | "h.write") {
            Ok(crate::project_file_mutation_ack(tool, &val).into_owned())
        } else if (feat.trace_bundling || feat.receipt_facts)
            && matches!(tool, "bash" | "h.bash" | "verify_targets" | "h.verify_targets")
        {
            Ok(crate::project_tool_result_js_additive(tool, &val, &feat, Some(self.workspace_root())).into_owned())
        } else {
            Ok(val)
        }
    }
}

/// No-op host that rejects all `h.*` callbacks with `CapabilityUnsupported`.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopRunCodeHost;

impl RunCodeHost for NoopRunCodeHost {
    fn call_tool(&mut self, tool: &str, _args: Value, _cancel: Option<CancelToken>) -> Result<Value, ToolsError> {
        Err(ToolsError::CapabilityUnsupported(format!("tool '{tool}' is not enabled on NoopRunCodeHost")))
    }
}

/// Runs programs one after the other in one Node process, which it starts when it is first needed.
pub struct RunCodeRunner {
    config: RunCodeConfig,
    process: Option<RunnerProcess>,
    spawn_count: u64,
    exec_count: u64,
}

impl RunCodeRunner {
    pub fn new(config: RunCodeConfig) -> Self {
        Self { config, process: None, spawn_count: 0, exec_count: 0 }
    }

    /// How often Node was started.
    pub fn spawn_count(&self) -> u64 {
        self.spawn_count
    }

    /// How many programs were run.
    pub fn exec_count(&self) -> u64 {
        self.exec_count
    }

    pub fn runner_pid(&mut self) -> Option<u32> {
        self.is_running().then(|| self.process.as_ref().map(RunnerProcess::pid))?
    }

    pub fn is_running(&mut self) -> bool {
        let alive = self.process.as_mut().is_some_and(RunnerProcess::is_alive);
        if !alive {
            self.kill();
        }
        alive
    }

    /// Starts Node before the first program and returns its PID.
    pub fn warm_up(&mut self) -> Result<u32, ToolsError> {
        Ok(self.started(&CancelToken::new())?.pid())
    }

    /// Runs a program in a sandbox of its own; `host` answers its `h.*` calls.
    pub fn exec(
        &mut self,
        call_id: &str,
        code: &str,
        timeout_ms: Option<u64>,
        cancel: Option<CancelToken>,
        host: &mut dyn RunCodeHost,
    ) -> Result<RunCodeExecOutcome, ToolsError> {
        let caller = cancel.unwrap_or_default();
        if caller.is_cancelled() {
            return Err(cancelled());
        }
        let timeout_ms = timeout_ms.filter(|&ms| ms > 0).unwrap_or(self.config.default_timeout.as_millis() as u64);
        let frame = exec_frame(call_id, code, timeout_ms, caller.job_output.is_some());
        let mut reused_warm_process = self.is_running();
        if self.started(&caller)?.send(&frame).is_err() {
            // The pipe broke before the runner read the program, so a new one can run it.
            self.kill();
            reused_warm_process = false;
            self.started(&caller)?.send(&frame)?;
        }
        self.exec_count += 1;

        let process = self.process.as_mut().expect("it got the program");
        let started = Instant::now();
        let time_up = started + Duration::from_millis(timeout_ms);
        let call = Call {
            id: call_id,
            timeout_ms,
            kill_at: time_up + self.config.extra_grace_timeout,
            caller: &caller,
            token: caller.nested(),
            timed_out: Arc::default(),
        };
        let _on_cancel = {
            let (token, kill) = (call.token.clone(), process.kill_handle());
            caller.on_cancel(move || {
                token.cancel();
                kill.kill_tree();
            })
        };
        let _job_execution = caller.start_job_execution(time_up);
        let result = Watchdog::arm(&call, time_up, process.kill_handle())
            .and_then(|_armed| call.serve(process, host))
            .map(|frame| (frame, process.pid()));
        match result {
            Ok((frame, pid)) => {
                Ok(decode_exec_result(&frame, started.elapsed().as_millis() as u64, reused_warm_process, pid))
            }
            Err(error) => {
                self.kill();
                Err(error)
            }
        }
    }

    /// Ends the runner in good order, and kills its process tree if that takes too long.
    pub fn shutdown(&mut self) {
        if let Some(process) = self.process.take() {
            process.shutdown();
        }
    }

    fn kill(&mut self) {
        if let Some(process) = self.process.take() {
            process.terminate();
        }
    }

    fn started(&mut self, caller: &CancelToken) -> Result<&mut RunnerProcess, ToolsError> {
        if !self.is_running() {
            self.process = Some(RunnerProcess::start(&self.config, caller)?);
            self.spawn_count += 1;
        }
        Ok(self.process.as_mut().expect("it runs"))
    }
}

impl Drop for RunCodeRunner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A program while it runs.
struct Call<'a> {
    id: &'a str,
    timeout_ms: u64,
    /// The runner ends a program itself when its time is up. One that has not done so by now is killed.
    kill_at: Instant,
    caller: &'a CancelToken,
    /// For the `h.*` calls: ends with the token of the caller, or when the time is up.
    token: CancelToken,
    timed_out: Arc<AtomicBool>,
}

impl Call<'_> {
    fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Acquire)
    }

    /// Serves the calls of the program until its result arrives. After an error the runner is of no more use.
    fn serve(&self, process: &mut RunnerProcess, host: &mut dyn RunCodeHost) -> Result<Value, ToolsError> {
        loop {
            if self.caller.is_cancelled() {
                return Err(cancelled());
            }
            let frame = match process.next_event(self.kill_at) {
                Some(RunnerEvent::Frame(frame)) => frame?,
                Some(RunnerEvent::Exited) => return Err(runner_exited(&process.last_words())),
                Some(RunnerEvent::Killed) if self.caller.is_cancelled() => return Err(cancelled()),
                Some(RunnerEvent::Killed) | None => return Err(timed_out(self.timeout_ms)),
            };
            if frame["call_id"].as_str() != Some(self.id) {
                continue;
            }
            match frame["type"].as_str() {
                Some("exec_log") => {
                    if let (Some(tail), Some(text)) = (&self.caller.job_output, frame["text"].as_str()) {
                        tail.push(text.as_bytes());
                        tail.push(b"\n");
                    }
                }
                Some("rpc_call") => self.answer(&frame, process, host)?,
                Some("exec_result") => return Ok(frame),
                _ => {}
            }
        }
    }

    fn answer(
        &self,
        request: &Value,
        process: &mut RunnerProcess,
        host: &mut dyn RunCodeHost,
    ) -> Result<(), ToolsError> {
        let result = (!self.timed_out()).then(|| {
            let args = request.get("args").cloned().unwrap_or_else(|| json!({}));
            host.call_tool(request["tool"].as_str().unwrap_or(""), args, Some(self.token.clone()))
        });
        if self.caller.is_cancelled() {
            return Err(cancelled());
        }
        match result {
            Some(result) if !self.timed_out() => {
                let reply = reply_frame(self.id, request["req_id"].as_str().unwrap_or(""), result);
                process.send(&reply).map_err(|_| runner_exited(&process.last_words()))
            }
            // Too late: the program ends here, whatever the call brought.
            _ => {
                let _ = process.send(&protocol::timeout_frame(self.id, self.timeout_ms));
                Ok(())
            }
        }
    }
}

/// Ends the calls of a program when its time is up, and later the runner if it did not react.
struct Watchdog {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    fn arm(call: &Call, time_up: Instant, kill: Arc<KillHandle>) -> Result<Self, ToolsError> {
        let (stop, stopped) = mpsc::channel();
        let (caller, token) = (call.caller.clone(), call.token.clone());
        let (timed_out, kill_at) = (Arc::clone(&call.timed_out), call.kill_at);
        let thread = std::thread::Builder::new().name("harness-runcode-watchdog".to_owned()).spawn(move || {
            let reached = |at: Instant| {
                let left = at.saturating_duration_since(Instant::now());
                stopped.recv_timeout(left) == Err(mpsc::RecvTimeoutError::Timeout)
            };
            if reached(time_up) {
                if !caller.is_cancelled() {
                    timed_out.store(true, Ordering::Release);
                }
                token.cancel();
                if reached(kill_at) {
                    kill.kill_tree();
                }
            }
        })?;
        Ok(Self { stop: Some(stop), thread: Some(thread) })
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
