//! `bash` and `run_code` of a Claude child. Each call runs as a job of its own, in a process that the keeper owns. When a
//! hot switch freezes the call, the job goes on, the next process takes it over, and the call finds the result here when
//! it is sent again.

use super::*;
use crate::bridge_mcp::jobs::{self, RunningJob};
use harness_tools::JobKind;
use tokio::sync::watch;

const LOST: &str = "MCP_OUTCOME_UNKNOWN: the service was updated while this call ran, and its result is lost. It was not run again: check what it did before you repeat it";

/// The calls that have not returned yet, each with its result once that is there.
#[derive(Clone, Default)]
pub(in crate::runtime_bridge) struct KeptCalls(Arc<Mutex<HashMap<CallId, watch::Sender<Option<ToolExecResult>>>>>);

impl KeptCalls {
    /// `false`: the call is known, so it must not run again.
    fn open(&self, call: &CallId) -> bool {
        let mut calls = self.0.lock().expect("kept calls");
        let new = !calls.contains_key(call);
        if new {
            calls.insert(call.clone(), watch::channel(None).0);
        }
        new
    }

    fn close(&self, call: &CallId) {
        self.0.lock().expect("kept calls").remove(call);
    }

    /// The first result counts.
    pub fn publish(&self, call: &CallId, result: &ToolExecResult) {
        if let Some(slot) = self.0.lock().expect("kept calls").get(call) {
            slot.send_if_modified(|kept| {
                let first = kept.is_none();
                if first {
                    *kept = Some(result.clone());
                }
                first
            });
        }
    }

    async fn result(&self, call: &CallId) -> ToolExecResult {
        let slot = self.0.lock().expect("kept calls").get(call).map(watch::Sender::subscribe);
        let Some(mut slot) = slot else { return failed(LOST) };
        let result = slot.wait_for(Option::is_some).await.ok().and_then(|kept| kept.clone());
        result.unwrap_or_else(|| failed(LOST))
    }

    /// Results that no call has taken, because it was frozen before.
    pub fn finished(&self) -> Vec<(CallId, ToolExecResult)> {
        let calls = self.0.lock().expect("kept calls");
        calls.iter().filter_map(|(call, slot)| Some((call.clone(), slot.borrow().clone()?))).collect()
    }

    /// Answers the calls that have neither a job nor a result: they would wait for ever.
    pub fn fail_lost(&self, jobs: &harness_tools::JobRegistry) {
        let open: Vec<CallId> = self.0.lock().expect("kept calls").keys().cloned().collect();
        for call in open.iter().filter(|call| !jobs.has_call(call)) {
            self.publish(call, &failed(LOST));
        }
    }
}

impl SessionToolRunner {
    /// Only the calls of a Claude child can be frozen. A member of a team notes receipts while its shell runs, and
    /// cannot be handed over at all.
    pub(in crate::runtime_bridge) fn keeps_calls_of(&self, tool: &str) -> bool {
        matches!(tool, "bash" | "run_code")
            && self.team_job.is_none()
            && self.api_child.as_ref().is_some_and(|child| child.claude.is_some())
            && self.keeper_bash_enabled.load(Ordering::Acquire)
    }

    /// Runs the call, or waits for the result of the same call when it runs already.
    pub(super) fn run_kept(
        &self,
        run: &RunId,
        call: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let (runner, run) = (self.clone(), run.clone());
        Box::pin(async move {
            let calls = &runner.kept_calls;
            if calls.open(&call) && !runner.start_kept(&run, &call, name, input, &cancel) {
                calls.close(&call);
                return failed("Managed queue is full or this tool call is already active; tool was not started");
            }
            let result = calls.result(&call);
            tokio::pin!(result);
            let stop = async {
                cancel.cancelled().await;
                // After a switch the job may come later than the call.
                loop {
                    runner.jobs.cancel_call(&call);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            let result = tokio::select! { biased;
                result = &mut result => result,
                () = stop => unreachable!(),
            };
            calls.close(&call);
            result
        })
    }

    /// The job belongs to the call, not to whoever waits for it: a frozen call drops its waiter.
    fn start_kept(&self, run: &RunId, call: &CallId, name: String, input: Value, cancel: &CancellationToken) -> bool {
        let token = CancellationToken::new();
        let execution = harness_tools::jobs::JobExecution::default();
        let job_cancel = CancelToken::new().with_job_execution(execution.clone());
        let linked = token.clone();
        job_cancel.register_abort_hook(move || linked.cancel());
        let script = name == "run_code";
        let kind = if script { JobKind::RunCode } else { JobKind::Exec };
        let summary = crate::bridge_mcp::command_summary(&name, &input).unwrap_or_else(|| name.clone());
        let Some(id) = self.jobs.admit_bridge_call(kind, summary, job_cancel, run.as_str(), call) else {
            return false;
        };
        let job = RunningJob {
            queue: Default::default(),
            id,
            origin: run.clone(),
            execution,
            progress: Default::default(),
            full_output: Default::default(),
            exec_status: Default::default(),
        };
        let (runner, worker_call, worker_token) = (self.clone(), call.clone(), token.clone());
        let (calls, call) = (self.kept_calls.clone(), call.clone());
        jobs::spawn_worker(
            self.jobs.clone(),
            job,
            token,
            [cancel.clone(), cancel.clone()],
            script.then(kept_script_lifetime),
            async move { runner.execute_checked(worker_call, name, input, worker_token).await },
            move |result| calls.publish(&call, result),
        );
        true
    }

    /// Freezes a running call for a hot switch. `None`: it is not kept here, or its job cannot change hands right now.
    pub(super) fn hold_kept_call(&self, call: &CallId) -> Option<Value> {
        if !self.kept_calls.0.lock().expect("kept calls").contains_key(call) {
            return None;
        }
        let job = self.jobs.hold_call(call)?;
        Some(json!({"kind": KEPT_WAIT, "job_id": job}))
    }

    pub(super) fn expect_kept_call(&self, call: &CallId) {
        self.kept_calls.open(call);
    }

    /// The jobs that must end before a hot switch. A running command of a child need not: its call can be frozen.
    pub(in crate::runtime_bridge) fn hot_job_blockers(&self) -> Vec<(harness_types::JobId, JobKind)> {
        let mut blockers = self.jobs.hot_job_blockers_except(&self.keeper_programs(false));
        if self.keeps_calls_of("bash") {
            blockers.retain(|(job, _)| !self.jobs.can_hold(job));
        }
        blockers
    }
}

/// The kind of wait that a frozen call leaves in the hand-over.
pub(in crate::runtime_bridge) const KEPT_WAIT: &str = "child_job";

/// Ends a script that got stuck. The timeout of the script itself starts with the script, not with the call, which may
/// wait for an approval first.
pub(in crate::runtime_bridge) fn kept_script_lifetime() -> Duration {
    jobs::run_code_lifetime(jobs::BACKGROUND_DEFAULT_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_call_whose_job_is_lost_gets_an_answer() {
        let (calls, jobs) = (KeptCalls::default(), harness_tools::JobRegistry::new(None));
        let (lost, done) = (CallId::new("lost"), CallId::new("done"));
        assert!(calls.open(&lost) && calls.open(&done));
        assert!(!calls.open(&lost), "a call that is sent again must not start again");
        calls.publish(&done, &ToolExecResult::ok_readonly("result"));
        calls.fail_lost(&jobs);
        assert_eq!(calls.result(&done).await.output, "result");
        let answer = calls.result(&lost).await;
        assert!(answer.is_error && answer.output.starts_with("MCP_OUTCOME_UNKNOWN"), "{}", answer.output);
        calls.close(&done);
        assert_eq!(calls.finished().len(), 1);
    }
}
