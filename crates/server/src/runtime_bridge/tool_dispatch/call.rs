//! One tool call: what was asked, under which settings it runs, and the card that shows it.

use super::names::tool_effect_class;
use super::*;
use crate::bridge_mcp::jobs::{RunningJob, RUNNING_JOB};

/// How much of an output a stored card keeps.
const CARD_OUTPUT_CHARS: usize = 16_000;

const CANCELLED_IN_QUEUE: &str = "CANCELLED: tool cancelled while waiting for the execution slot";

/// The part of an output that its card keeps, and whether something was cut.
pub(in crate::runtime_bridge) fn card_output(output: &str) -> (&str, bool) {
    match output.char_indices().nth(CARD_OUTPUT_CHARS) {
        Some((end, _)) => (&output[..end], true),
        None => (output, false),
    }
}

/// How a call ends. `Err` is the result of a call that ended before its tool ran, so that `?` leaves early.
pub(in crate::runtime_bridge) type CallResult<T = ToolExecResult> = std::result::Result<T, ToolExecResult>;

pub(in crate::runtime_bridge) struct ToolCall {
    pub runner: SessionToolRunner,
    pub id: CallId,
    pub name: String,
    pub input: Value,
    pub cancel: CancellationToken,
    pub features: HarnessFeatures,
    /// The stored name of the policy; the keeper hands it on to the next process.
    pub policy: String,
    pub effect_class: &'static str,
    /// The background job this call runs as, if any.
    pub job: Option<RunningJob>,
}

impl ToolCall {
    /// Settings are read when the call starts, not when it was queued.
    pub(super) fn start(
        runner: SessionToolRunner,
        id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> Self {
        let features = runner.features.lock().expect("features").clone();
        let policy = runner.policy_id.lock().expect("policy").clone();
        let effect_class = runner.effect_class(&name, &input);
        let job = RUNNING_JOB.try_with(Clone::clone).ok();
        Self { runner, id, name, input, cancel, features, policy, effect_class, job }
    }

    /// Writes a state of the card.
    pub fn card(&self, state: &str, details: Value) {
        self.runner.tool_card(&self.id, &self.name, self.effect_class, state, details);
    }

    /// What the card of a running call shows.
    pub(super) fn started(&self) -> Value {
        json!({
            "rationale": self.input["rationale"].as_str(),
            "started_at_ms": auth::now_ms(),
            "command_summary": crate::bridge_mcp::command_summary(&self.name, &self.input),
        })
    }

    /// Closes the card with the message that the model gets.
    pub fn fail(&self, message: impl Into<String>) -> ToolExecResult {
        let message = message.into();
        let display = tool_display::build_tool_error_display(&self.name, &message);
        self.card("failed", json!({"error": message, "display": display}));
        failed(message)
    }

    /// Closes the card of a call that was stopped before it started.
    pub(super) fn stopped(&self, message: &str) -> ToolExecResult {
        self.card("cancelled", json!({"error": message}));
        failed(message)
    }

    /// Waits for a lock of the session, unless the call is stopped first.
    pub(super) async fn queued<T>(&self, lock: impl std::future::Future<Output = T>) -> CallResult<T> {
        tokio::select! { biased;
            _ = self.cancel.cancelled() => Err(self.stopped(CANCELLED_IN_QUEUE)),
            guard = lock => Ok(guard),
        }
    }

    /// Asks the soft gate, which may answer in place of the tool.
    pub fn soft_gate(&self, path_safe: bool) -> CallResult<Option<harness_runtime::SoftGateHint>> {
        let (runner, features) = (&self.runner, &self.features);
        runner.behavior_gate_precheck(features, &self.id, &self.name, &self.input, self.effect_class, path_safe)
    }

    /// The cancel token of blocking work. It feeds the output tail of the job; a shell also takes over the job's id.
    pub fn cancel_token(&self, shell: bool) -> CancelToken {
        let token = match &self.job {
            Some(job) => CancelToken::new()
                .with_job_output(job.progress.clone(), shell.then(|| job.id.clone()))
                .with_job_execution(job.execution.clone()),
            None => CancelToken::new(),
        };
        if self.cancel.is_cancelled() {
            token.cancel();
        }
        token
    }

    /// Waits for blocking work. A cancelled call tells the work so and still waits: a process tree has two seconds to
    /// end and to drain its pipes.
    pub async fn join<T>(
        &self,
        token: &CancelToken,
        mut work: tokio::task::JoinHandle<std::result::Result<T, ToolsError>>,
    ) -> std::result::Result<T, ToolsError> {
        let joined = tokio::select! {
            done = &mut work => done,
            _ = self.cancel.cancelled() => {
                token.cancel();
                work.await
            }
        };
        joined.unwrap_or_else(|error| Err(ToolsError::Io(std::io::Error::other(error.to_string()))))
    }

    pub(super) fn lane_owner(&self) -> String {
        self.job.as_ref().map_or_else(|| format!("call_id={}", self.id), |job| format!("job_id={}", job.id))
    }
}

pub(in crate::runtime_bridge) fn failed(message: impl Into<String>) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(message) }
}

impl SessionToolRunner {
    /// Writes a state of the card of a tool call.
    pub(in crate::runtime_bridge) fn tool_card(
        &self,
        call: &CallId,
        name: &str,
        effect_class: &str,
        state: &str,
        details: Value,
    ) {
        let mut card = json!({"call_id": call, "name": name, "effect_class": effect_class, "state": state});
        if let (Value::Object(card), Value::Object(details)) = (&mut card, details) {
            card.extend(details);
        }
        let session = self.tool_event_session_id();
        observe_event(&self.dispatcher, session, "tool.state", None, card, None, auth::now_ms());
    }

    /// What a call does to the workspace, for its card and the soft gate: `read`, `mutate` or `exec`.
    pub(in crate::runtime_bridge) fn effect_class(&self, name: &str, input: &Value) -> &'static str {
        if harness_tools::mcp::is_mcp_tool_name(name) {
            let info = self.mcp_host.as_ref().and_then(|host| host.tool_info(name));
            let read_only = info.is_some_and(|tool| tool.read_only_hint == Some(true) && tool.name != mcp::HOST_INPUT);
            return if read_only { "read" } else { "exec" };
        }
        if name == "subagent" && matches!(input["action"].as_str(), Some("list" | "wait")) {
            return "read";
        }
        tool_effect_class(name)
    }
}
