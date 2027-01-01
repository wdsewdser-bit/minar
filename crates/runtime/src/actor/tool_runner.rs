//! What the runtime needs from the tools, and what a call returns.

use super::*;

/// What one tool call returned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<harness_types::ToolImage>,
    pub output: String,
    pub is_error: bool,
    pub applied_file_changes: usize,
    pub squash_requested: bool,
    #[serde(default)]
    pub tracked_op_succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_status: Option<PreflightCompileStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slump_signal: Option<SlumpSignal>,
    /// Outcomes of the calls inside a script, in order. `None` is a success; it ends a slump.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slump_outcomes: Vec<Option<SlumpSignal>>,
    /// (source, text): messages for the model that follow the tool results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_notes: Vec<(String, String)>,
    /// What the model reads below this result, a line each. The stored output does not have it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closing_lines: Vec<String>,
    /// Files the session keeps track of because of this call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hot_files: Vec<HotFileEntry>,
    /// The script noted in the ledger where the work stands, and changed nothing after that.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changes_noted: bool,
}

/// The tool that stopped the turn, its text, and the reason stored with the finished run.
pub type ReportedStop = (&'static str, String, String);

impl ToolExecResult {
    /// A call that worked and changed nothing.
    pub fn ok_readonly(output: impl Into<String>) -> Self {
        Self {
            images: Vec::new(),
            output: output.into(),
            is_error: false,
            applied_file_changes: 0,
            squash_requested: false,
            tracked_op_succeeded: false,
            preflight_status: None,
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            closing_lines: Vec::new(),
            hot_files: Vec::new(),
            changes_noted: false,
        }
    }

    /// A call that failed and changed nothing.
    pub fn failed(output: impl Into<String>) -> Self {
        Self { is_error: true, ..Self::ok_readonly(output) }
    }

    /// Adds a note that the model gets as a message of its own after the tool results.
    pub fn with_harness_note(mut self, source: impl Into<String>, text: impl Into<String>) -> Self {
        self.harness_notes.push((source.into(), text.into()));
        self
    }

    /// A successful report_blocker result carries the summary separately from its `ok` output.
    pub fn reported_blocker(&self) -> Option<&str> {
        self.harness_notes
            .iter()
            .find_map(|(source, text)| (!self.is_error && source == "report_blocker").then_some(text.as_str()))
    }

    /// A result that ends the run: (source of the note, text, durable run.finished reason). The tools that end a run
    /// do it only when they succeed; the end of a tool loop follows from a failure.
    pub fn reported_stop(&self) -> Option<ReportedStop> {
        self.harness_notes.iter().find_map(|(source, text)| match source.as_str() {
            TOOL_LOOP_STOP => Some((TOOL_LOOP_STOP, text.clone(), text.clone())),
            _ if self.is_error => None,
            "report_blocker" => {
                Some(("report_blocker", text.clone(), format!("{RUN_FINISHED_REASON_BLOCKER_PREFIX}{text}")))
            }
            "report_safety_block" => {
                Some(("report_safety_block", text.clone(), format!("{RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX}{text}")))
            }
            "ask_parent" => Some(("ask_parent", text.clone(), format!("{RUN_FINISHED_REASON_ASK_PREFIX}{text}"))),
            _ => None,
        })
    }

    /// The behaviour gate did not run the call. That is no failure of the tool, so the slump guard ignores it.
    pub fn behavior_soft_reject(reject: &crate::behavior_gate::BehaviorSoftReject) -> Self {
        let payload = serde_json::json!({
            "status": "behavior_soft_reject",
            "code": reject.code,
            "rule_id": reject.rule_id,
            "message": reject.message,
            "retry_hint": reject.retry_hint,
            "grant_id": reject.grant_id,
        });
        Self::ok_readonly(payload.to_string()).with_harness_note("behavior_gate_soft_reject", reject.code.clone())
    }

    pub fn is_behavior_soft_reject(&self) -> bool {
        self.harness_notes.iter().any(|(src, _)| src == "behavior_gate_soft_reject")
    }

    pub fn with_hot_files(mut self, hot_files: Vec<HotFileEntry>) -> Self {
        self.hot_files = hot_files;
        self
    }
}

/// Built-in tools without side effects: neighbouring calls of one step run at the same time.
pub fn is_builtin_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "read_many"
            | "grep"
            | "glob"
            | "history"
            | "ledger"
            | "evidence_slice"
            | "session_logs"
            | "h.read"
            | "h.read_many"
            | "h.grep"
            | "h.glob"
            | "h.history"
            | "h.ledger"
            | "h.evidence_slice"
    )
}

/// State of one tool boundary, measured by the actor.
#[derive(Clone, Debug, Default)]
pub struct WindowBoundary {
    pub input_tokens: u64,
    /// The force line (or another mandatory trigger) was reached.
    pub forced: bool,
    /// No room to wait for another step.
    pub hard: bool,
    /// Why a voluntary switch cannot be taken now.
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowVerdict {
    /// Keep the window, optionally telling the model why.
    Stay(Option<String>),
    Switch,
}

/// Runs the tools of a session.
pub trait ToolRunner: Send + Sync + 'static {
    /// Reset per-logical-call parameter repair budgets at a complete turn boundary.
    fn on_turn_start(&self) {}
    /// Whether this tool call is side-effect-free read-only and safe to execute concurrently
    /// with adjacent read-only calls in the same step batch while preserving deterministic order.
    fn is_read_only_tool(&self, name: &str, _input: &Value) -> bool {
        is_builtin_read_only_tool(name)
    }
    /// Called by the owner of a paused MCP execution future, while permission replies are fenced.
    fn hot_wait_ref(&self, _call: &CallId) -> Option<Value> {
        None
    }
    fn restore_hot_wait(&self, _call: &CallId, _wait: &Value) -> Result<(), String> {
        Err("runner cannot restore this wait".into())
    }
    fn has_background_work(&self) -> bool {
        false
    }
    fn blocks_window_handoff(&self) -> bool {
        self.has_background_work() || self.bridge_job_registry().is_some_and(|jobs| jobs.blocks_handoff())
    }
    fn window_handoff_block_reason(&self) -> Option<String> {
        self.blocks_window_handoff().then(|| "background work is still active".to_owned())
    }
    /// Asked after each complete tool batch on a route where the actor owns the loop.
    /// `None`: this runner has no window controller for the run.
    fn window_boundary(&self, _run: &RunId, _boundary: WindowBoundary) -> BoxFuture<Option<WindowVerdict>> {
        Box::pin(async { None })
    }
    /// The window was sealed; returns the first message of the new one.
    fn window_switched(&self, _run: &RunId, _retained_calls: Vec<(String, Value)>) -> BoxFuture<Option<String>> {
        Box::pin(async { None })
    }
    fn on_turn_context(&self, _user_input: String, _tier: Tier) {}
    /// Definitions of the tools of all connected MCP servers.
    fn mcp_tools_schema(&self) -> Vec<Value> {
        Vec::new()
    }
    /// Model-facing external tools; some runners defer their full schemas until discovery.
    fn mcp_model_tools_schema(&self) -> Vec<Value> {
        self.mcp_tools_schema()
    }
    /// Resolves a lazy MCP invocation to its exact configured tool before the normal policy/receipt path.
    fn resolve_mcp_model_call(&self, name: String, input: Value) -> Result<(String, Value), String> {
        if name != harness_tools::mcp::lazy::CALL {
            return Ok((name, input));
        }
        if self.readonly_tool_access().is_some() {
            return Err("PERMISSION_DENIED: MCP tools are not exposed to this read-only session".into());
        }
        harness_tools::mcp::lazy::resolve(&self.mcp_tools_schema(), input)
    }
    /// Available only for a managed native deployment. Absent on the cold path.
    fn hot_deploy_tool_schema(&self) -> Option<Value> {
        None
    }
    /// Some(allow_session_logs) denotes a readonly tool runner; None permits normal policy checks.
    fn readonly_tool_access(&self) -> Option<bool> {
        None
    }
    fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
        None
    }
    /// The session ends: stop the jobs that still run.
    fn cancel_jobs(&self) {
        if let Some(jobs) = self.bridge_job_registry() {
            jobs.cancel_all();
        }
    }
    fn execute_in_turn_controlled(
        &self,
        run: &RunId,
        call: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
        _control: Arc<crate::TurnInputControl>,
    ) -> BoxFuture<ToolExecResult> {
        self.execute_in_turn(run, call, name, input, cancel)
    }
    /// What the connected MCP servers say about themselves; part of the second standing layer.
    fn mcp_skills_entries(&self) -> Vec<String> {
        Vec::new()
    }
    /// Hands over the behaviour gate of the actor, for calls that do not pass through the actor; `None` takes it back.
    fn attach_behavior_gate(
        &self,
        _gate: Option<Arc<std::sync::Mutex<crate::behavior_gate::BehaviorGate>>>,
        _clock: Option<Arc<dyn Clock>>,
    ) {
    }
    /// The estimated size of the context, and whether the model can delegate to subagents.
    fn on_behavior_gate_context(&self, _context_tokens: u64, _subagent_exposed: bool) {}
    /// Associate bridge tools with one native model response, when observed.
    fn on_behavior_gate_sdk_batch(&self, _batch: &(String, String)) {}
    /// Where the usage of a running step is written, for a gate that judges calls in the middle of the step.
    fn behavior_gate_context_sink(&self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        None
    }
    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult>;

    /// Execute a provider-emitted call with its owning turn's identity.
    fn execute_in_turn(
        &self,
        _run: &RunId,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        self.execute(call_id, name, input, cancel)
    }
}

/// One tool call of a finished turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutputRecord {
    pub call_id: CallId,
    pub name: String,
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slump_escalation: Option<SlumpEscalation>,
}
