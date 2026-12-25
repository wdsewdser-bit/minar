//! The Node process of one program: its protocol, its deadline, and the loop that serves its calls.

use super::*;
use harness_process::keeper::{OutputStream, ProcessOutput, SpawnProcess};
use harness_tools::{
    exec::keeper::Silence,
    run_code::{
        decode_exec_result, encode_tools_error_info, resolve_runner_script, runner_not_started, RunCodeConfig,
        RunCodeExecOutcome,
    },
};
use serde::{Deserialize, Serialize};
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Guest {
    pub(super) id: String,
    pub(super) pid: u32,
    pub(super) started_ms: i64,
    pub(super) deadline_ms: i64,
    pub(super) offset: u64,
    pub(super) pending: Vec<u8>,
    #[serde(skip)]
    pub(super) silence: Silence,
    #[serde(skip)]
    pub(super) idle: Pause,
}

/// The wait before the next read when the last one found nothing. An answer mostly comes within a few milliseconds, so
/// the first waits are short; in a long silence they grow to the longest one and cost no more reads than a fixed wait.
#[derive(Clone, Default)]
pub(super) struct Pause(u32);

impl Pause {
    pub(super) fn next(&mut self, longest_ms: u64) -> Duration {
        let wait = 1 << self.0;
        if wait < longest_ms {
            self.0 += 1;
        }
        Duration::from_millis(wait.min(longest_ms))
    }
}

impl Guest {
    pub(super) fn start(
        processes: &dyn KeeperProcesses,
        cfg: &Config,
        code: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<Self, ToolsError> {
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("run_code cancelled before spawn".into()));
        }
        let settings = RunCodeConfig::default();
        let script = resolve_runner_script(settings.runner_script.as_deref())?;
        let id = format!("{}:node", cfg.job.record.job_id);
        let now = now_ms();
        let startup = settings.startup_timeout.as_millis() as u64;
        let process = processes.spawn(SpawnProcess {
            id: id.clone(),
            program: settings.node_binary,
            args: vec![harness_process::path_for_node(&script).to_string_lossy().into_owned()],
            windows_raw_arg: None,
            cwd: std::env::current_dir().ok(),
            env: vec![],
            output: ProcessOutput::DuplexJob {
                timeout_ms: startup + cfg.timeout_ms + settings.extra_grace_timeout.as_millis() as u64,
            },
        })?;
        let mut guest = Self {
            id,
            pid: process.pid,
            started_ms: now,
            deadline_ms: now + startup as i64,
            offset: 0,
            pending: vec![],
            silence: Silence::default(),
            idle: Pause::default(),
        };
        let started = (|| {
            guest.wait_ready(processes, cancel, settings.startup_timeout)?;
            send(
                processes,
                &guest.id,
                &json!({"type":"exec", "call_id":cfg.job.call_id,
                "code":code,"timeout_ms":cfg.timeout_ms,"live_logs":true}),
            )?;
            guest.started_ms = now_ms();
            guest.deadline_ms = guest.started_ms + cfg.timeout_ms as i64;
            Ok(())
        })();
        if let Err(e) = started {
            stop_guest(processes, &guest.id);
            return Err(e);
        }
        Ok(guest)
    }

    /// `limit` is the one behind `deadline_ms`; the program gets its own time after this.
    pub(super) fn wait_ready(
        &mut self,
        processes: &dyn KeeperProcesses,
        cancel: &CancellationToken,
        limit: Duration,
    ) -> std::result::Result<(), ToolsError> {
        loop {
            cancelled(cancel)?;
            match self.look(processes) {
                Ok((Some(msg), _)) if msg["type"] == "ready" => return Ok(()),
                Ok(_) => (),
                Err(_) if self.remaining().is_zero() => return Err(runner_not_started(limit)),
                Err(error) => return Err(error),
            }
        }
    }

    pub(super) fn remaining(&self) -> Duration {
        Duration::from_millis(self.deadline_ms.saturating_sub(now_ms()).max(0) as u64)
    }

    pub(super) fn next(&mut self, processes: &dyn KeeperProcesses) -> std::result::Result<Option<Value>, ToolsError> {
        if let Some(newline) = self.pending.iter().position(|b| *b == b'\n') {
            let frame = serde_json::from_slice::<Value>(&self.pending[..newline]);
            self.pending.drain(..=newline);
            return Ok(Some(frame?));
        }
        let read = processes.read(&self.id, OutputStream::Stdout, self.offset);
        if self.silence.forgives(&read) {
            std::thread::sleep(Duration::from_millis(15));
            return Ok(None);
        }
        let read = read?;
        if read.start != self.offset {
            return Err(ToolsError::Io(std::io::Error::other("keeper lost a run_code protocol byte")));
        }
        self.offset = read.end;
        if read.data.is_empty() {
            if read.eof {
                return Err(ToolsError::RunCode {
                    code: "RUNNER_CRASHED".into(),
                    message: "keeper run_code closed stdout".into(),
                });
            }
            std::thread::sleep(self.idle.next(15));
        } else {
            self.idle = Pause::default();
            self.pending.extend(read.data);
        }
        Ok(None)
    }

    /// The next frame, or `None` to look again; `true`: the deadline had passed before this look. What a script wrote in
    /// time counts, however late this thread is and however slowly the keeper answers.
    pub(super) fn look(
        &mut self,
        processes: &dyn KeeperProcesses,
    ) -> std::result::Result<(Option<Value>, bool), ToolsError> {
        let expired = self.remaining().is_zero();
        let offset = self.offset;
        match self.next(processes) {
            Ok(None) if expired && self.offset == offset && !self.silence.lasts() => Err(timeout()),
            Err(_) if expired => Err(timeout()),
            next => Ok((next?, expired)),
        }
    }

    pub(super) fn drive(
        &mut self,
        runner: &SessionToolRunner,
        processes: &dyn KeeperProcesses,
        cfg: &Config,
        host: &mut SessionRunCodeHost,
        inner: &CancelToken,
        cancel: &CancellationToken,
        output: &harness_tools::jobs::JobOutputTail,
        boundary: Boundary,
    ) -> std::result::Result<RunCodeExecOutcome, ToolsError> {
        match boundary {
            Boundary::Poll => (),
            Boundary::Reply(reply) => {
                stopped(cancel, self)?;
                send(processes, &self.id, &reply)?;
            }
            Boundary::Call(req, wait) => {
                self.call(runner, processes, cfg, host, inner, cancel, req, *wait)?;
            }
        }
        loop {
            runner.checkpoint(cfg, self, host, || Boundary::Poll)?;
            cancelled(cancel)?;
            // JS may have finished on time while neither brain was reading. Drain
            // already buffered frames, but never start another RPC past deadline.
            let (Some(msg), expired) = self.look(processes)? else { continue };
            if msg["call_id"].as_str() != Some(cfg.job.call_id.as_str()) {
                continue;
            }
            match msg["type"].as_str() {
                Some("exec_log") => {
                    if let Some(text) = msg["text"].as_str() {
                        output.push(text.as_bytes());
                        output.push(b"\n");
                    }
                }
                Some("rpc_call") if expired => return Err(timeout()),
                Some("rpc_call") => {
                    let req: Request = serde_json::from_value(msg)?;
                    self.call(runner, processes, cfg, host, inner, cancel, req, HostWait::BeforeCall)?;
                }
                Some("exec_result") => {
                    if expired && !msg["duration_ms"].as_u64().is_some_and(|ms| ms <= cfg.timeout_ms) {
                        return Err(timeout());
                    }
                    return Ok(decode_exec_result(
                        &msg,
                        now_ms().saturating_sub(self.started_ms).max(0) as u64,
                        false,
                        self.pid,
                    ));
                }
                _ => (),
            }
        }
    }

    fn call(
        &self,
        runner: &SessionToolRunner,
        processes: &dyn KeeperProcesses,
        cfg: &Config,
        host: &mut SessionRunCodeHost,
        inner: &CancelToken,
        cancel: &CancellationToken,
        req: Request,
        wait: HostWait,
    ) -> std::result::Result<(), ToolsError> {
        let callback = KeeperCallback { runner, processes, cfg, guest: self, req: &req, cancel, wait: &wait };
        let result = if let HostWait::Bash(shell) = &wait {
            // Launch and approval already happened. Resume collection, not admission.
            let result = callback.run_shell(host, shell.clone(), inner);
            host.observe_resumed_bash(&req.name, &req.args, result)
        } else {
            callback.checkpoint(host, || wait.clone())?;
            if let Err(e) = stopped(cancel, self) {
                match &wait {
                    HostWait::Verify { shell, .. } => shell.stop(processes),
                    HostWait::Approval(a) => a.cancel(&host.permissions),
                    _ => (),
                }
                return Err(e);
            }
            host.call_tool_with_keeper(&req.name, req.args.clone(), Some(inner.clone()), Some(&callback))
        };
        stopped(cancel, self)?;
        let mut msg = json!({"type":"rpc_result", "req_id":req.req_id, "call_id":cfg.job.call_id});
        match result {
            Ok(value) => {
                msg["ok"] = json!(true);
                msg["value"] = value;
            }
            Err(err) => {
                msg["ok"] = json!(false);
                msg["error"] = json!(encode_tools_error_info(&err));
            }
        }
        // The callback and its observations are complete. Transfer only its
        // unsent response; the next writer must never execute the call again.
        runner.checkpoint(cfg, self, host, || Boundary::Reply(msg.clone()))?;
        stopped(cancel, self)?;
        send(processes, &self.id, &msg)
    }
}

pub(super) fn stop_guest(processes: &dyn KeeperProcesses, id: &str) {
    if processes.stop(id).is_ok() {
        let _ = processes.forget(id);
    }
}

fn send(processes: &dyn KeeperProcesses, id: &str, msg: &Value) -> std::result::Result<(), ToolsError> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    processes.write(id, &line)?;
    Ok(())
}

pub(super) fn now_ms() -> i64 {
    auth::now_ms()
}

fn timeout() -> ToolsError {
    ToolsError::RunCode { code: "TIMEOUT".into(), message: "keeper run_code reached its original deadline".into() }
}

fn cancelled(cancel: &CancellationToken) -> std::result::Result<(), ToolsError> {
    if cancel.is_cancelled() {
        return Err(ToolsError::Cancelled("keeper run_code cancelled".into()));
    }
    Ok(())
}

pub(super) fn stopped(cancel: &CancellationToken, guest: &Guest) -> std::result::Result<(), ToolsError> {
    cancelled(cancel)?;
    if guest.remaining().is_zero() {
        return Err(timeout());
    }
    Ok(())
}
