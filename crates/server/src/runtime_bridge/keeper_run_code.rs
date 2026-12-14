//! Dedicated keeper runner for explicitly detached run_code. Only an approved,
//! running Bash callback in an empty gateway batch can be handed to another brain.
use super::*;
use harness_process::keeper::{KeeperProcesses, OutputStream, ProcessOutput, SpawnProcess};
use harness_tools::{
    exec::keeper::KeeperBash,
    jobs::KeeperRunCodeJob,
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
}

#[derive(Clone, Serialize, Deserialize)]
struct Guest {
    id: String,
    pid: u32,
    started_ms: i64,
    deadline_ms: i64,
    offset: u64,
    pending: Vec<u8>,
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
    images: Vec<harness_types::ToolImage>,
    tracked: bool,
    slump: Vec<Option<harness_runtime::SlumpSignal>>,
    summary: super::run_code_host::HSummaryTracker,
}

impl HostSnapshot {
    fn capture(host: &SessionRunCodeHost) -> Self {
        Self {
            images: host.images.clone(),
            tracked: host.tracked_op_succeeded,
            slump: host.slump_outcomes.clone(),
            summary: host.h_summary.clone(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct RunCodeHandoff {
    cfg: Config,
    guest: Guest,
    batch: u64,
    req: Request,
    shell: KeeperBash,
    host: HostSnapshot,
}

impl RunCodeHandoff {
    pub(super) fn prepare(&self, processes: &dyn KeeperProcesses) -> std::io::Result<()> {
        if processes.status(&self.guest.id)?.pid != self.guest.pid {
            return Err(std::io::Error::other(
                "keeper run_code PID differs from handoff",
            ));
        }
        self.shell.prepare(processes)
    }
}

pub(super) type RunCodeSlot = Arc<Mutex<Option<ParkedBash>>>;

pub(super) struct ParkedBash {
    handoff: RunCodeHandoff,
    paused: bool,
}

impl SessionToolRunner {
    pub(super) fn keeper_run_code_at_bash(&self) -> Option<JobId> {
        self.keeper_run_code
            .lock()
            .unwrap()
            .as_ref()
            .map(|p| p.handoff.cfg.job.record.job_id.clone())
    }

    pub(super) fn keeper_run_code_paused(&self) -> Option<JobId> {
        self.keeper_run_code
            .lock()
            .unwrap()
            .as_ref()
            .filter(|p| p.paused)
            .map(|p| p.handoff.cfg.job.record.job_id.clone())
    }

    pub(super) fn pause_keeper_run_code(&self) -> Option<RunCodeHandoff> {
        let mut slot = self.keeper_run_code.lock().unwrap();
        let parked = slot.as_mut()?;
        let id = &parked.handoff.cfg.job.record.job_id;
        let job = self.jobs.keeper_run_code_identity(id)?;
        parked.paused = true;
        let mut handoff = parked.handoff.clone();
        handoff.cfg.job = job;
        Some(handoff)
    }

    pub(super) fn resume_keeper_run_code(&self) {
        if let Some(parked) = self.keeper_run_code.lock().unwrap().as_mut() {
            parked.paused = false;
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
                .expect("explicit background job"),
            features,
            policy,
            output_cap,
            squash,
            hint,
            timeout_ms: timeout_ms.unwrap_or(30_000),
        };
        let runner = self.clone();
        let output = job.progress.clone();
        let job_cancel = cancel.clone();
        let tokio = tokio::runtime::Handle::current();
        let work_cfg = cfg.clone();
        let joined = tokio::task::spawn_blocking(move || {
            runner.run_keeper_program(
                processes.as_ref(),
                &work_cfg,
                Start::New(code),
                job_cancel,
                output,
                tokio,
            )
        })
        .await
        .unwrap_or_else(|e| Err(ToolsError::Io(std::io::Error::other(e.to_string()))));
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

    pub(super) fn adopt_keeper_run_code(
        &self,
        processes: Arc<dyn KeeperProcesses>,
        handoff: RunCodeHandoff,
    ) -> std::result::Result<(), String> {
        let cfg = handoff.cfg.clone();
        let token = self.jobs.restore_keeper_run_code(&cfg.job);
        let cancelled = CancellationToken::new();
        let linked = cancelled.clone();
        token.register_abort_hook(move || linked.cancel());
        let runner = self.clone();
        let tokio = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let joined = runner.run_keeper_program(
                processes.as_ref(),
                &cfg,
                Start::Resume(Box::new(handoff)),
                cancelled.clone(),
                Default::default(),
                tokio,
            );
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
        });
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
        let (mut guest, resumed, saved) = match start {
            Start::New(code) => (Guest::start(processes, cfg, &code, &cancel)?, None, None),
            Start::Resume(handoff) => {
                let RunCodeHandoff {
                    guest,
                    batch,
                    req,
                    shell,
                    host,
                    ..
                } = *handoff;
                (guest, Some((batch, req, shell)), Some(host))
            }
        };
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
        let mut pending = resumed;
        let result = (|| {
            let mut gw = self.gateway.lock().unwrap().fork_for_keeper(cfg.features.clone());
            if let Some((batch, _, _)) = &pending {
                gw.restore_hot_empty_batch(*batch, origin)?;
            } else {
                let mut opts = BatchOptions::with_two_tier();
                opts.squash_transaction = cfg.squash;
                gw.begin_batch_with_origin(opts, Some(origin))?;
            }
            let saved = saved.unwrap_or_else(|| HostSnapshot {
                images: vec![],
                tracked: false,
                slump: vec![],
                summary: Default::default(),
            });
            let mut host = SessionRunCodeHost {
                child_runner: self.child_wait_runner(self.features.lock().expect("features").enable_subagents),
                readonly_tool_access: self.readonly_tool_access,
                managed_timeout_ms: Some(cfg.timeout_ms),
                images: saved.images,
                session_id: self.session_id.clone(),
                permission_session: self.api_parent_id.clone().unwrap_or_else(|| self.session_id.clone()),
                call_id: cfg.job.call_id.to_string(),
                policy: self.policy_id.clone(),
                job_execution: None, // Explicit jobs never use the foreground-steer path.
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
            let exec_res = guest.drive(
                self,
                processes,
                cfg,
                &mut host,
                &inner,
                &cancel,
                &output,
                pending.take(),
            );
            let report = {
                let mut gw = host.gateway.lock().unwrap();
                match gw.commit_batch() {
                    Ok(report) => report,
                    Err(e) => {
                        let _ = gw.rollback_batch();
                        return Err(e);
                    }
                }
            };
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
        if let Some((_, _, shell)) = pending {
            shell.stop(processes);
        }
        stop_guest(processes, &guest_id);
        result
    }
}

enum Start {
    New(String),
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
        let read = processes.read(&self.id, OutputStream::Stdout, self.offset)?;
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
        resumed: Option<(u64, Request, KeeperBash)>,
    ) -> std::result::Result<RunCodeExecOutcome, ToolsError> {
        if let Some((batch, req, shell)) = resumed {
            let callback = BashCallback {
                runner,
                processes,
                cfg,
                guest: self,
                req: &req,
                cancel,
            };
            let result = {
                let write = host.gateway.lock().unwrap().write_lock();
                drop(write.lock().unwrap());
                callback.run_shell(host, Some(batch), shell, inner)
            };
            let result = host.observe_resumed_bash(&req.name, &req.args, result);
            stopped(cancel, self)?;
            self.reply(processes, cfg, &req, result)?;
        }
        loop {
            stopped(cancel, self)?;
            let Some(msg) = self.next(processes)? else {
                continue;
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
                Some("rpc_call") => {
                    let req: Request = serde_json::from_value(msg)?;
                    let callback =
                        matches!(req.name.as_str(), "bash" | "h.bash").then_some(BashCallback {
                            runner,
                            processes,
                            cfg,
                            guest: self,
                            req: &req,
                            cancel,
                        });
                    let result = host.call_tool_with_keeper(
                        &req.name,
                        req.args.clone(),
                        Some(inner.clone()),
                        callback,
                    );
                    stopped(cancel, self)?;
                    self.reply(processes, cfg, &req, result)?;
                }
                Some("exec_result") => {
                    return Ok(decode_exec_result(
                        &msg,
                        now_ms().saturating_sub(self.started_ms).max(0) as u64,
                        false,
                        self.pid,
                    ))
                }
                _ => (),
            }
        }
    }

    fn reply(
        &self,
        processes: &dyn KeeperProcesses,
        cfg: &Config,
        req: &Request,
        result: std::result::Result<Value, ToolsError>,
    ) -> std::result::Result<(), ToolsError> {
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
        send(processes, &self.id, &msg)
    }
}

pub(super) struct BashCallback<'a> {
    runner: &'a SessionToolRunner,
    processes: &'a dyn KeeperProcesses,
    cfg: &'a Config,
    guest: &'a Guest,
    req: &'a Request,
    cancel: &'a CancellationToken,
}

impl BashCallback<'_> {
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
        let (root, write, batch, background) = {
            let gw = host.gateway.lock().unwrap();
            (
                gw.workspace_root().to_owned(),
                gw.write_lock(),
                gw.hot_empty_batch(),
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
        self.run_shell(host, batch, shell, inner)
    }

    fn run_shell(
        &self,
        host: &SessionRunCodeHost,
        batch: Option<u64>,
        mut shell: KeeperBash,
        inner: &CancelToken,
    ) -> std::result::Result<Value, ToolsError> {
        // Only one hot handoff slot per session. Concurrent keepers must not
        // overwrite a parked callback; the others poll locally and block handoff.
        let mut slot = self.runner.keeper_run_code.lock().unwrap();
        if let Some(batch) = batch.filter(|_| slot.is_none()) {
            *slot = Some(ParkedBash {
                handoff: RunCodeHandoff {
                    cfg: self.cfg.clone(),
                    guest: self.guest.clone(),
                    batch,
                    req: self.req.clone(),
                    shell,
                    host: HostSnapshot::capture(host),
                },
                paused: false,
            });
            drop(slot);
            loop {
                let progress = {
                    let mut slot = self.runner.keeper_run_code.lock().unwrap();
                    let parked = slot.as_mut().unwrap();
                    if parked.paused {
                        false
                    } else {
                        let bash = &mut parked.handoff.shell;
                        match self.poll(bash, inner) {
                            Ok((progress, None)) => progress,
                            result => {
                                let saved = slot.take().unwrap();
                                drop(slot);
                                return self.finish_shell(host, saved.handoff.shell, result);
                            }
                        }
                    }
                };
                if !progress {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        drop(slot);
        loop {
            match self.poll(&mut shell, inner) {
                Ok((progress, None)) => {
                    if !progress {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                result => return self.finish_shell(host, shell, result),
            }
        }
    }

    fn poll(
        &self,
        shell: &mut KeeperBash,
        inner: &CancelToken,
    ) -> std::result::Result<
        (
            bool,
            Option<harness_tools::windows_process::ProcessTreeOutcome>,
        ),
        ToolsError,
    > {
        stopped(self.cancel, self.guest)?;
        Ok(shell.poll(self.processes, inner)?)
    }

    fn finish_shell(
        &self,
        host: &SessionRunCodeHost,
        shell: KeeperBash,
        result: std::result::Result<
            (
                bool,
                Option<harness_tools::windows_process::ProcessTreeOutcome>,
            ),
            ToolsError,
        >,
    ) -> std::result::Result<Value, ToolsError> {
        match result {
            Ok((_, Some(outcome))) => {
                let output = shell.render(outcome, &self.runner.jobs, &host.store);
                host.finish_keeper_bash(output, &self.req.name)
            }
            Err(e) => {
                shell.stop(self.processes);
                Err(e)
            }
            Ok((_, None)) => unreachable!("collector has not finished"),
        }
    }
}
