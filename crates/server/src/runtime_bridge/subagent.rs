//! Subagent dispatch. API and Claude delegations own durable sessions.
mod agy_child;
mod anti_slump;
#[path = "subagent_api.rs"]
pub(super) mod api;
pub(super) mod ask;
mod child_guard;
pub(super) mod control;
mod execution;
mod hot_child;
pub(super) mod message;
mod partial;
mod plan;
mod prompt;
mod request;
mod route;
mod settings;
mod settle;
mod supervise;
mod wait;
pub(super) mod waiting_daemons;
use super::*;
pub(super) use anti_slump::SlumpContext;
use child_guard::{ChildGuard, LiveChild};
use control::Acted;
use harness_store::{meta, team::TeamKind};
use harness_types::features::tool_surface_for_features;
use harness_types::TokenUsage;
use partial::SubagentPartialState;
use plan::Plan;
pub(super) use request::task_summary;
use request::{dispatch_task, Request};
use route::{Halt, Route};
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
                (matches!(n, "report" | "report_blocker" | "report_safety_block" | "ask_parent")
                    || is_supported_gateway_tool(n))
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

fn subagent_error(error: impl ToString) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error.to_string()) }
}

/// The result of an action on children that run already, and how many files they changed.
fn answered(answer: std::result::Result<(Value, usize), String>) -> ToolExecResult {
    match answer {
        Ok((value, changes)) => {
            ToolExecResult { applied_file_changes: changes, ..ToolExecResult::ok_readonly(value.to_string()) }
        }
        Err(error) => subagent_error(error),
    }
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

impl SessionToolRunner {
    /// Completion criteria travel with the brief; resumes inherit them and note an interruption.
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

    pub(super) fn resident_board_changed(&self) {
        if let Ok(Some(root)) = self.store.read_with(|db| harness_store::team::owner_for_card(db, &self.session_id)) {
            observe_event(&self.dispatcher, &root, "team.changed", None, json!({}), None, auth::now_ms());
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
        mut input: Value,
        cancel: CancellationToken,
        origin: Option<RunId>,
    ) -> ToolExecResult {
        if input.get("action").is_some() {
            match self.act_on_children(&call_id, &input, &cancel, origin.as_ref()).await {
                Acted::Answer(result) => return result,
                Acted::Resume(dispatch) => input = dispatch,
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
        background: Option<&mut BackgroundDispatch>,
    ) -> (ToolExecResult, SubagentRunMeta) {
        match self.delegate(call_id, input, cancel, background).await {
            Ok(done) => done,
            Err(refusal) => (subagent_error(refusal), SubagentRunMeta::default()),
        }
    }

    /// Runs one delegation from the request to the settled result. `Err` refuses it: nothing was started or written.
    async fn delegate(
        &self,
        call_id: CallId,
        mut input: Value,
        cancel: CancellationToken,
        mut background: Option<&mut BackgroundDispatch>,
    ) -> std::result::Result<(ToolExecResult, SubagentRunMeta), String> {
        let lead = self.leads_a_team();
        if self.is_subagent && (!lead || self.team_job.is_none()) {
            return Err("Only the Ultra main session or a team lead can dispatch".into());
        }
        if let (Some(_), Some(input)) = (&self.child_override, input.as_object_mut()) {
            // Automatic sessions pin the child route at creation, even across restarts.
            input.retain(|key, _| !matches!(key.as_str(), "tier" | "preset" | "model" | "thinking"));
        }
        let request = Request::parse(input, lead)?;
        // Foreground, background, resume and automatic dispatch all enter here.
        // Hold the permit through completion, not just the background admission reply.
        let _slot = self.child_slot(background.as_ref().map_or(&cancel, |bg| &bg.admission_cancel)).await?;
        let started = std::time::Instant::now();
        let (runner, call, in_background) = (self.clone(), call_id.clone(), background.is_some());
        let (plan, route) = off_worker(move || {
            let plan = runner.plan_delegation(request, &call)?;
            let route = runner.route_child(&plan, in_background);
            Ok::<_, String>((plan, route))
        })
        .await?;
        let mut terminal = Terminal {
            usage_request_key: call_id.to_string(),
            call_id,
            resolved_tier: plan.tier,
            resolved_provider: None,
            resolved_model: None,
            readonly: plan.readonly,
            automatic: plan.request.automatic,
            trigger: plan.trigger.clone(),
            trigger_reason: plan.trigger_reason.clone(),
            actual_context: if plan.resumes() { "resume" } else { "fresh" }.into(),
            context_fallback_reason: None,
            child_name: String::new(),
            task_summary: plan.request.task_summary.clone(),
            dispatched_child: None,
            done_when: plan.request.input["done_when"].as_str().map(str::to_owned),
        };
        let mut guard = None;
        let report = match route {
            Err(Halt::Refused(reason)) => return Err(reason),
            Err(Halt::Failed(reason)) => api::Report::error(reason),
            Ok(route) => {
                terminal.resolved_tier = route.tier;
                terminal.resolved_provider = Some(route.provider_id.clone());
                terminal.resolved_model = Some(route.model_id.clone());
                terminal.actual_context = route.context.into();
                terminal.context_fallback_reason = route.context_fallback_reason.clone();
                // Not earlier: a refused request must not leave a card that says "running" for good.
                self.show_running(&plan, &terminal);
                self.run_child(&plan, route, &mut terminal, &mut guard, &cancel, background.as_deref_mut()).await
            }
        };
        if guard.as_ref().is_some_and(ChildGuard::handed_off) {
            // hot_detach drops the retired actor's reply. Only the new owner may finalize it.
            return Err("detached child supervisor".into());
        }
        let job = background.as_ref().filter(|bg| bg.admission.is_none()).and_then(|bg| bg.job.as_ref());
        Ok(self.finish_delegation(terminal, report, guard, job, started.elapsed().as_millis() as u64).await)
    }

    fn show_running(&self, plan: &Plan, terminal: &Terminal) {
        let card = json!({
            "call_id": terminal.call_id,
            "name": "subagent",
            "state": "running",
            "child_id": (!plan.resumes()).then_some(&plan.child_id),
            "effect_class": if plan.readonly { "read" } else { "exec" },
            "rationale": plan.request.input["rationale"].as_str(),
            "trigger_reason": plan.trigger_reason,
            "tier": terminal.resolved_tier,
            "readonly": plan.readonly,
            "automatic": plan.request.automatic,
            "trigger": plan.trigger,
            "brief": bounded(&plan.brief, 12000),
        });
        observe_event(&self.dispatcher, &self.session_id, "tool.state", None, card, None, auth::now_ms());
    }

    /// Claims the child, so that only one run of it is live, and lets it work until it reports.
    async fn run_child(
        &self,
        plan: &Plan,
        mut route: Route,
        terminal: &mut Terminal,
        guard: &mut Option<ChildGuard>,
        cancel: &CancellationToken,
        mut background: Option<&mut BackgroundDispatch>,
    ) -> api::Report {
        let (child, registry) = (&plan.child_id, route.registry.clone());
        let (cancel, done) = (cancel.child_token(), CancellationToken::new());
        {
            let mut runs = registry.subagent_runs.lock().expect("subagent runs");
            let std::collections::hash_map::Entry::Vacant(slot) = runs.entry(child.clone()) else {
                return api::Report::error(format!("SUBAGENT_STILL_RUNNING: subagent '{child}' is still running"));
            };
            slot.insert(subagent_background::LiveRun {
                parent: self.session_id.clone(),
                cancel: cancel.clone(),
                done: done.clone(),
                dispatch_seq: None,
                readonly: plan.readonly,
                hot: None,
                started_ms: auth::now_ms(),
                next_turn: None,
            });
        }
        let run_seq = match plan.resumes().then(|| session_actor::next_run_seq(&self.store, child)).transpose() {
            Ok(seq) => seq.unwrap_or(1),
            Err(error) => {
                registry.subagent_runs.lock().expect("subagent runs").remove(child);
                return api::Report::error(error);
            }
        };
        // Provider tool call IDs may repeat across turns; each dispatch invocation is unique.
        terminal.usage_request_key = if run_seq == 1 { child.clone() } else { format!("{child}-run-{run_seq}") };
        let keepalive = &registry.cache_keepalive;
        *keepalive.subagents.lock().expect("subagents").entry(self.session_id.clone()).or_default() += 1;
        keepalive.child_parents.lock().expect("child parents").insert(child.clone(), self.session_id.clone());
        let mut approvals = None;
        if let Some(bg) = background.as_deref_mut() {
            let unique = auth::random_secret();
            bg.job = Some(subagent_background::Job {
                id: unique.unwrap_or_else(|_| format!("{}-{child}-{}", bg.origin_run, terminal.call_id)),
                parent: self.session_id.clone(),
                origin_run: bg.origin_run.clone(),
                child: child.clone(),
                call: terminal.call_id.to_string(),
                team: route.team.take(),
            });
            approvals = Some(Arc::new(self.permissions.for_background_child(&self.session_id, child)));
        }
        *guard = Some(ChildGuard::new(LiveChild {
            parent_id: self.session_id.clone(),
            registry: registry.clone(),
            id: child.clone(),
            cancel: cancel.clone(),
            done,
            approvals: approvals.clone(),
            keep_cache: background.is_none(),
            resident: route.team_kind == Some(TeamKind::Resident),
        }));
        terminal.dispatched_child = Some(child.clone());
        let has_actor = registry
            .get_provider(&route.provider_id)
            .is_some_and(|entry| entry.kind != "agy" || registry.session_agy_gateway_enabled(&self.session_id));
        let dispatch = api::Dispatch { plan, route, run_seq, terminal: &mut *terminal, cancel, background, approvals };
        if !has_actor {
            return self.run_agy_child(dispatch).await;
        }
        let mut report = self.run_api_child(dispatch).await;
        report.child_session |= !terminal.child_name.is_empty();
        report
    }

    /// Waits for one of the child slots of an automatic session.
    async fn child_slot(
        &self,
        stop: &CancellationToken,
    ) -> std::result::Result<Option<tokio::sync::SemaphorePermit<'_>>, String> {
        let Some(slots) = &self.child_slots else { return Ok(None) };
        tokio::select! {
            biased;
            _ = stop.cancelled() => Err("CANCELLED".into()),
            permit = slots.acquire() => Ok(Some(permit.expect("child semaphore never closed"))),
        }
    }
}
