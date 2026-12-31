//! The keeper owns Node (including JS timers and promises). Only the serial RPC
//! driver moves: never replay JS, an acknowledged call, or a running shell.
use super::*;
use harness_process::keeper::KeeperProcesses;
use harness_tools::jobs::JobExecution;
use std::time::Duration;
use tool_dispatch::{RunCodeWorkerResult, Script, ScriptRun, ToolCall};

mod guest;
mod handoff;
mod programs;
mod shell;
#[cfg(test)]
mod tests;
mod waits;

use guest::{now_ms, stop_guest, stopped, Guest, Pause};
pub(super) use handoff::RunCodeHandoff;
use handoff::{Boundary, Config, Driver, HostSnapshot, HostWait, Request};
use programs::Program;
pub(super) use programs::RunCodeSlot;
pub(super) use shell::KeeperCallback;
use waits::Approval;

impl SessionToolRunner {
    pub(super) async fn start_keeper_run_code(
        &self,
        processes: Arc<dyn KeeperProcesses>,
        job: &crate::bridge_mcp::jobs::RunningJob,
        call: &ToolCall,
        script: Script,
    ) -> ToolExecResult {
        let cfg = Config {
            job: self.jobs.keeper_run_code_identity(&job.id).expect("managed run_code job"),
            features: call.features.clone(),
            policy: call.policy.clone(),
            output_cap: script.output_cap,
            squash: script.squash,
            hint: script.hint,
            timeout_ms: script.timeout_ms.unwrap_or(tool_dispatch::default_timeout().as_millis() as u64),
            lifetime_ms: self.api_child.is_some().then(|| tool_dispatch::kept_script_lifetime().as_millis() as u64),
            lease_ready: None,
        };
        let runner = self.clone();
        let output = job.progress.clone();
        let execution = job.execution.clone();
        let job_cancel = call.cancel.clone();
        let tokio = tokio::runtime::Handle::current();
        let work_cfg = cfg.clone();
        let joined = tokio::task::spawn_blocking(move || {
            runner.run_keeper_program(
                processes.as_ref(),
                &work_cfg,
                Start::New(script.code, execution),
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
        self.finish_run_code_tool(&call.id, cfg.output_cap, cfg.squash, &cfg.features, cfg.hint, joined)
    }

    pub(super) async fn adopt_keeper_run_code(
        &self,
        processes: Arc<dyn KeeperProcesses>,
        handoff: RunCodeHandoff,
    ) -> std::result::Result<(), String> {
        let mut cfg = handoff.cfg.clone();
        let lease_ready = handoff.holds_write_lease().then(|| Arc::new(tokio::sync::Notify::new()));
        cfg.lease_ready = lease_ready.clone();
        if let Driver::Saved { boundary: Boundary::Call(_, wait), .. } = &handoff.driver {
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
            let (jobs, calls) = (self.jobs.clone(), self.kept_calls.clone());
            let id = cfg.job.record.job_id.clone();
            let held = cfg.job.held.then(|| cfg.job.call_id.clone());
            let left = cfg.lifetime_deadline().saturating_sub(now_ms()).max(0) as u64;
            async move {
                crate::bridge_mcp::jobs::wait_run_code_watchdog(&jobs, &id, Duration::from_millis(left)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
                let message = "TIMEOUT: background run_code exceeded its original lifetime limit";
                if let Some(call) = held {
                    calls.publish(&call, &tool_dispatch::failed(message));
                }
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
                &cfg.job.call_id,
                cfg.output_cap,
                cfg.squash,
                &cfg.features,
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
            if cfg.job.held {
                runner.kept_calls.publish(&cfg.job.call_id, &result);
            }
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
            Start::New(code, execution) => {
                let stored = run_code_host::stored_values(&self.store, &self.session_id);
                (Guest::start(processes, cfg, &code, &stored, &cancel)?, None, None, Some(execution))
            }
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
                web: self.web_accounts(),
                jobs: self.bridge_job_registry(),
                readonly_tool_access: self.readonly_tool_access,
                managed_timeout_ms: Some(cfg.timeout_ms),
                images: saved.images,
                session_id: self.session_id.clone(),
                permission_session: self.permission_session().to_owned(),
                call_id: cfg.job.call_id.to_string(),
                policy: self.policy_id.clone(),
                job_execution: execution,
                pinned_policy: Some(cfg.policy.clone()),
                permissions: self.permissions.clone(),
                gateway: Arc::new(Mutex::new(gw)),
                browser: self.browser.clone(),
                store: self.store.clone(),
                window_server: self.window_server.clone(),
                tokio_handle: tokio,
                async_cancel: cancel.clone(),
                tracked_op_succeeded: saved.tracked,
                slump_outcomes: saved.slump,
                observations: self.observations.clone(),
                h_summary: saved.summary,
            };
            let active =
                host.job_execution.as_ref().map(|e| e.start_until(std::time::Instant::now() + guest.remaining()));
            let exec_res = guest.drive(self, processes, cfg, &mut host, &inner, &cancel, &output, boundary);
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
            run_code_host::add_changed_files(&mut hot_files, &report);
            Ok(ScriptRun {
                outcome: exec_res,
                report,
                tracked_op_succeeded: host.tracked_op_succeeded,
                slump_outcomes: host.slump_outcomes,
                images: host.images,
                h_summary: host.h_summary,
                hot_files,
            })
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
        Ok(run) => tool_dispatch::timed_out(&run.outcome),
        Err(ToolsError::RunCode { code, .. }) => code == "TIMEOUT",
        Err(_) => false,
    }
}
