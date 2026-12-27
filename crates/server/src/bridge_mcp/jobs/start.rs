//! Starts a shell or a script for a bridge. The call runs as a job from the start, so that it can go on in the background
//! when the model asks for it, when it takes longer than the model wants to wait, or when a steer or a hot switch comes.

use super::*;

/// How long a call stays in the foreground.
struct Wait {
    /// The model asked for the background at once.
    explicit: bool,
    budget: Duration,
    /// The time limit of the program itself, as the model gave it.
    timeout: Option<u64>,
}

/// Takes the fields about waiting out of the arguments. `Ok(None)`: the call runs in the foreground, without a job.
/// `jobs` says whether the turn can have jobs, and whether they would survive it.
fn parse_wait(
    name: &str,
    args: &mut Value,
    jobs: Option<bool>,
    auto_after: Duration,
) -> Result<Option<Wait>, &'static str> {
    let mut take = |field| args.as_object_mut().and_then(|args| args.remove(field));
    let (background, wait) = (take("background"), take("foreground_wait_ms"));
    let background = match background {
        None => None,
        Some(Value::Bool(on)) => Some(on),
        Some(_) => return Err("background must be a boolean"),
    };
    let budget = match &wait {
        None => auto_after,
        Some(ms) => match ms.as_u64().filter(|ms| (1..=MAX_FOREGROUND_WAIT_MS).contains(ms)) {
            Some(ms) => Duration::from_millis(ms),
            None => return Err("foreground_wait_ms must be between 1 and 600000"),
        },
    };
    // Models with strict schemas fill every field, so a wait arrives next to `background`. `false` repeats the default,
    // and `true` plus a wait means what the wait already does. A refusal made GPT try the same call again and again.
    let background = background.filter(|_| wait.is_none());
    let explicit = background == Some(true);
    let timeout = args["timeout_ms"].as_u64();
    let durable = jobs == Some(true);
    // A program that may take longer than the foreground allows becomes a job where that is possible.
    let too_long = name == "run_code" && timeout.is_some_and(|ms| ms > FRONT_RUN_CODE_MS);
    if jobs.is_none() || background == Some(false) && !(too_long && durable) {
        if explicit {
            return Err("Background jobs are unavailable for this turn; omit background and split the work into shorter foreground calls");
        }
        if too_long {
            args["timeout_ms"] = json!(FRONT_RUN_CODE_MS);
        }
        return Ok(None);
    }
    let in_range = timeout.is_some_and(|ms| (1..=BACKGROUND_MAX_MS).contains(&ms));
    if !args.is_object() || args.get("timeout_ms").is_some() && !in_range {
        return Err("timeout_ms must be between 1 and 86400000");
    }
    if (explicit || wait.is_some()) && !durable {
        return Err("Background jobs are unavailable without a durable session owner; use shorter foreground calls");
    }
    Ok(Some(Wait { explicit, budget, timeout }))
}

/// Registers the call as a job of its turn. It is a foreground job until it is promoted.
fn admit(
    turn: &TurnJobs,
    jobs: &JobRegistry,
    call_id: &CallId,
    name: &str,
    args: &Value,
    cancel: CancelToken,
) -> Result<JobId, &'static str> {
    let kind = if name == "bash" { JobKind::Exec } else { JobKind::RunCode };
    let summary = command_summary(name, args).unwrap_or_else(|| name.to_owned());
    let admit = || jobs.admit_bridge_call(kind, summary, cancel, &turn.run_id, call_id);
    let id = match &turn.input_control {
        Some(control) => control.admit(admit).ok_or("NOT_STARTED: run no longer admits foreground tools")?,
        None => admit(),
    };
    id.ok_or("Managed queue is full or this tool call is already active; tool was not started")
}

/// A call with `background: true` has to be a durable job before its program starts.
fn promote_at_once(jobs: &JobRegistry, id: &JobId) -> Result<(), &'static str> {
    match jobs.promote_with_reason(id, "explicit") {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(error) => eprintln!("could not persist bridge job {id}: {error}"),
    }
    jobs.finish_job(id, JobState::Failed, None, Vec::new(), None);
    Err("Could not register a durable background job; tool was not started")
}

/// A call that runs in the foreground.
struct Foreground<'a> {
    turn: &'a TurnJobs,
    jobs: &'a JobRegistry,
    id: &'a JobId,
    cancel: &'a CancellationToken,
    queue: &'a QueueWait,
    until: Instant,
    /// Whether a hot switch may detach the call: a keeper has to own its process or guest, so that it lives on.
    survives_switch: bool,
}

impl Foreground<'_> {
    /// Waits for the end of the call, or for a reason to go on without it. `Err` is that reason.
    async fn wait(&self, mut worker: tokio::task::JoinHandle<ToolExecResult>) -> Result<ToolExecResult, &'static str> {
        let ended = |outcome: Result<ToolExecResult, _>| outcome.unwrap_or_else(|_| failure("Tool worker failed"));
        // A steer can land while the tool is inside an approval or a write and cannot be handed off at that instant.
        // It is tried again, with the delay doubling up to half a second, while the end of the tool and the limit of
        // the wait are still watched.
        let mut refused: u32 = 0;
        let mut again = "user_steer";
        loop {
            let hot_drain = async {
                if !self.survives_switch || refused > 0 {
                    return std::future::pending::<()>().await;
                }
                self.jobs.hot_drain_started().await
            };
            let reason = tokio::select! {
                biased;
                outcome = &mut worker => return Ok(ended(outcome)),
                _ = hot_drain => "hot_update",
                _ = self.steer_or_next_attempt(refused) => if refused > 0 { again } else { "user_steer" },
                _ = tokio::time::sleep_until(self.until) => "foreground_timeout",
            };
            again = reason;
            if self.cancel.is_cancelled() || self.turn.parent.is_cancelled() {
                self.jobs.cancel_if_foreground(self.id);
            }
            match self.promote(reason) {
                Ok(true) => return Err(reason),
                Ok(false) if matches!(reason, "user_steer" | "hot_update") => refused += 1,
                refusal => {
                    if let Err(error) = refusal {
                        eprintln!("could not promote bridge job {}: {error}", self.id);
                    }
                    self.queue.promotion_failed.cancel();
                    return Ok(ended(worker.await));
                }
            }
        }
    }

    /// Returns when a steer arrives. After a refused promotion this is the delay before the next attempt.
    async fn steer_or_next_attempt(&self, refused: u32) {
        if refused > 0 {
            return tokio::time::sleep(Duration::from_millis((25u64 << refused.min(5)).min(500))).await;
        }
        let Some(control) = &self.turn.input_control else {
            return std::future::pending::<()>().await;
        };
        let mut events = control.subscribe();
        while !events.borrow_and_update().steer {
            if events.changed().await.is_err() {
                return;
            }
        }
    }

    fn promote(&self, reason: &'static str) -> Result<bool, harness_store::StoreError> {
        let promote = || self.jobs.promote_with_reason(self.id, reason);
        match self.turn.input_control.as_ref().filter(|_| reason == "user_steer") {
            Some(control) => control.promote(promote).unwrap_or(Ok(false)),
            None if reason == "user_steer" => Ok(false),
            None => promote(),
        }
    }
}

/// What the model gets in place of the result when the call goes on in the background.
fn receipt(
    turn: &TurnJobs,
    id: &JobId,
    reason: &str,
    started: Instant,
    progress: Option<String>,
    blocker: Option<String>,
) -> Value {
    let explicit = reason == "explicit";
    let timed_out = reason == "foreground_timeout";
    let mut receipt = json!({"job_id":id,"status":if explicit { "queued" } else { "running" }, "background":true,
    "promoted":!explicit, "timed_out":timed_out, "foreground_timed_out":timed_out,
    "detach_reason":reason,
    "origin_run_id":turn.run_id(), "elapsed_ms":started.elapsed().as_millis(),
    "output_summary":progress,
    "next":if woken_when_done(&turn.run_id) {
        "Do not wait for this job. Do other work, or end the turn if nothing else is left: the session is woken with the result when it finishes. job(action: status | cancel, job_id) checks or stops it."
    } else {
        "Use job(action: status | wait | cancel, job_id) to query, get text output, or cancel. Collect the result before you finish: a subagent is not woken by it."
    }});
    if reason == "hot_update" {
        receipt["hot_update"] = json!(true);
        receipt["reason"] = json!("The service is hot-updating. The job was moved to the background and keeps running; you will be notified when it finishes; job(action: status, job_id) checks on it.");
    }
    if let Some(blocker) = blocker.filter(|_| timed_out) {
        receipt["blocked_by"] = json!(blocker);
    }
    receipt
}

/// `None`: not a shell or script, or one that runs without a job. The flag is true when the call went on in the
/// background, so that the answer is a receipt; a call that ended in time has an ordinary result.
pub(crate) async fn dispatch(
    runner: Arc<dyn ToolRunner>,
    turn: Option<&TurnJobs>,
    call_id: &CallId,
    name: &str,
    args: &mut Value,
    cancel: CancellationToken,
    auto_after: Duration,
) -> Option<(ToolExecResult, bool)> {
    if !matches!(name, "bash" | "run_code") {
        return None;
    }
    let context = turn.zip(runner.bridge_job_registry());
    let durable = context.as_ref().map(|(_, jobs)| jobs.has_durable_owner());
    let wait = match parse_wait(name, args, durable, auto_after) {
        Ok(wait) => wait?,
        Err(reason) => return Some((failure(reason), false)),
    };
    let (turn, jobs) = context?;
    Some(match start(runner, turn, &jobs, call_id, name, args, cancel, wait).await {
        Ok(answer) => answer,
        Err(reason) => (failure(reason), false),
    })
}

#[allow(clippy::too_many_arguments)]
async fn start(
    runner: Arc<dyn ToolRunner>,
    turn: &TurnJobs,
    jobs: &JobRegistry,
    call_id: &CallId,
    name: &str,
    args: &Value,
    cancel: CancellationToken,
    wait: Wait,
) -> Result<(ToolExecResult, bool), &'static str> {
    if cancel.is_cancelled() || turn.parent.is_cancelled() {
        return Err("Turn cancelled");
    }
    let started = Instant::now();
    let token = CancellationToken::new();
    let execution = harness_tools::jobs::JobExecution::default();
    if args["squash_transaction"].as_bool() == Some(true) {
        execution.block_steer();
    }
    let job_cancel = CancelToken::new().with_job_execution(execution.clone());
    let linked = token.clone();
    job_cancel.register_abort_hook(move || linked.cancel());
    let id = admit(turn, jobs, call_id, name, args, job_cancel)?;
    if wait.explicit {
        if cancel.is_cancelled() || turn.parent.is_cancelled() {
            jobs.cancel_if_foreground(&id);
        }
        promote_at_once(jobs, &id)?;
    }

    let (progress, queue) = (harness_tools::jobs::JobOutputTail::default(), QueueWait::default());
    let context = RunningJob {
        queue: queue.clone(),
        id: id.clone(),
        origin: turn.run_id(),
        execution,
        progress: progress.clone(),
        full_output: Default::default(),
        exec_status: Default::default(),
    };
    let timeout = wait.timeout.unwrap_or(BACKGROUND_DEFAULT_MS);
    let mut args = args.clone();
    args["timeout_ms"] = json!(timeout);
    // The watchdog of a detached run_code: its own timeout plus twice the runner's outer grace, counted from the
    // moment the program begins. A program that never begins has the start limit on top.
    let watchdog = (name == "run_code").then(|| run_code_lifetime(timeout));
    let (call, tool, worker_token) = (call_id.clone(), name.to_owned(), token.clone());
    let program = async move { runner.execute(call, tool, args, worker_token).await };
    let stops = [cancel.clone(), turn.parent.clone()];
    let worker = spawn_worker(jobs.clone(), context, token, stops, watchdog, program, |_| {});

    let reason = if wait.explicit {
        "explicit"
    } else {
        let survives_switch = match name {
            "run_code" => jobs.keeper_for_promotable_run_code(&id).is_some(),
            _ => turn.keeper_bash_enabled && jobs.has_durable_owner(),
        };
        let until = started + wait.budget;
        let foreground = Foreground { turn, jobs, id: &id, cancel: &cancel, queue: &queue, until, survives_switch };
        match foreground.wait(worker).await {
            Ok(result) => return Ok((result, false)),
            Err(reason) => reason,
        }
    };
    let receipt = receipt(turn, &id, reason, started, progress.summary(), queue.blocker());
    Ok((ToolExecResult::ok_readonly(receipt.to_string()), true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_runs_as_near_to_its_fields_as_its_turn_allows() {
        let parse = |jobs, mut args: Value| {
            let wait = parse_wait("run_code", &mut args, jobs, Duration::from_secs(300));
            (wait.map(|wait| wait.map(|wait| (wait.explicit, wait.timeout))), args)
        };
        let long = 900_000;
        // Without jobs it stays in the foreground, and ends when that ends.
        for mut args in [
            json!({"foreground_wait_ms":5}),
            json!({"foreground_wait_ms":5, "background":true}),
            json!({"background":false}),
            json!({}),
        ] {
            args["timeout_ms"] = json!(long);
            assert_eq!(parse(None, args), (Ok(None), json!({"timeout_ms":FRONT_RUN_CODE_MS})));
        }
        assert!(parse(None, json!({"background":true})).0.unwrap_err().contains("unavailable for this turn"));

        // A job of its own is better than an early end, if the job outlives the turn.
        let args = json!({"background":false, "timeout_ms":long});
        assert_eq!(parse(Some(true), args.clone()).0, Ok(Some((false, Some(long)))));
        assert_eq!(parse(Some(false), args), (Ok(None), json!({"timeout_ms":FRONT_RUN_CODE_MS})));
        let short = json!({"background":false, "timeout_ms":5});
        assert_eq!(parse(Some(true), short), (Ok(None), json!({"timeout_ms":5})));
    }
}
