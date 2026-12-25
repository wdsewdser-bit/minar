//! Native MCP background jobs share the session's existing JobRegistry and completion queue.
mod keeper_wait;
use super::*;
use harness_tools::{CancelToken, JobKind, JobRegistry, JobState};
use harness_types::JobId;
use harness_types::RunId;
use std::time::Duration;
use tokio::time::Instant;

const FRONT_RUN_CODE_MS: u64 = 600_000;
const MAX_FOREGROUND_WAIT_MS: u64 = 600_000;
const DEFAULT_JOB_WAIT_MS: u64 = 30_000;
const MAX_JOB_WAIT_MS: u64 = 600_000;
/// A finished job wakes a main session, so a longer wait would only hold its turn open. A child
/// session gives its report when its turn ends and cannot be woken; it keeps the full budget.
const MAX_WOKEN_SESSION_WAIT_MS: u64 = 60_000;
const END_TURN_NEXT: &str = "The job is still running. Do not wait for it again: do other work, or end the turn now. The session is woken with the result as soon as the job finishes.";

/// Takes a session or run ID; a run ID starts with its session ID.
pub(crate) fn woken_when_done(id: &str) -> bool {
    !id.contains("-subagent-")
}
pub(super) const HOT_UPDATE_REASON: &str = "The wait ended early because the service is hot-updating. The job is still running and was not cancelled; call wait again to keep waiting.";
pub(crate) const BACKGROUND_DEFAULT_MS: u64 = 2 * 60 * 60 * 1000;
const BACKGROUND_MAX_MS: u64 = 24 * 60 * 60 * 1000;

/// How long a script may take to begin.
pub(crate) fn run_code_start_limit() -> Duration {
    harness_tools::run_code::RunCodeConfig::default().startup_timeout
}

/// The time of a script that has begun. The runner's own limit acts first.
pub(crate) fn run_code_lifetime(timeout_ms: u64) -> Duration {
    Duration::from_millis(timeout_ms) + 2 * harness_tools::run_code::RunCodeConfig::default().extra_grace_timeout
}

pub(crate) async fn wait_run_code_watchdog(jobs: &JobRegistry, id: &JobId, limit: Duration) {
    // A paused or advanced Tokio clock must not expire the wall-clock budget early.
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let mut backoff_ms = 20u64;
    while !jobs.claim_run_code_timeout(id) {
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms = (backoff_ms.saturating_mul(2)).min(250);
    }
}

// The slot can change hands while a call is queued. Read its current owner
// at timeout, not a snapshot taken when joining the queue.
pub(crate) type LaneOwner = Arc<Mutex<String>>;

#[derive(Clone, Default)]
pub(crate) struct QueueWait {
    pub(crate) waiting_on: Arc<Mutex<Option<LaneOwner>>>,
    pub(crate) promotion_failed: CancellationToken,
}

impl QueueWait {
    pub(crate) fn blocker(&self) -> Option<String> {
        self.waiting_on.lock().unwrap().as_ref().map(|owner| owner.lock().unwrap().clone())
    }
}

#[derive(Clone)]
pub(crate) struct RunningJob {
    pub(crate) queue: QueueWait,
    pub(crate) id: JobId,
    pub(crate) origin: RunId,
    pub(crate) execution: harness_tools::jobs::JobExecution,
    pub(crate) progress: harness_tools::jobs::JobOutputTail,
    pub(crate) full_output: Arc<Mutex<Option<String>>>,
    pub(crate) exec_status: Arc<Mutex<Option<(harness_tools::ExecStatus, Option<i32>)>>>,
}

tokio::task_local! { pub(crate) static RUNNING_JOB: RunningJob; }

pub(crate) struct TurnJobs {
    run_id: String,
    parent: CancellationToken,
    pub(super) input_control: Option<Arc<harness_runtime::TurnInputControl>>,
    pub(super) keeper_bash_enabled: bool,
}

impl TurnJobs {
    pub(crate) fn new(run_id: String, parent: &CancellationToken) -> Self {
        Self { run_id, parent: parent.clone(), input_control: None, keeper_bash_enabled: false }
    }

    pub(crate) fn with_input_control(mut self, input_control: Option<Arc<harness_runtime::TurnInputControl>>) -> Self {
        self.input_control = input_control;
        self
    }

    pub(crate) fn with_keeper_bash(mut self, enabled: bool) -> Self {
        self.keeper_bash_enabled = enabled;
        self
    }

    pub(super) fn run_id(&self) -> RunId {
        RunId::new(&self.run_id)
    }

    pub(super) fn stop_provider_step(&self) {
        self.parent.cancel();
    }
}

pub(crate) fn auto_background_after() -> Duration {
    let ms = std::env::var("HARNESS_AUTO_BACKGROUND_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|ms| (1..=600_000).contains(ms))
        .unwrap_or(300_000);
    Duration::from_millis(ms)
}

/// The MCP catalog uses inputSchema; native providers use parameters.
pub(crate) fn extend_catalog(tools: &mut Vec<Value>, parameters_key: &str) {
    for schema in tools.iter_mut().filter(|t| matches!(t["name"].as_str(), Some("bash" | "run_code"))) {
        let is_code = schema["name"] == "run_code";
        let props = &mut schema[parameters_key]["properties"];
        props["background"] = json!({"type":"boolean","description":"true: return a durable job ID without waiting for execution; when it finishes, the session is woken with the result, so end the turn instead of waiting if nothing else is left to do. false: stay foreground until completion or hard timeout. Omit: allow promotion after the foreground wait budget. Cannot combine with foreground_wait_ms."});
        props["foreground_wait_ms"] = json!({"type":"integer","minimum":1,"maximum":MAX_FOREGROUND_WAIT_MS,"description":"Soft foreground wait in milliseconds from admission, including queue/permission time (default: server automatic threshold, normally 300000). On expiry the same execution continues as a background job. For a 30-second wait set 30000 here, not in timeout_ms. Cannot combine with background."});
        props["timeout_ms"]["maximum"] = json!(BACKGROUND_MAX_MS);
        if is_code {
            props["timeout_ms"]["description"] = json!("Hard whole-program watchdog in milliseconds (terminates execution, not a foreground wait). Default: 7200000 with automatic or explicit backgrounding. Strict foreground (background:false): default 30000, maximum 600000.");
        } else {
            props["timeout_ms"]["description"] = json!("Hard command watchdog in milliseconds (terminates execution, not a foreground wait). Default: 7200000 with automatic or explicit backgrounding, 30000 in strict foreground (background:false).");
        }
    }
    if !tools.iter().any(|tool| tool["name"] == "job") {
        let mut schema = job_schema();
        if parameters_key != "parameters" {
            let parameters = schema.as_object_mut().unwrap().remove("parameters").unwrap();
            schema[parameters_key] = parameters;
        }
        tools.push(schema);
    }
}

pub(crate) fn job_schema() -> Value {
    json!({"name":"job","description":"Read status, briefly wait for text output, or cancel a background bash/run_code job in this session. Do not wait for a long job: the session is woken with the result when it finishes, so do other work or end the turn. Only a subagent, which cannot be woken, waits for its jobs. A keeper-backed h.daemon_start also returns a job_id for status/wait (exit status only; h.daemon_logs for logs). Run_code images and turn-control metadata are not included.","parameters":{"type":"object","properties":{"job_id":{"type":"string"},"action":{"enum":["status","wait","cancel"],"type":"string"},"wait_ms":{"type":"integer","minimum":1,"maximum":MAX_JOB_WAIT_MS,"description":"Only for wait (default 30000 ms; at most 60000 takes effect outside subagents). Return current status when this waiting budget expires; does not stop the job."}},"required":["action","job_id"],"additionalProperties":false}})
}

pub(crate) fn failure(msg: &str) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(msg) }
}

fn durable_control(store: Option<&harness_store::Store>, sid: &str, id: &JobId, action: &str) -> ToolExecResult {
    let Some(store) = store else {
        return failure("Unknown background job in this session");
    };
    let data = store.read_with(|c| {
        let mut q=c.prepare("SELECT result_json FROM job WHERE id=?1 AND session_id=?2 AND json_extract(spec_json,'$.bridge_background')=1")?;
        let mut rows=q.query((id.as_str(), sid))?;
        Ok(rows.next()?.map(|r| r.get::<_,String>(0)).transpose()?)
    }).ok().flatten().and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let Some(mut data) = data else {
        return failure("Unknown background job in this session");
    };
    if action == "cancel" {
        return ToolExecResult::ok_readonly(json!({"job_id":id,"cancellation_requested":false}).to_string());
    }
    // A finished job's status carries what its notice would say; wait adds the output.
    result_was_read(Some(store), sid, id);
    if data.get("job").is_none() {
        data["job"] = json!({"job_id":id,"kind":data["job_kind"],"state":data["status"],"command":data["command"]});
    }
    data["output"] = if action == "wait" {
        json!(data["output_refs"][0]["blake3"]
            .as_str()
            .and_then(|hash| store.get_blob(hash).ok().flatten())
            .map(|b| String::from_utf8_lossy(&b).into_owned()))
    } else {
        Value::Null
    };
    if let Some(output) = data["output"].as_str() {
        data["output"] = json!(job_model_output(output));
    }
    ToolExecResult::ok_readonly(data.to_string())
}

fn job_model_output(text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if value.get("stdout").is_some() && value.get("stderr").is_some() {
            return harness_tools::output_limit::bash_model_output(text);
        }
    }
    text.to_owned()
}

/// The model now knows how this job ended, so its finished-job notice must not cut the running turn short.
/// A job that changed files still gets its notice once the session is idle, where the turn checkpoints the changes.
fn result_was_read(store: Option<&harness_store::Store>, sid: &str, id: &JobId) {
    mark_result_read(store, sid, &format!("notif-job-{id}"), "job.bridge");
}

fn mark_result_read(store: Option<&harness_store::Store>, sid: &str, notice: &str, kind: &'static str) {
    let Some(store) = store else {
        return;
    };
    let (sid, notice) = (sid.to_owned(), notice.to_owned());
    if let Err(error) = store.write_with(move |tx, _| {
        tx.execute(
            "UPDATE job_notification SET payload=json_set(payload,'$.result_read',json('true'))
            WHERE id=?1 AND session_id=?2 AND kind=?3 AND delivered_at IS NULL",
            (&notice, &sid, kind),
        )?;
        Ok(())
    }) {
        eprintln!("could not mark the notice of a read {kind} result: {error}");
    }
}

#[cfg(test)]
pub(crate) async fn control(
    store: Option<&harness_store::Store>,
    sid: &str,
    jobs: &JobRegistry,
    args: &Value,
    cancel: CancellationToken,
) -> ToolExecResult {
    control_in_turn(store, sid, jobs, args, cancel, None).await
}

#[cfg(test)]
pub(crate) async fn control_in_turn(
    store: Option<&harness_store::Store>,
    sid: &str,
    jobs: &JobRegistry,
    args: &Value,
    cancel: CancellationToken,
    input: Option<&harness_runtime::TurnInputControl>,
) -> ToolExecResult {
    control_keyed_in_turn(store, sid, jobs, args, cancel, input, None).await
}

/// `input` is the running turn's input control: a wait ends early once the user sends a message, the job keeps running.
pub(crate) async fn control_keyed_in_turn(
    store: Option<&harness_store::Store>,
    sid: &str,
    jobs: &JobRegistry,
    args: &Value,
    cancel: CancellationToken,
    input: Option<&harness_runtime::TurnInputControl>,
    call: Option<&CallId>,
) -> ToolExecResult {
    let Some(id) = args["job_id"].as_str().map(JobId::new) else {
        return failure("job_id is required");
    };
    let action = args["action"].as_str().unwrap_or("");
    if !matches!(action, "status" | "wait" | "cancel") {
        return failure("Use action status, wait, or cancel");
    }
    let deadline = if let Some(value) = args.get("wait_ms") {
        let Some(ms) = value.as_u64().filter(|ms| action == "wait" && (1..=MAX_JOB_WAIT_MS).contains(ms)) else {
            return failure("wait_ms is only valid for wait and must be between 1 and 600000");
        };
        let ms = if woken_when_done(sid) { ms.min(MAX_WOKEN_SESSION_WAIT_MS) } else { ms };
        Some(Instant::now() + Duration::from_millis(ms))
    } else {
        (action == "wait").then(|| Instant::now() + Duration::from_millis(DEFAULT_JOB_WAIT_MS))
    };
    if id.as_str().starts_with("notif-daemon-") && jobs.supports_keeper_jobs() {
        let mut args = args.clone();
        if woken_when_done(sid) {
            if let Some(ms) = args["wait_ms"].as_u64() {
                args["wait_ms"] = json!(ms.min(MAX_WOKEN_SESSION_WAIT_MS));
            }
        }
        return keeper_wait::control(store, sid, jobs, &args, cancel, input, call).await;
    }
    if !jobs.owns_session(sid) || !jobs.is_bridge_background(&id) {
        return durable_control(store, sid, &id, action);
    }
    if action == "cancel" {
        return ToolExecResult::ok_readonly(json!({"job_id":id,"cancellation_requested":jobs.cancel(&id)}).to_string());
    }
    let mut updates = jobs.subscribe();
    let user_input = async {
        match input {
            Some(control) => control.user_input_arrived().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(user_input);
    loop {
        // A job may be evicted after the initial lookup, including while wait is asleep.
        if action == "status" {
            return match jobs.get(&id) {
                Some(record) => {
                    if jobs.is_settled(&id) {
                        result_was_read(store, sid, &id);
                    }
                    ToolExecResult::ok_readonly(json!({"job":record,"output":null}).to_string())
                }
                None => durable_control(store, sid, &id, action),
            };
        }
        if jobs.is_settled(&id) {
            return match jobs.result(&id) {
                Some((record, output)) => {
                    result_was_read(store, sid, &id);
                    ToolExecResult::ok_readonly(
                        json!({"job":record,"output":output.as_deref().map(job_model_output)}).to_string(),
                    )
                }
                None => durable_control(store, sid, &id, action),
            };
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return failure("Turn cancelled"),
            _ = jobs.hot_drain_started() => {
                if jobs.is_settled(&id) { continue; }
                return match jobs.get(&id) {
                    Some(record) => ToolExecResult::ok_readonly(json!({"job":record,"output":null,"wait_interrupted":true,"hot_update":true,
                        "reason":HOT_UPDATE_REASON}).to_string()),
                    None => durable_control(store, sid, &id, action),
                };
            },
            _ = &mut user_input => {
                if jobs.is_settled(&id) { continue; }
                return match jobs.get(&id) {
                    Some(record) => ToolExecResult::ok_readonly(json!({"job":record,"output":null,"wait_interrupted":true,
                        "reason":"A new input is waiting. The job is still running and will report when it finishes."}).to_string()),
                    None => durable_control(store, sid, &id, action),
                };
            },
            _ = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                // Settlement wins if it completed while the wait timer was waking up.
                if jobs.is_settled(&id) { continue; }
                return match jobs.get(&id) {
                    Some(record) => {
                        let mut value = json!({"job":record,"output":null,"wait_timed_out":true});
                        if woken_when_done(sid) { value["next"] = json!(END_TURN_NEXT); }
                        ToolExecResult::ok_readonly(value.to_string())
                    }
                    None => durable_control(store, sid, &id, action),
                };
            },
            _ = updates.changed() => {},
        }
    }
}

/// Runs a call as the job it was admitted as, and settles the job with the result. `publish` gets the result before
/// that, so whoever looks finds the job or its result. A cancelled turn stops the job as long as it is in the foreground.
pub(crate) fn spawn_worker(
    jobs: JobRegistry,
    context: RunningJob,
    token: CancellationToken,
    [native_cancel, origin_cancel]: [CancellationToken; 2],
    watchdog: Option<Duration>,
    execution: impl std::future::Future<Output = ToolExecResult> + Send + 'static,
    publish: impl FnOnce(&ToolExecResult) + Send + 'static,
) -> tokio::task::JoinHandle<ToolExecResult> {
    let id = context.id.clone();
    let (full_output, exec_status) = (context.full_output.clone(), context.exec_status.clone());
    let program = context.execution.clone();
    let queued = std::time::Instant::now();
    tokio::spawn(async move {
        let mut execution = tokio::spawn(RUNNING_JOB.scope(context, execution));
        let expired = async {
            let Some(limit) = watchdog else { return std::future::pending::<()>().await };
            while !program.has_begun() && queued.elapsed() < run_code_start_limit() {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            wait_run_code_watchdog(&jobs, &id, limit).await;
        };
        let joined = tokio::select! {
            biased;
            result = &mut execution => result,
            _ = expired => {
                let message = if program.has_begun() {
                    format!("TIMEOUT: background run_code exceeded its {}ms lifetime limit and was terminated",
                        watchdog.map_or(0, |limit| limit.as_millis()))
                } else {
                    harness_tools::run_code::runner_not_started(queued.elapsed()).to_string()
                };
                token.cancel();
                if tokio::time::timeout(Duration::from_secs(5), &mut execution).await.is_err() { execution.abort(); }
                let result = failure(&message);
                publish(&result);
                jobs.finish_job_with_result(&id, JobState::TimedOut, None, Vec::new(),
                    Some(json!({"reason": message})), Some(message), 0);
                return result;
            }
            _ = native_cancel.cancelled() => { jobs.cancel_if_foreground(&id); execution.await },
            _ = origin_cancel.cancelled() => { jobs.cancel_if_foreground(&id); execution.await },
        };
        let result = joined.unwrap_or_else(|_| failure("Tool worker failed"));
        use harness_tools::ExecStatus;
        let (state, exit) = match *exec_status.lock().unwrap() {
            Some((status, exit)) => (
                match status {
                    ExecStatus::Succeeded => JobState::Succeeded,
                    ExecStatus::Failed => JobState::Failed,
                    ExecStatus::TimedOut => JobState::TimedOut,
                    ExecStatus::Cancelled => JobState::Cancelled,
                },
                exit,
            ),
            None => (
                if token.is_cancelled() {
                    JobState::Cancelled
                } else if result.is_error {
                    JobState::Failed
                } else {
                    JobState::Succeeded
                },
                None,
            ),
        };
        let output = full_output.lock().unwrap().take().unwrap_or_else(|| result.output.clone());
        publish(&result);
        jobs.finish_job_with_result(&id, state, exit, Vec::new(), None, Some(output), result.applied_file_changes);
        result
    })
}

/// Returns (result, handled_as_job). A finished automatic candidate is still a normal tool result.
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
    let background = args.as_object_mut().and_then(|a| a.remove("background"));
    let fail = |msg| Some((failure(msg), false));
    if background.as_ref().is_some_and(|v| !v.is_boolean()) {
        return fail("background must be a boolean");
    }
    let wait = args.as_object_mut().and_then(|a| a.remove("foreground_wait_ms"));
    // Strict-schema models fill every optional field, so a wait budget arrives next to `background`.
    // `false` restates the default, and `true` plus a wait means "wait this long, then keep it in the
    // background" — exactly what the wait budget already does. Refusing it looped GPT turns to failure.
    let background =
        if wait.is_some() && background.as_ref().is_some_and(Value::is_boolean) { None } else { background };
    let wait_budget = match wait {
        Some(ref value) => match value.as_u64().filter(|ms| (1..=MAX_FOREGROUND_WAIT_MS).contains(ms)) {
            Some(ms) => Duration::from_millis(ms),
            None => return fail("foreground_wait_ms must be between 1 and 600000"),
        },
        None => auto_after,
    };
    let timeout = args["timeout_ms"].as_u64();
    let explicit_bg = background == Some(Value::Bool(true));
    let context = turn.zip(runner.bridge_job_registry());
    let can_background = context.as_ref().is_some_and(|(_, jobs)| jobs.has_durable_owner());
    if background == Some(Value::Bool(false)) || context.is_none() {
        if explicit_bg || wait.is_some() {
            return fail("Background jobs are unavailable for this turn; omit background and foreground_wait_ms and split the work into shorter foreground calls");
        }
        if name == "run_code" && timeout.is_some_and(|t| t > FRONT_RUN_CODE_MS) {
            return fail(if can_background {
                "Foreground run_code exceeds 600000 ms; set background:true and read its output when it finishes, or shorten the call"
            } else {
                "Foreground run_code exceeds 600000 ms; set timeout_ms to at most 600000 and split the work into shorter calls"
            });
        }
        return None;
    }
    if !args.is_object()
        || args.get("timeout_ms").is_some() && !timeout.is_some_and(|t| (1..=BACKGROUND_MAX_MS).contains(&t))
    {
        return fail("timeout_ms must be between 1 and 86400000");
    }
    let (turn, jobs) = context.unwrap();
    if (explicit_bg || wait.is_some()) && !can_background {
        return fail("Background jobs are unavailable without a durable session owner; use shorter foreground calls");
    }
    if cancel.is_cancelled() || turn.parent.is_cancelled() {
        return fail("Turn cancelled");
    }
    let token = CancellationToken::new();
    let execution = harness_tools::jobs::JobExecution::default();
    let job_cancel = CancelToken::new().with_job_execution(execution.clone());
    let linked = token.clone();
    job_cancel.register_abort_hook(move || linked.cancel());
    let started = Instant::now();
    if args["squash_transaction"].as_bool() == Some(true) {
        execution.block_steer();
    }
    let admit = || {
        jobs.admit_bridge_call(
            if name == "bash" { JobKind::Exec } else { JobKind::RunCode },
            command_summary(name, args).unwrap_or_else(|| name.to_owned()),
            job_cancel,
            &turn.run_id,
            call_id,
        )
    };
    let id = match &turn.input_control {
        Some(control) => match control.admit(admit) {
            Some(id) => id,
            None => return fail("NOT_STARTED: run no longer admits foreground tools"),
        },
        None => admit(),
    };
    let Some(id) = id else {
        return fail("Managed queue is full or this tool call is already active; tool was not started");
    };
    if explicit_bg {
        if cancel.is_cancelled() || turn.parent.is_cancelled() {
            jobs.cancel_if_foreground(&id);
        }
        match jobs.promote_with_reason(&id, "explicit") {
            Ok(true) => {}
            result => {
                if let Err(error) = result {
                    eprintln!("could not persist bridge job {id}: {error}");
                }
                jobs.finish_job(&id, JobState::Failed, None, Vec::new(), None);
                return fail("Could not register a durable background job; tool was not started");
            }
        }
    }
    let progress = harness_tools::jobs::JobOutputTail::default();
    let full_output = Arc::new(Mutex::new(None));
    let exec_status = Arc::new(Mutex::new(None));
    let queue = QueueWait::default();
    let context = RunningJob {
        queue: queue.clone(),
        id: id.clone(),
        origin: turn.run_id(),
        execution,
        progress: progress.clone(),
        full_output: full_output.clone(),
        exec_status: exec_status.clone(),
    };
    let name_is_run_code = name == "run_code";
    let name_is_bash = name == "bash";
    let call_id = call_id.clone();
    let name = name.to_owned();
    let mut args = args.clone();
    args["timeout_ms"] = json!(timeout.unwrap_or(BACKGROUND_DEFAULT_MS));
    // The watchdog of a detached run_code: its own timeout plus twice the runner's outer grace, counted from the
    // moment the program begins. A program that never begins has the start limit on top.
    let watchdog =
        (name == "run_code").then(|| run_code_lifetime(args["timeout_ms"].as_u64().unwrap_or(BACKGROUND_DEFAULT_MS)));
    let worker_token = token.clone();
    let mut worker = spawn_worker(
        jobs.clone(),
        context,
        token,
        [cancel.clone(), turn.parent.clone()],
        watchdog,
        async move { runner.execute(call_id, name, args, worker_token).await },
        |_| {},
    );
    let mut reason = "explicit";
    if !explicit_bg {
        // 插话到来时，工具可能正卡在一次审批或写入上，那一刻转不了后台。过一会儿再试，
        // 同时照常等它结束、等前台等待到时。间隔逐次加倍，封顶半秒。
        // A steer can land while the tool is inside an approval or a write and cannot be handed
        // off at that instant. It is tried again, with the delay doubling up to half a second,
        // while the tool's end and the foreground limit are still watched.
        let mut refused: u32 = 0;
        let mut retry_reason = "user_steer";
        // A hot drain moves a foreground run_code or keeper-backed bash call to the background
        // only when a keeper owns its process/guest so it survives handoff cleanly.
        let hot_yield = (name_is_run_code && jobs.keeper_for_promotable_run_code(&id).is_some())
            || (name_is_bash && turn.keeper_bash_enabled && jobs.has_durable_owner());
        loop {
            let steered = async {
                if refused > 0 {
                    return tokio::time::sleep(Duration::from_millis((25u64 << refused.min(5)).min(500))).await;
                }
                let Some(control) = &turn.input_control else {
                    return std::future::pending::<()>().await;
                };
                let mut events = control.subscribe();
                loop {
                    if events.borrow_and_update().steer {
                        break;
                    }
                    if events.changed().await.is_err() {
                        return;
                    }
                }
            };
            // While a refused promotion waits out its retry delay, `steered` is that delay.
            let hot_drain = async {
                if !hot_yield || refused > 0 {
                    return std::future::pending::<()>().await;
                }
                jobs.hot_drain_started().await
            };
            reason = tokio::select! {
                biased;
                outcome = &mut worker => return Some((outcome.unwrap_or_else(|_| failure("Tool worker failed")), false)),
                _ = hot_drain => "hot_update",
                _ = steered => if refused > 0 { retry_reason } else { "user_steer" },
                _ = tokio::time::sleep_until(started + wait_budget) => "foreground_timeout",
            };
            retry_reason = reason;
            if cancel.is_cancelled() || turn.parent.is_cancelled() {
                jobs.cancel_if_foreground(&id);
            }
            let promotion = if reason == "user_steer" {
                turn.input_control
                    .as_ref()
                    .and_then(|control| control.promote(|| jobs.promote_with_reason(&id, reason)))
                    .unwrap_or(Ok(false))
            } else {
                jobs.promote_with_reason(&id, reason)
            };
            match promotion {
                Ok(true) => break,
                Ok(false) if matches!(reason, "user_steer" | "hot_update") => refused += 1,
                Ok(false) => {
                    queue.promotion_failed.cancel();
                    return Some((worker.await.unwrap_or_else(|_| failure("Tool worker failed")), false));
                }
                Err(error) => {
                    eprintln!("could not promote bridge job {id}: {error}");
                    queue.promotion_failed.cancel();
                    return Some((worker.await.unwrap_or_else(|_| failure("Tool worker failed")), false));
                }
            }
        }
    }
    let mut receipt = json!({"job_id":id,"status":if explicit_bg { "queued" } else { "running" }, "background":true,
    "promoted":!explicit_bg, "timed_out":reason == "foreground_timeout", "foreground_timed_out":reason == "foreground_timeout",
    "detach_reason":reason,
    "origin_run_id":turn.run_id(), "elapsed_ms":started.elapsed().as_millis(),
    "output_summary":progress.summary(),
    "next":if woken_when_done(&turn.run_id) {
        "Do not wait for this job. Do other work, or end the turn if nothing else is left: the session is woken with the result when it finishes. job(action: status | cancel, job_id) checks or stops it."
    } else {
        "Use job(action: status | wait | cancel, job_id) to query, get text output, or cancel. Collect the result before you finish: a subagent is not woken by it."
    }});
    if reason == "hot_update" {
        receipt["hot_update"] = json!(true);
        receipt["reason"] = json!("The service is hot-updating. The job was moved to the background and keeps running; you will be notified when it finishes; job(action: status, job_id) checks on it.");
    }
    if reason == "foreground_timeout" {
        if let Some(blocker) = queue.blocker() {
            receipt["blocked_by"] = json!(blocker);
        }
    }
    Some((ToolExecResult::ok_readonly(receipt.to_string()), true))
}
