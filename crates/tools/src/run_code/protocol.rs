//! The messages between a host and the script runner, one JSON object per line, and the errors of a call. The resident
//! process of a session and the processes of the keeper have loops of their own but speak this one protocol.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ToolsError;

/// How much of the stderr of a runner an error shows.
const MAX_STDERR_LINES: usize = 32;

/// Structured error returned from the Node sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunCodeErrorInfo {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// Outcome of a single `run_code` invocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunCodeExecOutcome {
    pub ok: bool,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RunCodeErrorInfo>,
    #[serde(default)]
    pub logs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs_truncated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_log_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_error_calls: Option<u64>,
    pub duration_ms: u64,
    pub wall_ms: u64,
    pub revoked_late_timers: u64,
    pub reused_warm_process: bool,
    pub runner_pid: u32,
}

/// Starts a program.
pub fn exec_frame(call_id: &str, code: &str, timeout_ms: u64, live_logs: bool) -> Value {
    json!({ "type": "exec", "call_id": call_id, "code": code, "timeout_ms": timeout_ms, "live_logs": live_logs })
}

/// Answers an `h.*` call of a program.
pub fn reply_frame(call_id: &str, req_id: &str, result: Result<Value, ToolsError>) -> Value {
    let mut frame = json!({ "type": "rpc_result", "req_id": req_id, "call_id": call_id, "ok": result.is_ok() });
    match result {
        Ok(value) => frame["value"] = value,
        Err(error) => frame["error"] = json!(encode_tools_error_info(&error)),
    }
    frame
}

/// Lets the runner end a program whose time is up.
pub(super) fn timeout_frame(call_id: &str, timeout_ms: u64) -> Value {
    json!({ "type": "cancel", "call_id": call_id, "code": "TIMEOUT", "reason": timeout_text(timeout_ms) })
}

/// A frame as the runner reads it.
pub fn frame_line(frame: &Value) -> Result<Vec<u8>, ToolsError> {
    let mut line = serde_json::to_vec(frame)?;
    line.push(b'\n');
    Ok(line)
}

/// Reads one line of the runner. `None` is stray output of Node. A frame that cannot be read may be the result itself
/// or an `h.*` call, and no wait brings it back.
pub fn parse_frame(line: &[u8]) -> Option<Result<Value, ToolsError>> {
    let line = line.trim_ascii();
    match serde_json::from_slice(line) {
        Ok(frame) => Some(Ok(frame)),
        Err(error) if line.starts_with(b"{") => Some(Err(run_code_error(
            "RUNNER_PROTOCOL_ERROR",
            format!("run_code runner sent a line that is not valid JSON ({error}); its result is lost, but writes it already made remain"),
        ))),
        Err(_) => None,
    }
}

pub(super) fn run_code_error(code: &str, message: impl Into<String>) -> ToolsError {
    ToolsError::RunCode { code: code.to_owned(), message: message.into() }
}

fn timeout_text(timeout_ms: u64) -> String {
    format!("run_code exceeded timeout of {timeout_ms}ms")
}

/// The program used up its time.
pub fn timed_out(timeout_ms: u64) -> ToolsError {
    run_code_error("TIMEOUT", timeout_text(timeout_ms))
}

/// The user or the owner of the job stopped the program.
pub fn cancelled() -> ToolsError {
    ToolsError::Cancelled("CANCELLED: run_code cancelled".to_owned())
}

/// The runner was not ready within its limit. No program was sent to it, so the call can simply be repeated.
pub fn runner_not_started(limit: Duration) -> ToolsError {
    run_code_error(
        "RUNNER_NOT_STARTED",
        format!(
            "the script runner did not start within {} s, so nothing of this program ran. The machine is probably overloaded: wait a moment, then send the same call again.",
            limit.as_secs()
        ),
    )
}

/// The runner is gone in the middle of a program. Its last words on stderr often name the reason, such as no memory.
pub fn runner_exited(stderr: &str) -> ToolsError {
    let reason = if stderr.is_empty() { String::new() } else { format!(": {stderr}") };
    run_code_error("RUNNER_CRASHED", format!("run_code runner exited unexpectedly{reason}"))
}

/// The end of what the runner wrote to stderr, on one line.
pub fn stderr_summary(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().collect();
    lines[lines.len().saturating_sub(MAX_STDERR_LINES)..].join(" | ")
}

/// The outcome of a program from its `exec_result` frame.
pub fn decode_exec_result(msg: &Value, wall_ms: u64, reused_warm_process: bool, runner_pid: u32) -> RunCodeExecOutcome {
    let ok = msg["ok"].as_bool().unwrap_or(false);
    let value = msg.get("value").cloned().unwrap_or(Value::Null);
    let error = if ok {
        None
    } else {
        let err_obj = &msg["error"];
        Some(RunCodeErrorInfo {
            code: err_obj["code"].as_str().unwrap_or("EXEC_ERROR").to_owned(),
            message: err_obj["message"].as_str().unwrap_or("run_code failed").to_owned(),
            stack: err_obj["stack"].as_str().map(str::to_owned),
            detail: err_obj.get("detail").cloned().filter(|v| !v.is_null()),
        })
    };
    let mut logs: Vec<String> = msg["logs"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    // Calls the script never awaited. Logs are the only part of the result every surface shows the model.
    logs.extend(
        msg["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|w| format!("[warning] {w}")),
    );
    let logs_truncated = msg.get("logs_truncated").and_then(Value::as_bool);
    let dropped_log_calls = msg.get("dropped_log_calls").and_then(Value::as_u64);
    let dropped_error_calls = msg.get("dropped_error_calls").and_then(Value::as_u64);
    let duration_ms = msg["duration_ms"].as_u64().unwrap_or(wall_ms);
    let revoked_late_timers = msg["revoked_late_timers"].as_u64().unwrap_or(0);

    RunCodeExecOutcome {
        ok,
        value,
        error,
        logs,
        logs_truncated,
        dropped_log_calls,
        dropped_error_calls,
        duration_ms,
        wall_ms,
        revoked_late_timers,
        reused_warm_process,
        runner_pid,
    }
}

/// A tool error as a program and the model see it: its code, its text and its details.
pub fn encode_tools_error_info(err: &ToolsError) -> RunCodeErrorInfo {
    let (code, message, detail) = encode(err);
    RunCodeErrorInfo { code, message, stack: None, detail: Some(detail).filter(|detail| !detail.is_null()) }
}

fn encode(err: &ToolsError) -> (String, String, Value) {
    if let Some(code) = err.rejection_code() {
        return (code.code_name().to_owned(), err.to_string(), err.rejection_detail().cloned().unwrap_or(Value::Null));
    }
    match err {
        ToolsError::PermissionDenied(msg) => ("PERMISSION_DENIED".to_owned(), msg.clone(), Value::Null),
        ToolsError::Cancelled(msg) => ("CANCELLED".to_owned(), msg.clone(), Value::Null),
        ToolsError::CapabilityUnsupported(msg) => ("CAPABILITY_UNSUPPORTED".to_owned(), msg.clone(), Value::Null),
        ToolsError::PathEscape { path, .. } => ("PATH_ESCAPE".to_owned(), err.to_string(), json!({ "path": path })),
        ToolsError::NotFound { path } => ("NOT_FOUND".to_owned(), err.to_string(), json!({ "path": path })),
        ToolsError::InvalidArgument(msg) => ("INVALID_ARGUMENT".to_owned(), msg.clone(), Value::Null),
        ToolsError::DaemonNotFound { id } => ("DAEMON_NOT_FOUND".to_owned(), err.to_string(), json!({ "id": id })),
        ToolsError::DaemonAlreadyRunning { id } => {
            ("DAEMON_ALREADY_RUNNING".to_owned(), err.to_string(), json!({ "id": id }))
        }
        ToolsError::RunCode { code, message } => (code.clone(), message.clone(), Value::Null),
        _ => ("TOOL_ERROR".to_owned(), err.to_string(), Value::Null),
    }
}
