//! What the runtime needs from the tools, and what a call returns.

use super::*;

/// 工具执行输出摘要 / Outcome of executing a single host tool call.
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
    /// 有序内部结果：None 成功重置，Some 失败。/ Ordered inner outcomes: None resets on success, Some records failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slump_outcomes: Vec<Option<SlumpSignal>>,
    /// Harness 运行时补充通告（独立通道注入，不混入工具输出）。/ Harness runtime notes injected outside tool results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_notes: Vec<(String, String)>,
    /// 本次工具调用产生并需要登记到会话热文件工作集的条目（已按批合并去重）。
    /// Hot-file workset entries produced by this tool call (merged within the batch).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hot_files: Vec<HotFileEntry>,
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
            hot_files: Vec::new(),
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

    /// A successful report_blocker / report_safety_block result: (tool name, text, durable run.finished reason).
    pub fn reported_stop(&self) -> Option<ReportedStop> {
        self.harness_notes.iter().find_map(|(source, text)| {
            if self.is_error {
                return None;
            }
            match source.as_str() {
                "report_blocker" => {
                    Some(("report_blocker", text.clone(), format!("{RUN_FINISHED_REASON_BLOCKER_PREFIX}{text}")))
                }
                "report_safety_block" => Some((
                    "report_safety_block",
                    text.clone(),
                    format!("{RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX}{text}"),
                )),
                _ => None,
            }
        })
    }

    /// 构造 D4 行为软拒绝结果（独立分类，不计入工具失败或防滑坡升级）。
    /// Construct an isolated D4 BehaviorSoftReject result.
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

    /// 判断是否为 D4 行为软拒绝结果。
    pub fn is_behavior_soft_reject(&self) -> bool {
        self.harness_notes.iter().any(|(src, _)| src == "behavior_gate_soft_reject")
    }

    /// 附加本次工具调用产生的热文件工作集条目 / Attach hot-file workset entries from this tool call.
    pub fn with_hot_files(mut self, hot_files: Vec<HotFileEntry>) -> Self {
        self.hot_files = hot_files;
        self
    }
}

/// 判断内置工具名称是否为无副作用的只读查询工具（可在单步工具批次内并发执行）。
/// Whether a built-in tool name is side-effect-free read-only and safe to run concurrently in a batch.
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
    /// Always false: a running turn takes no new input. The server still reads it.
    pub has_steer: bool,
    /// Why a voluntary switch cannot be taken now.
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowVerdict {
    /// Keep the window, optionally telling the model why.
    Stay(Option<String>),
    Switch,
}

/// 工具执行器抽象（无 `'a` 生命周期）/ Host tool runner trait (lifetime-free).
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
    /// 返回已连接 MCP 服务器的工具定义（已规范化）。
    fn mcp_tools_schema(&self) -> Vec<Value> {
        Vec::new()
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
    /// 返回已连接 MCP 服务器的指令摘要（写入 Layer 2 静态锚点）。
    fn mcp_skills_entries(&self) -> Vec<String> {
        Vec::new()
    }
    /// 挂载（或卸载）Actor 持有的 D4 BehaviorGate 状态机。
    fn attach_behavior_gate(
        &self,
        _gate: Option<Arc<std::sync::Mutex<crate::behavior_gate::BehaviorGate>>>,
        _clock: Option<Arc<dyn Clock>>,
    ) {
    }
    /// 同步 Actor 计算的上下文 token 估算及子代理工具面暴露状态。
    fn on_behavior_gate_context(&self, _context_tokens: u64, _subagent_exposed: bool) {}
    /// Associate bridge tools with one native model response, when observed.
    fn on_behavior_gate_sdk_batch(&self, _batch: &(String, String)) {}
    /// 返回用于流式用量实时回写的原子槽（仅 soft_gate 开启时使用）。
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

/// 回合中单次工具调用的记录（含可能注入的防滑坡头）/ Tool execution record for a turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutputRecord {
    pub call_id: CallId,
    pub name: String,
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slump_escalation: Option<SlumpEscalation>,
}
