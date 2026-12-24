//! Subagent dispatch. API and Claude delegations own durable sessions.
mod anti_slump;
#[path = "subagent_api.rs"]
pub(super) mod api;
mod child_guard;
mod partial;
mod prompt;
mod settle;
mod wait;
use super::*;
pub(super) use anti_slump::SlumpContext;
use child_guard::{ChildGuard, LiveChild};
use harness_store::{meta, team::TeamKind};
use harness_types::features::tool_surface_for_features;
use harness_types::TokenUsage;
use partial::SubagentPartialState;
use prompt::{build_fork_user_prompt, post_seal_ledger_notes};
use settle::Terminal;

const CHILD_TIMED_OUT: &str = "未完成：子代理超时 / deadline exceeded";

#[derive(Clone, Debug, Default)]
pub(super) struct SubagentRunMeta {
    pub duration_ms: u64,
    pub request_key: String,
    pub usage: Option<TokenUsage>,
    pub timed_out: bool,
    pub partial: bool,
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

/// The result of a delegation that did not work, for the model that asked for it.
fn delegation_failed(reason: impl std::fmt::Display) -> String {
    format!("子代理失败，主会话保持原模型继续；原因：{reason}")
}

fn bounded(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// The last `n` characters.
fn bounded_tail(s: &str, n: usize) -> &str {
    s.char_indices().rev().take(n).last().map_or("", |(start, _)| &s[start..])
}

/// The newest of `parts` that fit into `max` characters together, in their own order. The newest one is always there, cut at its end if it has to be.
fn newest_within<'a>(parts: impl DoubleEndedIterator<Item = &'a str>, separator: &str, max: usize) -> String {
    let mut kept = Vec::new();
    let mut used = 0;
    for part in parts.rev() {
        let size = part.chars().count() + if kept.is_empty() { 0 } else { separator.chars().count() };
        if !kept.is_empty() && used + size > max {
            break;
        }
        used += size;
        kept.push(part);
    }
    kept.reverse();
    bounded(&kept.join(separator), max)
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

impl SessionToolRunner {
    /// 完成条件随任务正文过窗；续派沿用上次条件，并说明上次是被中断的 / Completion criteria travel with the brief; resumes inherit them and note an interruption.
    fn with_rollover_context(&self, brief: String, resumed: Option<&str>, done_when: Option<&str>) -> String {
        let stored = |key: &str| {
            resumed
                .and_then(|child| self.store.read_with(|c| meta::get_raw(c, &format!("{key}:{child}"))).ok().flatten())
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

    /// Keeps what a resume of this child needs: whether a window limit stopped it, and its completion criteria.
    pub(super) fn remember_rollover_context(&self, child: &str, paused: bool, done_when: Option<&str>) {
        let paused_key = format!("subagent_paused:{child}");
        let done_when = done_when.map(str::trim).filter(|v| !v.is_empty());
        let remembered = self.store.read_with(|c| meta::get_raw(c, &paused_key)).and_then(|was_paused| {
            // Most children have nothing to keep: do not queue behind every other write for that.
            if !paused && was_paused.is_none() && done_when.is_none() {
                return Ok(());
            }
            let done = done_when.map(|text| (format!("subagent_done_when:{child}"), text.to_owned()));
            self.store.write_with(move |tx, _| {
                if paused {
                    meta::set(tx, &paused_key, "1")?;
                } else {
                    meta::delete(tx, &paused_key)?;
                }
                if let Some((key, text)) = &done {
                    meta::set(tx, key, text)?;
                }
                Ok(())
            })
        });
        if let Err(error) = remembered {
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

    fn makefun_receipt(&self, context: &str) -> String {
        self.child_override.as_ref().map(|ov| {
            let t = &ov.target;
            let label = ov.label.as_deref().unwrap_or("自动化");
            format!("\n{label} 使用固定路线，忽略 model/thinking/tier/preset 参数。实际模型 {}/{}，thinking={}，context={context}{}。",t.provider_id,t.model_id,thinking_to_str(t.default_thinking), if context=="fresh" {"（未沿用 fork 上下文）"} else {""})
        }).unwrap_or_default()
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
        let shared_brief = {
            let (runner, input, task) = (self.clone(), input.clone(), brief_base.to_owned());
            let resumed = resumed_meta.as_ref().map(|m| m.child_id.clone());
            off_worker(move || {
                let brief = task + &runner.file_anchors_from_input(&input);
                runner.with_rollover_context(brief, resumed.as_deref(), input["done_when"].as_str())
            })
            .await
        };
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
            match session_settings::tier_target(&self.store, resolved_tier, &self.workspace_id) {
                Ok(Some(target)) => Ok((
                    target.provider_id.to_string(),
                    target.model_id,
                    thinking_to_str(target.default_thinking).to_owned(),
                )),
                Ok(None) => Err(format!(
                    "no model is bound to the tier '{}'; choose one in the settings",
                    tier_to_str(resolved_tier)
                )),
                Err(error) => Err(error.to_string()),
            }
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
                                started_ms: auth::now_ms(),
                                next_turn: None,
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
                    live_guard = Some(ChildGuard::new(LiveChild {
                        parent_id: self.session_id.clone(),
                        registry: registry.clone(),
                        id: child_id.clone(),
                        cancel: child_cancel.clone(),
                        done,
                        approvals: approvals.clone(),
                        keep_cache: background.is_none(),
                        resident: team_kind.or(resumed_kind) == Some(TeamKind::Resident),
                    }));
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
                                run_seq: child_run_seq,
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
                        api_error = result.raw_error;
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
                        let settings = api::ChildSettings { readonly, max_rollovers: 0, native_claude: false };
                        settings.restrict(&mut features);
                        features.enable_browser = child.browser.enabled();
                        child.features = Arc::new(Mutex::new(features.clone()));
                        let schema = fork_tools_schema
                            .unwrap_or_else(|| settings.schema_with_mcp(&features, &self.mcp_tools_schema()));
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
                                let finished = {
                                    tokio::pin!(work);
                                    tokio::pin!(idle_sleep);
                                    tokio::select! {
                                        _ = child_cancel.cancelled() => {
                                            was_cancelled = true;
                                            None
                                        }
                                        _ = &mut idle_sleep => {
                                            timed_out = true;
                                            None
                                        }
                                        r = &mut work => Some(r),
                                    }
                                };
                                // Seal MCP admission, then let in-flight tools stop writing before rewind/delete.
                                child_cancel.cancel();
                                activity.wait_inactive().await;
                                let outcome = if let Some(outcome) = finished {
                                    total_changes += work_changes;
                                    outcome
                                } else {
                                    // Work that ends by itself collects its tool results. After an interruption they
                                    // are still here, including those of tools that ran until a moment ago.
                                    let mut partial = partial_state.lock().expect("partial");
                                    for (_, name, result) in registry.agy_mcp().take_completed(&child_id) {
                                        total_changes += result.applied_file_changes;
                                        partial.push_tool_finding(&name, &json!({}), &result.output);
                                    }
                                    match partial.render_partial().filter(|_| timed_out) {
                                        Some(text) => {
                                            has_partial = true;
                                            Ok(text)
                                        }
                                        None if timed_out => Err(CHILD_TIMED_OUT.into()),
                                        None => Err("子代理已取消 / cancelled".into()),
                                    }
                                };
                                let streamed_partial = {
                                    let state = partial_state.lock().expect("partial");
                                    usage_out = state.total_usage();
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
                                            "message_key": CHILD_TIMED_OUT,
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
            raw_error: api_error,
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
            let (catalog, window) = registry.agy_mcp().pin_agy_window(
                &child_id,
                catalog,
                child_run_id.clone(),
                self.store.clone(),
                self.dispatcher.clone(),
                registry.model_window(&provider_id, &model_id),
                false,
            );
            registry.agy_mcp().set_bridge_window(&child_id, window.clone());
            // Interrupting a turn cancels its token, so every turn gets its own.
            let turn_env = |tool_cancel: CancellationToken| {
                registry.agy_mcp().set_turn_cancel(&child_id, tool_cancel.clone());
                AgyMcpSessionEnv {
                    catalog_id: Some(catalog.id.clone()),
                    tool_definitions: catalog.tools.clone(),
                    endpoint: endpoint.clone(),
                    token: token.clone(),
                    tool_cancel: Some(tool_cancel),
                    on_turn_tool_cancel: None,
                    tool_activity: registry.agy_mcp().tool_activity(&child_id),
                }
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
            let (next_turn, mut inputs) = tokio::sync::mpsc::unbounded_channel();
            if let Some(run) = registry.subagent_runs.lock().expect("subagent runs").get_mut(&child_id) {
                run.next_turn = Some(next_turn);
            }
            let part_failure = Arc::new(Mutex::new(None));
            let store_part = |kind: &str, text: &str| {
                let note = |failure: &Mutex<Option<String>>, error: String| {
                    failure.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(error);
                };
                let failure = part_failure.clone();
                let payload = json!({"message_id": child_msg_id, "step_id": "step-1", "kind": kind, "text": text});
                let done = move |result: std::result::Result<(), harness_store::StoreError>| {
                    if let Err(error) = result {
                        note(&failure, error.to_string());
                    }
                };
                let queued =
                    persistence::queue_event(&self.dispatcher, &child_id, "message.part", &child_run_id, payload, done);
                if let Err(error) = queued {
                    note(&part_failure, error.to_string());
                }
            };
            let mut text = String::new();
            let mut persisted_resume_ref = false;
            // The CLI reads input only when a turn starts. An input that arrives meanwhile ends the turn
            // between two tool calls, and the next turn of the same conversation begins with it.
            let mut input: Option<quota_automation::child::NextTurnInput> = None;
            let stream_error = loop {
                let turn_cancel = cancel.child_token();
                let stream = agy
                    .run_subagent_turn(
                        &child_id,
                        &child_id,
                        &agy_model,
                        self.workspace_root.to_string_lossy().into_owned(),
                        system.clone(),
                        &prompt_to_send,
                        Some(turn_env(turn_cancel.clone())),
                        turn_cancel,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                if let Some(input) = input.take() {
                    let _ = input.started.send(());
                }
                // The writer serves every session: merge waiting fragments and share their commits.
                let mut stream = ready_deltas::backend(stream);
                // Until the model answers, the conversation may not hold the task yet.
                let mut answering = false;
                let mut interrupted = false;
                let mut stream_error = None;
                loop {
                    let event = tokio::select! {
                        event = stream.next() => match event {
                            Some(event) => event,
                            None => break,
                        },
                        Some(next) = inputs.recv(), if input.is_none() => {
                            input = Some(next);
                            continue;
                        }
                        _ = activity.wait_inactive(), if input.is_some() && answering && !interrupted => {
                            interrupted = true;
                            let run_id = RunId::new(&child_id);
                            let _ = harness_providers::BackendControl::command(&*agy, harness_types::BackendCommand::Steer { run_id, text: String::new() }).await;
                            continue;
                        }
                    };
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
                    answering |= matches!(event, BackendEvent::Model(_) | BackendEvent::AgyUsage { .. });
                    match event {
                        BackendEvent::Model(ModelEvent::TextDelta { text: delta }) => {
                            // Stream the full answer; parent_report bounds the result and archives omitted bytes.
                            text.push_str(&delta);
                            partial_state.lock().expect("partial").push_delta(&delta);
                            store_part("text", &delta);
                        }
                        BackendEvent::Model(ModelEvent::ReasoningDelta { text: delta }) => {
                            store_part("reasoning", &delta)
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
                let cut_for_input =
                    interrupted && !cancel.is_cancelled() && matches!(stream_error, Some(ProviderError::Cancelled));
                let Some(next) = input.as_ref().filter(|_| cut_for_input) else { break stream_error };
                prompt_to_send = next.text.clone();
                partial_state.lock().expect("partial").next_turn();
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
            };
            let flushed = persistence::flush_queued_events(&self.dispatcher).await;
            let lost = part_failure.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(error) = lost.or_else(|| flushed.err().map(|e| e.to_string())) {
                persistence::record_stream_error(&self.dispatcher, &child_id, &child_run_id, "message.part", error)
                    .await;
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
