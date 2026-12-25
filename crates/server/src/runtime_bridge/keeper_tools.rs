//! Ownership transfer at the existing hot boundary; the keeper itself never parses this manifest.
use super::*;
use harness_process::keeper::KeeperProcesses;
use harness_tools::{
    browser::{BrowserHandoff, BrowserService, BrowserSession},
    daemon::{DaemonHandoff, DaemonManager},
    jobs::KeeperBashHandoff,
};
use std::time::Duration;

#[derive(Clone)]
pub(super) struct KeeperToolServices {
    process: Arc<dyn KeeperProcesses>,
    browser: BrowserService,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct KeeperToolHandoff {
    browser: BrowserHandoff,
    daemons: Vec<(String, DaemonHandoff)>,
    bash: Vec<(String, Vec<KeeperBashHandoff>)>,
    run_code: Vec<(String, keeper_run_code::RunCodeHandoff)>,
    /// Results whose call was frozen before it could take them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    finished_calls: Vec<(String, Vec<(CallId, ToolExecResult)>)>,
}

impl KeeperToolHandoff {
    /// Whether a frozen call of a child waits for one of these commands.
    pub(super) fn holds_calls(&self) -> bool {
        !self.finished_calls.is_empty()
            || self.bash.iter().any(|(_, jobs)| jobs.iter().any(KeeperBashHandoff::is_held))
            || self.run_code.iter().any(|(_, program)| program.is_held())
    }

    /// Commands may end while the tools are being detached. Call this once none of them settles here any more.
    pub(super) fn take_finished_calls(&mut self, service: &RuntimeService) {
        let sessions = service.hot_sessions().into_iter();
        let finished = sessions.map(|(sid, _, runner)| (sid, runner.kept_calls.finished()));
        self.finished_calls = finished.filter(|(_, calls)| !calls.is_empty()).collect();
    }
}

impl ProviderRegistry {
    /// Must be configured before either cold runtime recovery or hot adopter assembly.
    pub fn set_keeper_processes(&self, process: Arc<dyn KeeperProcesses>) -> std::io::Result<()> {
        let profile = harness_tools::browser::default_profile()
            .ok_or_else(|| std::io::Error::other("no browser profile directory"))?;
        let browser = BrowserService::new_with_keeper(profile, Duration::from_secs(300), Arc::clone(&process));
        *self.keeper_tools.lock().expect("keeper tools") = Some(KeeperToolServices { process, browser });
        Ok(())
    }

    pub fn set_background_on_session_end(&self, policy: harness_tools::BackgroundOnSessionEnd) {
        *self.background_on_session_end.lock().unwrap() = policy;
    }

    pub fn allow_background_breakaway(&self) {
        self.background_breakaway.store(true, Ordering::Release);
    }

    pub(super) fn configure_keeper_tool_runner(&self, runner: &mut SessionToolRunner) {
        runner.gateway.lock().expect("gateway").configure_background(
            *self.background_on_session_end.lock().unwrap(),
            self.background_breakaway.load(Ordering::Acquire),
        );
        let Some(keeper) = self.keeper_tools.lock().expect("keeper tools").clone() else {
            return;
        };
        runner.browser = keeper
            .browser
            .session_for(&runner.session_id, runner.browser.enabled())
            .with_root(Some(runner.workspace_root.clone()));
        let gateway = runner.gateway.lock().expect("gateway");
        let daemon_jobs = gateway.daemons().set_keeper(keeper.process);
        gateway.jobs().set_keeper_daemons(daemon_jobs);
    }

    pub(super) fn configure_keeper_bash(&self, runner: &SessionToolRunner) {
        if let Some(keeper) = self.keeper_tools.lock().expect("keeper tools").as_ref() {
            runner.jobs.set_keeper_processes(keeper.process.clone());
            runner.keeper_bash_enabled.store(true, Ordering::Release);
        }
    }

    pub(super) fn browser_tool_session(&self, sid: &str, enabled: bool, root: PathBuf) -> BrowserSession {
        let keeper = self.keeper_tools.lock().expect("keeper tools").clone();
        let session = match keeper {
            Some(keeper) => keeper.browser.session_for(sid, enabled),
            None => BrowserService::global().session(enabled),
        };
        session.with_root(Some(root))
    }
}

impl RuntimeService {
    /// Run only after admission closes and in-flight browser/daemon operations settle.
    pub fn detach_keeper_tools(&self) -> std::result::Result<Option<KeeperToolHandoff>, String> {
        let Some(keeper) = self.registry.keeper_tools.lock().expect("keeper tools").clone() else {
            return Ok(None);
        };
        let runners = self.hot_sessions();
        let mut daemons = Vec::new();
        let mut bash = Vec::new();
        let mut run_code = Vec::new();
        // Finish the CDP queue and disconnect the old brain before taking its daemon offsets.
        let browser = keeper.browser.detach_for_hot()?;
        for (sid, _, runner) in runners {
            let gateway = runner.gateway.lock().expect("gateway");
            if !gateway.daemons().list().is_empty() {
                let state = gateway.daemons().detach_for_handoff().map_err(|e| e.to_string())?;
                daemons.push((sid.clone(), state));
            }
            let jobs = runner.jobs.pause_keeper_bash();
            if !jobs.is_empty() {
                bash.push((sid.clone(), jobs));
            }
            for saved in runner.paused_keeper_programs() {
                run_code.push((sid.clone(), saved));
            }
        }
        for (child, waiting) in self.registry.waiting_daemons() {
            daemons.push((child, waiting.detach_for_handoff().map_err(|e| e.to_string())?));
        }
        Ok(Some(KeeperToolHandoff { browser, daemons, bash, run_code, finished_calls: Vec::new() }))
    }

    /// Before staging actors, bind their stable browser owner IDs without connecting to CDP.
    pub fn prepare_keeper_tools_before_go(&self, handoff: &KeeperToolHandoff) -> std::result::Result<(), String> {
        let keeper = self
            .registry
            .keeper_tools
            .lock()
            .expect("keeper tools")
            .clone()
            .ok_or_else(|| "keeper tools were not configured".to_owned())?;
        for (_, daemon) in &handoff.daemons {
            daemon.prepare(keeper.process.as_ref()).map_err(|e| e.to_string())?;
        }
        for (_, jobs) in &handoff.bash {
            for job in jobs {
                job.prepare(keeper.process.as_ref()).map_err(|e| e.to_string())?;
            }
        }
        for (_, program) in &handoff.run_code {
            program.prepare(keeper.process.as_ref()).map_err(|e| e.to_string())?;
        }
        handoff.browser.prepare(keeper.process.clone())?;
        keeper.browser.prepare_hot(&handoff.browser)
    }

    /// Resume CDP and the log watchers after GO; no process is spawned from this snapshot.
    /// One that cannot be resumed does not hold up the others; the error names every loss.
    pub async fn restore_keeper_tools_after_go(
        &self,
        handoff: KeeperToolHandoff,
        adopt_bash: bool,
    ) -> std::result::Result<(), String> {
        let keeper = self
            .registry
            .keeper_tools
            .lock()
            .expect("keeper tools")
            .clone()
            .ok_or_else(|| "keeper tools were not configured".to_owned())?;
        let mut lost = Vec::new();
        if let Err(error) = keeper.browser.restore_hot(handoff.browser) {
            lost.push(format!("browser: {error}"));
        }
        let runners: HashMap<_, _> = self.hot_sessions().into_iter().map(|(sid, _, runner)| (sid, runner)).collect();
        for (sid, state) in handoff.daemons {
            let restored = self
                .daemons_after_switch(&runners, &sid, &keeper)
                .and_then(|daemons| daemons.attach_after_go(state).map_err(|e| e.to_string()));
            if let Err(error) = restored {
                lost.push(format!("daemons of {sid}: {error}"));
            }
        }
        if adopt_bash {
            // Re-establish verification leases before another script can mutate the workspace.
            let mut programs = handoff.run_code;
            programs.sort_by_key(|(_, program)| !program.holds_write_lease());
            for (sid, program) in programs {
                let adopted = match self.keeper_handoff_runner(&runners, &sid) {
                    Ok(runner) => runner.adopt_keeper_run_code(keeper.process.clone(), program).await,
                    Err(error) => Err(error),
                };
                if let Err(error) = adopted {
                    lost.push(format!("run_code of {sid}: {error}"));
                }
            }
            for (sid, jobs) in handoff.bash {
                let adopted = self
                    .keeper_handoff_runner(&runners, &sid)
                    .and_then(|runner| jobs.into_iter().try_for_each(|job| runner.adopt_keeper_bash(job)));
                if let Err(error) = adopted {
                    lost.push(format!("bash of {sid}: {error}"));
                }
            }
            for (sid, calls) in handoff.finished_calls {
                if let Some(runner) = runners.get(&sid) {
                    calls.iter().for_each(|(call, result)| runner.kept_calls.publish(call, result));
                }
            }
            runners.values().for_each(|runner| runner.kept_calls.fail_lost(&runner.jobs));
        }
        if lost.is_empty() {
            Ok(())
        } else {
            Err(lost.join("; "))
        }
    }

    /// The daemons of a running session, or of a child that waits for an answer.
    fn daemons_after_switch(
        &self,
        runners: &HashMap<String, Arc<SessionToolRunner>>,
        sid: &str,
        keeper: &KeeperToolServices,
    ) -> std::result::Result<Arc<DaemonManager>, String> {
        if !runners.contains_key(sid) {
            // The switch was given up, and the child still waits here.
            if let Some(waiting) = self.registry.waiting_daemons().get(sid).cloned() {
                return Ok(waiting);
            }
            let stored = self.stored_session(sid).map_err(|e| e.to_string())?;
            if stored.child.is_some() {
                let daemons = Arc::new(DaemonManager::new(stored.workspace_root, Some(self.store.clone())));
                daemons.set_keeper(keeper.process.clone());
                daemons.attach_session(WorkspaceId::new(stored.workspace_id), SessionId::new(sid), None);
                self.registry.add_waiting_daemons(sid, Arc::clone(&daemons));
                return Ok(daemons);
            }
        }
        let runner = self.keeper_handoff_runner(runners, sid)?;
        let daemons = runner.gateway.lock().expect("gateway").share_daemons();
        Ok(daemons)
    }

    fn keeper_handoff_runner(
        &self,
        runners: &HashMap<String, Arc<SessionToolRunner>>,
        sid: &str,
    ) -> std::result::Result<Arc<SessionToolRunner>, String> {
        if let Some(runner) = runners.get(sid) {
            return Ok(runner.clone()); // includes the original child dispatch actor
        }
        self.ensure_session(sid).map_err(|e| e.to_string())?;
        Ok(self.sessions.lock().expect("sessions")[sid].session_tool_runner.clone())
    }
}

fn job_state(status: harness_tools::ExecStatus) -> harness_tools::JobState {
    match status {
        harness_tools::ExecStatus::Succeeded => harness_tools::JobState::Succeeded,
        harness_tools::ExecStatus::Failed => harness_tools::JobState::Failed,
        harness_tools::ExecStatus::TimedOut => harness_tools::JobState::TimedOut,
        harness_tools::ExecStatus::Cancelled => harness_tools::JobState::Cancelled,
    }
}

/// State and details of the card of a background shell. `value` is missing when the shell could not be collected.
fn adopted_shell_card(output: &str, value: Option<&Value>) -> (&'static str, Value) {
    match value {
        Some(value) => {
            let (shown, cut) = tool_dispatch::card_output(output);
            let display = tool_display::build_tool_display("bash", value);
            ("completed", json!({"output": shown, "output_truncated": cut, "display": display}))
        }
        None => {
            let display = tool_display::build_tool_error_display("bash", output);
            ("failed", json!({"error": output, "display": display}))
        }
    }
}

impl SessionToolRunner {
    fn adopt_keeper_bash(&self, saved: KeeperBashHandoff) -> std::result::Result<(), String> {
        // Already-spawned keeper processes can be restored concurrently (e.g. a background bash
        // plus a promoted foreground bash in the same session); hold the background_shell slot
        // best-effort so new queued background shells still serialize without rejecting extra
        // handed-off jobs.
        let execution = self.background_shell.clone().try_lock_owned().ok();
        let job = self.jobs.adopt_keeper_bash(saved);
        let runner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _execution = execution;
            let collected = job.collect(&runner.jobs, &runner.store).map(|mut result| {
                runner.gateway.lock().expect("gateway").finish_bash(&mut result);
                result
            });
            let (state, exit) = match &collected {
                Ok(result) => (job_state(result.status), result.exit_code),
                Err(_) => (harness_tools::JobState::Failed, None),
            };
            let done = collected.map(|result| serde_json::to_value(&result).expect("serializable bash result"));
            let output = match &done {
                Ok(value) => value.to_string(),
                Err(error) => error.to_string(),
            };
            if let Some(call) = &job.held_call {
                let result = runner.adopted_shell_result(call, &job.command, done);
                runner.kept_calls.publish(call, &result);
            } else if let Some(call) = &job.call_id {
                let (shown_state, card) = adopted_shell_card(&output, done.as_ref().ok());
                runner.tool_card(call, "bash", "exec", shown_state, card);
            }
            runner.jobs.finish_job_with_result(&job.id, state, exit, vec![], None, Some(output), 0);
        });
        Ok(())
    }
}
