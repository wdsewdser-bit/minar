//! The keeper owns Node (including JS timers and promises). Only the serial RPC
//! driver moves: never replay JS, an acknowledged call, or a running shell.
use super::*;
use harness_process::keeper::{KeeperProcesses, OutputStream, ProcessOutput, SpawnProcess};
use harness_tools::{
    exec::keeper::{KeeperBash, Silence},
    jobs::{JobExecution, KeeperRunCodeJob},
    run_code::{
        decode_exec_result, encode_tools_error_info, resolve_runner_script, RunCodeConfig,
        RunCodeExecOutcome,
    },
    BashOptions, BashShell,
};
use harness_types::JobId;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tool_dispatch::RunCodeWorkerResult;

#[derive(Clone, Serialize, Deserialize)]
struct Config {
    job: KeeperRunCodeJob,
    features: HarnessFeatures,
    policy: String,
    output_cap: usize,
    squash: bool,
    hint: Option<harness_runtime::SoftGateHint>,
    timeout_ms: u64,
    #[serde(skip)]
    lease_ready: Option<Arc<tokio::sync::Notify>>,
}

impl Config {
    fn lifetime_deadline(&self) -> i64 {
        let lifetime = crate::agy_mcp::jobs::run_code_lifetime(self.timeout_ms);
        self.job.record.created_at_ms.saturating_add(lifetime.as_millis() as i64)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Guest {
    id: String,
    pid: u32,
    started_ms: i64,
    deadline_ms: i64,
    offset: u64,
    pending: Vec<u8>,
    #[serde(skip)]
    silence: Silence,
}

#[derive(Clone, Deserialize, Serialize)]
struct Request {
    req_id: String,
    #[serde(rename = "tool")]
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Clone, Serialize, Deserialize)]
struct HostSnapshot {
    #[serde(default)]
    steered: bool,
    images: Vec<harness_types::ToolImage>,
    tracked: bool,
    slump: Vec<Option<harness_runtime::SlumpSignal>>,
    summary: super::run_code_host::HSummaryTracker,
}

impl HostSnapshot {
    fn capture(host: &SessionRunCodeHost) -> Self {
        Self {
            steered: host.job_execution.as_ref().is_some_and(JobExecution::was_steered),
            images: host.images.clone(),
            tracked: host.tracked_op_succeeded,
            slump: host.slump_outcomes.clone(),
            summary: host.h_summary.clone(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Driver {
    // Read manifests produced by the Bash-only driver.
    Legacy {
        batch: u64,
        req: Request,
        shell: KeeperBash,
    },
    Saved {
        batch: Box<harness_tools::gateway::KeeperBatch>,
        boundary: Boundary,
    },
}

#[derive(Clone, Serialize, Deserialize)]
enum Boundary {
    Poll,
    Reply(Value),
    Call(Request, Box<HostWait>),
}

#[derive(Clone, Serialize, Deserialize)]
enum HostWait {
    BeforeCall,
    Bash(KeeperBash),
    Approval(Approval),
    DaemonReady {
        reply: Value,
        deadline_ms: i64,
    },
    Verify {
        check: harness_tools::gateway::KeeperVerification,
        shell: KeeperBash,
    },
    Children {
        selected: Vec<Value>,
        deadline_ms: i64,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct RunCodeHandoff {
    cfg: Config,
    guest: Guest,
    host: HostSnapshot,
    #[serde(flatten)]
    driver: Driver,
}

impl RunCodeHandoff {
    pub(super) fn holds_write_lease(&self) -> bool {
        matches!(&self.driver, Driver::Saved { boundary: Boundary::Call(_, wait), .. }
            if matches!(wait.as_ref(), HostWait::Verify { .. }))
    }

    pub(super) fn prepare(&self, processes: &dyn KeeperProcesses) -> std::io::Result<()> {
        if processes.status(&self.guest.id)?.pid != self.guest.pid {
            return Err(std::io::Error::other(
                "keeper run_code PID differs from handoff",
            ));
        }
        match &self.driver {
            Driver::Legacy { shell, .. } => shell.prepare(processes)?,
            Driver::Saved {
                boundary: Boundary::Call(_, wait),
                ..
            } => {
                if let HostWait::Bash(shell) | HostWait::Verify { shell, .. } = wait.as_ref() {
                    shell.prepare(processes)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
}

pub(super) type RunCodeSlot = Arc<Programs>;

#[derive(Default)]
pub(super) struct Programs {
    states: Mutex<HashMap<JobId, Program>>,
    released: std::sync::Condvar,
}

enum Program {
    Running,
    Reading(CancelToken),
    Requested,
    Parked(Box<RunCodeHandoff>),
    Detached,
}

impl SessionToolRunner {
    pub(super) fn keeper_programs(&self, paused_only: bool) -> Vec<JobId> {
        self.keeper_run_code
            .states
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| !paused_only || matches!(p, Program::Parked(_)))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Latch the request until each worker reaches a safe point. Sampling an
    /// instantaneous gap between callbacks would starve a tight polling loop.
    pub(super) fn request_keeper_pause(&self) -> bool {
        let mut programs = self.keeper_run_code.states.lock().unwrap();
        for (id, state) in programs.iter_mut() {
            if !self.jobs.is_bridge_background(id) {
                continue;
            }
            match state {
                Program::Reading(scan) => scan.cancel(),
                Program::Running => (),
                _ => continue,
            }
            *state = Program::Requested;
        }
        programs
            .values()
            .all(|state| matches!(state, Program::Parked(_)))
    }

    pub(super) fn paused_keeper_programs(&self) -> Vec<RunCodeHandoff> {
        self.keeper_run_code
            .states
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, state)| {
                let Program::Parked(saved) = state else {
                    return None;
                };
                let mut handoff = (**saved).clone();
                // Ingress is closed now. Include cancellation accepted during pre-drain.
                handoff.cfg.job = self.jobs.keeper_run_code_identity(id).expect("frozen job");
                if let Driver::Saved {
                    boundary: Boundary::Call(_, wait),
                    ..
                } = &mut handoff.driver
                {
                    if let HostWait::Approval(approval) = wait.as_mut() {
                        approval.refresh(&self.permissions);
                    }
                }
                Some(handoff)
            })
            .collect()
    }

    pub(super) fn release_keeper_programs(&self, detach: bool) {
        let mut programs = self.keeper_run_code.states.lock().unwrap();
        self.jobs.release_keeper_run_code(detach);
        for state in programs.values_mut() {
            if matches!(state, Program::Requested | Program::Parked(_)) {
                *state = if detach {
                    Program::Detached
                } else {
                    Program::Running
                };
            }
        }
        self.keeper_run_code.released.notify_all();
    }

    fn checkpoint(
        &self,
        cfg: &Config,
        guest: &Guest,
        host: &SessionRunCodeHost,
        boundary: impl FnOnce() -> Boundary,
    ) -> std::result::Result<(), ToolsError> {
        let id = &cfg.job.record.job_id;
        let mut programs = self.keeper_run_code.states.lock().unwrap();
        match programs.get(id) {
            Some(Program::Detached) => {
                return Err(ToolsError::Cancelled("collector transferred".into()))
            }
            Some(Program::Requested) => (),
            _ => return Ok(()),
        }
        if !self.jobs.freeze_keeper_run_code(id) {
            programs.insert(id.clone(), Program::Running);
            return Ok(());
        }
        let handoff = RunCodeHandoff {
            cfg: cfg.clone(),
            guest: guest.clone(),
            host: HostSnapshot::capture(host),
            driver: Driver::Saved {
                batch: Box::new(host.gateway.lock().unwrap().keeper_batch()),
                boundary: boundary(),
            },
        };
        programs.insert(id.clone(), Program::Parked(Box::new(handoff)));
        loop {
            programs = self.keeper_run_code.released.wait(programs).unwrap();
            match programs.get(id) {
                Some(Program::Parked(_)) => continue,
                Some(Program::Detached) => {
                    return Err(ToolsError::Cancelled("collector transferred".into()))
                }
                _ => return Ok(()), // abort: same stack, shell, and cursor
            }
        }
    }

    pub(super) async fn start_keeper_run_code(
        &self,
        processes: Arc<dyn KeeperProcesses>,
        job: &crate::agy_mcp::jobs::RunningJob,
        call: CallId,
        code: String,
        timeout_ms: Option<u64>,
        cancel: CancellationToken,
        features: HarnessFeatures,
        policy: String,
        output_cap: usize,
        squash: bool,
        hint: Option<harness_runtime::SoftGateHint>,
    ) -> ToolExecResult {
        let cfg = Config {
            job: self
                .jobs
                .keeper_run_code_identity(&job.id)
                .expect("managed run_code job"),
            features,
            policy,
            output_cap,
            squash,
            hint,
            timeout_ms: timeout_ms.unwrap_or(30_000),
            lease_ready: None,
        };
        let runner = self.clone();
        let output = job.progress.clone();
        let execution = job.execution.clone();
        let job_cancel = cancel.clone();
        let tokio = tokio::runtime::Handle::current();
        let work_cfg = cfg.clone();
        let joined = tokio::task::spawn_blocking(move || {
            runner.run_keeper_program(
                processes.as_ref(),
                &work_cfg,
                Start::New(code, execution),
                job_cancel,
                output,
                tokio,
            )
        })
        .await
        .unwrap_or_else(|e| Err(ToolsError::Io(std::io::Error::other(e.to_string()))));
        if self.jobs.get(&job.id).is_none() {
            return ToolExecResult::ok_readonly(String::new()); // transferred, no old tool.state
        }
        if result_is_timeout(&joined) {
            *job.exec_status.lock().unwrap() = Some((harness_tools::ExecStatus::TimedOut, None));
        }
        self.finish_run_code_tool(
            call,
            cfg.output_cap,
            cfg.squash,
            cfg.features,
            cfg.hint,
            joined,
        )
    }

    pub(super) async fn adopt_keeper_run_code(
        &self,
        processes: Arc<dyn KeeperProcesses>,
        handoff: RunCodeHandoff,
    ) -> std::result::Result<(), String> {
        let mut cfg = handoff.cfg.clone();
        let lease_ready = handoff
            .holds_write_lease()
            .then(|| Arc::new(tokio::sync::Notify::new()));
        cfg.lease_ready = lease_ready.clone();
        if let Driver::Saved {
            boundary: Boundary::Call(_, wait),
            ..
        } = &handoff.driver
        {
            if let HostWait::Approval(approval) = wait.as_ref() {
                approval.restore(&self.permissions, &cfg.job.call_id);
            }
        }
        let token = self.jobs.restore_keeper_run_code(&cfg.job);
        let cancelled = CancellationToken::new();
        let linked = cancelled.clone();
        token.register_abort_hook(move || linked.cancel());
        let runner = self.clone();
        let tokio = tokio::runtime::Handle::current();
        // The normal guest/callback watchdog fires first. The outer guard also
        // covers stalled collectors and settlement, as in the initial dispatch.
        let outer = tokio.spawn({
            let jobs = self.jobs.clone();
            let id = cfg.job.record.job_id.clone();
            let left = cfg.lifetime_deadline().saturating_sub(now_ms()).max(0) as u64;
            async move {
                crate::agy_mcp::jobs::wait_run_code_watchdog(
                    &jobs,
                    &id,
                    Duration::from_millis(left),
                )
                .await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                let message = "TIMEOUT: background run_code exceeded its original lifetime limit";
                jobs.finish_job_with_result(
                    &id,
                    harness_tools::JobState::TimedOut,
                    None,
                    vec![],
                    Some(json!({"reason":message})),
                    Some(message.to_owned()),
                    0,
                );
            }
        });
        let worker = tokio::task::spawn_blocking(move || {
            let joined = runner.run_keeper_program(
                processes.as_ref(),
                &cfg,
                Start::Resume(Box::new(handoff)),
                cancelled.clone(),
                Default::default(),
                tokio,
            );
            if runner.jobs.is_settled(&cfg.job.record.job_id) {
                outer.abort();
                return;
            }
            let timed_out = result_is_timeout(&joined);
            let result = runner.finish_run_code_tool(
                cfg.job.call_id,
                cfg.output_cap,
                cfg.squash,
                cfg.features,
                cfg.hint,
                joined,
            );
            let state = if cancelled.is_cancelled() {
                harness_tools::JobState::Cancelled
            } else if timed_out {
                harness_tools::JobState::TimedOut
            } else if result.is_error {
                harness_tools::JobState::Failed
            } else {
                harness_tools::JobState::Succeeded
            };
            runner.jobs.finish_job_with_result(
                &cfg.job.record.job_id,
                state,
                None,
                vec![],
                None,
                Some(result.output),
                result.applied_file_changes,
            );
            outer.abort();
        });
        if let Some(ready) = lease_ready {
            tokio::select! {
                _ = ready.notified() => (),
                result = worker => result.map_err(|e| e.to_string())?,
            }
        }
        Ok(())
    }

    fn run_keeper_program(
        &self,
        processes: &dyn KeeperProcesses,
        cfg: &Config,
        start: Start,
        cancel: CancellationToken,
        output: harness_tools::jobs::JobOutputTail,
        tokio: tokio::runtime::Handle,
    ) -> RunCodeWorkerResult {
        let id = &cfg.job.record.job_id;
        let origin = (id.clone(), RunId::new(&cfg.job.origin_run));
        let (mut guest, driver, saved, execution) = match start {
            Start::New(code, execution) => (Guest::start(processes, cfg, &code, &cancel)?, None, None, Some(execution)),
            Start::Resume(handoff) => {
                let RunCodeHandoff { guest, driver, host, .. } = *handoff;
                let execution = host.steered.then(JobExecution::resumed_steer);
                (guest, Some(driver), Some(host), execution)
            }
        };
        guest.deadline_ms = guest.deadline_ms.min(cfg.lifetime_deadline());
        self.jobs.set_pid(id, guest.pid);
        let guest_id = guest.id.clone();
        let inner = CancelToken::new().with_job_output(output.clone(), None);
        // Cancel ordinary in-flight host callbacks too; keeper's watchdog independently owns
        // process cleanup while no brain is attached. Polling does not reset either deadline.
        let watchdog = tokio.spawn({
            let inner = inner.clone();
            let cancel = cancel.clone();
            let remaining = guest.remaining();
            async move {
                tokio::select! { _ = cancel.cancelled() => (), _ = tokio::time::sleep(remaining) => () }
                inner.cancel();
            }
        });
        self.keeper_run_code.states.lock().unwrap().insert(id.clone(), Program::Running);
        let result = (|| {
            let mut gw = self.gateway.lock().unwrap().fork_for_keeper(cfg.features.clone());
            let boundary = match driver {
                Some(Driver::Legacy { batch, req, shell }) => {
                    gw.restore_hot_empty_batch(batch, origin)?;
                    Boundary::Call(req, Box::new(HostWait::Bash(shell)))
                }
                Some(Driver::Saved { batch, boundary }) => {
                    gw.restore_keeper_batch(*batch, origin)?;
                    boundary
                }
                None => {
                    let mut opts = BatchOptions::with_two_tier();
                    opts.squash_transaction = cfg.squash;
                    gw.begin_batch_with_origin(opts, Some(origin))?;
                    Boundary::Poll
                }
            };
            let saved = saved.unwrap_or_else(|| HostSnapshot {
                steered: false,
                images: vec![],
                tracked: false,
                slump: vec![],
                summary: Default::default(),
            });
            let mut host = SessionRunCodeHost {
                child_runner: self.child_wait_runner(self.features.lock().expect("features").enable_subagents),
                chatgpt: self.chatgpt_accounts(),
                readonly_tool_access: self.readonly_tool_access,
                managed_timeout_ms: Some(cfg.timeout_ms),
                images: saved.images,
                session_id: self.session_id.clone(),
                permission_session: self.api_parent_id.clone().unwrap_or_else(|| self.session_id.clone()),
                call_id: cfg.job.call_id.to_string(),
                policy: self.policy_id.clone(),
                job_execution: execution,
                pinned_policy: Some(cfg.policy.clone()),
                permissions: self.permissions.clone(),
                gateway: Arc::new(Mutex::new(gw)),
                browser: self.browser.clone(),
                store: self.store.clone(),
                tokio_handle: tokio,
                async_cancel: cancel.clone(),
                tracked_op_succeeded: saved.tracked,
                slump_outcomes: saved.slump,
                observations: self.observations.clone(),
                h_summary: saved.summary,
            };
            let active = host.job_execution.as_ref().map(|e| e.start_until(std::time::Instant::now() + guest.remaining()));
            let exec_res = guest.drive(
                self,
                processes,
                cfg,
                &mut host,
                &inner,
                &cancel,
                &output,
                boundary,
            );
            drop(active);
            if matches!(self.keeper_run_code.states.lock().unwrap().get(id), Some(Program::Detached)) {
                return Err(ToolsError::Cancelled("collector transferred".into()));
            }
            let mut report = {
                let mut gw = host.gateway.lock().unwrap();
                match gw.commit_batch() {
                    Ok(report) => report,
                    Err(e) => {
                        let _ = gw.rollback_batch();
                        return Err(e);
                    }
                }
            };
            if !self.jobs.is_bridge_background(id) {
                let gw = host.gateway.lock().unwrap();
                self.gateway.lock().unwrap().accept_foreground_verification(&gw);
            }
            let root = host.gateway.lock().unwrap().workspace_root().to_owned();
            host.h_summary.add_shell_json_diagnostics(&root, &mut report);
            let mut hot_files = host.h_summary.take_hot_files();
            for change in &report.changes {
                if !change.is_unchanged() {
                    super::run_code_host::upsert_hot_file_in_batch(
                        &mut hot_files,
                        &change.path,
                        &change.after_rev_short,
                    );
                }
            }
            Ok((
                exec_res,
                report,
                host.tracked_op_succeeded,
                host.slump_outcomes,
                host.images,
                host.h_summary,
                hot_files,
            ))
        })();
        watchdog.abort();
        if matches!(self.keeper_run_code.states.lock().unwrap().remove(id), Some(Program::Detached)) {
            return result; // Neither commit the batch nor stop a transferred process.
        }

        stop_guest(processes, &guest_id);
        result
    }
}

enum Start {
    New(String, JobExecution),
    Resume(Box<RunCodeHandoff>),
}

fn result_is_timeout(joined: &RunCodeWorkerResult) -> bool {
    match joined {
        Ok((Ok(outcome), ..)) => outcome.error.as_ref().is_some_and(|e| e.code == "TIMEOUT"),
        Ok((Err(ToolsError::RunCode { code, .. }), ..)) | Err(ToolsError::RunCode { code, .. }) => {
            code == "TIMEOUT"
        }
        _ => false,
    }
}

fn stop_guest(processes: &dyn KeeperProcesses, id: &str) {
    if processes.stop(id).is_ok() {
        let _ = processes.forget(id);
    }
}

fn send(
    processes: &dyn KeeperProcesses,
    id: &str,
    msg: &Value,
) -> std::result::Result<(), ToolsError> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    processes.write(id, &line)?;
    Ok(())
}

fn now_ms() -> i64 {
    auth::now_ms()
}

fn timeout() -> ToolsError {
    ToolsError::RunCode {
        code: "TIMEOUT".into(),
        message: "keeper run_code reached its original deadline".into(),
    }
}

fn stopped(cancel: &CancellationToken, guest: &Guest) -> std::result::Result<(), ToolsError> {
    if cancel.is_cancelled() {
        return Err(ToolsError::Cancelled("keeper run_code cancelled".into()));
    }
    if guest.remaining().is_zero() {
        return Err(timeout());
    }
    Ok(())
}

impl Guest {
    fn start(
        processes: &dyn KeeperProcesses,
        cfg: &Config,
        code: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<Self, ToolsError> {
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled(
                "run_code cancelled before spawn".into(),
            ));
        }
        let settings = RunCodeConfig::default();
        let script = resolve_runner_script(settings.runner_script.as_deref())?;
        let id = format!("{}:node", cfg.job.record.job_id);
        let now = now_ms();
        let startup = settings.startup_timeout.as_millis() as u64;
        let process = processes.spawn(SpawnProcess {
            id: id.clone(),
            program: settings.node_binary,
            args: vec![harness_process::path_for_node(&script)
                .to_string_lossy()
                .into_owned()],
            windows_raw_arg: None,
            cwd: std::env::current_dir().ok(),
            env: vec![],
            output: ProcessOutput::DuplexJob {
                timeout_ms: startup
                    + cfg.timeout_ms
                    + settings.extra_grace_timeout.as_millis() as u64,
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
        };
        let started = (|| {
            loop {
                stopped(cancel, &guest)?;
                if let Some(msg) = guest.next(processes)? {
                    if msg["type"] == "ready" {
                        break;
                    }
                }
            }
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

    fn remaining(&self) -> Duration {
        Duration::from_millis(self.deadline_ms.saturating_sub(now_ms()).max(0) as u64)
    }

    fn next(
        &mut self,
        processes: &dyn KeeperProcesses,
    ) -> std::result::Result<Option<Value>, ToolsError> {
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
            return Err(ToolsError::Io(std::io::Error::other(
                "keeper lost a run_code protocol byte",
            )));
        }
        self.offset = read.end;
        if read.data.is_empty() {
            if read.eof {
                return Err(ToolsError::RunCode {
                    code: "RUNNER_CRASHED".into(),
                    message: "keeper run_code closed stdout".into(),
                });
            }
            std::thread::sleep(Duration::from_millis(15));
        } else {
            self.pending.extend(read.data);
        }
        Ok(None)
    }

    fn drive(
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
            if cancel.is_cancelled() {
                return Err(ToolsError::Cancelled("keeper run_code cancelled".into()));
            }
            // JS may have finished on time while neither brain was reading. Drain
            // already buffered frames, but never start another RPC past deadline.
            let expired = self.remaining().is_zero();
            let offset = self.offset;
            let msg = match self.next(processes) {
                Ok(Some(msg)) => msg,
                Ok(None) if !expired || self.offset != offset => continue,
                Ok(None) => return Err(timeout()),
                Err(_) if expired => return Err(timeout()),
                Err(e) => return Err(e),
            };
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
                    self.call(
                        runner,
                        processes,
                        cfg,
                        host,
                        inner,
                        cancel,
                        req,
                        HostWait::BeforeCall,
                    )?;
                }
                Some("exec_result") => {
                    if expired
                        && !msg["duration_ms"]
                            .as_u64()
                            .is_some_and(|ms| ms <= cfg.timeout_ms)
                    {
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
        let callback = KeeperCallback {
            runner,
            processes,
            cfg,
            guest: self,
            req: &req,
            cancel,
            wait: &wait,
        };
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
            host.call_tool_with_keeper(
                &req.name,
                req.args.clone(),
                Some(inner.clone()),
                Some(&callback),
            )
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

pub(super) struct KeeperCallback<'a> {
    runner: &'a SessionToolRunner,
    processes: &'a dyn KeeperProcesses,
    cfg: &'a Config,
    guest: &'a Guest,
    req: &'a Request,
    wait: &'a HostWait,
    cancel: &'a CancellationToken,
}

#[cfg(test)]
mod tests;
mod waits;
use waits::Approval;

impl KeeperCallback<'_> {
    fn checkpoint(
        &self,
        host: &SessionRunCodeHost,
        wait: impl FnOnce() -> HostWait,
    ) -> std::result::Result<(), ToolsError> {
        self.runner.checkpoint(self.cfg, self.guest, host, || {
            Boundary::Call(self.req.clone(), Box::new(wait()))
        })
    }

    pub(super) fn run(
        &self,
        host: &SessionRunCodeHost,
        args: Value,
        inner: &CancelToken,
    ) -> std::result::Result<Value, ToolsError> {
        #[derive(Deserialize)]
        struct Args {
            cmd: String,
            cwd: Option<String>,
            timeout_ms: Option<u64>,
            #[serde(default)]
            shell: BashShell,
            #[serde(default)]
            pipefail: bool,
        }
        let a: Args = serde_json::from_value(args)?;
        stopped(self.cancel, self.guest)?;
        let (root, write, background) = {
            let gw = host.gateway.lock().unwrap();
            (
                gw.workspace_root().to_owned(),
                gw.write_lock(),
                gw.jobs().background_owner(),
            )
        };
        let _write = write.try_lock().map_err(|_| {
            ToolsError::rejected(
                harness_types::RejectionCode::WorkspaceLocked,
                "workspace write lease is held; cannot execute h.bash",
                json!({"cmd":a.cmd}),
            )
        })?;
        let id = JobId::new(format!(
            "{}:bash:{}",
            self.cfg.job.record.job_id, self.req.req_id
        ));
        let shell = KeeperBash::start_nested(
            &root,
            &a.cmd,
            id,
            &BashOptions {
                cwd: a.cwd,
                shell: a.shell,
                pipefail: a.pipefail,
                timeout_ms: Some(
                    a.timeout_ms
                        .unwrap_or(self.cfg.timeout_ms)
                        .min(self.guest.remaining().as_millis().max(1) as u64),
                ),
                cleanup_timeout: Some(Duration::from_secs(2)),
                ..Default::default()
            },
            &self.cfg.features,
            self.processes,
            inner,
            background,
        )?;
        drop(_write);
        self.run_shell(host, shell, inner)
    }

    fn run_shell(
        &self,
        host: &SessionRunCodeHost,
        shell: KeeperBash,
        inner: &CancelToken,
    ) -> std::result::Result<Value, ToolsError> {
        let output =
            self.collect_shell(host, shell, inner, |shell| HostWait::Bash(shell.clone()))?;
        host.finish_keeper_bash(output, &self.req.name)
    }

    fn collect_shell(
        &self,
        host: &SessionRunCodeHost,
        mut shell: KeeperBash,
        inner: &CancelToken,
        save: impl Fn(&KeeperBash) -> HostWait,
    ) -> std::result::Result<harness_tools::BashResult, ToolsError> {
        loop {
            self.checkpoint(host, || save(&shell))?;
            let poll = stopped(self.cancel, self.guest)
                .and_then(|_| shell.poll(self.processes, inner).map_err(ToolsError::from));
            match poll {
                Ok((_, Some(outcome))) => {
                    return Ok(shell.render(outcome, &self.runner.jobs, &host.store))
                }
                Ok((false, None)) => std::thread::sleep(Duration::from_millis(50)),
                Ok((true, None)) => (),
                Err(e) => {
                    shell.stop(self.processes);
                    return Err(e);
                }
            }
        }
    }
}
