//! Subagent dispatch. API and Claude delegations own durable sessions.
#[path = "subagent_api.rs"]
pub(super) mod api;
use super::*;
use harness_store::team::TeamKind;
use harness_types::features::{tool_surface_for_features, AntiSlumpMode};
use harness_types::TokenUsage;

#[derive(Clone)]
pub(super) struct SlumpContext {
    pub user_input: String,
    pub tier: Tier,
    pub failures: Vec<(String, String)>,
    pub consulted: bool,
}

impl Default for SlumpContext {
    fn default() -> Self {
        Self { user_input: String::new(), tier: Tier::Low, failures: Vec::new(), consulted: false }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct SubagentRunMeta {
    pub duration_ms: u64,
    pub request_key: String,
    pub usage: Option<TokenUsage>,
    pub timed_out: bool,
    pub partial: bool,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
struct SubagentPartialState {
    current_text: String,
    completed_texts: Vec<String>,
    tool_findings: Vec<String>,
    usage: Option<TokenUsage>,
    actual_model: Option<String>,
    usage_is_partial: bool,
    step_usage: Option<(TokenUsage, bool)>,
}

impl SubagentPartialState {
    fn push_delta(&mut self, delta: &str) {
        if self.current_text.len() < 24_000 {
            self.current_text.push_str(delta);
        }
    }

    fn finish_step_text(&mut self) {
        if !self.current_text.trim().is_empty() {
            self.completed_texts.push(std::mem::take(&mut self.current_text));
        } else {
            self.current_text.clear();
        }
    }

    fn push_tool_finding(&mut self, name: &str, input: &Value, output: &str) {
        if self.tool_findings.len() >= 16 {
            return;
        }
        let args = bounded(&input.to_string(), 240);
        let excerpt = bounded(output, 1600);
        self.tool_findings.push(format!(
            "[{name}({args})]
{excerpt}"
        ));
    }

    fn add_usage(&mut self, u: TokenUsage) {
        Self::accumulate(&mut self.usage, u);
    }

    fn accumulate(total: &mut Option<TokenUsage>, u: TokenUsage) {
        match total {
            None => *total = Some(u),
            Some(acc) => {
                acc.input_tokens = acc.input_tokens.saturating_add(u.input_tokens);
                acc.output_tokens = acc.output_tokens.saturating_add(u.output_tokens);
                acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(u.cache_read_tokens);
                acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(u.cache_write_tokens);
                acc.cache_write_known = acc.cache_write_known && u.cache_write_known;
                acc.cache_write_5m_tokens = match (acc.cache_write_5m_tokens, u.cache_write_5m_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    _ => None,
                };
                acc.cache_write_1h_tokens = match (acc.cache_write_1h_tokens, u.cache_write_1h_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    _ => None,
                };
                acc.cache_write_30m_tokens =
                    acc.cache_write_30m_tokens.zip(u.cache_write_30m_tokens).map(|(a, b)| a.saturating_add(b));
                acc.cache_write_12h_tokens =
                    acc.cache_write_12h_tokens.zip(u.cache_write_12h_tokens).map(|(a, b)| a.saturating_add(b));
                acc.reasoning_tokens = match (acc.reasoning_tokens, u.reasoning_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
        }
    }

    fn record_agy_usage(&mut self, usage: &TokenUsage, turn_total: bool) -> bool {
        if turn_total {
            let all_zero = usage.input_tokens == 0
                && usage.output_tokens == 0
                && usage.cache_read_tokens == 0
                && usage.reasoning_tokens.unwrap_or(0) == 0;
            // Failed AGY results can carry placeholder zero counters.
            if all_zero && self.usage.is_some() {
                return false;
            }
            self.usage = Some(usage.clone());
            self.usage_is_partial = false;
        } else {
            if self.usage.is_some() && !self.usage_is_partial {
                return false;
            }
            self.add_usage(usage.clone());
            self.usage_is_partial = true;
        }
        true
    }

    fn finish_step_usage(&mut self) {
        if let Some((usage, partial)) = self.step_usage.take() {
            self.add_usage(usage);
            self.usage_is_partial |= partial;
        }
    }

    fn total_usage(&self) -> Option<TokenUsage> {
        let mut total = self.usage.clone();
        if let Some((usage, _)) = &self.step_usage {
            Self::accumulate(&mut total, usage.clone());
        }
        total
    }

    fn usage_is_partial(&self) -> bool {
        self.usage_is_partial || self.step_usage.as_ref().is_some_and(|(_, partial)| *partial)
    }

    fn render_partial(&self) -> Option<String> {
        let mut sections = Vec::new();
        let mut text_parts = self.completed_texts.clone();
        if !self.current_text.trim().is_empty() {
            text_parts.push(self.current_text.clone());
        }
        if !text_parts.is_empty() {
            sections.push(format!(
                "已输出部分判断：
{}",
                bounded(
                    &text_parts.join(
                        "
"
                    ),
                    8000
                )
            ));
        }
        if !self.tool_findings.is_empty() {
            sections.push(format!(
                "已收集只读工具证据：
{}",
                bounded(
                    &self.tool_findings.join(
                        "

"
                    ),
                    12000
                )
            ));
        }
        if sections.is_empty() {
            None
        } else {
            Some(format!(
                "[未完成：子代理达到时间上限，以下为已获取的部分调查结果]

{}",
                sections.join(
                    "

"
                )
            ))
        }
    }
}

fn build_readonly_subagent_schema() -> Value {
    let tools = harness_types::features::bridge_tool_definitions(true, false, true, true);
    json!({ "mode": "classic_tools", "tools": tools })
}

pub(in crate::runtime_bridge) fn build_writable_subagent_schema(
    features: &HarnessFeatures,
    external_mcp_tools: &[Value],
) -> Value {
    let mut schema = tool_surface_for_features(features);
    if let Some(tools) = schema["tools"].as_array_mut() {
        tools.retain(|t| {
            t["name"].as_str().is_some_and(|n| {
                (matches!(n, "report" | "report_blocker" | "report_safety_block") || is_supported_gateway_tool(n))
                    && !matches!(n, "subagent" | "effort")
            })
        });
        if !tools.iter().any(|t| t["name"] == "run_code") {
            let mut rc = harness_types::features::run_code_tool_schema();
            let notes = harness_types::features::run_code_feature_notes(features);
            if !notes.is_empty() {
                let base = rc["description"].as_str().unwrap_or_default().to_owned();
                rc["description"] = json!(format!("{base}{notes}"));
            }
            harness_types::features::apply_rationale_schema(&mut rc);
            tools.push(rc);
        }
        tools.extend(external_mcp_tools.iter().cloned());
    }
    schema
}

fn set_dispatch_seq(registry: &ProviderRegistry, child: &str, seq: Option<u64>) {
    if let Some(run) = registry.subagent_runs.lock().expect("subagent runs").get_mut(child) {
        run.dispatch_seq = seq;
        registry.cache_keepalive.active_subagents.lock().expect("active_subagents").insert(child.to_owned());
    }
}

fn resolve_subagent_model(
    registry: &ProviderRegistry,
    bound_provider: &str,
    requested: &str,
) -> std::result::Result<(String, String), String> {
    let (provider, model) = requested.split_once('/').map_or((None, requested), |(pid, mid)| (Some(pid), mid));
    let mut matches = Vec::new();
    let mut examples = Vec::new();
    for entry in registry.list_entries() {
        let pid = entry.id.as_str();
        if registry.catalog_definitely_unavailable(pid) {
            continue;
        }
        // The UI pool folds effort variants. Keep exact wire IDs (e.g. AGY -low) valid too.
        let state = registry.catalog.state_of(pid);
        let discovered =
            state.as_ref().and_then(|s| s["models"].as_array()).into_iter().flatten().filter_map(Value::as_str);
        let mut ids = entry.models.iter().map(String::as_str).chain(discovered);
        let offered = ids.any(|id| id == model || harness_providers::fold_model_id(id) == model);
        if !offered || provider.is_some_and(|p| p != pid) || !registry.model_enabled(pid, model) {
            if examples.len() < 5 {
                if let Some(id) = entry.models.iter().find(|id| registry.model_enabled(pid, id)) {
                    examples.push(format!("{pid}/{id}"));
                }
            }
            continue;
        }
        if provider.is_some() || pid == bound_provider {
            return Ok((pid.to_owned(), model.to_owned()));
        }
        matches.push((entry.id, matches!(entry.kind.as_str(), "claude" | "claude-bridge")));
    }
    // Several providers offer it: a single native Claude channel wins (relays stay explicit).
    let native: Vec<String> = matches.iter().filter(|(_, n)| *n).map(|(p, _)| p.clone()).collect();
    let matches: Vec<String> = if native.len() == 1 { native } else { matches.into_iter().map(|(p, _)| p).collect() };
    match matches.as_slice() {
        [pid] => Ok((pid.clone(), model.to_owned())),
        [] => {
            let hint =
                if examples.is_empty() { "enable a provider and model first".to_owned() } else { examples.join(", ") };
            Err(format!("Unknown or unavailable subagent model '{requested}'. Use provider/model: {hint}"))
        }
        _ => {
            let choices = matches.iter().map(|pid| format!("{pid}/{model}")).collect::<Vec<_>>().join(", ");
            Err(format!("Ambiguous subagent model '{requested}'. Choose provider/model: {choices}"))
        }
    }
}

fn subagent_error(error: impl ToString) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error.to_string()) }
}

fn bounded(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

async fn subagent_timeout(
    activity: &harness_providers::tool_activity::ToolActivity,
    timeout: Duration,
    automatic: bool,
) {
    if automatic {
        tokio::time::sleep(timeout).await;
    } else {
        activity.wait_idle_timeout(timeout).await;
    }
}

// Byte budget leaves room for the tool framing, including for multi-byte reports.
fn parent_report(store: &Store, parent: &str, text: &str) -> (String, Option<String>, bool) {
    if text.len() <= 12_000 {
        return (text.to_owned(), None, false);
    }
    let head = text.floor_char_boundary(6_000);
    let tail = text.ceil_char_boundary(text.len() - 4_000);
    let handle = store
        .put_blob(text.as_bytes(), "text/plain; charset=utf-8")
        .and_then(|blob| {
            store.issue_evidence_handle(
                parent,
                &blob.blake3,
                harness_store::EvidenceHandleMeta {
                    captured_bytes: text.len(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_lossy: false,
                    stderr_lossy: false,
                    streams_merged_not_interleaved: false,
                    source_tool: harness_store::SUBAGENT_REPORT_SOURCE.to_owned(),
                },
            )
        })
        .map_err(|error| eprintln!("could not archive full subagent report: {error}"))
        .ok();
    let hint = handle.as_ref().map_or_else(
        || "The full report could not be archived; see the child session.".to_owned(),
        |handle| format!(r#"Read omitted bytes {head}..{tail} via h.evidence_slice({{handle: "{handle}", offset: {head}, limit: 6000}}) in run_code; continue from next_offset."#),
    );
    (format!("{}\n[output_truncated: true; {hint}]\n{}", &text[..head], &text[tail..]), handle, true)
}

pub(super) fn task_summary(task: &str) -> String {
    let task = task.trim();
    let end = task
        .char_indices()
        .find_map(|(i, c)| {
            let end = i + c.len_utf8();
            match c {
                '\n' | '\r' if i > 0 => Some(i),
                '。' | '！' | '？' | '.' | '!' | '?'
                    if i > 0 && (!c.is_ascii() || task[end..].chars().next().is_none_or(char::is_whitespace)) =>
                {
                    Some(end)
                }
                _ => None,
            }
        })
        .unwrap_or(task.len());
    bounded(&task[..end].split_whitespace().collect::<Vec<_>>().join(" "), 40)
}

fn short_name(source: &str) -> String {
    let mut words = source.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty());
    let name = bounded(&words.by_ref().take(5).collect::<Vec<_>>().join("-"), 24);
    let name = name.trim_end_matches('-');
    if name.is_empty() {
        "子代理".into()
    } else {
        name.into()
    }
}

fn dispatch_task(input: &Value) -> std::result::Result<&str, &'static str> {
    input.get("task").or_else(|| input.get("brief")).and_then(Value::as_str)
        .map(str::trim).filter(|text| !text.is_empty())
        .ok_or("INVALID_ARGUMENT: subagent 'task' (or legacy 'brief') must be a non-empty task description; fill in the task and retry")
}

fn dispatch_identity(name: &str, child_id: &str, task_summary: &str) -> Value {
    json!({"name":name, "child_id":child_id, "task_summary":task_summary})
}

struct BackgroundDispatch {
    admission_cancel: CancellationToken,
    by_lead: bool,
    origin_run: String,
    admission: Option<oneshot::Sender<ToolExecResult>>,
    job: Option<subagent_background::Job>,
}

impl BackgroundDispatch {
    fn admit(&mut self, name: &str, task_summary: &str, route: String) {
        if let (Some(job), Some(reply)) = (&self.job, self.admission.take()) {
            let identity = dispatch_identity(name, &job.child, task_summary);
            let who = if self.by_lead { "成员" } else { "子代理" };
            let delivery = format!("{who}已在后台派发。结果会在你结束当前回合之后送达；若没有别的事可做就直接结束回合，不要睡眠等待。如需在回合内拿到结果，请用 subagent 的 wait 动作。");
            let _ = reply.send(ToolExecResult::ok_readonly(format!(
                "{delivery}{route}\n{identity}\n\n[subagent_id: {}]",
                job.child
            )));
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Terminal {
    call_id: CallId,
    resolved_tier: Tier,
    resolved_provider: Option<String>,
    resolved_model: Option<String>,
    readonly: bool,
    automatic: bool,
    trigger: String,
    trigger_reason: Option<String>,
    actual_context: String,
    context_fallback_reason: Option<String>,
    child_name: String,
    task_summary: String,
    usage_request_key: String,
    dispatched_child: Option<String>,
    done_when: Option<String>,
}

struct ChildGuard {
    registry: Arc<ProviderRegistry>,
    id: String,
    cancel: CancellationToken,
    parent_id: String,
    done: CancellationToken,
    approvals: Option<Arc<PermissionManager>>,
    keep_cache: bool,
    resident: bool,
}

impl ChildGuard {
    fn handed_off(&self) -> bool {
        self.registry
            .subagent_runs
            .lock()
            .expect("subagent runs")
            .get(&self.id)
            .and_then(|r| r.hot.as_ref())
            .is_some_and(|h| h.detached.load(Ordering::Acquire))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.handed_off() {
            return;
        }
        self.cancel.cancel();
        if let Some(permissions) = &self.approvals {
            permissions.cancel_background_child(&self.id);
        }
        if let Some(n) = self.registry.cache_keepalive.subagents.lock().expect("subagents").get_mut(&self.parent_id) {
            *n = n.saturating_sub(1);
        }
        self.registry.cache_keepalive.child_quota_notes.lock().expect("child quota notes").remove(&self.id);
        // Team cards never go back to ordinary idle protection. Only a resident
        // with an unfinished quota wait can keep its reusable baseline.
        let team_kind = self
            .registry
            .store()
            .and_then(|store| store.read_with(|db| harness_store::team::kind_for_card(db, &self.id)).ok().flatten());
        let quota_held = self.registry.child_quota_held(&self.id);
        let keep = match team_kind {
            Some(TeamKind::Resident) => quota_held && self.registry.child_has_reusable_cache(&self.id),
            Some(TeamKind::OneShot | TeamKind::Review) => false,
            Some(TeamKind::Lead) | None => !self.resident && (self.keep_cache || quota_held),
        };
        if !keep || !self.registry.finish_child_cache(&self.id) {
            self.registry.clear_child_cache(&self.id);
            self.registry.agy_mcp().unregister_session(&self.id);
            if let Some(b) = self.registry.claude_bridge() {
                b.close_session(&self.id);
            }
            if let Some(b) = self.registry.agy_bridge() {
                b.close_session(&self.id);
            }
        }
        self.registry.cache_keepalive.active_subagents.lock().expect("active_subagents").remove(&self.id);
        self.registry.subagent_runs.lock().expect("subagent runs").remove(&self.id);
        self.done.cancel();
    }
}

fn parse_optional_tier(input: &Value) -> std::result::Result<Tier, String> {
    if let Some(val) = input.get("tier").filter(|v| !v.is_null()) {
        return serde_json::from_value(val.clone())
            .map_err(|_| "INVALID_ARGUMENT: subagent 'tier' must be low, med, high, or xhigh".to_owned());
    }
    if let Some(preset) = input.get("preset").and_then(Value::as_str) {
        if let Ok(tier) = serde_json::from_value::<Tier>(json!(preset.to_ascii_lowercase())) {
            return Ok(tier);
        }
    }
    Ok(Tier::Med)
}

fn parse_optional_thinking(input: &Value) -> std::result::Result<Option<ThinkingLevel>, String> {
    match input.get("thinking").filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(val) => serde_json::from_value(val.clone()).map(Some).map_err(|_| {
            "INVALID_ARGUMENT: subagent 'thinking' must be off, low, medium, high, xhigh, or max".to_owned()
        }),
    }
}

fn parse_context_mode(input: &Value) -> std::result::Result<&'static str, String> {
    match input.get("context").and_then(Value::as_str) {
        None | Some("fork") => Ok("fork"),
        Some("fresh") => Ok("fresh"),
        Some(other) => Err(format!("unsupported subagent context '{other}'")),
    }
}

fn parse_optional_resume(input: &Value) -> std::result::Result<Option<String>, String> {
    match input.get("resume").filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(val) => val
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| "INVALID_ARGUMENT: subagent 'resume' must be a non-empty subagent name or ID".to_owned()),
    }
}

fn post_seal_ledger_notes(store: &Store, session_id: &str, sealed_at_ms: i64) -> String {
    let rows = store.read_with(|c| {
        let mut q = c.prepare(
            "SELECT kind, COALESCE(status, ''), content FROM ledger_note WHERE session_id = ?1 AND updated_at_ms > ?2 ORDER BY created_at_ms ASC LIMIT 20",
        )?;
        let iter = q.query_map((session_id, sealed_at_ms), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out = Vec::new();
        for row in iter {
            out.push(row?);
        }
        Ok(out)
    }).unwrap_or_default();
    if rows.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    for (kind, status, content) in rows {
        let kind = harness_context::skeletal_tower::note_display_kind(&kind);
        let tag = if status.is_empty() { kind.to_owned() } else { format!("{kind}/{status}") };
        lines.push(format!("- [{tag}] {}", content.trim()));
    }
    bounded(
        &lines.join(
            "
",
        ),
        4000,
    )
}

fn build_fork_user_prompt(notes: &str, brief: &str) -> String {
    const IDENTITY: &str = "你是子代理，不是主代理。系统提示中的项目背景和账本属于主代理的工作环境，仅供参考。只完成下面这一个任务，不要续做账本里的其他待办，不要修改主代理的账本、笔记或记忆；用当前工具支持的方式记录自己的任务进展。每隔几步用 report 汇报一次进度（与其他工具在同一批里并发调用，不单独占一个回合）；有可视成果时在 images 里附上工作区内的图片路径。完成后返回简明的发现、证据和下一步建议。";
    if notes.is_empty() {
        format!(
            "[子代理身份声明]
{IDENTITY}

[任务]
{brief}"
        )
    } else {
        format!(
            "[最新账本笔记（封口后新增）]
{notes}

[子代理身份声明]
{IDENTITY}

[任务]
{brief}"
        )
    }
}

#[cfg(test)]
#[test]
fn fork_prompt_separates_parent_notes_from_child_progress() {
    let brief = "Synthetic task: locate the parser error.\n完成条件：给出证据。";
    for notes in ["", "Synthetic parent ledger excerpt"] {
        let prompt = build_fork_user_prompt(notes, brief);
        assert!(prompt.contains("不要修改主代理的账本、笔记或记忆"));
        assert!(prompt.contains("用当前工具支持的方式记录自己的任务进展"));
        assert!(!prompt.contains("不要写账本、笔记或记忆"));
        assert!(prompt.ends_with(brief));
        if !notes.is_empty() {
            assert!(prompt.starts_with(&format!("[最新账本笔记（封口后新增）]\n{notes}\n\n")));
        }
    }
}

impl SessionToolRunner {
    pub(super) fn execute_observed(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let runner = self.clone();
        Box::pin(async move {
            let mut result = runner.execute_once(call_id.clone(), name.clone(), input.clone(), cancel.clone()).await;
            tool_images::retain(&runner, &call_id, &name, &mut result);
            if name == "subagent" || result.is_behavior_soft_reject() {
                return result;
            }
            let features = runner.features.lock().expect("features").clone();
            if !features.enable_anti_slump || features.anti_slump_mode != AntiSlumpMode::Subagent {
                runner.slump_context.lock().expect("slump context").failures.clear();
                return result;
            }
            let automatic = {
                let mut context = runner.slump_context.lock().expect("slump context");
                if context.tier != Tier::Low {
                    context.failures.clear();
                    return result;
                }
                if context.consulted {
                    return result;
                }
                let outcomes = if !result.slump_outcomes.is_empty() {
                    result.slump_outcomes.clone()
                } else if let Some(signal) = &result.slump_signal {
                    vec![Some(signal.clone())]
                } else if !result.is_error
                    && (harness_runtime::SlumpGuard::is_tracked_tool(&name)
                        || result.tracked_op_succeeded
                        || result.applied_file_changes > 0)
                {
                    vec![None]
                } else {
                    Vec::new()
                };
                for outcome in outcomes {
                    if let Some(signal) = outcome {
                        let label = signal.label().to_owned();
                        let detail = format!(
                            "Tool: {name}\nArguments: {}\nFailure: {label}\nOutput excerpt:\n{}",
                            bounded(&input.to_string(), 2000),
                            bounded(&result.output, 2500)
                        );
                        context.failures.push((label, detail));
                    } else {
                        context.failures.clear();
                    }
                }
                if context.failures.len() < 2 {
                    None
                } else {
                    context.consulted = true;
                    let start = context.failures.len().saturating_sub(2);
                    let recent: Vec<(String, String)> = context.failures.drain(..).skip(start).collect();
                    Some((context.user_input.clone(), recent))
                }
            };
            if let Some((request, recent)) = automatic {
                let labels: Vec<String> = recent.iter().map(|(l, _)| l.clone()).collect();
                let failures: Vec<String> = recent.into_iter().map(|(_, d)| d).collect();
                let trigger_reason = format!("连续 {} 次工具失败：{}", labels.len(), labels.join(" → "));
                let files = runner.workset_anchors();
                // 失败命令里点名的文件也要给到子代理：只靠 file_workset 时，纯 bash 失败的回合常常一个锚点都没有，
                // 子代理只能复述两个失败标记，主模型就会抱怨"不存在可采纳的结论"。
                // Files named by the failed commands are added too: a bash-only failure turn often has an
                // empty file_workset, and a brief without anchors yields a conclusion made of failure labels.
                let referenced = runner.failure_file_anchors(&failures);
                let brief = format!(
                    "Original user request:\n{}\nConsecutive failed tool operations (recorded by Harness):\n{}\nRelevant workset files and anchors:\n{}{}\n前面失败的做法不要重试。Do not repeat the failed operations above. Diagnose the blockage and return a concrete safe next step. This is an advisory consultation; do not perform writes or execute commands.",
                    bounded(&request, 6000),
                    failures.join("\n\n"),
                    files,
                    referenced
                );
                let child = runner
                    .execute_subagent(
                        CallId::new(format!("{}-anti-slump", call_id.as_str())),
                        json!({
                            "brief": brief,
                            "trigger_reason": trigger_reason,
                            "tier": "med",
                            "allow_write": false,
                            "automatic": true
                        }),
                        cancel,
                    )
                    .await;
                let note = if child.is_error {
                    format!(
                        "Harness 运行时状态通告（非工具输出；主会话保持原模型不变）。\n\
                        连续两次工具执行失败后，Harness 运行时尝试派发只读诊断子代理，但未能完成：{}\n\
                        请勿重复此前失败的命令，改用其他方式排查。",
                        child.output
                    )
                } else {
                    format!(
                        "Harness 运行时诊断通告（非工具输出；主会话保持原模型不变）。\n\
                        连续两次工具执行失败后，Harness 运行时已自动派发只读诊断子代理完成排查。以下是子代理给出的安全下一步建议，请直接采纳并据此调整操作（勿重复已失败的命令）：\n\n{}",
                        child.output
                    )
                };
                result.harness_notes.push(("harness_runtime".to_owned(), note));
                result.applied_file_changes += child.applied_file_changes;
            }
            result
        })
    }

    fn workset_anchors(&self) -> String {
        self.store
            .read_with(|c| {
                let mut q = c.prepare(
                    "SELECT path_display, rev_short FROM file_workset WHERE session_id = ?1 ORDER BY is_pinned DESC, is_hot DESC, last_touched_seq DESC LIMIT 8",
                )?;
                let entries = q
                    .query_map([&self.session_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if entries.is_empty() {
                    return Ok("No recorded workset files.".to_owned());
                }
                Ok(entries
                    .into_iter()
                    .map(|(path, rev)| {
                        let excerpt = harness_tools::files::read_file(
                            &self.workspace_root,
                            &path,
                            harness_tools::files::ReadOptions {
                                start: Some(1),
                                end: Some(24),
                                ..Default::default()
                            },
                        )
                        .ok()
                        .map(|r| bounded(&r.content, 1600))
                        .unwrap_or_default();
                        format!("{path} rev={rev}\n{excerpt}")
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            })
            .unwrap_or_else(|_| "No recorded workset files.".into())
    }

    /// 从失败调用的参数里挑出源码文件名，附上有界摘录作为子代理锚点。
    /// Pick source files named in the failed calls and attach bounded excerpts as subagent anchors.
    fn failure_file_anchors(&self, failures: &[String]) -> String {
        const SOURCE_EXTENSIONS: [&str; 12] =
            ["rs", "ts", "tsx", "js", "mjs", "cjs", "py", "json", "toml", "md", "txt", "sh"];
        let mut seen = BTreeSet::new();
        let mut sections = Vec::new();
        for detail in failures {
            let Some(arguments) = detail.lines().find_map(|line| line.strip_prefix("Arguments: ")) else {
                continue;
            };
            for token in
                arguments.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '\\' | '-')))
            {
                if sections.len() >= 4 {
                    break;
                }
                let token = token.trim();
                if token.chars().count() < 3 || token.chars().count() > 200 || token.contains("..") {
                    continue;
                }
                let Some(extension) = token.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase())
                else {
                    continue;
                };
                if !SOURCE_EXTENSIONS.contains(&extension.as_str()) || !seen.insert(token.to_ascii_lowercase()) {
                    continue;
                }
                let Ok(read) = harness_tools::files::read_file(
                    &self.workspace_root,
                    token,
                    harness_tools::files::ReadOptions { start: Some(1), end: Some(40), ..Default::default() },
                ) else {
                    continue;
                };
                sections.push(format!("{token} rev={}\n{}", read.rev_short, bounded(&read.content, 1600)));
            }
        }
        if sections.is_empty() {
            String::new()
        } else {
            format!("\nFiles referenced by the failed operations:\n{}", sections.join("\n"))
        }
    }

    /// 完成条件随任务正文过窗；续派沿用上次条件，并说明上次是被中断的 / Completion criteria travel with the brief; resumes inherit them and note an interruption.
    fn with_rollover_context(&self, brief: String, resumed: Option<&str>, done_when: Option<&str>) -> String {
        let stored = |key: &str| {
            resumed
                .and_then(|child| {
                    self.store
                        .read_with(|c| {
                            Ok(c.query_row(
                                "SELECT value_json FROM meta WHERE key=?1",
                                [format!("{key}:{child}")],
                                |r| r.get::<_, String>(0),
                            )?)
                        })
                        .ok()
                })
                .and_then(|value| serde_json::from_str::<String>(&value).ok())
        };
        let mut out = String::new();
        if stored("subagent_paused").is_some() {
            out.push_str("[上次是被换窗上限中断的，不是做完了；之前的结论不代表验收通过。先对照完成条件和账本里未结束的任务继续。]\n\n");
        }
        out.push_str(&brief);
        if let Some(done) = done_when
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| stored("subagent_done_when"))
        {
            out.push_str(&format!("\n\n完成条件（done_when）：{done}\n结束时对每一条回答：达成 / 未达成 / 还能优化。"));
        }
        out
    }

    fn remember_rollover_context(&self, child: &str, paused: bool, done_when: Option<&str>) {
        let paused_key = format!("subagent_paused:{child}");
        let done = done_when
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| (format!("subagent_done_when:{child}"), json!(v).to_string()));
        let result = self.store.write_with(move |tx, _| {
            const UPSERT: &str = "INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json";
            if paused { tx.execute(UPSERT, (&paused_key, "\"1\""))?; }
            else { tx.execute("DELETE FROM meta WHERE key=?1", [&paused_key])?; }
            if let Some((key, value)) = &done { tx.execute(UPSERT, (key, value))?; }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("could not record subagent rollover context: {error}");
        }
    }

    fn file_anchors_from_input(&self, input: &Value) -> String {
        let Some(files) = input.get("files").and_then(Value::as_array) else {
            return String::new();
        };
        let mut sections = Vec::new();
        for item in files.iter().take(8) {
            let Some(path) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let excerpt = harness_tools::files::read_file(
                &self.workspace_root,
                path,
                harness_tools::files::ReadOptions { start: Some(1), end: Some(40), ..Default::default() },
            )
            .map(|r| format!("{path} rev={}\n{}", r.rev_short, bounded(&r.content, 1600)))
            .unwrap_or_else(|e| format!("{path}: unavailable ({e})"));
            sections.push(excerpt);
        }
        if sections.is_empty() {
            String::new()
        } else {
            format!("\n\nRequested file anchors:\n{}", sections.join("\n"))
        }
    }

    pub(super) fn resident_board_changed(&self) {
        if let Ok(Some(root)) = self.store.read_with(|db| harness_store::team::owner_for_card(db, &self.session_id)) {
            append_observed_event(&self.dispatcher, &root, "team.changed", None, json!({}), None, auth::now_ms());
        }
    }

    pub(super) fn child_wait_runner(&self, enabled: bool) -> Option<Self> {
        (enabled && (!self.is_subagent || self.api_child.as_ref().is_some_and(|child| child.team_lead)))
            .then(|| self.clone())
    }

    fn makefun_receipt(&self, context: &str) -> String {
        self.child_override.as_ref().map(|ov| {
            let t = &ov.target;
            let label = ov.label.as_deref().unwrap_or("自动化");
            format!("\n{label} 使用固定路线，忽略 model/thinking/tier/preset 参数。实际模型 {}/{}，thinking={}，context={context}{}。",t.provider_id,t.model_id,thinking_to_str(t.default_thinking), if context=="fresh" {"（未沿用 fork 上下文）"} else {""})
        }).unwrap_or_default()
    }

    pub(super) async fn child_results(
        &self,
        input: &Value,
        cancel: &CancellationToken,
        keeper: Option<(&keeper_run_code::KeeperCallback<'_>, &SessionRunCodeHost)>,
    ) -> std::result::Result<(Value, usize), String> {
        let waiting = input["action"] == "wait";
        let names: Vec<String> = match input.get("names").filter(|_| waiting) {
            None => Vec::new(),
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|_| "INVALID_ARGUMENT: names must be an array of child names")?,
        };
        let any = match input.get("mode").filter(|_| waiting) {
            None => true,
            Some(v) if v == "any" => true,
            Some(v) if v == "all" => false,
            _ => return Err("INVALID_ARGUMENT: mode must be any or all".into()),
        };
        const MAX_WAIT_TIMEOUT_MS: u64 = 3_600_000;
        let timeout = match input.get("timeout_ms") {
            None => 30_000,
            Some(v) => v
                .as_u64()
                .ok_or("INVALID_ARGUMENT: timeout_ms must be a non-negative integer")?
                .min(MAX_WAIT_TIMEOUT_MS),
        };
        let start = tokio::time::Instant::now();
        let registry = self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade);
        let (mut selected, timeout) = keeper
            .and_then(|(k, _)| k.child_selection())
            .map(|(sel, ms)| (sel, ms.min(MAX_WAIT_TIMEOUT_MS)))
            .unwrap_or_else(|| (Vec::new(), timeout));
        let mut drift_backoff_ms = 20u64;
        loop {
            if cancel.is_cancelled() {
                return Err("CANCELLED".into());
            }
            let mut children = sessions::list_subagents(&self.store, registry.as_deref(), &self.session_id, None)
                .map_err(|e| e.to_string())?;
            if waiting {
                // Freeze the default set so old, already delivered reports cannot satisfy a new wait-any.
                if selected.is_empty() {
                    for name in &names {
                        let child = children
                            .iter()
                            .find(|c| {
                                c["child_id"] == *name
                                    || c["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))
                            })
                            .ok_or_else(|| format!("INVALID_ARGUMENT: unknown child {name}"))?;
                        if child["status"] == "running" || child["result_pending"] == true {
                            selected.push(child["child_id"].clone());
                        }
                    }
                    if names.is_empty() {
                        selected.extend(
                            children
                                .iter()
                                .filter(|c| c["status"] == "running" || c["result_pending"] == true)
                                .map(|c| c["child_id"].clone()),
                        );
                    }
                }
                children.retain(|c| selected.contains(&c["child_id"]));
            }
            let running = children.iter().filter(|c| c["status"] == "running").count();
            let ready = running == 0 || (any && running < children.len());
            let remaining = Duration::from_millis(timeout).saturating_sub(start.elapsed());
            if waiting && !ready && !remaining.is_zero() {
                // The completion is persisted before the live slot is removed. If the
                // child finished during the snapshot (or DB has a stale running row not in
                // memory), wait with bounded backoff instead of spinning 100% CPU on SQLite.
                let done = registry
                    .as_ref()
                    .map(|registry| {
                        let live = registry.subagent_runs.lock().expect("subagent runs");
                        children
                            .iter()
                            .filter(|c| c["status"] == "running")
                            .filter_map(|c| live.get(c["child_id"].as_str()?).map(|run| run.done.clone()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if done.len() != running {
                    let poll_delay = remaining.min(Duration::from_millis(drift_backoff_ms));
                    drift_backoff_ms = (drift_backoff_ms.saturating_mul(2)).min(500);
                    if done.is_empty() {
                        tokio::select! {
                            _ = cancel.cancelled() => (),
                            _ = tokio::time::sleep(poll_delay) => (),
                        }
                    } else {
                        tokio::select! {
                            _ = cancel.cancelled() => (),
                            _ = tokio::time::sleep(poll_delay) => (),
                            _ = futures_util::future::select_all(done.into_iter().map(CancellationToken::cancelled_owned).map(Box::pin)) => (),
                        }
                    }
                    continue;
                }
                drift_backoff_ms = 20;
                let wait = async {
                    tokio::select! {
                        _ = cancel.cancelled() => (),
                        _ = tokio::time::sleep(remaining) => (),
                        _ = futures_util::future::select_all(done.into_iter().map(CancellationToken::cancelled_owned).map(Box::pin)) => (),
                    }
                };
                if let Some((k, host)) = keeper {
                    k.wait_children(host, &selected, remaining, wait).await?;
                } else {
                    wait.await;
                }
                continue;
            }
            let mut receipts = Vec::new();
            let mut items = Vec::new();
            for child in children {
                let mut item = json!({"name":child["name"], "child_id":child["child_id"], "status":child["status"],
                    "task_summary":child["task_summary"], "last_activity_at_ms":child["last_activity_at_ms"],
                    "failure_reason":child["failure_reason"], "resumable":child["resumable"]});
                if (waiting || child["result_pending"] == true)
                    && child["status"] != "running"
                    && !child["report"].is_null()
                {
                    item["report"] = child["report"].clone();
                    if let Some(id) = child["receipt_id"].as_str() {
                        receipts.push((id.to_owned(), child["changes"].as_u64().unwrap_or(0) as usize));
                    }
                }
                items.push(item);
            }
            let mut result = json!({"items":items});
            if waiting {
                result["timed_out"] = json!(!ready);
            }
            let changes = if receipts.is_empty() {
                0
            } else {
                self.store
                    .write_with(move |tx, _| {
                        let mut changes = 0;
                        for (id, count) in receipts {
                            if harness_store::mark_job_notification_delivered_in_tx(tx, &id, auth::now_ms())? {
                                changes += count;
                            }
                        }
                        Ok(changes)
                    })
                    .map_err(|e| e.to_string())?
            };
            return Ok((result, changes));
        }
    }

    pub(super) async fn dispatch_subagent(
        &self,
        call_id: CallId,
        input: Value,
        cancel: CancellationToken,
        origin: Option<RunId>,
    ) -> ToolExecResult {
        match input.get("action") {
            Some(action) if action == "list" || action == "wait" => {
                return match self.child_results(&input, &cancel, None).await {
                    Ok((value, changes)) => {
                        let mut result = ToolExecResult::ok_readonly(value.to_string());
                        result.applied_file_changes = changes;
                        result
                    }
                    Err(error) => subagent_error(error),
                };
            }
            None => {}
            Some(_) => {
                return subagent_error(
                    "INVALID_ARGUMENT: subagent 'action' must be list or wait (omit to dispatch or resume)",
                )
            }
        }
        if self.is_subagent
            && (self.team_job.is_none() || !self.api_child.as_ref().is_some_and(|child| child.team_lead))
        {
            return subagent_error("Only the Ultra main session or a team lead can dispatch");
        }
        if let Err(error) = dispatch_task(&input) {
            return subagent_error(error);
        }
        if input.get("team_card").is_some() && input["background"] == false {
            return subagent_error("Team cards require a background fresh SDK or native API child");
        }
        match input.get("background") {
            Some(Value::Bool(false)) => {
                if self
                    .subagent_registry
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .is_some_and(|r| r.manages_child_handoffs())
                {
                    return self.foreground_child_wait(call_id, input, cancel).await;
                }
                return self.execute_subagent(call_id, input, cancel).await;
            }
            None | Some(Value::Bool(true)) => {}
            Some(_) => return subagent_error("INVALID_ARGUMENT: subagent 'background' must be a boolean"),
        }
        if cancel.is_cancelled() {
            return subagent_error("CANCELLED");
        }
        let Some(origin_run) = origin.map(|run| run.to_string()) else {
            return subagent_error("后台子代理只能从活跃回合派发");
        };
        let runner = self.clone();
        let (send, receive) = oneshot::channel();
        tokio::spawn(async move {
            let mut bg = BackgroundDispatch {
                admission_cancel: cancel,
                by_lead: runner.api_child.as_ref().is_some_and(|c| c.team_lead),
                origin_run,
                admission: Some(send),
                job: None,
            };
            let (result, _) = runner.run_subagent(call_id, input, CancellationToken::new(), Some(&mut bg)).await;
            if let Some(reply) = bg.admission.take() {
                let _ = reply.send(result);
            }
        });
        receive.await.unwrap_or_else(|_| subagent_error("后台子代理派发中断"))
    }

    pub(super) fn hot_child_wait_ref(&self, call: &CallId) -> Option<Value> {
        // Only explicitly supervised foreground calls can outlive their HTTP waiter.
        if !self.hot_child_replies.lock().unwrap().contains_key(call.as_str()) {
            return None;
        }
        let registry = self.subagent_registry.as_ref()?.upgrade()?;
        registry
            .hot_foreground_id(&self.session_id, call)
            .map(|child| json!({"kind":"child","call_id":call,"child_id":child}))
    }

    pub(super) fn restore_hot_child_wait(&self, call: &CallId, wait: &Value) -> std::result::Result<(), String> {
        if wait["kind"] != "child"
            || wait["call_id"] != call.as_str()
            || !self.hot_child_replies.lock().unwrap().contains_key(call.as_str())
        {
            return Err("no original child wait for this callback".into());
        }
        Ok(())
    }

    async fn foreground_child_wait(&self, call: CallId, input: Value, cancel: CancellationToken) -> ToolExecResult {
        let (tx, mut rx, fresh) = {
            let mut replies = self.hot_child_replies.lock().unwrap();
            match replies.entry(call.to_string()) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    e.insert(tx.clone());
                    (tx, rx, true)
                }
                std::collections::hash_map::Entry::Occupied(e) => (e.get().clone(), e.get().subscribe(), false),
            }
        };
        if fresh {
            let parent = self.clone();
            let id = call.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let result = parent.execute_subagent(id, input, cancel).await;
                tx.send_replace(Some(result));
            });
        }
        let completed = async { rx.wait_for(Option::is_some).await.ok().and_then(|v| v.clone()) };
        tokio::pin!(completed);
        let result = tokio::select! {
            result=&mut completed=>result,
            _=cancel.cancelled()=>{
                if let Some(reg)=self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade) {
                    if let Some(id)=reg.hot_foreground_id(&self.session_id,&call) {
                        if let Some(run)=reg.subagent_runs.lock().unwrap().get(&id) {run.cancel.cancel();}
                    }
                }
                completed.await
            }
        };
        self.hot_child_replies.lock().unwrap().remove(call.as_str());
        result.unwrap_or_else(|| subagent_error("child result was not available; dispatch was not repeated"))
    }

    pub(super) async fn execute_subagent(
        &self,
        call_id: CallId,
        input: Value,
        cancel: CancellationToken,
    ) -> ToolExecResult {
        self.execute_subagent_detailed(call_id, input, cancel).await.0
    }

    pub(super) async fn execute_subagent_detailed(
        &self,
        call_id: CallId,
        input: Value,
        cancel: CancellationToken,
    ) -> (ToolExecResult, SubagentRunMeta) {
        self.run_subagent(call_id, input, cancel, None).await
    }

    async fn run_subagent(
        &self,
        call_id: CallId,
        input: Value,
        cancel: CancellationToken,
        mut background: Option<&mut BackgroundDispatch>,
    ) -> (ToolExecResult, SubagentRunMeta) {
        // Automatic sessions pin the child route at creation, even across restarts.
        // A fork can only inherit the exact parent route; otherwise start fresh.
        let mut input = input;
        if self.child_override.is_some() {
            if let Some(obj) = input.as_object_mut() {
                for key in ["tier", "preset", "model", "thinking"] {
                    obj.remove(key);
                }
            }
        }
        let brief_base = match dispatch_task(&input) {
            Ok(task) => task,
            Err(error) => return (subagent_error(error), SubagentRunMeta::default()),
        };
        let task_summary = task_summary(brief_base);
        let name_base = match input.get("name").filter(|name| !name.is_null()) {
            None => short_name(&task_summary).to_lowercase(),
            Some(name) => match name.as_str().filter(|s| s.chars().any(char::is_alphanumeric)) {
                Some(name) => short_name(name),
                None => {
                    return (
                        subagent_error("INVALID_ARGUMENT: subagent 'name' must contain a letter or number"),
                        SubagentRunMeta::default(),
                    )
                }
            },
        };
        let tier = match parse_optional_tier(&input) {
            Ok(t) => t,
            Err(reason) => {
                let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                return (
                    ToolExecResult {
                        images: Vec::new(),
                        output,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                        hot_files: Vec::new(),
                    },
                    SubagentRunMeta::default(),
                );
            }
        };
        let thinking_override = match parse_optional_thinking(&input) {
            Ok(t) => t,
            Err(reason) => {
                let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                return (
                    ToolExecResult {
                        images: Vec::new(),
                        output,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                        hot_files: Vec::new(),
                    },
                    SubagentRunMeta::default(),
                );
            }
        };
        // Foreground, background, resume and automatic dispatch all enter here.
        // Hold the permit through completion, not just the background admission reply.
        let _slot = if let Some(slots) = &self.child_slots {
            let queued = background.as_ref().map_or(&cancel, |bg| &bg.admission_cancel);
            tokio::select! {
                biased;
                _ = queued.cancelled() => return (subagent_error("CANCELLED"), SubagentRunMeta::default()),
                permit = slots.acquire() => Some(permit.expect("child semaphore never closed")),
            }
        } else {
            None
        };
        let automatic = input["automatic"].as_bool() == Some(true);
        let perspective =
            match input.get("perspective").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                Some(key) => match harness_context::sandwich::find_ultra_review_perspective(key) {
                    Some(p) => Some(p),
                    None => {
                        return (
                            subagent_error(format!("INVALID_ARGUMENT: unknown ultra review perspective '{key}'")),
                            SubagentRunMeta::default(),
                        )
                    }
                },
                None => None,
            };
        let lead = self.api_child.as_ref().is_some_and(|child| child.team_lead);
        if self.is_subagent && (!lead || self.team_job.is_none()) {
            return (
                subagent_error("Only the Ultra main session or a team lead can dispatch"),
                SubagentRunMeta::default(),
            );
        }
        let supplied_kind: Option<TeamKind> = match input.get("kind") {
            None => None,
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(kind) => Some(kind),
                Err(_) => {
                    return (
                        subagent_error("kind must be lead, one_shot, resident, or review"),
                        SubagentRunMeta::default(),
                    )
                }
            },
        };
        let requested_context = if (automatic || perspective.is_some() || supplied_kind.is_some() || lead)
            && input.get("context").is_none()
        {
            "fresh"
        } else {
            match parse_context_mode(&input) {
                Ok(c) => c,
                Err(reason) => {
                    let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                    return (
                        ToolExecResult {
                            images: Vec::new(),
                            output,
                            is_error: true,
                            applied_file_changes: 0,
                            squash_requested: false,
                            tracked_op_succeeded: false,
                            preflight_status: None,
                            slump_signal: None,
                            slump_outcomes: Vec::new(),
                            harness_notes: Vec::new(),
                            hot_files: Vec::new(),
                        },
                        SubagentRunMeta::default(),
                    );
                }
            }
        };
        let resume_id = match parse_optional_resume(&input) {
            Ok(r) => r,
            Err(reason) => {
                let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                return (
                    ToolExecResult {
                        images: Vec::new(),
                        output,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                        hot_files: Vec::new(),
                    },
                    SubagentRunMeta::default(),
                );
            }
        };
        let resumed_meta = if let Some(ref selector) = resume_id {
            let meta = match sessions::lookup_resumable_child(&self.store, &self.session_id, selector) {
                Ok(meta) => meta,
                Err(reason) => return (subagent_error(reason), SubagentRunMeta::default()),
            };
            if self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade).is_some_and(|registry| {
                registry.subagent_runs.lock().expect("subagent runs").contains_key(&meta.child_id)
            }) {
                return (
                    subagent_error(format!("SUBAGENT_STILL_RUNNING: subagent '{selector}' is still running")),
                    SubagentRunMeta::default(),
                );
            }
            Some(meta)
        } else {
            None
        };
        let is_resume = resumed_meta.is_some();
        if is_resume && (supplied_kind.is_some() || input.get("team_card").is_some()) {
            return (
                subagent_error("Resume inherits the existing card; omit kind and team_card"),
                SubagentRunMeta::default(),
            );
        }
        let resumed_kind = match resumed_meta.as_ref() {
            Some(meta) => match self.store.read_with(|db| harness_store::team::kind_for_card(db, &meta.child_id)) {
                Ok(kind) => kind,
                Err(error) => return (subagent_error(error), SubagentRunMeta::default()),
            },
            None => None,
        };
        let fresh_kind = (!is_resume && (lead || supplied_kind.is_some() || input.get("team_card").is_some()))
            .then(|| supplied_kind.unwrap_or(if perspective.is_some() { TeamKind::Review } else { TeamKind::OneShot }));
        if lead && !matches!(fresh_kind.or(resumed_kind), Some(TeamKind::OneShot | TeamKind::Resident)) {
            return (
                subagent_error("A lead can dispatch or resume only its one_shot or resident members"),
                SubagentRunMeta::default(),
            );
        }
        if fresh_kind == Some(TeamKind::Resident) && !lead {
            return (subagent_error("Only an active lead can dispatch a resident"), SubagentRunMeta::default());
        }
        if resumed_kind == Some(TeamKind::Resident) {
            let child = &resumed_meta.as_ref().expect("resident resume").child_id;
            match self.store.read_with(|db| harness_store::team::resident_phase(db, child)) {
                Ok(Some(phase)) if phase == "released" => return (
                    subagent_error(
                        "This resident was released when its lead was accepted or stopped; dispatch a fresh resident",
                    ),
                    SubagentRunMeta::default(),
                ),
                Ok(_) => {}
                Err(error) => return (subagent_error(error), SubagentRunMeta::default()),
            }
        }
        let insert_row = resumed_meta.as_ref().is_none_or(|m| m.parent_session_id.is_none());
        let explicit_tier = input.get("tier").filter(|v| !v.is_null()).is_some()
            || input
                .get("preset")
                .and_then(Value::as_str)
                .is_some_and(|p| matches!(p.to_ascii_lowercase().as_str(), "low" | "med" | "high" | "xhigh"));
        let explicit_allow_write = input.get("allow_write").and_then(Value::as_bool);
        let explicit_model_opt =
            input.get("model").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        if resumed_kind == Some(TeamKind::Resident)
            && (explicit_tier || explicit_model_opt.is_some() || thinking_override.is_some())
        {
            return (
                subagent_error("A resident resumes on its last route; omit tier, preset, model and thinking"),
                SubagentRunMeta::default(),
            );
        }
        let registry = self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade);
        let parent_snap =
            registry.as_ref().filter(|_| !is_resume && requested_context == "fork").and_then(|registry| {
                registry.cache_keepalive.parents.lock().expect("cache parents").get(&self.session_id).cloned()
            });
        let requested_context = if self.child_override.as_ref().is_some_and(|ov| {
            let target = &ov.target;
            parent_snap.as_ref().is_some_and(|snap| {
                snap.provider_id != target.provider_id.as_str()
                    || snap.model_id != target.model_id
                    || snap.thinking != target.default_thinking
            })
        }) {
            "fresh"
        } else {
            requested_context
        };
        if let Some(snap) = parent_snap.as_ref().filter(|snap| snap.supports_fork && requested_context == "fork") {
            let qualified_model = format!("{}/{}", snap.provider_id, snap.model_id);
            let mut conflicts = Vec::new();
            if explicit_tier && tier != snap.tier {
                conflicts.push("tier");
            }
            if explicit_model_opt.as_deref().is_some_and(|m| m != snap.model_id && m != qualified_model) {
                conflicts.push("model");
            }
            if thinking_override.is_some_and(|t| t != snap.thinking) {
                conflicts.push("thinking");
            }
            if !conflicts.is_empty() {
                return (subagent_error(format!("subagent context=fork inherits the parent route; conflicting {}. Use context=fresh to override it.", conflicts.join(", "))), SubagentRunMeta::default());
            }
        }
        let extra_anchors = self.file_anchors_from_input(&input);
        let shared_brief =
            if extra_anchors.is_empty() { brief_base.to_owned() } else { format!("{brief_base}{extra_anchors}") };
        let shared_brief = self.with_rollover_context(
            shared_brief,
            resumed_meta.as_ref().map(|m| m.child_id.as_str()),
            input["done_when"].as_str(),
        );
        let full_brief = match perspective {
            Some(p) => harness_context::sandwich::build_review_subagent_brief(&shared_brief, p),
            None => shared_brief,
        };
        #[allow(unused_mut)]
        let mut timeout_ms = if automatic {
            input["timeout_ms"].as_u64().unwrap_or(60_000).clamp(100, 120_000)
        } else {
            input["timeout_ms"].as_u64().unwrap_or(600_000).clamp(100, 3_600_000)
        };
        #[cfg(test)]
        if let Some(ov) = *self.subagent_timeout_override_ms.lock().expect("timeout override") {
            timeout_ms = ov.clamp(100, 3_600_000);
        }
        let trigger = input["trigger"].as_str().unwrap_or(if automatic { "anti_slump" } else { "manual" });
        let parent_readonly = lead && self.readonly_tool_access.is_some();
        if parent_readonly && explicit_allow_write == Some(true) {
            return (subagent_error("A read-only lead cannot dispatch a writable member"), SubagentRunMeta::default());
        }
        let readonly = parent_readonly
            || automatic
            || explicit_allow_write
                .map(|aw| !aw)
                .unwrap_or_else(|| resumed_meta.as_ref().map(|m| m.readonly).unwrap_or(false));
        let rationale_opt = input.get("rationale").and_then(Value::as_str).map(str::to_owned);
        let trigger_reason = input.get("trigger_reason").and_then(Value::as_str).map(str::to_owned).or_else(|| {
            if automatic {
                Some("连续工具失败自动触发只读诊断".to_owned())
            } else {
                rationale_opt.clone().or_else(|| resumed_meta.as_ref().and_then(|m| m.trigger_reason.clone()))
            }
        });
        let started = std::time::Instant::now();
        let child_id = resumed_meta.as_ref().map(|m| m.child_id.clone()).unwrap_or_else(|| {
            format!(
                "{}-subagent-{}",
                self.session_id,
                auth::random_secret().unwrap_or_else(|e| {
                    eprintln!("subagent invocation id generation failed for {call_id}: {e}");
                    format!("{}-{}", call_id, auth::now_ms())
                })
            )
        });
        let name_base = if is_resume && insert_row { sessions::legacy_child_name(&child_id) } else { name_base };
        let ultra_root = !self.is_subagent
            && (fresh_kind.is_some() || perspective.is_some())
            && crate::agy_mcp::team::ultra_enabled(&self.store, &self.session_id);
        if fresh_kind.is_some() && !lead && !ultra_root {
            return (subagent_error("Team cards require an Ultra root or active lead"), SubagentRunMeta::default());
        }
        let review_lens = !is_resume && ultra_root && perspective.is_some() && requested_context == "fresh";
        let default_kind = fresh_kind.or_else(|| review_lens.then_some(TeamKind::Review));
        let mut resolved_tier = if explicit_tier {
            tier
        } else if let Some(meta) = resumed_meta.as_ref() {
            meta.tier
        } else if let Some(kind) = default_kind {
            let defaults = match session_settings::ultra_default_tiers(&self.store) {
                Ok(defaults) => defaults,
                Err(error) => return (subagent_error(error), SubagentRunMeta::default()),
            };
            match kind {
                TeamKind::Lead => defaults.lead,
                TeamKind::OneShot => defaults.one_shot,
                TeamKind::Resident => defaults.resident,
                TeamKind::Review => defaults.review,
            }
        } else {
            tier
        };

        // Defer tool.state: running until after route/team validation succeeds so
        // early validation errors cannot leave a permanently dangling running card.

        let target = if let Some(ov) = &self.child_override {
            let target = &ov.target;
            Ok((
                target.provider_id.to_string(),
                target.model_id.clone(),
                thinking_to_str(target.default_thinking).to_owned(),
            ))
        } else if let Some(meta) =
            resumed_meta.as_ref().filter(|m| !explicit_tier && !m.provider_id.is_empty() && !m.model_id.is_empty())
        {
            let default_thinking = serde_json::to_value(meta.thinking)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "medium".to_owned());
            Ok((meta.provider_id.clone(), meta.model_id.clone(), default_thinking))
        } else {
            self.store.read_with(|c| {
                let mut q = c.prepare(
                    "SELECT primary_provider_id, primary_model_id, default_thinking FROM tier_binding WHERE tier = ?1 AND ((scope = 'machine' AND owner_id = 'default') OR (scope = 'project' AND owner_id = ?2)) ORDER BY CASE scope WHEN 'project' THEN 0 ELSE 1 END LIMIT 1",
                )?;
                Ok(q.query_row(
                    (serde_json::to_value(resolved_tier).unwrap().as_str().unwrap(), &self.workspace_id),
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
                )?)
            }).map_err(|e| e.to_string())
        };

        let mut total_changes = 0usize;
        let mut usage_out: Option<TokenUsage> = None;
        let mut usage_is_partial = false;
        let mut actual_model: Option<String> = None;
        let mut usage_request_key = call_id.to_string();
        let mut resolved_provider: Option<String> = None;
        let mut resolved_model: Option<String> = None;
        let mut actual_context: &'static str = if is_resume { "resume" } else { "fresh" };
        let mut context_fallback_reason: Option<String> = None;
        let mut resume_fallback_reason: Option<String> = None;
        let mut timed_out = false;
        let mut has_partial = false;
        let mut dispatched_child = None;
        let mut has_child_session = false;
        let mut was_cancelled = false;
        let mut api_error = None;
        let mut child_name = String::new();
        let mut live_guard = None;

        let result = if let Ok((mut provider_id, mut model_id, default_thinking)) = target {
            if let Some(registry) = registry {
                if resumed_kind.is_some()
                    && explicit_tier
                    && resumed_meta.as_ref().is_some_and(|m| provider_id != m.provider_id)
                {
                    return (subagent_error("Cannot resume a team card on a tier bound to another provider; choose a tier on the original provider or dispatch fresh"), SubagentRunMeta::default());
                }
                let fork_snap = if !is_resume && requested_context == "fork" {
                    match parent_snap {
                        Some(snap) if snap.supports_fork => {
                            actual_context = "fork";
                            Some(snap)
                        }
                        Some(snap) => {
                            context_fallback_reason =
                                snap.fallback_reason.or_else(|| Some("channel_fork_unsupported".to_owned()));
                            None
                        }
                        None => {
                            context_fallback_reason = Some("parent_context_unavailable".to_owned());
                            None
                        }
                    }
                } else {
                    None
                };

                let brief_preview = bounded(&full_brief, 12000);
                let (thinking, fork_system, fork_tools_schema, fork_supports_effort, fork_catalog, fork_brief) =
                    if let Some(snap) = fork_snap {
                        provider_id = snap.provider_id;
                        model_id = snap.model_id;
                        resolved_tier = snap.tier;
                        let notes = post_seal_ledger_notes(&self.store, &self.session_id, snap.sealed_at_ms);
                        let prompt = build_fork_user_prompt(&notes, &full_brief);
                        (
                            snap.thinking,
                            Some(snap.system_layers),
                            Some(snap.tools_schema),
                            snap.supports_effort,
                            snap.catalog,
                            prompt,
                        )
                    } else {
                        if let Some(explicit_model) = explicit_model_opt.as_deref() {
                            match resolve_subagent_model(&registry, &provider_id, explicit_model) {
                                Ok(route) => (provider_id, model_id) = route,
                                Err(error) => return (subagent_error(error), SubagentRunMeta::default()),
                            }
                        }
                        let t: ThinkingLevel = thinking_override.unwrap_or_else(|| {
                            serde_json::from_value(json!(default_thinking)).unwrap_or(ThinkingLevel::Medium)
                        });
                        (t, None, None, false, None, full_brief)
                    };
                let team_route = registry.get_provider(&provider_id).is_some_and(|entry| match entry.kind.as_str() {
                    "claude" | "claude-bridge" => registry
                        .claude_bridge()
                        .is_some_and(|bridge| bridge.channel() != harness_providers::ClaudeChannel::InteractiveCli),
                    "agy" => false,
                    _ => entry.provider.is_some(),
                });
                if resumed_kind.is_some() && resumed_meta.as_ref().is_some_and(|m| provider_id != m.provider_id) {
                    return (subagent_error("Cannot change provider when resuming a team card; choose a tier on the original provider or dispatch fresh"), SubagentRunMeta::default());
                }
                if resumed_kind.is_some() && (background.is_none() || !team_route) {
                    return (
                        subagent_error("Resume a team card as a background SDK or native API child"),
                        SubagentRunMeta::default(),
                    );
                }
                let team_root = ultra_root && registry.agy_mcp().has_team_root(&self.session_id);
                let team_kind = fresh_kind.or_else(|| {
                    (review_lens && team_root && background.is_some() && team_route).then_some(TeamKind::Review)
                });
                let team = if let Some(kind) = team_kind {
                    if (!lead && !team_root)
                        || background.is_none()
                        || requested_context != "fresh"
                        || !team_route
                        || (perspective.is_some() && kind != TeamKind::Review)
                    {
                        return (subagent_error("Team cards require a background fresh SDK or native API child; perspective requires kind:review"), SubagentRunMeta::default());
                    }
                    let empty = json!({});
                    let card = input.get("team_card").unwrap_or(&empty);
                    match crate::agy_mcp::team::card_spec(brief_base, card, &self.workspace_root) {
                        Ok(spec) => {
                            if kind == TeamKind::Lead
                                && matches!(
                                    &spec.acceptance,
                                    Some(harness_store::team::TeamAcceptance::NamedTest { exact_pytest: Some(_), .. })
                                )
                            {
                                return (subagent_error("Exact pytest acceptance requires a non-lead card; leads can have still-running member writes after their turn"), SubagentRunMeta::default());
                            }
                            if readonly
                                && matches!(
                                    &spec.acceptance,
                                    Some(harness_store::team::TeamAcceptance::NamedTest { .. })
                                )
                            {
                                return (
                                    subagent_error("Named test cards must allow host bash; use allow_write:true"),
                                    SubagentRunMeta::default(),
                                );
                            }
                            Some(spec)
                        }
                        Err(error) => return (subagent_error(error), SubagentRunMeta::default()),
                    }
                } else {
                    None
                };
                resolved_provider = Some(provider_id.clone());
                resolved_model = Some(model_id.clone());
                append_observed_event(
                    &self.dispatcher,
                    &self.session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id,
                        "name": "subagent",
                        "state": "running",
                        "child_id": (!is_resume).then_some(child_id.as_str()),
                        "effect_class": if readonly { "read" } else { "exec" },
                        "rationale": rationale_opt,
                        "trigger_reason": trigger_reason,
                        "tier": resolved_tier,
                        "readonly": readonly,
                        "automatic": automatic,
                        "trigger": trigger,
                        "brief": brief_preview,
                    }),
                    None,
                    auth::now_ms(),
                );
                let child_cancel = cancel.child_token();
                let done = CancellationToken::new();
                let already_active = {
                    let mut runs = registry.subagent_runs.lock().expect("subagent runs");
                    match runs.entry(child_id.clone()) {
                        std::collections::hash_map::Entry::Occupied(_) => true,
                        std::collections::hash_map::Entry::Vacant(slot) => {
                            slot.insert(subagent_background::LiveRun {
                                parent: self.session_id.clone(),
                                cancel: child_cancel.clone(),
                                done: done.clone(),
                                dispatch_seq: None,
                                readonly,
                                hot: None,
                            });
                            false
                        }
                    }
                };
                if already_active {
                    Err(format!("SUBAGENT_STILL_RUNNING: subagent '{child_id}' is still running"))
                } else {
                    let child_run_seq =
                        if is_resume { sessions::next_run_seq_for_stream(&self.store, &child_id) } else { 1 };
                    // Provider tool call IDs may repeat across turns; each dispatch invocation is unique.
                    usage_request_key =
                        if child_run_seq == 1 { child_id.clone() } else { format!("{child_id}-run-{child_run_seq}") };
                    *registry
                        .cache_keepalive
                        .subagents
                        .lock()
                        .expect("subagents")
                        .entry(self.session_id.clone())
                        .or_default() += 1;
                    registry
                        .cache_keepalive
                        .child_parents
                        .lock()
                        .expect("child parents")
                        .insert(child_id.clone(), self.session_id.clone());
                    let mut approvals = None;
                    if let Some(bg) = background.as_deref_mut() {
                        bg.job = Some(subagent_background::Job {
                            id: auth::random_secret()
                                .unwrap_or_else(|_| format!("{}-{child_id}-{call_id}", bg.origin_run)),
                            parent: self.session_id.clone(),
                            origin_run: bg.origin_run.clone(),
                            child: child_id.clone(),
                            call: call_id.to_string(),
                            team,
                        });
                        approvals = Some(Arc::new(self.permissions.for_background_child(&self.session_id, &child_id)));
                    }
                    live_guard = Some(ChildGuard {
                        parent_id: self.session_id.clone(),
                        registry: registry.clone(),
                        id: child_id.clone(),
                        cancel: child_cancel.clone(),
                        done,
                        approvals: approvals.clone(),
                        keep_cache: background.is_none(),
                        resident: team_kind.or(resumed_kind) == Some(TeamKind::Resident),
                    });
                    dispatched_child = Some(child_id.clone());
                    let legacy_events = resumed_meta.as_ref().map(|m| m.legacy_events.clone()).unwrap_or_default();
                    let api_child = registry.get_provider(&provider_id).is_some_and(|entry| {
                        entry.kind != "agy" || registry.session_agy_gateway_enabled(&self.session_id)
                    });
                    if api_child {
                        let result = self
                            .run_api_child(api::Dispatch {
                                registry,
                                child_id,
                                call_id: &call_id,
                                usage_request_key: &usage_request_key,
                                done_when: input["done_when"].as_str(),
                                provider_id,
                                model_id,
                                thinking,
                                tier: resolved_tier,
                                brief: fork_brief,
                                task: brief_base,
                                task_summary: &task_summary,
                                name_base: &name_base,
                                child_name: &mut child_name,
                                fork_prefix: fork_system.zip(fork_tools_schema),
                                fork_catalog,
                                readonly,
                                max_rollovers: input.get("max_rollovers"),
                                timeout: Duration::from_millis(timeout_ms),
                                cancel: child_cancel.clone(),
                                background: background.as_deref_mut(),
                                approvals,
                                automatic,
                                trigger,
                                trigger_reason: trigger_reason.as_deref(),
                                context: actual_context,
                                context_fallback_reason: context_fallback_reason.as_deref(),
                                is_resume,
                                team_kind: team_kind.or(resumed_kind),
                                insert_row,
                                legacy_events,
                            })
                            .await;
                        total_changes = result.changes;
                        usage_out = result.usage;
                        usage_is_partial = result.usage_is_partial;
                        actual_model = result.actual_model;
                        timed_out = result.timed_out;
                        has_partial = result.partial;
                        has_child_session = result.child_session || !child_name.is_empty();
                        was_cancelled = result.cancelled;
                        api_error = result.failure_reason;
                        resume_fallback_reason = result.resume_fallback_reason;
                        result.output
                    } else {
                        let mut child = if let Some(approvals) = approvals {
                            let mut runner = Self::new(
                                child_id.clone(),
                                self.workspace_id.clone(),
                                self.workspace_root.clone(),
                                self.store.clone(),
                                self.features.clone(),
                                self.policy_id.clone(),
                                self.dispatcher.clone(),
                                approvals,
                            );
                            registry.configure_keeper_tool_runner(&mut runner);
                            runner
                                .gateway
                                .lock()
                                .expect("gateway")
                                .set_fallback_attachment_session(self.session_id.clone());
                            runner.mcp_host = self.mcp_host.clone();
                            runner
                        } else {
                            self.clone()
                        };
                        child.is_subagent = true;
                        child.child_event_session_id = Some(child_id.clone());
                        child.quota_notes = Some(Arc::clone(&registry.cache_keepalive.child_quota_notes));
                        // 子代理用自己的作业表：注销时的 cancel_all 不能波及父会话 / Own job table so teardown cannot cancel parent jobs.
                        child.jobs = Default::default();
                        child.readonly_tool_access = readonly.then_some(true);
                        child.subagent_registry = None;
                        child.slump_context = Default::default();
                        child.observations = Default::default();
                        child.behavior_gate = Default::default();
                        child.behavior_gate_clock = Default::default();
                        child.behavior_gate_context_tokens = Default::default();
                        child.behavior_gate_subagent_exposed = Default::default();
                        child.behavior_gate_forbids_delegation = Default::default();
                        child.behavior_gate_readonly_intent = Default::default();
                        child.browser = registry.browser_tool_session(
                            &child_id,
                            !readonly && self.browser.enabled(),
                            self.workspace_root.clone(),
                        );
                        let mut features = child.features.lock().expect("features").clone();
                        features.enable_anti_slump = false;
                        features.soft_gate = false;
                        features.tool_surface_mode = harness_types::ToolSurfaceMode::ClassicTools;
                        features.enable_browser = child.browser.enabled();
                        child.features = Arc::new(Mutex::new(features.clone()));
                        let schema = if let Some(parent_schema) = fork_tools_schema {
                            parent_schema
                        } else if readonly {
                            build_readonly_subagent_schema()
                        } else {
                            build_writable_subagent_schema(&features, &self.mcp_tools_schema())
                        };
                        let session_prep = if insert_row {
                            sessions::insert_bridge_child_session(
                                &self.dispatcher,
                                &self.session_id,
                                &child_id,
                                &provider_id,
                                &model_id,
                                resolved_tier,
                                thinking,
                                &features,
                                sessions::ChildSessionMeta {
                                    call_id: call_id.as_str(),
                                    trigger,
                                    trigger_reason: trigger_reason.as_deref(),
                                    brief: brief_base,
                                    name_base: &name_base,
                                    task_summary: &task_summary,
                                    readonly,
                                    automatic,
                                },
                                background.as_ref().and_then(|bg| bg.job.as_ref()).cloned(),
                            )
                        } else {
                            sessions::touch_resumed_child_session(
                                &self.dispatcher,
                                &child_id,
                                &provider_id,
                                &model_id,
                                resolved_tier,
                                thinking,
                                &features,
                                readonly,
                                None,
                                brief_base,
                                &task_summary,
                                background.as_ref().and_then(|bg| bg.job.as_ref()).cloned(),
                            )
                        };
                        match session_prep {
                            Err(error) => Err(error.to_string()),
                            Ok((dispatch_seq, name)) => {
                                child_name = name;
                                set_dispatch_seq(&registry, &child_id, dispatch_seq);
                                has_child_session = true;
                                let child_run_id = format!("{child_id}-run-{child_run_seq}");
                                let child_msg_id = format!("msg_{child_run_id}");
                                let child_umsg_id = if child_run_seq == 1 {
                                    format!("umsg_{child_id}")
                                } else {
                                    format!("umsg_{child_run_id}")
                                };
                                let started_at_ms = auth::now_ms();
                                let task_blob = self.store.put_blob(fork_brief.as_bytes(), "text/plain").ok();
                                let _ = append_internal_event(
                                    &self.dispatcher,
                                    &child_id,
                                    "message.finalized",
                                    None,
                                    json!({
                                        "message_id": child_umsg_id,
                                        "role": "user",
                                        "content_ref": task_blob,
                                        "text": fork_brief,
                                        "extracted_notes": [],
                                        "finish": "stop",
                                        "complete": true,
                                    }),
                                    None,
                                    started_at_ms,
                                );
                                let _ = append_internal_event(
                                    &self.dispatcher,
                                    &child_id,
                                    "run.started",
                                    Some(&child_run_id),
                                    json!({
                                        "run_id": child_run_id,
                                        "input_ids": [],
                                        "epoch_id": "ep-1",
                                        "tier": resolved_tier,
                                        "backend": provider_id,
                                        "model": model_id,
                                        "thinking": thinking,
                                        "budget_ref": harness_types::BlobRef::from_bytes(b"{}", "application/json"),
                                        "authorization_ref": "local",
                                    }),
                                    None,
                                    started_at_ms,
                                );

                                let child_runner: Arc<dyn ToolRunner> = Arc::new(child);
                                registry.agy_mcp().register_session(
                                    &child_id,
                                    self.workspace_root.clone(),
                                    child_runner.clone(),
                                );
                                let vision = if let Some(entry) = registry.get_provider(&provider_id) {
                                    if entry.kind == "agy" && registry.session_agy_gateway_enabled(&self.session_id) {
                                        true
                                    } else {
                                        tool_images::visible_with_table(
                                            &registry.capability_table(),
                                            &entry,
                                            &model_id,
                                            false,
                                        )
                                    }
                                } else {
                                    false
                                };
                                registry.agy_mcp().set_image_delivery(&child_id, Some(self.store.clone()), vision);
                                registry.agy_mcp().set_browser_enabled(&child_id, !readonly && self.browser.enabled());
                                registry.agy_mcp().set_disable_subagent(&child_id, true);
                                registry.agy_mcp().set_is_subagent(&child_id, true);
                                let activity = registry.agy_mcp().tool_activity(&child_id);

                                append_observed_event(
                                    &self.dispatcher,
                                    &self.session_id,
                                    "subagent.started",
                                    None,
                                    json!({
                                        "call_id": call_id,
                                        "tier": resolved_tier,
                                        "provider": provider_id,
                                        "model": model_id,
                                        "thinking": thinking,
                                        "child_id": child_id,
                                        "child_session": true,
                                        "subagent_name": child_name,
                                        "task_summary": task_summary,
                                        "state": "running",
                                        "readonly": readonly,
                                        "automatic": automatic,
                                        "trigger": trigger,
                                        "trigger_reason": trigger_reason,
                                        "brief": bounded(brief_base, 12000),
                                        "context": actual_context,
                                        "context_fallback_reason": context_fallback_reason,
                                        "resumed": is_resume,
                                        "background": background.is_some(),
                                    }),
                                    None,
                                    started_at_ms,
                                );

                                if let Some(bg) = background.as_deref_mut() {
                                    bg.admit(&child_name, &task_summary, self.makefun_receipt(actual_context));
                                }
                                let partial_state = Arc::new(Mutex::new(SubagentPartialState::default()));
                                let mut work_changes = 0usize;
                                let work = self.subagent_work(
                                    registry.clone(),
                                    child_id.clone(),
                                    child_run_id.clone(),
                                    provider_id,
                                    model_id,
                                    thinking,
                                    resolved_tier,
                                    fork_brief,
                                    fork_system,
                                    fork_supports_effort,
                                    schema,
                                    child_cancel.clone(),
                                    is_resume,
                                    legacy_events,
                                    &mut resume_fallback_reason,
                                    activity.clone(),
                                    &mut work_changes,
                                    Arc::clone(&partial_state),
                                );
                                let idle_sleep =
                                    subagent_timeout(&activity, Duration::from_millis(timeout_ms), automatic);
                                let mut completed_from_work = false;
                                let outcome = {
                                    tokio::pin!(work);
                                    tokio::pin!(idle_sleep);
                                    tokio::select! {
                                        _ = child_cancel.cancelled() => {
                                            was_cancelled = true;
                                            child_cancel.cancel();
                                            Err("子代理已取消 / cancelled".into())
                                        }
                                        _ = &mut idle_sleep => {
                                            timed_out = true;
                                            child_cancel.cancel();
                                            for (_, tool_name, tool_res) in registry.agy_mcp().take_completed(&child_id) {
                                                total_changes += tool_res.applied_file_changes;
                                                partial_state.lock().expect("partial").push_tool_finding(
                                                    &tool_name,
                                                    &json!({}),
                                                    &tool_res.output,
                                                );
                                            }
                                            let rendered = partial_state.lock().expect("partial").render_partial();
                                            if let Some(partial_text) = rendered {
                                                has_partial = true;
                                                Ok(partial_text)
                                            } else {
                                                Err("未完成：子代理超时 / deadline exceeded".into())
                                            }
                                        }
                                        r = &mut work => {
                                            completed_from_work = true;
                                            r
                                        }
                                    }
                                };
                                // Seal MCP admission, then let in-flight tools stop writing before rewind/delete.
                                child_cancel.cancel();
                                activity.wait_inactive().await;
                                if completed_from_work {
                                    total_changes += work_changes;
                                }
                                let streamed_partial = {
                                    let state = partial_state.lock().expect("partial");
                                    usage_out = state.usage.clone();
                                    usage_is_partial = state.usage_is_partial();
                                    actual_model = state.actual_model.clone();
                                    state.current_text.clone()
                                };
                                let child_finished_at = auth::now_ms();
                                let child_assistant_text = match &outcome {
                                    Ok(text) => text.clone(),
                                    Err(_) => streamed_partial,
                                };
                                let child_complete = outcome.is_ok() && !timed_out;
                                if !child_assistant_text.trim().is_empty() {
                                    let body_ref =
                                        self.store.put_blob(child_assistant_text.as_bytes(), "text/plain").ok();
                                    let _ = append_internal_event(
                                        &self.dispatcher,
                                        &child_id,
                                        "message.finalized",
                                        Some(&child_run_id),
                                        json!({
                                            "message_id": child_msg_id,
                                            "role": "assistant",
                                            "content_ref": body_ref,
                                            "text": child_assistant_text,
                                            "extracted_notes": [],
                                            "finish": if was_cancelled { "cancelled" } else if !child_complete { "error" } else { "stop" },
                                            "complete": child_complete,
                                        }),
                                        None,
                                        child_finished_at,
                                    );
                                }
                                let blocker = outcome.as_ref().err().filter(|reason| {
                                    reason.starts_with(harness_runtime::RUN_FINISHED_REASON_BLOCKER_PREFIX)
                                        || reason.starts_with(harness_runtime::RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX)
                                });
                                if let Some(err_msg) = outcome.as_ref().err().filter(|_| blocker.is_none()) {
                                    let _ = append_internal_event(
                                        &self.dispatcher,
                                        &child_id,
                                        "error.recorded",
                                        Some(&child_run_id),
                                        json!({
                                            "code": if was_cancelled { "CANCELLED" } else if timed_out { "TIMEOUT" } else { "SUBAGENT_FAILED" },
                                            "scope": "subagent",
                                            "session_id": child_id,
                                            "run_id": child_run_id,
                                            "message_key": err_msg,
                                            "retryable": false,
                                            "terminal": true,
                                        }),
                                        None,
                                        child_finished_at,
                                    );
                                } else if timed_out {
                                    let _ = append_internal_event(
                                        &self.dispatcher,
                                        &child_id,
                                        "error.recorded",
                                        Some(&child_run_id),
                                        json!({
                                            "code": "TIMEOUT",
                                            "scope": "subagent",
                                            "session_id": child_id,
                                            "run_id": child_run_id,
                                            "message_key": "未完成：子代理超时 / deadline exceeded",
                                            "retryable": false,
                                            "terminal": true,
                                        }),
                                        None,
                                        child_finished_at,
                                    );
                                }
                                let _ = persistence::append_finished_event(
                                    &self.dispatcher,
                                    &child_id,
                                    &child_run_id,
                                    json!({
                                        "run_id": child_run_id,
                                        "status": if was_cancelled { "cancelled" } else if !child_complete { "failed" } else { "succeeded" },
                                        "reason": if let Some(reason) = blocker { reason.as_str() } else if was_cancelled { "cancelled" } else if timed_out { "timeout" } else if outcome.is_err() { "error" } else { "completed" },
                                        "pending_input_ids": [],
                                    }),
                                    child_finished_at,
                                );
                                outcome
                            }
                        }
                    }
                }
            } else {
                Err("子代理后端未配置".into())
            }
        } else {
            Err(target.as_ref().err().cloned().unwrap_or_default())
        };

        if live_guard.as_ref().is_some_and(ChildGuard::handed_off) {
            // hot_detach drops the retired actor's reply. Only the new owner may finalize it.
            return (subagent_error("detached child supervisor"), SubagentRunMeta::default());
        }
        let report = api::Report {
            output: result,
            changes: total_changes,
            usage: usage_out,
            usage_is_partial,
            actual_model,
            timed_out,
            cancelled: was_cancelled,
            failure_reason: api_error,
            partial: has_partial,
            child_session: has_child_session,
            resume_fallback_reason,
        };
        let terminal = Terminal {
            call_id,
            resolved_tier,
            resolved_provider,
            resolved_model,
            readonly,
            automatic,
            trigger: trigger.to_owned(),
            trigger_reason,
            actual_context: actual_context.into(),
            context_fallback_reason,
            child_name,
            task_summary,
            usage_request_key,
            dispatched_child,
            done_when: input["done_when"].as_str().map(str::to_owned),
        };
        let bg_job = background.as_ref().filter(|bg| bg.admission.is_none()).and_then(|bg| bg.job.as_ref());
        self.finish_delegation(terminal, report, live_guard, bg_job, started.elapsed().as_millis() as u64).await
    }

    async fn finish_delegation(
        &self,
        terminal: Terminal,
        report: api::Report,
        mut live_guard: Option<ChildGuard>,
        bg_job: Option<&subagent_background::Job>,
        duration_ms: u64,
    ) -> (ToolExecResult, SubagentRunMeta) {
        let Terminal {
            call_id,
            resolved_tier,
            resolved_provider,
            resolved_model,
            readonly,
            automatic,
            trigger,
            trigger_reason,
            actual_context,
            context_fallback_reason,
            child_name,
            task_summary,
            usage_request_key,
            dispatched_child,
            done_when,
        } = terminal;
        let api::Report {
            output: result,
            changes: total_changes,
            usage: usage_out,
            usage_is_partial,
            actual_model,
            timed_out,
            cancelled: was_cancelled,
            failure_reason: api_error,
            partial: has_partial,
            child_session: has_child_session,
            resume_fallback_reason,
        } = report;
        let (output, is_error, error_reason) = match result {
            Ok(text) => (text, false, None),
            Err(reason) => (format!("子代理失败，主会话保持原模型继续；原因：{reason}"), true, Some(reason)),
        };
        let explicitly_cancelled = was_cancelled && !timed_out;
        let paused = !explicitly_cancelled
            && !timed_out
            && api_error
                .as_deref()
                .is_some_and(|reason| reason.contains(harness_runtime::rollover::ROLLOVER_PAUSE_PREFIX));
        if let Some(cid) = dispatched_child.as_ref() {
            self.remember_rollover_context(&cid.to_string(), paused, done_when.as_deref());
        }
        let quota_checkpoint = !explicitly_cancelled
            && !timed_out
            && !is_error
            && api_error.is_none()
            && bg_job.is_some_and(|job| quota_automation::team::checkpointed(&self.store, &job.child).unwrap_or(false));
        let status = if explicitly_cancelled {
            "interrupted"
        } else if paused || quota_checkpoint {
            "paused"
        } else if timed_out || is_error || api_error.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        let error_reason = error_reason
            .or(api_error)
            .or_else(|| quota_checkpoint.then(|| "额度暂停：已保留未完成事项，重置后由负责人续做。".into()))
            .or_else(|| timed_out.then(|| "未完成：子代理超时 / deadline exceeded".into()));
        let failure_reason = (status != "succeeded").then(|| {
            subagent_background::failure_reason(
                error_reason.as_deref().unwrap_or("子代理未完成"),
                actual_model.as_deref().or(resolved_model.as_deref()),
                timed_out,
                explicitly_cancelled,
            )
        });

        let summary = (!is_error).then(|| bounded(&output, 2000));
        let (parent_output, report_handle, out_truncated) = parent_report(&self.store, &self.session_id, &output);
        let finished_at = auth::now_ms();
        let terminal_event = json!({
                "call_id": call_id,
                "tier": resolved_tier,
                "provider": resolved_provider,
                "model": resolved_model,
                "readonly": readonly,
                "automatic": automatic,
                "trigger": trigger,
                "trigger_reason": trigger_reason,
                "context": actual_context,
                "context_fallback_reason": context_fallback_reason,
                "duration_ms": duration_ms,
                "summary": summary,
                "output_truncated": out_truncated,
                "report_handle": report_handle,
                "error": error_reason,
                "failure_reason": failure_reason,
                "status": status,
                "subagent_name": (!child_name.is_empty()).then_some(child_name.as_str()),
                "task_summary": task_summary,
                "usage": usage_out,
                "usage_partial": usage_is_partial,
                "actual_model": actual_model,
                "usage_request_key": usage_request_key,
                "child_id": dispatched_child,
                "child_session": has_child_session,
                "timed_out": timed_out,
                "partial": has_partial,
        });

        if bg_job.is_none() {
            let mut event = terminal_event.clone();
            event["output"] = json!(parent_output);
            if explicitly_cancelled {
                event["state"] = json!("cancelled");
            }
            append_observed_event(
                &self.dispatcher,
                &self.session_id,
                // Synchronous partial output remains a completed tool result; status still describes the child.
                if is_error || explicitly_cancelled { "subagent.failed" } else { "subagent.completed" },
                None,
                event,
                None,
                finished_at,
            );
        }
        let terminal_tool = json!({
            "call_id": call_id,
            "name": "subagent",
            "state": if explicitly_cancelled { "cancelled" } else if is_error || (bg_job.is_some() && matches!(status, "failed" | "paused")) { "failed" } else { "completed" },
            "background": bg_job.is_some(),
            "effect_class": if readonly { "read" } else { "exec" },
            "tier": resolved_tier,
            "provider": resolved_provider,
            "model": resolved_model,
            "readonly": readonly,
            "automatic": automatic,
            "trigger": trigger,
            "trigger_reason": trigger_reason,
            "duration_ms": duration_ms,
            "summary": summary,
            "output": parent_output,
            "output_truncated": out_truncated,
            "report_handle": report_handle,
            "error": error_reason,
            "failure_reason": failure_reason,
            "status": status,
            "subagent_name": (!child_name.is_empty()).then_some(child_name.as_str()),
            "task_summary": task_summary,
            "usage": usage_out,
            "usage_partial": usage_is_partial,
            "actual_model": actual_model,
            "usage_request_key": usage_request_key,
            "child_id": dispatched_child,
            "child_session": has_child_session,
            "timed_out": timed_out,
            "partial": has_partial,
        });
        let mut returned_output = parent_output.clone();
        if let Some(ref cid) = dispatched_child {
            if let Some(ref fb) = resume_fallback_reason {
                returned_output.push_str(&format!("\n[subagent_resume_fallback: {fb}]"));
            }
            if !child_name.is_empty() {
                returned_output.push_str(&format!(
                    "\n\n[subagent_dispatch: {}]",
                    dispatch_identity(&child_name, cid, &task_summary)
                ));
            }
            returned_output.push_str(&self.makefun_receipt(&actual_context));
            returned_output.push_str(&format!("\n\n[subagent_id: {cid}]"));
        }
        let exec = ToolExecResult {
            images: Vec::new(),
            output: returned_output,
            is_error,
            applied_file_changes: total_changes,
            squash_requested: false,
            tracked_op_succeeded: false,
            preflight_status: None,
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        };
        let stopped_lead = bg_job.filter(|job| {
            explicitly_cancelled
                && self.store.read_with(|db| harness_store::team::kind_for_card(db, &job.child)).ok().flatten()
                    == Some(TeamKind::Lead)
        });
        if let (Some(job), Some(guard)) = (stopped_lead, &live_guard) {
            guard.registry.stop_residents(&self.store, &job.id).await;
        }
        let wake = bg_job.is_some_and(|job| {
            // Keep the durable job's existing cancellation state while exposing interrupted to the parent.
            let job_state = if explicitly_cancelled { "cancelled" } else { status };
            let exact = (job_state == "succeeded")
                .then(|| team_receipts::current_exact_ticket(&self.store, &self.workspace_root, &job.child, &job.id))
                .flatten();
            subagent_background::finish(
                job,
                &self.dispatcher,
                job_state,
                terminal_event,
                &parent_output,
                total_changes,
                finished_at,
                exact,
            )
            .unwrap_or_else(|error| {
                eprintln!("background subagent {} could not persist completion: {error}", job.child);
                false
            })
        });
        if wake && live_guard.as_ref().is_some_and(|guard| guard.resident) {
            self.resident_board_changed();
        }
        if bg_job.is_none() || wake {
            append_observed_event(
                &self.dispatcher,
                &self.session_id,
                "tool.state",
                None,
                terminal_tool,
                None,
                finished_at,
            );
        }
        if wake && status == "succeeded" {
            if let Some(guard) = &mut live_guard {
                guard.keep_cache = true;
            }
        }
        if let Some(guard) = &live_guard {
            if let Err(error) = quota_automation::team::settle(&self.store, &guard.id, status) {
                eprintln!("team quota settlement for {}: {error}", guard.id);
            }
        }
        let registry = live_guard.as_ref().map(|guard| guard.registry.clone());
        drop(live_guard);
        if wake {
            if let Some(registry) = registry {
                registry.agy_mcp().wake_jobs(&self.session_id);
            }
        }
        (
            exec,
            SubagentRunMeta {
                request_key: usage_request_key,
                duration_ms,
                usage: usage_out,
                timed_out,
                partial: has_partial,
            },
        )
    }

    async fn subagent_work(
        &self,
        registry: Arc<ProviderRegistry>,
        child_id: String,
        child_run_id: String,
        provider_id: String,
        model_id: String,
        thinking: ThinkingLevel,
        tier: Tier,
        brief: String,
        fork_system: Option<Vec<String>>,
        fork_supports_effort: bool,
        schema: Value,
        cancel: CancellationToken,
        is_resume: bool,
        legacy_events: Vec<(String, String, i64)>,
        resume_fallback_reason: &mut Option<String>,
        activity: harness_providers::tool_activity::ToolActivity,
        total_changes: &mut usize,
        partial_state: Arc<Mutex<SubagentPartialState>>,
    ) -> std::result::Result<String, String> {
        let entry = registry.get_provider(&provider_id).ok_or("subagent provider not registered")?;
        let is_fork = fork_system.is_some();
        let system = fork_system.unwrap_or_else(|| vec![
            "Handle only the self-contained TaskBrief. Return concise findings, evidence and a safe next step. Never repeat operations marked failed. Follow the parent session permission policy. Tool rationale is optional; use it to describe the purpose of the operation."
                .to_owned(),
        ]);
        let child_msg_id = format!("msg_{child_run_id}");
        let cache_request = PreparedRequest {
            session_id: SessionId::new(&child_id),
            run_id: RunId::new(&child_id),
            step_id: StepId::new("subagent-last"),
            provider_id: ProviderId::new(&provider_id),
            model_id: model_id.clone(),
            tier,
            thinking,
            quota_bucket_id: QuotaBucketId::new("subagent"),
            system_layers: system.clone(),
            messages: Vec::new(),
            tools_schema: schema.clone(),
            max_output_tokens: 2048,
        };
        registry.child_cache_start(cache_request);
        if entry.kind == "agy" {
            let agy = registry.agy_bridge().ok_or("AGY bridge unavailable")?;
            let (endpoint, token, _) = registry.agy_mcp().session_env(&child_id)?;
            let agy_model = registry.expand_wire_model(&provider_id, &entry.kind, &model_id, thinking);
            let catalog = if is_fork {
                registry.agy_mcp().pin_turn_tools(&child_id, &schema, fork_supports_effort)?
            } else {
                registry.agy_mcp().pin_tools(&child_id, &schema)?
            };
            let provider_cancel = cancel.child_token();
            let (catalog, window) = registry.agy_mcp().pin_agy_window(
                &child_id,
                catalog,
                child_run_id.clone(),
                self.store.clone(),
                self.dispatcher.clone(),
                registry.model_window(&provider_id, &model_id),
                false,
            );
            registry.agy_mcp().set_turn_cancel(&child_id, provider_cancel.clone());
            registry.agy_mcp().set_bridge_window(&child_id, window.clone());
            let mcp_env = AgyMcpSessionEnv {
                catalog_id: Some(catalog.id),
                tool_definitions: catalog.tools,
                endpoint,
                token,
                tool_cancel: Some(provider_cancel.clone()),
                on_turn_tool_cancel: None,
                tool_activity: registry.agy_mcp().tool_activity(&child_id),
            };

            let mut prompt_to_send = brief.clone();
            if is_resume {
                let has_live = agy.session_conversation_id(&child_id).is_some();
                let restored = if has_live {
                    true
                } else if let Some(persisted) =
                    load_backend_resume(&self.store, &entry.kind, &child_id).map_err(|e| e.to_string())?
                {
                    agy.restore_conversation(&child_id, &persisted)
                } else {
                    false
                };
                if !restored {
                    let summary = build_child_history_fallback_summary(&self.store, &child_id, &legacy_events);
                    if let Some(prompt) =
                        window.as_ref().map(|w| w.child_resume_prompt(&brief, &summary)).transpose()?.flatten()
                    {
                        prompt_to_send = prompt;
                    } else if !summary.is_empty() {
                        prompt_to_send =
                            format!("[Resumed Subagent Context Fallback]\n{summary}\n\n[Follow-up Task]\n{brief}");
                    }
                    *resume_fallback_reason =
                        Some("native_agy_conversation_unavailable_reconstructed_from_history".to_owned());
                }
            }
            let mut stream = agy
                .run_subagent_turn(
                    &child_id,
                    &child_id,
                    &agy_model,
                    self.workspace_root.to_string_lossy().into_owned(),
                    system,
                    &prompt_to_send,
                    Some(mcp_env),
                    provider_cancel,
                )
                .await
                .map_err(|e| e.to_string())?;
            let mut text = String::new();
            let mut persisted_resume_ref = false;
            let mut stream_error = None;
            while let Some(event) = stream.next().await {
                activity.touch();
                if !persisted_resume_ref {
                    if let Some(conv_id) = agy.session_conversation_id(&child_id) {
                        checkpoints::persist_backend_resume(
                            &self.store,
                            &entry.kind,
                            &child_id,
                            &conv_id,
                            &child_run_id,
                        );
                        persisted_resume_ref = true;
                    }
                }
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        stream_error = Some(error);
                        break;
                    }
                };
                match event {
                    BackendEvent::Model(ModelEvent::TextDelta { text: delta }) => {
                        // Stream the full answer; parent_report bounds the result and archives omitted bytes.
                        text.push_str(&delta);
                        partial_state.lock().expect("partial").push_delta(&delta);
                        append_observed_event(
                            &self.dispatcher,
                            &child_id,
                            "message.part",
                            Some(&child_run_id),
                            json!({"message_id": child_msg_id, "step_id": "step-1", "kind": "text", "text": delta}),
                            None,
                            auth::now_ms(),
                        );
                    }
                    BackendEvent::Model(ModelEvent::ReasoningDelta { text: delta }) => {
                        append_observed_event(
                            &self.dispatcher,
                            &child_id,
                            "message.part",
                            Some(&child_run_id),
                            json!({"message_id": child_msg_id, "step_id": "step-1", "kind": "reasoning", "text": delta}),
                            None,
                            auth::now_ms(),
                        );
                    }
                    BackendEvent::Model(ModelEvent::NativeItemCaptured { item }) if item.kind == "actual_model" => {
                        partial_state.lock().expect("partial").actual_model =
                            item.payload["model"].as_str().map(str::to_owned);
                    }
                    BackendEvent::AgyUsage { usage, turn_total } => {
                        let accepted = partial_state.lock().expect("partial").record_agy_usage(&usage, turn_total);
                        if accepted {
                            registry.child_cache_usage(&child_id, &usage);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(conv_id) = agy.session_conversation_id(&child_id) {
                checkpoints::persist_backend_resume(&self.store, &entry.kind, &child_id, &conv_id, &child_run_id);
            }
            let mut blocker = None;
            for (_, _, result) in registry.agy_mcp().take_completed(&child_id) {
                *total_changes += result.applied_file_changes;
                if blocker.is_none() {
                    blocker = result.reported_stop().map(|(_, _, reason)| reason);
                }
            }
            if let Some(reason) = blocker {
                return Err(reason);
            }
            if let Some(error) = stream_error {
                return Err(error.to_string());
            }
            if text.is_empty() {
                Err("subagent returned no public answer".into())
            } else {
                Ok(text)
            }
        } else {
            Err("subagent provider route changed; retry the dispatch".into())
        }
    }
}
