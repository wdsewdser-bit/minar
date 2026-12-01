//! Stateless bounded subagent consultations. The parent never changes model, prefix or permissions.
use super::*;
use harness_types::features::{AntiSlumpMode, tool_surface_for_features};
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
        Self {
            user_input: String::new(),
            tier: Tier::Low,
            failures: Vec::new(),
            consulted: false,
        }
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

#[derive(Default)]
struct SubagentPartialState {
    current_text: String,
    completed_texts: Vec<String>,
    tool_findings: Vec<String>,
    usage: Option<TokenUsage>,
    actual_model: Option<String>,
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
        self.tool_findings.push(format!("[{name}({args})]
{excerpt}"));
    }

    fn add_usage(&mut self, u: TokenUsage) {
        match &mut self.usage {
            None => self.usage = Some(u),
            Some(acc) => {
                acc.input_tokens = acc.input_tokens.saturating_add(u.input_tokens);
                acc.output_tokens = acc.output_tokens.saturating_add(u.output_tokens);
                acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(u.cache_read_tokens);
                acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(u.cache_write_tokens);
                acc.cache_write_known = acc.cache_write_known && u.cache_write_known;
                acc.cache_write_5m_tokens = match (acc.cache_write_5m_tokens, u.cache_write_5m_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)), _ => None,
                };
                acc.cache_write_1h_tokens = match (acc.cache_write_1h_tokens, u.cache_write_1h_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)), _ => None,
                };
                acc.reasoning_tokens = match (acc.reasoning_tokens, u.reasoning_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
        }
    }

    fn render_partial(&self) -> Option<String> {
        let mut sections = Vec::new();
        let mut text_parts = self.completed_texts.clone();
        if !self.current_text.trim().is_empty() {
            text_parts.push(self.current_text.clone());
        }
        if !text_parts.is_empty() {
            sections.push(format!("已输出部分判断：
{}", bounded(&text_parts.join("
"), 8000)));
        }
        if !self.tool_findings.is_empty() {
            sections.push(format!("已收集只读工具证据：
{}", bounded(&self.tool_findings.join("

"), 12000)));
        }
        if sections.is_empty() {
            None
        } else {
            Some(format!(
                "[未完成：子代理达到时间上限，以下为已获取的部分调查结果]

{}",
                sections.join("

")
            ))
        }
    }
}

fn build_readonly_subagent_schema(rationale_required: bool) -> Value {
    let tools = harness_types::features::bridge_tool_definitions(true, false, true, true, rationale_required);
    json!({ "mode": "classic_tools", "tools": tools })
}

fn bounded(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

struct ChildGuard {
    registry: Arc<ProviderRegistry>,
    id: String,
    cancel: CancellationToken,
    parent_id:String,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(n)=self.registry.cache_keepalive.subagents.lock().expect("subagents").get_mut(&self.parent_id){*n=n.saturating_sub(1);}
        if self.registry.finish_child_cache(&self.id){return;}
        self.registry.cache_keepalive.child_parents.lock().expect("child parents").remove(&self.id);
        self.registry.agy_mcp().unregister_session(&self.id);
        if let Some(b) = self.registry.claude_bridge() {
            b.close_session(&self.id);
        }
        if let Some(b) = self.registry.agy_bridge() {
            b.close_session(&self.id);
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
        Some(val) => serde_json::from_value(val.clone())
            .map(Some)
            .map_err(|_| "INVALID_ARGUMENT: subagent 'thinking' must be off, low, medium, high, xhigh, or max".to_owned()),
    }
}

fn parse_context_mode(input: &Value) -> std::result::Result<&'static str, String> {
    match input.get("context").and_then(Value::as_str) {
        None | Some("fork") => Ok("fork"),
        Some("fresh") => Ok("fresh"),
        Some(other) => Err(format!("unsupported subagent context '{other}'")),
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
        let tag = if status.is_empty() { kind } else { format!("{kind}/{status}") };
        lines.push(format!("- [{tag}] {}", content.trim()));
    }
    bounded(&lines.join("
"), 4000)
}

fn build_fork_user_prompt(notes: &str, brief: &str) -> String {
    const IDENTITY: &str = "你是子代理，不是主代理。系统提示中的项目背景和账本属于主代理的工作环境，仅供参考。只完成下面这一个任务，不要续做账本里的其他待办，不要写账本、笔记或记忆。完成后返回简明的发现、证据和下一步建议。";
    if notes.is_empty() {
        format!("[子代理身份声明]
{IDENTITY}

[任务]
{brief}")
    } else {
        format!("[最新账本笔记（封口后新增）]
{notes}

[子代理身份声明]
{IDENTITY}

[任务]
{brief}")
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
            let mut result = runner
                .execute_once(call_id.clone(), name.clone(), input.clone(), cancel.clone())
                .await;
            crate::runtime_bridge::tool_images::retain(&runner,&call_id,&name,&mut result);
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
                let trigger_reason = format!(
                    "连续 {} 次工具失败：{}",
                    labels.len(),
                    labels.join(" → ")
                );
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
        const SOURCE_EXTENSIONS: [&str; 12] = [
            "rs", "ts", "tsx", "js", "mjs", "cjs", "py", "json", "toml", "md", "txt", "sh",
        ];
        let mut seen = std::collections::BTreeSet::new();
        let mut sections = Vec::new();
        for detail in failures {
            let Some(arguments) = detail.lines().find_map(|line| line.strip_prefix("Arguments: ")) else {
                continue;
            };
            for token in arguments.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '\\' | '-'))) {
                if sections.len() >= 4 {
                    break;
                }
                let token = token.trim();
                if token.chars().count() < 3 || token.chars().count() > 200 || token.contains("..") {
                    continue;
                }
                let Some(extension) = token.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase()) else {
                    continue;
                };
                if !SOURCE_EXTENSIONS.contains(&extension.as_str()) || !seen.insert(token.to_ascii_lowercase()) {
                    continue;
                }
                let Ok(read) = harness_tools::files::read_file(
                    &self.workspace_root,
                    token,
                    harness_tools::files::ReadOptions {
                        start: Some(1),
                        end: Some(40),
                        ..Default::default()
                    },
                ) else {
                    continue;
                };
                sections.push(format!("{token} rev={}\n{}", read.rev_short, bounded(&read.content, 1600)));
            }
        }
        if sections.is_empty() {
            String::new()
        } else {
            format!(
                "\nFiles referenced by the failed operations:\n{}",
                sections.join("\n")
            )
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
                harness_tools::files::ReadOptions {
                    start: Some(1),
                    end: Some(40),
                    ..Default::default()
                },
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
        let tier = match parse_optional_tier(&input) {
            Ok(t) => t,
            Err(reason) => {
                let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                return (ToolExecResult {
                    images: Vec::new(),
output,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(), hot_files: Vec::new(),
                }, SubagentRunMeta::default());
            }
        };
        let thinking_override = match parse_optional_thinking(&input) {
            Ok(t) => t,
            Err(reason) => {
                let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                return (ToolExecResult {
                    images: Vec::new(),
output,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(), hot_files: Vec::new(),
                }, SubagentRunMeta::default());
            }
        };
        let automatic = input["automatic"].as_bool() == Some(true);
        let requested_context = if automatic && input.get("context").is_none() {
            "fresh"
        } else {
            match parse_context_mode(&input) {
            Ok(c) => c,
            Err(reason) => {
                let output = format!("子代理失败，主会话保持原模型继续；原因：{reason}");
                return (ToolExecResult {
                    images: Vec::new(),
                    output,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(), hot_files: Vec::new(),
                }, SubagentRunMeta::default());
            }
            }
        };
        let brief_base = input.get("brief").and_then(Value::as_str).unwrap_or("");
        let extra_anchors = self.file_anchors_from_input(&input);
        let full_brief = if extra_anchors.is_empty() {
            brief_base.to_owned()
        } else {
            format!("{brief_base}{extra_anchors}")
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
        let readonly = automatic || input["allow_write"].as_bool() == Some(false);
        let rationale_opt = input.get("rationale").and_then(Value::as_str).map(str::to_owned);
        let trigger_reason = input
            .get("trigger_reason")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                if automatic {
                    Some("连续工具失败自动触发只读诊断".to_owned())
                } else {
                    rationale_opt.clone()
                }
            });
        let started = std::time::Instant::now();

        append_observed_event(
            &self.dispatcher,
            &self.session_id,
            "tool.state",
            None,
            json!({
                "call_id": call_id,
                "name": "subagent",
                "state": "running",
                "effect_class": if readonly { "read" } else { "exec" },
                "rationale": rationale_opt,
                "trigger_reason": trigger_reason,
                "tier": tier,
                "readonly": readonly,
                "automatic": automatic,
                "trigger": trigger,
                "brief": bounded(&full_brief, 12000),
            }),
            None,
            auth::now_ms(),
        );

        let target = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT primary_provider_id, primary_model_id, default_thinking FROM tier_binding WHERE tier = ?1 AND ((scope = 'machine' AND owner_id = 'default') OR (scope = 'project' AND owner_id = ?2)) ORDER BY CASE scope WHEN 'project' THEN 0 ELSE 1 END LIMIT 1",
            )?;
            Ok(q.query_row(
                (serde_json::to_value(tier).unwrap().as_str().unwrap(), &self.workspace_id),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )?)
        });
        let target = target.map_err(|e| e.to_string());

        let mut total_changes = 0usize;
        let mut usage_out: Option<TokenUsage> = None;
        let mut actual_model: Option<String> = None;
        let mut usage_request_key = call_id.to_string();
        let mut resolved_provider: Option<String> = None;
        let mut resolved_model: Option<String> = None;
        let mut resolved_tier = tier;
        let mut actual_context: &'static str = "fresh";
        let mut context_fallback_reason: Option<String> = None;
        let mut timed_out = false;
        let mut has_partial = false;

        let result = if brief_base.trim().is_empty() {
            Err("TaskBrief is required".into())
        } else if let Ok((mut provider_id, mut model_id, default_thinking)) = target {
            let registry = self.subagent_registry.as_ref().and_then(std::sync::Weak::upgrade);
            if let Some(registry) = registry {
                let parent_snap = registry
                    .cache_keepalive
                    .parents
                    .lock()
                    .expect("cache parents")
                    .get(&self.session_id)
                    .cloned();
                let fork_snap = if requested_context == "fork" {
                    match parent_snap {
                        Some(ref snap) if snap.supports_fork => {
                            actual_context = "fork";
                            Some(snap.clone())
                        }
                        Some(snap) => {
                            actual_context = "fresh";
                            context_fallback_reason = snap
                                .fallback_reason
                                .or_else(|| Some("channel_fork_unsupported".to_owned()));
                            None
                        }
                        None => {
                            actual_context = "fresh";
                            context_fallback_reason = Some("parent_context_unavailable".to_owned());
                            None
                        }
                    }
                } else {
                    actual_context = "fresh";
                    None
                };

                let (thinking, fork_system, fork_tools_schema, fork_supports_effort, fork_catalog, fork_brief) =
                    if let Some(snap) = fork_snap {
                        provider_id = snap.provider_id;
                        model_id = snap.model_id;
                        resolved_tier = snap.tier;
                        let notes = post_seal_ledger_notes(&self.store, &self.session_id, snap.sealed_at_ms);
                        let prompt = build_fork_user_prompt(&notes, &full_brief);
                        (snap.thinking, Some(snap.system_layers), Some(snap.tools_schema), snap.supports_effort, snap.catalog, prompt)
                    } else {
                        if let Some(explicit_model) = input
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if let Some((pid, mid)) = explicit_model.split_once('/') {
                                if registry.get_provider(pid).is_some() {
                                    provider_id = pid.to_owned();
                                    model_id = mid.to_owned();
                                } else {
                                    model_id = explicit_model.to_owned();
                                }
                            } else {
                                model_id = explicit_model.to_owned();
                            }
                        }
                        let t: ThinkingLevel = thinking_override.unwrap_or_else(|| {
                            serde_json::from_value(json!(default_thinking)).unwrap_or(ThinkingLevel::Medium)
                        });
                        (t, None, None, false, None, full_brief)
                    };
                resolved_provider = Some(provider_id.clone());
                resolved_model = Some(model_id.clone());
                let child_id = format!(
                    "{}-subagent-{}",
                    self.session_id,
                    auth::random_secret().unwrap_or_else(|e| {
                        eprintln!("subagent invocation id generation failed for {call_id}: {e}");
                        format!("{}-{}", call_id, auth::now_ms())
                    })
                );
                // Provider tool call IDs may repeat across turns; the child invocation is unique.
                usage_request_key = child_id.clone();
                let child_cancel = cancel.child_token();
                *registry.cache_keepalive.subagents.lock().expect("subagents").entry(self.session_id.clone()).or_default()+=1;
                registry.cache_keepalive.child_parents.lock().expect("child parents").insert(child_id.clone(),self.session_id.clone());
                let guard = ChildGuard {
                    parent_id:self.session_id.clone(),
                    registry: registry.clone(),
                    id: child_id.clone(),
                    cancel: child_cancel.clone(),
                };
                let mut child = self.clone();
                child.is_subagent = true;
                // 子代理用自己的作业表：注销时的 cancel_all 不能波及父会话 / Own job table so teardown cannot cancel parent jobs.
                child.jobs = Default::default();
                child.readonly_tool_access = readonly.then_some(true);
                child.subagent_registry = None;
                child.slump_context = Default::default();
                child.rationale_repairs = Default::default();
                child.observations = Default::default();
                child.behavior_gate = Default::default();
                child.behavior_gate_clock = Default::default();
                child.behavior_gate_context_tokens = Default::default();
                child.behavior_gate_subagent_exposed = Default::default();
                child.behavior_gate_forbids_delegation = Default::default();
                child.behavior_gate_readonly_intent = Default::default();
                child.browser = harness_tools::browser::BrowserService::global().session(!readonly && self.browser.enabled()).with_root(Some(self.workspace_root.clone()));
                let mut features = child.features.lock().expect("features").clone();
                features.enable_anti_slump = false;
                features.soft_gate = false;
                features.tool_surface_mode = harness_types::ToolSurfaceMode::ClassicTools;
                features.enable_browser = child.browser.enabled();
                child.features = Arc::new(Mutex::new(features.clone()));
                let schema = if let Some(parent_schema) = fork_tools_schema {
                    parent_schema
                } else if readonly {
                    build_readonly_subagent_schema(features.enable_rationale)
                } else {
                    let mut schema = tool_surface_for_features(&features);
                    schema["tools"].as_array_mut().unwrap().retain(|t| {
                        t["name"].as_str().is_some_and(|n| is_supported_gateway_tool(n) && n != "report")
                    });
                    schema
                };
                let child_runner: Arc<dyn ToolRunner> = Arc::new(child);
                registry
                    .agy_mcp()
                    .register_session(&child_id, self.workspace_root.clone(), child_runner.clone());
                registry.agy_mcp().set_browser_enabled(&child_id, !readonly && self.browser.enabled());
                registry.agy_mcp().set_disable_subagent(&child_id, true);
                registry.agy_mcp().set_is_subagent(&child_id, true);
                registry.agy_mcp().set_turn_cancel(&child_id, child_cancel.clone());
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
                        "readonly": readonly,
                        "automatic": automatic,
                        "trigger": trigger,
                        "trigger_reason": trigger_reason,
                        "context": actual_context,
                        "context_fallback_reason": context_fallback_reason,
                    }),
                    None,
                    auth::now_ms(),
                );

                let partial_state = Arc::new(Mutex::new(SubagentPartialState::default()));
                let mut work_changes = 0usize;
                let work = self.subagent_work(
                    registry.clone(),
                    child_id.clone(),
                    provider_id,
                    model_id,
                    thinking,
                    resolved_tier,
                    fork_brief,
                    fork_system,
                    fork_supports_effort,
                    fork_catalog,
                    schema,
                    child_runner,
                    child_cancel.clone(),
                    readonly,
                    activity.clone(),
                    &mut work_changes,
                    Arc::clone(&partial_state),
                );
                let idle_sleep = activity.wait_idle_timeout(Duration::from_millis(timeout_ms));
                let mut completed_from_work = false;
                let outcome = {
                    tokio::pin!(work);
                    tokio::pin!(idle_sleep);
                    tokio::select! {
                        _ = cancel.cancelled() => {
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
                if completed_from_work {
                    total_changes += work_changes;
                }
                usage_out = partial_state.lock().expect("partial").usage.clone();
                actual_model = partial_state.lock().expect("partial").actual_model.clone();
                drop(guard);
                outcome
            } else {
                Err("子代理后端未配置".into())
            }
        } else {
            Err(target.as_ref().err().cloned().unwrap_or_default())
        };

        let (output, is_error, error_reason) = match result {
            Ok(text) => (text, false, None),
            Err(reason) => (
                format!("子代理失败，主会话保持原模型继续；原因：{reason}"),
                true,
                Some(reason),
            ),
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let summary = (!is_error).then(|| bounded(&output, 2000));
        let out_truncated = output.chars().count() > 16000;
        let finished_at = auth::now_ms();
        append_observed_event(
            &self.dispatcher,
            &self.session_id,
            if is_error { "subagent.failed" } else { "subagent.completed" },
            None,
            json!({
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
                "error": error_reason,
                "usage": usage_out,
                "actual_model": actual_model,
                "usage_request_key": usage_request_key,
                "timed_out": timed_out,
                "partial": has_partial,
            }),
            None,
            finished_at,
        );
        append_observed_event(
            &self.dispatcher,
            &self.session_id,
            "tool.state",
            None,
            json!({
                "call_id": call_id,
                "name": "subagent",
                "state": if is_error { "failed" } else { "completed" },
                "effect_class": if readonly { "read" } else { "exec" },
                "tier": tier,
                "provider": resolved_provider,
                "model": resolved_model,
                "readonly": readonly,
                "automatic": automatic,
                "trigger": trigger,
                "trigger_reason": trigger_reason,
                "duration_ms": duration_ms,
                "summary": summary,
                "output": bounded(&output, 16000),
                "output_truncated": out_truncated,
                "error": error_reason,
                "usage": usage_out,
                "actual_model": actual_model,
                "usage_request_key": usage_request_key,
                "timed_out": timed_out,
                "partial": has_partial,
            }),
            None,
            finished_at,
        );
        (ToolExecResult {
            images: Vec::new(),
            output: bounded(&output, 24000),
            is_error,
            applied_file_changes: total_changes,
            squash_requested: false,
            tracked_op_succeeded: false,
            preflight_status: None,
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(), hot_files: Vec::new(),
        }, SubagentRunMeta {
            request_key: usage_request_key,
            duration_ms,
            usage: usage_out,
            timed_out,
            partial: has_partial,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn subagent_work(
        &self,
        registry: Arc<ProviderRegistry>,
        child_id: String,
        provider_id: String,
        model_id: String,
        thinking: ThinkingLevel,
        tier: Tier,
        brief: String,
        fork_system: Option<Vec<String>>,
        fork_supports_effort: bool,
        fork_catalog: Option<crate::agy_mcp::PinnedBridgeCatalog>,
        schema: Value,
        tools: Arc<dyn ToolRunner>,
        cancel: CancellationToken,
        readonly: bool,
        activity: harness_providers::tool_activity::ToolActivity,
        total_changes: &mut usize,
        partial_state: Arc<Mutex<SubagentPartialState>>,
    ) -> std::result::Result<String, String> {
        let entry = registry
            .get_provider(&provider_id)
            .ok_or("subagent provider not registered")?;
        let is_fork = fork_system.is_some();
        let system = fork_system.unwrap_or_else(|| vec![
            "Handle only the self-contained TaskBrief. Return concise findings, evidence and a safe next step. Never repeat operations marked failed. Follow the parent session permission policy. Tool rationale is an operation purpose, at least 15 non-whitespace characters when enabled."
                .to_owned(),
        ]);
        let cache_request=PreparedRequest{session_id:SessionId::new(&child_id),run_id:RunId::new(&child_id),step_id:StepId::new("subagent-last"),provider_id:ProviderId::new(&provider_id),model_id:model_id.clone(),tier,thinking,quota_bucket_id:QuotaBucketId::new("subagent"),system_layers:system.clone(),messages:Vec::new(),tools_schema:schema.clone(),max_output_tokens:2048};
        registry.child_cache_start(cache_request);
        if entry.kind.starts_with("claude") {
            let bridge = registry
                .claude_bridge()
                .ok_or("Claude bridge unavailable")?;
            let (endpoint, token, _) = registry.agy_mcp().session_env(&child_id)?;
            let mut options = ClaudeTurnOptions::with_thinking(thinking);
            options.effort_levels = registry.capability_table().resolve(&provider_id, &entry.kind, &model_id)
                .map(|cap| cap.supported_thinking_levels.clone());
            options.enable_thinking_tail_strip = Some(false);
            let ttl=registry.keeper_policy(&registry.cache_keepalive.children.lock().expect("children")[&child_id].request).ttl_secs;
            options.cache_ttl_secs=if matches!(ttl,300|3600){Some(ttl)}else{None};
            // fork 时桥侧开关按父会话取值，只读/禁递归由回环执行层拦截。
            // Fork keeps parent-shaped bridge flags; readonly and recursion limits are enforced by the loopback.
            let forked = fork_catalog.is_some();
            let catalog = match fork_catalog.clone() {
                Some(parent) => {
                    registry.agy_mcp().adopt_catalog(&child_id, &parent)?;
                    parent
                }
                None => registry.agy_mcp().pin_tools(&child_id, &schema)?,
            };
            options.mcp_env = Some(ClaudeMcpSessionEnv {
                catalog_tools: if forked {
                    catalog.tools.iter().filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect()
                } else {
                    Vec::new()
                },
                catalog_id: Some(catalog.id),
                endpoint,
                token,
                readonly: readonly && !forked,
                disable_subagent: !forked,
                allow_session_logs: readonly && !forked,
                disable_browser: if forked { !self.browser.enabled() } else { readonly || !self.browser.enabled() },
                on_turn_tool_cancel: None,
                tool_activity: registry.agy_mcp().tool_activity(&child_id),
                ..Default::default()
            });
            let mut stream = bridge
                .run_turn_with_options(
                    &child_id,
                    &child_id,
                    &model_id,
                    self.workspace_root.to_string_lossy().into_owned(),
                    system,
                    &brief,
                    options,
                    cancel,
                )
                .await
                .map_err(|e| e.to_string())?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                activity.touch();
                match event.map_err(|e| e.to_string())? {
                    BackendEvent::Model(ModelEvent::TextDelta { text: delta }) => {
                        if text.len() + delta.len() > 24000 {
                            return Err("subagent output limit".into());
                        }
                        text.push_str(&delta);
                        partial_state.lock().expect("partial").push_delta(&delta);
                    }
                    BackendEvent::Model(ModelEvent::NativeItemCaptured { item }) if item.kind == "actual_model" => {
                        partial_state.lock().expect("partial").actual_model = item.payload["model"].as_str().map(str::to_owned);
                    }
                    BackendEvent::Model(ModelEvent::Usage { usage }) => {
                        registry.child_cache_usage(&child_id,&usage);
                        partial_state.lock().expect("partial").add_usage(usage);
                    }
                    _ => {}
                }
            }
            for (_, _, result) in registry.agy_mcp().take_completed(&child_id) {
                *total_changes += result.applied_file_changes;
            }
            if text.is_empty() {
                Err("subagent returned no public answer".into())
            } else {
                Ok(text)
            }
        } else if entry.kind == "agy" && !registry.session_agy_gateway_enabled(&self.session_id) {
            let agy = registry.agy_bridge().ok_or("AGY bridge unavailable")?;
            let (endpoint, token, _) = registry.agy_mcp().session_env(&child_id)?;
            let agy_model = registry.expand_wire_model(&provider_id, &entry.kind, &model_id, thinking);
            let catalog = if is_fork {
                registry.agy_mcp().pin_turn_tools(&child_id, &schema, fork_supports_effort)?
            } else {
                registry.agy_mcp().pin_tools(&child_id, &schema)?
            };
            let mcp_env = AgyMcpSessionEnv {
                catalog_id: Some(catalog.id),
                tool_definitions: catalog.tools,
                endpoint,
                token,
                tool_cancel: Some(cancel.clone()),
                on_turn_tool_cancel: None,
                tool_activity: registry.agy_mcp().tool_activity(&child_id),
            };

            let mut stream = agy
                .run_turn(
                    &child_id,
                    &child_id,
                    &agy_model,
                    self.workspace_root.to_string_lossy().into_owned(),
                    system,
                    &brief,
                    Some(mcp_env),
                    cancel,
                )
                .await
                .map_err(|e| e.to_string())?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                activity.touch();
                match event.map_err(|e| e.to_string())? {
                    BackendEvent::Model(ModelEvent::TextDelta { text: delta }) => {
                        if text.len() + delta.len() > 24000 {
                            return Err("subagent output limit".into());
                        }
                        text.push_str(&delta);
                        partial_state.lock().expect("partial").push_delta(&delta);
                    }
                    BackendEvent::Model(ModelEvent::NativeItemCaptured { item }) if item.kind == "actual_model" => {
                        partial_state.lock().expect("partial").actual_model = item.payload["model"].as_str().map(str::to_owned);
                    }
                    BackendEvent::Model(ModelEvent::Usage { usage }) => {
                        registry.child_cache_usage(&child_id,&usage);
                        partial_state.lock().expect("partial").add_usage(usage);
                    }
                    _ => {}
                }
            }
            for (_, _, result) in registry.agy_mcp().take_completed(&child_id) {
                *total_changes += result.applied_file_changes;
            }
            if text.is_empty() {
                Err("subagent returned no public answer".into())
            } else {
                Ok(text)
            }
        } else {
            let table = registry.capability_table();
            let expanded_model = table.expand_model(&provider_id, &entry.kind, &model_id, thinking);
            let provider: Arc<dyn RequestProvider> = if entry.kind == "agy" {
                registry.agy_gateway()
            } else {
                entry.provider.ok_or("subagent API unavailable")?
            };
            let mut next_seq = 0u64;
            let mut messages = vec![Message {
                id: harness_types::MessageId::new("subagent-user"),
                seq: next_seq,
                role: Role::User,
                blocks: vec![Block::Text { text: brief }],
                extracted_notes: Vec::new(),
                skeletal_summary: String::new(),
                canonical_bytes_ref: None,
                source: Provenance::CoreSynthetic,
                is_pinned: false,
                complete: true,
                native_items: Vec::new(),
            }];
            next_seq += 1;
            // Anthropic 等接口要求 max_tokens ≥ 1：用模型能力上限，不另设上限 / Native APIs need max_tokens ≥ 1; use the model capability.
            let max_output_tokens = registry.capability_table().resolve(&provider_id, &entry.kind, &model_id)
                .map(|cap| cap.max_output_tokens).filter(|&n| n > 0).unwrap_or(8_192);
            for step in 0..64 {
                let step_schema = if step == 63 {
                    json!({ "mode": "classic_tools", "tools": [] })
                } else {
                    schema.clone()
                };
                let mut request = PreparedRequest {
                    session_id: SessionId::new(&child_id),
                    run_id: RunId::new(&child_id),
                    step_id: StepId::new(format!("subagent-{step}")),
                    provider_id: ProviderId::new(&provider_id),
                    model_id: model_id.clone(),
                    tier,
                    thinking,
                    quota_bucket_id: QuotaBucketId::new("subagent"),
                    system_layers: system.clone(),
                    messages: messages.clone(),
                    tools_schema: step_schema,
                    max_output_tokens,
                };
                let policy=registry.keeper_policy(&request);
                registry.child_cache_start(request.clone());
                request.model_id = expanded_model.clone();
                let mut wire = provider.prepare_with_capability_table(request, &table).map_err(|e| e.to_string())?;
                if matches!(policy.ttl_secs,300|3600){crate::cache_keepalive::set_wire_ttl(&mut wire.payload,policy.ttl_secs);}
                if wire.payload.get("max_output_tokens").is_some(){wire.payload["store"]=json!(false);}
                registry.cache_keepalive.native.lock().expect("cache native").insert(child_id.clone(),(provider.clone(),wire.clone()));
                let mut stream = provider
                    .start(wire, cancel.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                let mut text = String::new();
                let mut calls = Vec::new();
                let mut step_native_items = Vec::new();
                while let Some(event) = stream.next().await {
                    activity.touch();
                    match event.map_err(|e| e.to_string())? {
                        ModelEvent::TextDelta { text: delta } => {
                            if text.len() + delta.len() > 24000 {
                                return Err("subagent output limit".into());
                            }
                            text.push_str(&delta);
                            partial_state.lock().expect("partial").push_delta(&delta);
                        }
                        ModelEvent::ToolCall {
                            call_id,
                            name,
                            input,
                        } => calls.push((call_id, name, input)),
                        ModelEvent::NativeItemCaptured { item } => {
                            if item.kind == "actual_model" {
                                partial_state.lock().expect("partial").actual_model = item.payload["model"].as_str().map(str::to_owned);
                            }
                            step_native_items.push(item);
                        }
                        ModelEvent::Usage { usage } => {
                            registry.child_cache_usage(&child_id,&usage);
                        partial_state.lock().expect("partial").add_usage(usage);
                        }
                        _ => {}
                    }
                }
                partial_state.lock().expect("partial").finish_step_text();
                if calls.is_empty() {
                    return if text.is_empty() {
                        Err("subagent returned no public answer".into())
                    } else {
                        Ok(text)
                    };
                }
                let mut assistant = messages[0].clone();
                assistant.id = harness_types::MessageId::new(format!("subagent-assistant-{step}"));
                assistant.seq = next_seq;
                next_seq += 1;
                assistant.role = Role::Assistant;
                assistant.blocks = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![Block::Text { text }]
                };
                for (id, name, input) in &calls {
                    assistant.blocks.push(Block::ToolUse {
                        call_id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        rationale: None,
                    });
                }
                assistant.native_items = step_native_items;
                messages.push(assistant);
                let mut results = Vec::new();
                for (id, name, input) in calls {
                    let allowed = !matches!(name.as_str(), "subagent" | "report")
                        && (is_supported_gateway_tool(&name) || (readonly && name == "run_code"))
                        && (!readonly || name == "run_code" || harness_types::features::readonly_tool_allowed(
                            name.strip_prefix("h.").unwrap_or(&name), true,
                        ));
                    let result = if !allowed {
                        ToolExecResult {
                            images: Vec::new(),
                            is_error: true,
                            ..ToolExecResult::ok_readonly("subagent tool not allowed")
                        }
                    } else {
                        let _tool_guard = activity.start();
                        let out = tools
                            .execute(id.clone(), name.clone(), input.clone(), cancel.child_token())
                            .await;
                        partial_state.lock().expect("partial").push_tool_finding(
                            &name,
                            &input,
                            &out.output,
                        );
                        out
                    };
                    *total_changes += result.applied_file_changes;
                    results.push(Block::ToolResult {
                        call_id: id,
                        content: result.output,
                        is_error: result.is_error,
                        images: Vec::new(),
                        artifact_ref: None,
                    });
                }
                let mut tool_msg = messages[0].clone();
                tool_msg.id = harness_types::MessageId::new(format!("subagent-results-{step}"));
                tool_msg.seq = next_seq;
                next_seq += 1;
                tool_msg.role = Role::Tool;
                tool_msg.blocks = results;
                messages.push(tool_msg);
            }
            Err("subagent step limit exceeded".into())
        }
    }
}
