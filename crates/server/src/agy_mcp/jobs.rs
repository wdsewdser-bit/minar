//! Native MCP background jobs share the session's existing JobRegistry and completion queue.
use super::*;
use harness_tools::{CancelToken, JobKind, JobRegistry, JobState};
use harness_types::JobId;
use harness_types::RunId;
use std::time::Duration;
use tokio::time::Instant;

const FRONT_RUN_CODE_MS: u64 = 600_000;
const BACKGROUND_DEFAULT_MS: u64 = 2 * 60 * 60 * 1000;
const BACKGROUND_MAX_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone)]
pub(crate) struct RunningJob {
    pub(crate) id: JobId,
    pub(crate) progress: harness_tools::jobs::JobOutputTail,
    pub(crate) full_output: Arc<Mutex<Option<String>>>,
    pub(crate) exec_status: Arc<Mutex<Option<(harness_tools::ExecStatus, Option<i32>)>>>,
}

tokio::task_local! { pub(crate) static RUNNING_JOB: RunningJob; }

pub(crate) struct TurnJobs {
    run_id: String,
    parent: CancellationToken,
}

impl TurnJobs {
    pub(crate) fn new(run_id: String, parent: &CancellationToken) -> Self {
        Self { run_id, parent: parent.clone() }
    }

    pub(super) fn run_id(&self) -> RunId { RunId::new(&self.run_id) }
}

pub(crate) fn auto_background_after() -> Duration {
    let ms = std::env::var("HARNESS_AUTO_BACKGROUND_MS").ok().and_then(|v| v.parse::<u64>().ok())
        .filter(|ms| (1..=600_000).contains(ms)).unwrap_or(300_000);
    Duration::from_millis(ms)
}

/// The MCP catalog uses inputSchema; native providers use parameters.
pub(crate) fn extend_catalog(tools: &mut Vec<Value>, parameters_key: &str) {
    for schema in tools.iter_mut().filter(|t| matches!(t["name"].as_str(), Some("bash" | "run_code"))) {
        let is_code = schema["name"] == "run_code";
        let props = &mut schema[parameters_key]["properties"];
        props["background"] = json!({"type":"boolean","description":"true: return a job ID immediately. Omit: automatically move long work to the background. false: stay foreground. Use job(status/wait/cancel). Detached completion will wake the session."});
        props["timeout_ms"]["maximum"] = json!(BACKGROUND_MAX_MS);
        if is_code {
            props["timeout_ms"]["description"] = json!("Whole-program watchdog in milliseconds. Default: 7200000 with automatic or explicit backgrounding. Strict foreground (background:false): default 30000, maximum 600000.");
        } else {
            props["timeout_ms"]["description"] = json!("Command watchdog in milliseconds. Default: 7200000 with automatic or explicit backgrounding, 30000 in strict foreground (background:false).");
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
    json!({"name":"job","description":"Read status, wait for full output, or cancel a background bash/run_code job in this session.","parameters":{"type":"object","properties":{"job_id":{"type":"string"},"action":{"enum":["status","wait","cancel"],"type":"string"}},"required":["action","job_id"],"additionalProperties":false}})
}

pub(super) fn failure(msg: &str) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(msg) }
}

fn durable_control(store: Option<&harness_store::Store>, sid: &str, id: &JobId, action: &str) -> ToolExecResult {
    let Some(store) = store else { return failure("Unknown background job in this session"); };
    let data = store.read_with(|c| {
        let mut q=c.prepare("SELECT result_json FROM job WHERE id=?1 AND session_id=?2 AND json_extract(spec_json,'$.bridge_background')=1")?;
        let mut rows=q.query((id.as_str(), sid))?;
        Ok(rows.next()?.map(|r| r.get::<_,String>(0)).transpose()?)
    }).ok().flatten().and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let Some(mut data) = data else { return failure("Unknown background job in this session"); };
    if action == "cancel" { return ToolExecResult::ok_readonly(json!({"job_id":id,"cancellation_requested":false}).to_string()); }
    if action == "wait" {
        data["output"] = json!(data["output_refs"][0]["blake3"].as_str().and_then(|hash| store.get_blob(hash).ok().flatten()).map(|b| String::from_utf8_lossy(&b).into_owned()));
    }
    ToolExecResult::ok_readonly(data.to_string())
}

pub(crate) async fn control(store: Option<&harness_store::Store>, sid: &str, jobs: &JobRegistry, args: &Value, cancel: CancellationToken) -> ToolExecResult {
    let Some(id) = args["job_id"].as_str().map(JobId::new) else { return failure("job_id is required"); };
    let action = args["action"].as_str().unwrap_or("");
    if !matches!(action, "status" | "wait" | "cancel") { return failure("Use action status, wait, or cancel"); }
    if !jobs.is_bridge_background(&id) {
        return durable_control(store, sid, &id, action);
    }
    if action == "cancel" {
        return ToolExecResult::ok_readonly(json!({"job_id":id,"cancellation_requested":jobs.cancel(&id)}).to_string());
    }
    let mut updates = jobs.subscribe();
    loop {
        // A job may be evicted after the initial lookup, including while wait is asleep.
        if action == "status" {
            return match jobs.get(&id) {
                Some(record) => ToolExecResult::ok_readonly(json!({"job":record,"output":null}).to_string()),
                None => durable_control(store, sid, &id, action),
            };
        }
        if jobs.is_settled(&id) {
            return match jobs.result(&id) {
                Some((record, output)) => ToolExecResult::ok_readonly(json!({"job":record,"output":output}).to_string()),
                None => durable_control(store, sid, &id, action),
            };
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return failure("Turn cancelled"),
            _ = updates.changed() => {},
        }
    }
}

/// Returns (result, handled_as_job). A finished automatic candidate is still a normal tool result.
pub(crate) async fn dispatch(
    runner: Arc<dyn ToolRunner>, turn: Option<&TurnJobs>, call_id: &CallId, name: &str,
    args: &mut Value, cancel: CancellationToken, auto_after: Duration,
) -> Option<(ToolExecResult, bool)> {
    if !matches!(name, "bash" | "run_code") { return None; }
    let background = args.as_object_mut().and_then(|a| a.remove("background"));
    let fail = |msg| Some((failure(msg), true));
    if background.as_ref().is_some_and(|v| !v.is_boolean()) { return fail("background must be a boolean"); }
    let timeout = args["timeout_ms"].as_u64();
    let explicit_bg = background == Some(Value::Bool(true));
    let context = turn.zip(runner.bridge_job_registry());
    if background == Some(Value::Bool(false)) || context.is_none() {
        if explicit_bg { return fail("Background jobs are unavailable for this turn"); }
        if name == "run_code" && timeout.is_some_and(|t| t > FRONT_RUN_CODE_MS) {
            return fail("Foreground run_code exceeds 600000 ms; use background:true and retrieve its output with job(wait)");
        }
        return None;
    }
    if !args.is_object() || args.get("timeout_ms").is_some() && !timeout.is_some_and(|t| (1..=BACKGROUND_MAX_MS).contains(&t)) {
        return fail("timeout_ms must be between 1 and 86400000");
    }
    let (turn, jobs) = context.unwrap();
    if cancel.is_cancelled() || turn.parent.is_cancelled() { return fail("Turn cancelled"); }
    let token = CancellationToken::new();
    let job_cancel = CancelToken::new();
    let linked = token.clone();
    job_cancel.register_abort_hook(move || linked.cancel());
    let id = jobs.register_bridge_job(
        if name == "bash" { JobKind::Exec } else { JobKind::RunCode },
        command_summary(name, args).unwrap_or_else(|| name.to_owned()), job_cancel, &turn.run_id,
    );
    if explicit_bg {
        if let Err(error) = jobs.promote(&id) {
            jobs.finish_job(&id, JobState::Failed, None, Vec::new(), Some(json!(error.to_string())));
            return fail("Could not persist background job");
        }
    }
    let started = Instant::now();
    let progress = harness_tools::jobs::JobOutputTail::default();
    let full_output = Arc::new(Mutex::new(None));
    let exec_status = Arc::new(Mutex::new(None));
    let context = RunningJob { id: id.clone(), progress: progress.clone(), full_output: full_output.clone(), exec_status: exec_status.clone() };
    let call_id = call_id.clone();
    let name = name.to_owned();
    let mut args = args.clone();
    args["timeout_ms"] = json!(timeout.unwrap_or(BACKGROUND_DEFAULT_MS));
    let native_cancel = cancel.clone();
    let origin_cancel = turn.parent.clone();
    let worker_id = id.clone();
    let worker_jobs = jobs.clone();
    let mut worker = tokio::spawn(async move {
        let worker_token = token.clone();
        let mut execution = tokio::spawn(RUNNING_JOB.scope(context, async move { runner.execute(call_id, name, args, worker_token).await }));
        let joined = tokio::select! {
            biased;
            result = &mut execution => result,
            _ = native_cancel.cancelled() => { worker_jobs.cancel_if_foreground(&worker_id); execution.await },
            _ = origin_cancel.cancelled() => { worker_jobs.cancel_if_foreground(&worker_id); execution.await },
        };
        let result = joined.unwrap_or_else(|_| failure("Tool worker failed"));
        use harness_tools::ExecStatus;
        let (state, exit) = match *exec_status.lock().unwrap() {
            Some((status, exit)) => (match status {ExecStatus::Succeeded=>JobState::Succeeded, ExecStatus::Failed=>JobState::Failed, ExecStatus::TimedOut=>JobState::TimedOut, ExecStatus::Cancelled=>JobState::Cancelled},exit),
            None => (if token.is_cancelled() { JobState::Cancelled } else if result.is_error { JobState::Failed } else { JobState::Succeeded },None),
        };
        let output = full_output.lock().unwrap().take().unwrap_or_else(|| result.output.clone());
        worker_jobs.finish_job_with_result(&worker_id, state, exit, Vec::new(), None, Some(output), result.applied_file_changes);
        result
    });
    if !explicit_bg {
        tokio::select! {
            biased;
            outcome = &mut worker => return Some((outcome.unwrap_or_else(|_| failure("Tool worker failed")), false)),
            _ = tokio::time::sleep_until(started+auto_after) => {},
        }
        match jobs.promote(&id) {
            Ok(true) => {},
            Ok(false) => return Some((worker.await.unwrap_or_else(|_| failure("Tool worker failed")), false)),
            Err(error) => {
                eprintln!("could not promote bridge job {id}: {error}");
                return Some((worker.await.unwrap_or_else(|_| failure("Tool worker failed")), false));
            }
        }
    }
    Some((ToolExecResult::ok_readonly(json!({"job_id":id,"status":"running",
        "elapsed_ms":started.elapsed().as_millis(), "output_summary":progress.summary(),
        "next":"Use job(action: status | wait | cancel, job_id) to query, get the full result, or cancel. Completion wakes the session."}).to_string()), true))
}
