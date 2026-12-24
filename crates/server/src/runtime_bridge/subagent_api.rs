//! Private child-session admission and completion for API and Claude delegations.
use super::*;
use harness_providers::tool_activity::ToolActivity;
use harness_runtime::rollover::ROLLOVER_PAUSE_PREFIX;
use std::time::Instant;

/// 子会话账本里每个任务的最新状态，只列未结束的 / Latest state per child ledger task, unfinished ones only.
fn unfinished_tasks(store: &Store, child_id: &str) -> String {
    let rows = store.read_with(|c| {
        let mut stmt = c.prepare("SELECT task_key,status,content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 200")?;
        let rows = stmt.query_map([child_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    for (key, status, content) in rows {
        if key.as_ref().is_some_and(|key| !seen.insert(key.clone())) {
            continue;
        }
        if matches!(status.as_deref(), Some("done" | "revoked")) {
            continue;
        }
        let detail = match serde_json::from_str::<Value>(&content) {
            Ok(entry) if entry["title"].is_string() => format!(
                "{} — 下一步：{}",
                entry["title"].as_str().unwrap_or(""),
                entry["next_step"].as_str().filter(|v| !v.is_empty()).unwrap_or("未写")
            ),
            _ => content,
        };
        lines.push(format!("- [{}] {}", key.as_deref().unwrap_or("note"), bounded(&detail, 600)));
        if lines.len() == 12 {
            break;
        }
    }
    if lines.is_empty() {
        "账本里没有未结束的任务记录；按完成条件逐条核对。".into()
    } else {
        lines.join("\n")
    }
}

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime_bridge) struct ChildSettings {
    pub readonly: bool,
    pub max_rollovers: u64,
    #[serde(default)]
    pub native_claude: bool,
}

impl ChildSettings {
    pub fn restrict(self, features: &mut HarnessFeatures) {
        features.enable_anti_slump = false;
        features.soft_gate = false;
        features.enable_browser &= !self.readonly;
        features.enable_inline_notes = true;
        features.enable_skeletal_handoff = true;
        features.enable_rewind_squash = false;
        features.enable_turn_quota = false;
        features.tool_surface_mode = harness_types::ToolSurfaceMode::ClassicTools;
    }

    pub fn schema(self, features: &HarnessFeatures) -> Value {
        self.schema_with_mcp(features, &[])
    }

    pub fn schema_with_mcp(self, features: &HarnessFeatures, external_mcp_tools: &[Value]) -> Value {
        if self.readonly {
            build_readonly_subagent_schema()
        } else {
            build_writable_subagent_schema(features, external_mcp_tools)
        }
    }

    pub fn context(self, window: u64) -> ContextAssemblyConfig {
        ContextAssemblyConfig::new(
            "Handle only the pinned TaskBrief. Return one concise report with evidence and a safe next step. Never repeat approaches marked failed. Follow the parent permission policy. Record important findings as inline notes before a context rollover.",
        ).with_model_window(window).with_max_output_reserve((window / 4).min(16_384))
    }

    pub fn apply_runner(self, runner: &mut SessionToolRunner, parent_id: String) {
        runner.gateway.lock().expect("gateway").set_fallback_attachment_session(parent_id.clone());
        runner.is_subagent = true;
        runner.api_parent_id = Some(parent_id);
        runner.readonly_tool_access = self.readonly.then_some(true);
        runner.subagent_registry = None;
    }
}

#[derive(Default)]
pub(in crate::runtime_bridge) struct Execution {
    pub native_team: bool,
    pub resident: bool,
    pub team_lead: bool,
    pub activity: ToolActivity,
    pub claude: Option<ClaudeChild>,
    partial: Mutex<SubagentPartialState>,
    meter: Option<ChildUsageMeter>,
}

/// Interim counts grow with every token, and one row update per second is enough to show them.
const INTERIM_USAGE_INTERVAL: Duration = Duration::from_secs(1);

struct ChildUsageMeter {
    store: Store,
    parent: String,
    job: Option<String>,
    identity: Value,
    started_at: i64,
    interim_stored: Mutex<Option<Instant>>,
}

impl ChildUsageMeter {
    fn new(store: Store, parent: String, job: Option<String>, identity: Value, started_at: i64) -> Self {
        Self { store, parent, job, identity, started_at, interim_stored: Mutex::new(None) }
    }

    fn interim_due(&self, now: Instant) -> bool {
        let mut stored = self.interim_stored.lock().unwrap_or_else(|e| e.into_inner());
        let due = stored.is_none_or(|at| now.saturating_duration_since(at) >= INTERIM_USAGE_INTERVAL);
        if due {
            *stored = Some(now);
        }
        due
    }

    /// Queue the running total without waiting for its commit. The store queue is FIFO:
    /// the final receipt is written later and still wins.
    fn checkpoint(&self, usage: Option<TokenUsage>, actual_model: Option<String>) {
        let mut payload = self.identity.clone();
        payload["usage"] = json!(usage);
        payload["actual_model"] = json!(actual_model);
        let now = auth::now_ms();
        payload["duration_ms"] = json!(now.saturating_sub(self.started_at));
        let parent = self.parent.clone();
        let job = self.job.clone();
        let key = self.identity["usage_request_key"].clone();
        let report =
            move |error: harness_store::StoreError| eprintln!("child usage checkpoint failed for {key}: {error}");
        let failed = report.clone();
        let queued = self.store.enqueue_stream_write(
            move |tx| {
                if let Some(job) = &job {
                    let live = tx.execute(
                        "UPDATE job SET spec_json=json_set(spec_json,'$.usage_request_key',?2) WHERE id=?1 AND state='running'",
                        (job, payload["usage_request_key"].as_str()),
                    )?;
                    if live == 0 {
                        return Ok(());
                    }
                }
                harness_store::metering::project_subagent_usage_in_tx(tx, &parent, &payload, now, None)
            },
            move |result| {
                if let Err(error) = result {
                    failed(error);
                }
            },
        );
        if let Err(error) = queued {
            report(error);
        }
    }
}

pub(in crate::runtime_bridge) struct ClaudeChild {
    pub team: bool,
    pub team_resume: bool,
    pub max_rollovers: u64,
    pub fork_catalog: Option<crate::agy_mcp::PinnedBridgeCatalog>,
    pub readonly: bool,
    pub parent_browser_enabled: bool,
}

struct ChildMcpRegistration<'a> {
    mcp: Arc<crate::agy_mcp::AgyMcpServer>,
    id: &'a str,
    detached: Arc<AtomicBool>,
}

impl Drop for ChildMcpRegistration<'_> {
    fn drop(&mut self) {
        // Revoke tool execution and the WindowTurn nonce now. An in-process
        // keeper can still need this exact tools/list catalog for its SDK fork;
        // ChildGuard or the keeper unregisters it when the native session closes.
        if !self.detached.load(Ordering::Acquire) {
            self.mcp.retire_subagent_turn(self.id);
        }
    }
}

impl Execution {
    pub fn begin_step(&self) {
        self.activity.touch();
        let mut partial = self.partial.lock().expect("partial");
        partial.finish_step_text();
        partial.finish_step_usage();
    }

    pub fn observe(&self, id: &str, registry: &ProviderRegistry, event: &ModelEvent) {
        // The keeper fence is host bookkeeping, not model progress that renews an idle deadline.
        if matches!(event,ModelEvent::NativeItemCaptured{item} if item.backend=="claude-bridge" && item.kind=="keeper_fence")
        {
            return;
        }
        self.activity.touch();
        let mut partial = self.partial.lock().expect("partial");
        let mut store_usage = false;
        match event {
            ModelEvent::TextDelta { text } => partial.push_delta(text),
            ModelEvent::NativeItemCaptured { item } if item.kind == "actual_model" => {
                partial.actual_model = item.payload["model"].as_str().map(str::to_owned);
            }
            ModelEvent::NativeItemCaptured { item }
                if item.backend == "claude-bridge" && item.kind == "window_handoff" =>
            {
                partial.finish_step_text();
                registry.child_cache_new_window(id);
            }
            ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens } if self.claude.is_some() => {
                registry.child_cache_request_usage(id, *cache_read_tokens, *cache_write_tokens);
            }
            ModelEvent::PartialUsage { usage } => {
                if let Some(meter) = &self.meter {
                    partial.step_usage = Some((usage.clone(), true));
                    store_usage = meter.interim_due(Instant::now());
                }
            }
            ModelEvent::Usage { usage } => {
                registry.child_cache_usage(id, usage);
                if self.meter.is_some() {
                    partial.step_usage = Some((usage.clone(), false));
                    store_usage = true;
                } else {
                    partial.add_usage(usage.clone());
                }
            }
            _ => {}
        }
        if let Some(meter) = self.meter.as_ref().filter(|_| store_usage) {
            let (usage, actual_model) = (partial.total_usage(), partial.actual_model.clone());
            // Tools, the timeout and a hot switch need this state while the queue may be full.
            drop(partial);
            meter.checkpoint(usage, actual_model);
        }
    }

    pub fn tool_finding(&self, name: &str, input: &Value, result: &ToolExecResult) {
        self.partial.lock().expect("partial").push_tool_finding(name, input, &result.output);
    }
}

pub(super) struct Dispatch<'a> {
    pub registry: Arc<ProviderRegistry>,
    pub child_id: String,
    pub call_id: &'a CallId,
    pub usage_request_key: &'a str,
    pub done_when: Option<&'a str>,
    pub provider_id: String,
    pub model_id: String,
    pub thinking: ThinkingLevel,
    pub tier: Tier,
    pub brief: String,
    pub task: &'a str,
    pub task_summary: &'a str,
    pub name_base: &'a str,
    pub child_name: &'a mut String,
    pub fork_prefix: Option<(Vec<String>, Value)>,
    pub fork_catalog: Option<crate::agy_mcp::PinnedBridgeCatalog>,
    pub readonly: bool,
    pub max_rollovers: Option<&'a Value>,
    pub timeout: Duration,
    pub cancel: CancellationToken,
    pub background: Option<&'a mut BackgroundDispatch>,
    pub approvals: Option<Arc<PermissionManager>>,
    pub automatic: bool,
    pub trigger: &'a str,
    pub trigger_reason: Option<&'a str>,
    pub context: &'a str,
    pub context_fallback_reason: Option<&'a str>,
    pub is_resume: bool,
    pub team_kind: Option<TeamKind>,
    pub insert_row: bool,
    pub legacy_events: Vec<(String, String, i64)>,
}

pub(super) struct Report {
    pub output: std::result::Result<String, String>,
    pub changes: usize,
    pub usage: Option<TokenUsage>,
    pub usage_is_partial: bool,
    pub actual_model: Option<String>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub failure_reason: Option<String>,
    pub partial: bool,
    pub child_session: bool,
    pub resume_fallback_reason: Option<String>,
}

impl Report {
    fn error(error: impl ToString) -> Self {
        Self {
            output: Err(error.to_string()),
            changes: 0,
            usage: None,
            usage_is_partial: false,
            actual_model: None,
            timed_out: false,
            cancelled: false,
            failure_reason: None,
            partial: false,
            child_session: false,
            resume_fallback_reason: None,
        }
    }
}

fn uncollected_changes(registry: &ProviderRegistry, child: &str, claude: bool) -> usize {
    if !claude {
        return 0;
    }
    registry.agy_mcp().take_completed(child).into_iter().map(|(_, _, result)| result.applied_file_changes).sum()
}

impl SessionToolRunner {
    pub(super) async fn run_api_child(&self, mut dispatch: Dispatch<'_>) -> Report {
        let max_rollovers = match dispatch.max_rollovers.filter(|v| !v.is_null()) {
            None => crate::agy_mcp::DEFAULT_SUBAGENT_MAX_ROLLOVERS,
            Some(value) => match value.as_u64() {
                Some(limit) => limit,
                None => return Report::error("max_rollovers must be a non-negative integer"),
            },
        };
        let child_id = &dispatch.child_id;
        let registry = &dispatch.registry;
        let is_claude = registry
            .get_provider(&dispatch.provider_id)
            .is_some_and(|entry| matches!(entry.kind.as_str(), "claude" | "claude-bridge"));
        let has_native_resume = is_claude
            && registry.get_provider(&dispatch.provider_id).is_some_and(|entry| {
                registry.claude_bridge().and_then(|bridge| bridge.claude_session_id(child_id)).is_some()
                    || load_backend_resume(&self.store, &entry.kind, child_id).is_some()
            });
        if dispatch.is_resume && dispatch.team_kind == Some(TeamKind::Resident) && is_claude && !has_native_resume {
            return Report::error("The resident's native Claude session is unavailable; dispatch a fresh resident instead of silently resetting it");
        }
        let settings = ChildSettings { readonly: dispatch.readonly, max_rollovers, native_claude: is_claude };
        let Some(submissions) = registry.pending_submissions.lock().expect("pending submissions host").upgrade() else {
            return Report::error("subagent session host unavailable");
        };
        let _parent_pending = dispatch
            .background
            .is_none()
            .then(|| turns::PendingSubmission::new(Arc::clone(&submissions), self.session_id.clone()));
        let pending = || turns::PendingSubmission::new(Arc::clone(&submissions), child_id.clone());
        let mut first_pending = Some(pending());
        let mut features = self.features.lock().expect("features").clone();
        settings.restrict(&mut features);
        if is_claude {
            features.enable_thinking_tail_strip = false;
            features.enable_browser &= self.browser.enabled();
        }
        if dispatch.provider_id == "agy"
            || registry.get_provider(&dispatch.provider_id).is_some_and(|e| e.kind == "agy")
        {
            features.agy_gateway = true;
        }
        let job = dispatch.background.as_ref().and_then(|bg| bg.job.clone());
        let admitted_job_id = job.as_ref().map(|job| job.id.clone());
        let exact_pytest = job.as_ref().and_then(|job| job.team.as_ref()).is_some_and(|team| {
            matches!(
                team.acceptance.as_ref(),
                Some(harness_store::team::TeamAcceptance::NamedTest { exact_pytest: Some(_), .. })
            )
        }) || (dispatch.is_resume
            && self.store.read_with(|db| harness_store::team::needs_exact_pytest(db, child_id)).unwrap_or(false));
        if exact_pytest && !settings.readonly {
            features.targeted_verify = true;
        }
        // Native residents can also span several real requests per resume;
        // reuse the same live snapshot and final overwrite as the Claude path.
        let meter = (is_claude || dispatch.team_kind == Some(TeamKind::Resident)).then(|| {
            ChildUsageMeter::new(
                self.store.clone(),
                self.session_id.clone(),
                job.as_ref().map(|job| job.id.clone()),
                json!({"call_id":dispatch.call_id,"usage_request_key":dispatch.usage_request_key,
                    "trigger":dispatch.trigger,"tier":dispatch.tier,"provider":dispatch.provider_id,"model":dispatch.model_id}),
                auth::now_ms(),
            )
        });
        let prep = if dispatch.insert_row {
            sessions::insert_api_child_session(
                &self.dispatcher,
                &self.session_id,
                child_id,
                &dispatch.provider_id,
                &dispatch.model_id,
                dispatch.tier,
                dispatch.thinking,
                &features,
                settings,
                sessions::ChildSessionMeta {
                    call_id: dispatch.call_id.as_str(),
                    trigger: dispatch.trigger,
                    trigger_reason: dispatch.trigger_reason,
                    brief: dispatch.task,
                    readonly: dispatch.readonly,
                    automatic: dispatch.automatic,
                    name_base: dispatch.name_base,
                    task_summary: dispatch.task_summary,
                },
                job,
                dispatch.team_kind,
            )
        } else {
            sessions::touch_resumed_child_session(
                &self.dispatcher,
                child_id,
                &dispatch.provider_id,
                &dispatch.model_id,
                dispatch.tier,
                dispatch.thinking,
                &features,
                dispatch.readonly,
                Some(settings),
                dispatch.task,
                dispatch.task_summary,
                job,
            )
        };
        match prep {
            Ok((seq, name)) => {
                *dispatch.child_name = name;
                set_dispatch_seq(registry, child_id, seq);
            }
            Err(error) => return Report::error(error),
        }
        let team_job = admitted_job_id.filter(|_| {
            self.store.read_with(|db| harness_store::team::team_for_child(db, child_id)).ok().flatten().is_some()
        });
        let team = team_job.is_some();
        // A closed lead can still read its members' reports on an explicit resume. Only its
        // currently bound team job can admit another member; see dispatch_subagent.
        let team_lead = dispatch.team_kind == Some(TeamKind::Lead);
        if team_lead && team && dispatch.is_resume {
            // An explicit resume, unlike a member completion, can retry a failed
            // notification turn. Keep the open receipt and use the same next wake.
            let key = format!("job_wake_paused:{child_id}");
            if let Err(error) = self.store.write_with(move |tx, _| {
                tx.execute("DELETE FROM meta WHERE key=?1", [&key])?;
                Ok(())
            }) {
                return Report::error(error);
            }
        }
        let info = json!({
            "call_id": dispatch.call_id, "child_id": child_id, "child_session": true,
            "tier": dispatch.tier, "provider": dispatch.provider_id, "model": dispatch.model_id,
            "thinking": dispatch.thinking, "readonly": dispatch.readonly, "automatic": dispatch.automatic,
            "trigger": dispatch.trigger, "trigger_reason": dispatch.trigger_reason,
            "brief": bounded(dispatch.task, 12000),
            "subagent_name": dispatch.child_name.as_str(), "task_summary": dispatch.task_summary, "state": "running",
            "context": dispatch.context, "context_fallback_reason": dispatch.context_fallback_reason,
            "resumed": dispatch.is_resume, "background": dispatch.background.is_some(),
        });
        let now = auth::now_ms();
        append_observed_event(&self.dispatcher, &self.session_id, "subagent.started", None, info, None, now);
        if dispatch.team_kind == Some(TeamKind::Resident) {
            self.resident_board_changed();
        }
        if let Some(bg) = dispatch.background.as_deref_mut() {
            bg.admit(dispatch.child_name, dispatch.task_summary, self.makefun_receipt(dispatch.context));
        }
        let initial_run_seq =
            if dispatch.is_resume { sessions::next_run_seq_for_stream(&self.store, child_id) } else { 1 };
        let mut resume_fallback_reason: Option<String> = None;
        let mut effective_brief = dispatch.brief.clone();
        let reconstructed = if dispatch.is_resume && !dispatch.insert_row {
            match reconstruct_session_context_from_events(&self.store, &SessionId::new(child_id)) {
                Ok(ctx) => Some(ctx),
                Err(error) => return Report::error(error),
            }
        } else {
            None
        };
        // Rebuilt Harness messages are supplied directly to API providers. An
        // SDK turn without a native session sends only the latest user prompt,
        // so it still needs the public history fallback even if replay succeeded.
        let needs_fallback = dispatch.is_resume
            && !has_native_resume
            && (is_claude
                || reconstructed.as_ref().is_none_or(|c| c.window_messages.is_empty() && c.completed_turns == 0));
        if needs_fallback {
            let summary = build_child_history_fallback_summary(&self.store, child_id, &dispatch.legacy_events);
            if !summary.is_empty() {
                effective_brief =
                    format!("[Resumed Subagent Context Fallback]\n{summary}\n\n[Follow-up Task]\n{}", dispatch.brief,);
            }
            resume_fallback_reason = Some(
                if is_claude {
                    "native_claude_session_unavailable_reconstructed_from_history"
                } else {
                    "native_api_child_history_unavailable_reconstructed_from_summary"
                }
                .to_owned(),
            );
        }
        let window = registry.resolve_context_window(&dispatch.provider_id, &dispatch.model_id).tokens;
        let mut tools = settings.schema_with_mcp(&features, &self.mcp_tools_schema());
        if team_lead {
            let mut dispatch_tool = harness_types::features::subagent_tool_schema();
            harness_types::features::apply_rationale_schema(&mut dispatch_tool);
            tools["tools"].as_array_mut().expect("child tool schema").push(dispatch_tool);
        }
        let recipe = ActorRecipe {
            provider_id: dispatch.provider_id.clone(),
            model_id: dispatch.model_id.clone(),
            thinking: dispatch.thinking,
            tier: dispatch.tier,
            features: features.clone(),
            settings,
            window,
            fork_prefix: dispatch.fork_prefix.take(),
            tools,
            team_job: team_job.clone(),
            team_lead,
            team_resume: team && dispatch.is_resume && dispatch.team_kind == Some(TeamKind::Resident),
            parent_browser_enabled: self.browser.enabled(),
            fork_catalog: dispatch.fork_catalog.as_ref().map(|c| (c.id.clone(), c.tools.to_vec())),
        };
        let execution = Arc::new(Execution {
            native_team: team && !is_claude,
            resident: dispatch.team_kind == Some(TeamKind::Resident),
            team_lead,
            claude: is_claude.then(|| ClaudeChild {
                team,
                team_resume: team && dispatch.is_resume && dispatch.team_kind == Some(TeamKind::Resident),
                max_rollovers,
                fork_catalog: dispatch.fork_catalog.take(),
                readonly: settings.readonly,
                parent_browser_enabled: self.browser.enabled(),
            }),
            meter,
            ..Execution::default()
        });
        let (handle, runner) = match self.spawn_child_actor(
            child_id,
            &recipe,
            Arc::clone(registry),
            Arc::clone(&execution),
            dispatch.approvals.take().unwrap_or_else(|| Arc::clone(&self.permissions)),
            initial_run_seq,
            reconstructed,
        ) {
            Ok(pair) => pair,
            Err(e) => return Report::error(e),
        };
        let detached = Arc::new(AtomicBool::new(false));
        let _registration = ChildMcpRegistration { mcp: registry.agy_mcp(), id: child_id, detached: detached.clone() };
        let progress_rule = "连续两窗无进展会中断。";
        let guidance = if is_claude {
            "换窗前请用 ledger_append 保存关键发现与下一步；换窗后用 ledger_read 和 history 查阅。调查完成后只提交一份最终报告。"
        } else {
            "自动换窗前请用 ledger_append 保存关键发现与下一步，换窗后用 ledger_read 和 history 查阅。调查完成后只提交一份最终报告。"
        };
        let effective_brief = if let Some(job) = team_job.as_deref() {
            let exact = self.store.read_with(|db| harness_store::team::exact_check(db, child_id, job)).ok().flatten();
            let check = self.store.read_with(|db| harness_store::team::named_check(db, child_id, job)).ok().flatten();
            let instructions = match (exact, check) {
                (Some((cwd, profile)), _) => format!(
                    "Run the frozen exact pytest check after your final write via verify_targets or h.verify_targets. Use these exact options without replacing the pytest executable or editing the frozen test fixtures. The host rechecks the receipt at completion.\n{}",
                    json!({"cwd":cwd,"targets":profile.targets,"proof_paths":profile.proof_paths,"require_exact":true})
                ),
                (None, Some((command, cwd))) => format!(
                    "Run the frozen host bash check after your final write. Use the exact cmd and cwd below; the host, not the final report, records the result.\n{}",
                    json!({"cmd":command,"cwd":cwd})
                ),
                (None, None) => "For a judgment deliverable, read the actual artifact and cite its host-printed evidence handle in a team fact or final report.".into(),
            };
            let members = if team_lead {
                "\nYou may dispatch fresh one_shot or resident members. Their reports arrive as direct task notifications; don't poll. Resume a resident by ID with the next task on the same route; board changes do not wake it. Your residents stay attached during verification and rework. They are released when your card is accepted or you are stopped."
            } else {
                ""
            };
            format!("{effective_brief}\n\n[Team card]\n{instructions}{members}")
        } else {
            effective_brief
        };
        let mut request = TurnRequest::new(if is_claude && dispatch.is_resume {
            effective_brief
        } else {
            format!("{effective_brief}\n\n{guidance}{progress_rule}")
        });
        request.max_output_tokens = registry
            .get_provider(&dispatch.provider_id)
            .and_then(|e| {
                registry
                    .capability_table()
                    .resolve(&dispatch.provider_id, &e.kind, &dispatch.model_id)
                    .map(|cap| cap.max_output_tokens)
            })
            .filter(|&n| n > 0)
            .unwrap_or(8_192)
            .min((window / 4).clamp(1, 16_384));
        let timeout_ms = dispatch.timeout.as_millis() as u64;
        let terminal = Terminal {
            call_id: dispatch.call_id.clone(),
            resolved_tier: dispatch.tier,
            resolved_provider: Some(dispatch.provider_id.clone()),
            resolved_model: Some(dispatch.model_id.clone()),
            readonly: settings.readonly,
            automatic: dispatch.automatic,
            trigger: dispatch.trigger.into(),
            trigger_reason: dispatch.trigger_reason.map(str::to_owned),
            actual_context: dispatch.context.into(),
            context_fallback_reason: dispatch.context_fallback_reason.map(str::to_owned),
            child_name: dispatch.child_name.clone(),
            task_summary: dispatch.task_summary.into(),
            usage_request_key: dispatch.usage_request_key.into(),
            dispatched_child: Some(child_id.clone()),
            done_when: dispatch.done_when.map(str::to_owned),
        };
        let saved = HotChild {
            child_id: child_id.clone(),
            parent_id: self.session_id.clone(),
            recipe,
            terminal,
            job: dispatch
                .background
                .as_ref()
                .and_then(|b| b.job.as_ref())
                .map(|j| (j.id.clone(), j.origin_run.clone())),
            resident: dispatch.team_kind == Some(TeamKind::Resident),
            timeout_ms,
            started_at: execution.meter.as_ref().map_or(now, |m| m.started_at),
            resume_fallback_reason,
            partial: Default::default(),
            changes: 0,
            notification: false,
            max_output: request.max_output_tokens,
            timeout_at: None,
            dispatch_seq: None,
        };
        let state = Arc::new(OwnedChild {
            saved: Mutex::new(saved),
            handle: handle.clone(),
            runner,
            execution: execution.clone(),
            phase: tokio::sync::watch::channel(DeadlineGate::Monitoring).0,
            detached,
        });
        // Only callbacks whose caller can explicitly join the original UUID can cross.
        // A plain background API subagent has no live caller to rejoin: its terminal is the job
        // notification, which the same HotChild snapshot re-issues on the new version.
        let native_background = !is_claude
            && dispatch.background.is_some()
            && team_job.is_none()
            && !team_lead
            && dispatch.team_kind != Some(TeamKind::Resident);
        if native_background
            || (is_claude
                && registry.manages_child_handoffs()
                && (dispatch.background.is_some()
                    || self.hot_child_replies.lock().unwrap().contains_key(dispatch.call_id.as_str())))
        {
            if let Some(slot) = registry.subagent_runs.lock().unwrap().get_mut(child_id) {
                slot.hot = Some(state.clone());
            }
        }
        self.supervise_child(
            registry,
            state,
            dispatch.cancel,
            first_pending.take().expect("first pending"),
            First::Start(request),
        )
        .await
    }

    fn spawn_child_actor(
        &self,
        child_id: &String,
        recipe: &ActorRecipe,
        registry: Arc<ProviderRegistry>,
        execution: Arc<Execution>,
        approvals: Arc<PermissionManager>,
        initial_run_seq: u64,
        reconstructed: Option<harness_runtime::ReconstructedSessionContext>,
    ) -> std::result::Result<(SessionActorHandle, Arc<SessionToolRunner>), String> {
        let features = &recipe.features;
        let settings = recipe.settings;
        let window = recipe.window;
        let team_lead = recipe.team_lead;
        let team_job = recipe.team_job.clone();
        let target = TierBindingTarget {
            provider_id: ProviderId::new(&recipe.provider_id),
            model_id: recipe.model_id.clone(),
            default_thinking: recipe.thinking,
        };
        let mut cfg = SessionActorConfig::new(
            SessionId::new(child_id),
            features.clone(),
            TierRouterConfig {
                session_id: SessionId::new(child_id),
                baseline_tier: recipe.tier,
                tier_bindings: vec![TierBindingInfo { tier: recipe.tier, primary: target, fallback: None }],
                enabled_pool: Vec::new(),
            },
        )
        .with_initial_run_seq(initial_run_seq)
        .with_clock(Arc::clone(&registry.clock))
        .with_store(Arc::new(self.store.clone()))
        .with_workspace(WorkspaceId::new(&self.workspace_id), self.workspace_root.clone())
        .with_context_config(settings.context(window))
        .with_in_turn_rollovers(settings.max_rollovers, recipe.fork_prefix.clone(), recipe.tools.clone());
        cfg.auto_retry_safety_block = true;
        if let Some(ctx) = reconstructed {
            cfg = cfg.with_reconstructed_context(ctx);
        }
        let mut runner = SessionToolRunner::new(
            child_id.clone(),
            self.workspace_id.clone(),
            self.workspace_root.clone(),
            self.store.clone(),
            Arc::new(Mutex::new(features.clone())),
            Arc::clone(&self.policy_id),
            self.dispatcher.clone(),
            approvals,
        );
        registry.configure_keeper_tool_runner(&mut runner);
        runner.window_server = Arc::downgrade(&registry.agy_mcp());
        settings.apply_runner(&mut runner, self.session_id.clone());
        if team_lead {
            runner.subagent_registry = Some(Arc::downgrade(&registry));
            runner.child_override = self.child_override.clone();
            runner.child_slots = self.child_slots.clone();
        }
        if !settings.readonly {
            if let Some(host) = &self.mcp_host {
                runner.attach_mcp_host(Arc::clone(host));
            }
        }
        runner.team_job = team_job.clone();
        runner.api_child = Some(Arc::clone(&execution));
        runner.quota_notes = Some(Arc::clone(&registry.cache_keepalive.child_quota_notes));
        let backend = Arc::new(SessionBackend {
            registry: Arc::clone(&registry),
            session_id: child_id.clone(),
            provider: Mutex::new(recipe.provider_id.clone()),
            api_child: Some(Arc::clone(&execution)),
        });
        let runner = Arc::new(runner);
        let handle = match SessionActorHandle::spawn(cfg, backend, runner.clone()) {
            Ok(handle) => handle,
            Err(error) => return Err(error.to_string()),
        };

        let mcp = registry.agy_mcp();
        mcp.unregister_session(child_id);
        mcp.register_session(child_id, self.workspace_root.clone(), runner.clone());
        mcp.attach_actor(child_id, &handle);
        mcp.set_browser_enabled(child_id, features.enable_browser);
        mcp.set_disable_subagent(child_id, !team_lead);
        mcp.set_is_subagent(child_id, true);
        mcp.set_team_job(child_id, team_job.clone());
        mcp.set_tool_activity(child_id, execution.activity.clone());
        Ok((handle, runner))
    }

    async fn supervise_child(
        &self,
        registry: &Arc<ProviderRegistry>,
        state: Arc<OwnedChild>,
        cancel: CancellationToken,
        first_pending: turns::PendingSubmission,
        first: First,
    ) -> Report {
        let saved = state.saved.lock().unwrap().clone();
        let handle = &state.handle;
        let execution = &state.execution;
        let features = &saved.recipe.features;
        let child_id = &saved.child_id;
        let is_claude = saved.recipe.settings.native_claude;
        let team_lead = saved.recipe.team_lead;
        let team_job = saved.recipe.team_job.clone();
        let max_output = saved.max_output;
        let mut first_pending = Some(first_pending);
        let submissions = registry.pending_submissions.lock().unwrap().upgrade().expect("supervisor admission");
        let pending = || turns::PendingSubmission::new(submissions.clone(), child_id.clone());
        let mut first = first;
        let mut timed_out = false;
        let mut stopped = None;
        let mut changes = saved.changes;
        let mut failure;
        let mut notification = saved.notification;
        let outcome = loop {
            let guard = first_pending.take().unwrap_or_else(&pending);
            let attached = matches!(&first, First::Attach(_));
            let response = match first {
                First::Start(req) => handle.submit_turn_channel(req).await,
                First::Attach(reply) => Ok(reply),
            };
            let mut reply = match response {
                Ok(reply) => reply,
                Err(error) => {
                    let _ = handle.shutdown().await;
                    let mut report = Report::error(error);
                    report.child_session = true;
                    report.changes = changes;
                    return report;
                }
            };
            if !attached {
                execution.activity.touch();
            }
            let now = auth::now_ms();
            let mut remaining = saved.timeout_ms;
            if attached {
                if let Some(deadline) = saved.timeout_at {
                    remaining = deadline.saturating_sub(now).max(0) as u64;
                }
            }
            {
                let mut snap = state.saved.lock().unwrap();
                snap.changes = changes;
                snap.notification = notification;
                snap.timeout_at = Some(now.saturating_add(remaining as i64));
            }
            let idle = async {
                if saved.terminal.automatic {
                    tokio::time::sleep(Duration::from_millis(remaining)).await;
                } else {
                    execution
                        .activity
                        .wait_idle_timeout_initial(
                            Duration::from_millis(saved.timeout_ms),
                            Duration::from_millis(remaining),
                        )
                        .await;
                }
            };
            tokio::pin!(idle);
            let interrupt = async {
                let timeout = tokio::select! {_ = cancel.cancelled()=>false, _=&mut idle=>true };
                // A timeout can expire while the standby validates the manifest. Keep the
                // original deadline but don't cancel a parked SDK in the middle of transfer.
                let mut gate = state.phase.subscribe();
                loop {
                    if state.phase.send_if_modified(|p| {
                        if *p == DeadlineGate::Monitoring {
                            *p = DeadlineGate::Stopping;
                            true
                        } else {
                            false
                        }
                    }) {
                        break;
                    }
                    if gate.changed().await.is_err() {
                        break;
                    }
                }
                timeout
            };
            let response = tokio::select! {
                result = &mut reply => result,
                timeout = interrupt => {
                    timed_out=timeout;
                    stopped=Some(if timeout {"未完成：子代理超时 / deadline exceeded"} else {"子代理已取消 / cancelled"});
                    let _ = handle.cancel_active_turn().await;
                    reply.await
                }
            };
            if state.detached.load(Ordering::Acquire) {
                return Report::error("detached child supervisor");
            }
            let response = response.map_err(|e| e.to_string()).and_then(|r| r.map_err(|e| e.to_string()));
            let mut outcome = match response {
                Ok(outcome) => outcome,
                Err(error) => {
                    let _ = handle.shutdown().await;
                    let mut report = Report::error(stopped.unwrap_or(&error));
                    report.changes = changes + uncollected_changes(registry, child_id, is_claude);
                    report.timed_out = timed_out;
                    report.cancelled = !timed_out && cancel.is_cancelled();
                    report.child_session = true;
                    let partial = execution.partial.lock().expect("partial");
                    report.usage = partial.total_usage();
                    report.usage_is_partial = partial.usage_is_partial();
                    report.actual_model = partial.actual_model.clone();
                    return report;
                }
            };
            let run_id = outcome.run_id.clone();
            // Completed steps are already written by the actor. Only salvage text
            // from an interrupted stream, otherwise its ledger would be duplicated.
            let uncommitted = {
                let partial = execution.partial.lock().expect("partial");
                let raw = partial.current_text.as_str();
                if outcome.assistant_text.ends_with(raw) {
                    String::new()
                } else {
                    raw.to_owned()
                }
            };
            if is_claude {
                if let Some(error) = stopped.or(outcome.error.as_deref()).filter(|error| {
                    !error.contains(ROLLOVER_PAUSE_PREFIX)
                        && !error.starts_with(harness_runtime::RUN_FINISHED_REASON_BLOCKER_PREFIX)
                        && !error.starts_with(harness_runtime::RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX)
                }) {
                    let _ = append_internal_event(
                        &self.dispatcher,
                        child_id,
                        "error.recorded",
                        Some(run_id.as_str()),
                        json!({
                            "code": if timed_out { "TIMEOUT" } else if cancel.is_cancelled() { "CANCELLED" } else { "SUBAGENT_FAILED" },
                            "scope": "subagent", "session_id": child_id, "run_id": run_id,
                            "message_key": error, "retryable": false, "terminal": true,
                        }),
                        None,
                        auth::now_ms(),
                    );
                }
            }
            failure = turns::finalize_turn_outcome(
                &self.dispatcher,
                &self.store,
                registry,
                child_id,
                run_id.as_str(),
                features,
                &mut outcome,
                guard,
                notification,
                Some(&uncommitted),
            )
            .err()
            .map(|error| error.to_string());
            changes += outcome.applied_file_changes;
            if !team_lead
                || team_job.is_none()
                || stopped.is_some()
                || failure.is_some()
                || outcome.status != RunStatus::Succeeded
            {
                break outcome;
            }
            // No polling or secondary queue: hold this actor across idle, then reuse the
            // regular durable job notification and same actor/provider when members report.
            // Ask whether anyone is live before reading receipts: a member persists its
            // receipt before removing the live slot, so the last result cannot be missed.
            let follow_up = async {
                loop {
                    // A resumed lead can still have members launched by its previous
                    // actor. Listen to the existing member lifetimes, not a parent-bound signal.
                    let members: Vec<_> = registry
                        .subagent_runs
                        .lock()
                        .expect("subagent runs")
                        .values()
                        .filter(|run| run.parent == *child_id)
                        .map(|run| run.done.clone())
                        .collect();
                    let rows = self.store.pending_subagent_notifications(child_id, auth::now_ms())?;
                    if !rows.is_empty() {
                        return job_notifications::accept_lead_notifications(
                            &self.store,
                            &self.dispatcher,
                            registry,
                            child_id,
                            &saved.recipe.provider_id,
                            &saved.recipe.model_id,
                            &rows,
                        );
                    }
                    if members.is_empty() {
                        return Ok(None);
                    }
                    futures_util::future::select_all(
                        members.into_iter().map(CancellationToken::cancelled_owned).map(Box::pin),
                    )
                    .await;
                }
            };
            match tokio::select! {
                biased;
                _ = cancel.cancelled() => { stopped = Some("子代理已取消 / cancelled"); Ok(None) },
                next = follow_up => next,
            } {
                Ok(Some(mut next)) => {
                    next.max_output_tokens = max_output;
                    first = First::Start(next);
                    notification = true;
                }
                Ok(None) => {
                    if stopped.is_none() {
                        match self.store.read_with(|db| harness_store::team::lead_has_pending_members(db, child_id)) {
                            Ok(false) => {}
                            Ok(true) => {
                                failure = Some(
                                    "Lead has unprocessed member results; resume the lead when its route is available."
                                        .into(),
                                )
                            }
                            Err(err) => failure = Some(err.to_string()),
                        }
                    }
                    break outcome;
                }
                Err(err) => {
                    failure = Some(err.to_string());
                    break outcome;
                }
            }
        };
        let _ = handle.shutdown().await;
        // On cancellation the actor may have stopped collecting before the MCP batch ended.
        changes += uncollected_changes(registry, child_id, is_claude);
        let partial = execution.partial.lock().expect("partial");
        let clean = |text: &str| extract_notes_with_seqs(text, features, &BTreeSet::new()).cleaned_text;
        let report = clean(&outcome.final_assistant_text);
        let error = stopped.map(str::to_owned).or(failure).or_else(|| {
            if outcome.status != RunStatus::Succeeded {
                Some(outcome.error.clone().unwrap_or_else(|| "子代理回合未完成".into()))
            } else if report.trim().is_empty() {
                Some("subagent returned no public answer".into())
            } else {
                None
            }
        });
        let failure_reason = error.clone();
        let paused = !timed_out && error.as_deref().is_some_and(|error| error.contains(ROLLOVER_PAUSE_PREFIX));
        let mut has_partial = false;
        let output = if let Some(error) = error {
            let ledger = self.store.read_with(|c| {
                let mut stmt = c.prepare("SELECT content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 40")?;
                let rows = stmt.query_map([child_id], |r| r.get::<_, String>(0))?;
                let notes = rows.collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(notes.join("\n"))
            }).unwrap_or_default();
            let mut sections = Vec::new();
            // 被中断时先说还差什么，再给阶段总结 / An interruption leads with what is left, then the progress report.
            if paused {
                sections.push(format!(
                    "未结束的账本任务和下一步：\n{}",
                    bounded(&unfinished_tasks(&self.store, child_id), 6000)
                ));
            }
            let last_text = std::iter::once(&partial.current_text)
                .chain(partial.completed_texts.iter().rev())
                .map(|text| clean(text))
                .find(|text| !text.trim().is_empty());
            if let Some(text) = last_text {
                let label = if paused {
                    "阶段总结（中断前的最后文本，不代表验收通过）"
                } else {
                    "最后文本"
                };
                sections.push(format!("{label}：\n{}", bounded(&text, 6000)));
            }
            if !ledger.trim().is_empty() {
                sections.push(format!("子会话账本：\n{}", bounded(&ledger, 8000)));
            }
            if !partial.tool_findings.is_empty() {
                let label = if saved.recipe.settings.readonly {
                    "已收集只读工具证据"
                } else {
                    "已收集工具证据"
                };
                sections.push(format!("{label}：\n{}", partial.recent_findings(8000)));
            }
            has_partial = !sections.is_empty();
            if has_partial {
                let header = if timed_out {
                    "未完成：子代理达到时间上限".to_owned()
                } else if paused {
                    // 去掉错误类型前缀，让首行直接说明中断 / Drop error-type prefixes so the first line states the interruption.
                    error[error.find(ROLLOVER_PAUSE_PREFIX).unwrap_or(0)..].to_owned()
                } else {
                    error
                };
                Ok(format!("[{header}]\n\n{}", sections.join("\n\n")))
            } else {
                Err(error)
            }
        } else {
            Ok(report)
        };
        Report {
            output,
            changes,
            usage: partial.total_usage(),
            usage_is_partial: partial.usage_is_partial(),
            actual_model: partial.actual_model.clone(),
            timed_out,
            cancelled: !timed_out && (stopped.is_some() || outcome.status == RunStatus::Cancelled),
            failure_reason,
            partial: has_partial,
            child_session: true,
            resume_fallback_reason: saved.resume_fallback_reason,
        }
    }
}

type Reply = oneshot::Receiver<std::result::Result<harness_runtime::TurnOutcome, RuntimeError>>;
enum First {
    Start(TurnRequest),
    Attach(Reply),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ActorRecipe {
    provider_id: String,
    model_id: String,
    thinking: ThinkingLevel,
    tier: Tier,
    features: HarnessFeatures,
    settings: ChildSettings,
    window: u64,
    fork_prefix: Option<(Vec<String>, Value)>,
    tools: Value,
    team_job: Option<String>,
    team_lead: bool,
    team_resume: bool,
    parent_browser_enabled: bool,
    fork_catalog: Option<(String, Vec<Value>)>,
}

/// Everything the original dispatch future needs *after* admission. No second dispatch,
/// reconstructed brief, or synthesized parent result is involved in completing this job.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct HotChild {
    pub(in crate::runtime_bridge) child_id: String,
    pub(in crate::runtime_bridge) parent_id: String,
    recipe: ActorRecipe,
    terminal: Terminal,
    job: Option<(String, String)>,
    resident: bool,
    timeout_ms: u64,
    timeout_at: Option<i64>,
    started_at: i64,
    resume_fallback_reason: Option<String>,
    partial: SubagentPartialState,
    changes: usize,
    notification: bool,
    max_output: u64,
    dispatch_seq: Option<u64>,
}

impl HotChild {
    pub(in crate::runtime_bridge) fn foreground_parent(&self) -> Option<&str> {
        self.job.is_none().then_some(self.parent_id.as_str())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeadlineGate {
    Monitoring,
    Held,
    Stopping,
}

pub(in crate::runtime_bridge) struct OwnedChild {
    phase: tokio::sync::watch::Sender<DeadlineGate>,
    saved: Mutex<HotChild>,
    handle: SessionActorHandle,
    runner: Arc<SessionToolRunner>,
    execution: Arc<Execution>,
    pub(super) detached: Arc<AtomicBool>,
}

impl ProviderRegistry {
    pub(super) fn manages_child_handoffs(&self) -> bool {
        self.claude_bridge().is_some_and(|bridge| {
            bridge.supports_hot_attach() && bridge.channel() != harness_providers::ClaudeChannel::InteractiveCli
        }) && self.agy_mcp().hot_managed_callbacks()
    }

    pub(super) fn hot_foreground_id(&self, parent: &str, call: &CallId) -> Option<String> {
        self.subagent_runs.lock().unwrap().iter().filter(|(_, r)| r.parent == parent).find_map(|(id, r)| {
            let hot = r.hot.as_ref()?;
            let s = hot.saved.lock().unwrap();
            (s.job.is_none() && &s.terminal.call_id == call).then(|| id.clone())
        })
    }

    pub(in crate::runtime_bridge) fn hot_child_actors(
        &self,
    ) -> Vec<(String, SessionActorHandle, Arc<SessionToolRunner>)> {
        self.subagent_runs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, run)| {
                let hot = run.hot.as_ref()?;
                Some((id.clone(), hot.handle.clone(), hot.runner.clone()))
            })
            .collect()
    }

    pub(in crate::runtime_bridge) fn hot_foreground_parent(&self, sid: &str) -> Option<String> {
        let live = self.subagent_runs.lock().unwrap();
        let saved = live.get(sid)?.hot.as_ref()?.saved.lock().unwrap();
        saved.foreground_parent().map(str::to_owned)
    }

    pub(in crate::runtime_bridge) fn hot_child_snapshot(&self, sid: &str) -> Option<HotChild> {
        let live = self.subagent_runs.lock().unwrap();
        let run = live.get(sid)?;
        let hot = run.hot.as_ref()?;
        if run.cancel.is_cancelled() {
            return None;
        }
        hot.phase.send_if_modified(|p| {
            if *p == DeadlineGate::Monitoring {
                *p = DeadlineGate::Held;
                true
            } else {
                false
            }
        });
        if *hot.phase.borrow() != DeadlineGate::Held {
            return None;
        }
        let mut saved = hot.saved.lock().unwrap().clone();
        saved.partial = hot.execution.partial.lock().unwrap().clone();
        saved.dispatch_seq = run.dispatch_seq;
        if !saved.terminal.automatic {
            let elapsed = hot.execution.activity.idle_elapsed();
            if let Some(elapsed) = elapsed {
                let remaining = saved.timeout_ms.saturating_sub(elapsed.as_millis() as u64);
                saved.timeout_at = Some(auth::now_ms().saturating_add(remaining as i64));
            }
        }
        Some(saved)
    }

    pub(in crate::runtime_bridge) fn hot_release_children(&self) {
        for live in self.subagent_runs.lock().unwrap().values() {
            if let Some(hot) = &live.hot {
                hot.phase.send_if_modified(|p| {
                    if *p == DeadlineGate::Held {
                        *p = DeadlineGate::Monitoring;
                        true
                    } else {
                        false
                    }
                });
            }
        }
    }

    pub(in crate::runtime_bridge) fn hot_detach_child(&self, sid: &str) -> std::result::Result<(), String> {
        let live = self.subagent_runs.lock().unwrap();
        let hot = live.get(sid).and_then(|r| r.hot.as_ref()).ok_or("missing child supervisor")?;
        hot.detached.store(true, Ordering::Release);
        Ok(())
    }
}

pub(in crate::runtime_bridge) struct PreparedChild {
    pub(in crate::runtime_bridge) handle: SessionActorHandle,
    pub(in crate::runtime_bridge) cancel: CancellationToken,
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
    state: Arc<OwnedChild>,
    parent: Arc<SessionToolRunner>,
    done: CancellationToken,
}

impl PreparedChild {
    pub(in crate::runtime_bridge) fn wrap_stream(
        &self,
        stream: ModelStream,
        registry: Arc<ProviderRegistry>,
    ) -> ModelStream {
        let sid = self.state.runner.session_id.clone();
        let execution = self.state.execution.clone();
        Box::pin(stream.inspect(move |ev| {
            if let Ok(event) = ev {
                execution.observe(&sid, &registry, event)
            }
        }))
    }
}

impl RuntimeService {
    pub(in crate::runtime_bridge) fn hot_prepare_child(
        &self,
        saved: HotChild,
    ) -> std::result::Result<PreparedChild, String> {
        let reg = &self.registry;
        // A lead can be private; its original runner is reconstituted before its members.
        let live_parent = reg
            .subagent_runs
            .lock()
            .unwrap()
            .get(&saved.parent_id)
            .and_then(|v| v.hot.as_ref())
            .map(|h| h.runner.clone());
        let parent = match live_parent {
            Some(parent) => parent,
            None => {
                self.ensure_session(&saved.parent_id).map_err(|e| e.to_string())?;
                self.sessions
                    .lock()
                    .unwrap()
                    .get(&saved.parent_id)
                    .ok_or("missing parent runner")?
                    .session_tool_runner
                    .clone()
            }
        };
        let slot = parent
            .child_slots
            .clone()
            .map(|slots| slots.try_acquire_owned())
            .transpose()
            .map_err(|_| "restored child count exceeds session limit")?;
        let r = &saved.recipe;
        let t = &saved.terminal;
        let id = &saved.child_id;
        let permissions = if saved.job.is_some() {
            Arc::new(parent.permissions.for_background_child(&saved.parent_id, id))
        } else {
            parent.permissions.clone()
        };
        let is_claude = r.settings.native_claude;
        let execution=Arc::new(Execution {team_lead:r.team_lead,resident:saved.resident,
            claude:is_claude.then(||ClaudeChild {team:r.team_job.is_some(),team_resume:r.team_resume,max_rollovers:r.settings.max_rollovers,
                fork_catalog:r.fork_catalog.as_ref().map(|(id,tools)|crate::agy_mcp::PinnedBridgeCatalog { id:id.clone(),tools:tools.clone().into()}),
                readonly:r.settings.readonly,parent_browser_enabled:r.parent_browser_enabled}),
            meter:is_claude.then(||ChildUsageMeter::new(self.store.clone(),saved.parent_id.clone(),saved.job.as_ref().map(|(id,_)|id.clone()),
                json!({"call_id":t.call_id,"usage_request_key":t.usage_request_key,"trigger":t.trigger,"tier":t.resolved_tier,
                    "provider":t.resolved_provider,"model":t.resolved_model}),saved.started_at)),
            partial:Mutex::new(saved.partial.clone()),..Execution::default()});
        let ctx =
            reconstruct_session_context_from_events(&self.store, &SessionId::new(id)).map_err(|e| e.to_string())?;
        let (handle, runner) =
            parent.spawn_child_actor(id, r, reg.clone(), execution.clone(), permissions, 1, Some(ctx))?;
        let cancel = CancellationToken::new();
        let done = CancellationToken::new();
        if saved.job.is_none() {
            parent
                .hot_child_replies
                .lock()
                .unwrap()
                .entry(t.call_id.to_string())
                .or_insert_with(|| tokio::sync::watch::channel(None).0);
        }
        let dispatch_seq = saved.dispatch_seq;
        let readonly = t.readonly;
        let parent_id = saved.parent_id.clone();
        let id = id.clone();
        let state = Arc::new(OwnedChild {
            saved: Mutex::new(saved),
            handle: handle.clone(),
            runner,
            execution,
            phase: tokio::sync::watch::channel(DeadlineGate::Monitoring).0,
            detached: Arc::new(AtomicBool::new(false)),
        });
        reg.subagent_runs.lock().unwrap().insert(
            id.clone(),
            subagent_background::LiveRun {
                parent: parent_id.clone(),
                cancel: cancel.clone(),
                done: done.clone(),
                dispatch_seq,
                readonly,
                hot: Some(state.clone()),
            },
        );
        if dispatch_seq.is_some() {
            reg.cache_keepalive.active_subagents.lock().unwrap().insert(id.clone());
        }
        reg.cache_keepalive.child_parents.lock().unwrap().insert(id, parent_id.clone());
        *reg.cache_keepalive.subagents.lock().unwrap().entry(parent_id).or_default() += 1;
        Ok(PreparedChild { handle, cancel, state, parent, done, slot })
    }

    pub(in crate::runtime_bridge) fn hot_finish_child(
        &self,
        prepared: PreparedChild,
        pending: turns::PendingSubmission,
        reply: Reply,
    ) {
        let registry = self.registry.clone();
        let counts = self.pending_submissions.clone();
        let PreparedChild { state, parent, cancel, done, slot, .. } = prepared;
        let saved = state.saved.lock().unwrap().clone();
        let id = saved.child_id.clone();
        let _parent_pending =
            saved.job.is_none().then(|| turns::PendingSubmission::new(counts, saved.parent_id.clone()));
        let guard = ChildGuard {
            registry: registry.clone(),
            id: id.clone(),
            parent_id: saved.parent_id.clone(),
            done,
            cancel: cancel.clone(),
            approvals: saved.job.as_ref().map(|_| state.runner.permissions.clone()),
            keep_cache: saved.job.is_none(),
            resident: saved.resident,
        };
        tokio::spawn(async move {
            let _slot = slot;
            let _parent_pending = _parent_pending;
            let registration =
                ChildMcpRegistration { mcp: registry.agy_mcp(), id: &id, detached: state.detached.clone() };
            let report = parent.supervise_child(&registry, state, cancel, pending, First::Attach(reply)).await;
            drop(registration);
            if guard.handed_off() {
                return;
            }
            let key = saved.terminal.call_id.to_string();
            let job = saved.job.map(|(job, origin_run)| subagent_background::Job {
                id: job,
                origin_run,
                child: id,
                parent: saved.parent_id,
                call: key.clone(),
                team: None,
            });
            let duration = auth::now_ms().saturating_sub(saved.started_at).max(0) as u64;
            let (exec, _) = parent.finish_delegation(saved.terminal, report, Some(guard), job.as_ref(), duration).await;
            if job.is_none() {
                if let Some(tx) = parent.hot_child_replies.lock().unwrap().get(&key) {
                    tx.send_replace(Some(exec));
                }
            }
        });
    }
}

#[cfg(test)]
mod hot_child_tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;

    fn admitted(f: &Fixture, parent: &str, background: bool) -> HotChild {
        let id = "synthetic-child";
        let call = "original-parent-callback";
        let job = background.then(|| subagent_background::Job {
            id: "synthetic-job".into(),
            parent: parent.into(),
            origin_run: "synthetic-parent-run".into(),
            child: id.into(),
            call: call.into(),
            team: None,
        });
        let settings = ChildSettings { readonly: true, max_rollovers: 2, native_claude: true };
        let mut features = HarnessFeatures::ultra_saver();
        settings.restrict(&mut features);
        let (dispatch_seq, name) = sessions::insert_api_child_session(
            &f.service.dispatcher,
            parent,
            id,
            "test",
            "one",
            Tier::Low,
            ThinkingLevel::Medium,
            &features,
            settings,
            sessions::ChildSessionMeta {
                name_base: "audit",
                task_summary: "read fixture",
                brief: "read fixture",
                call_id: call,
                trigger: "manual",
                trigger_reason: None,
                readonly: true,
                automatic: false,
            },
            job.clone(),
            None,
        )
        .unwrap();
        let recipe = ActorRecipe {
            provider_id: "test".into(),
            model_id: "one".into(),
            thinking: ThinkingLevel::Medium,
            tier: Tier::Low,
            tools: settings.schema(&features),
            features,
            settings,
            window: 256000,
            fork_prefix: None,
            team_job: None,
            team_lead: false,
            team_resume: false,
            parent_browser_enabled: false,
            fork_catalog: None,
        };
        let terminal = Terminal {
            call_id: CallId::new(call),
            resolved_tier: Tier::Low,
            resolved_provider: Some("test".into()),
            resolved_model: Some("one".into()),
            readonly: true,
            automatic: false,
            trigger: "manual".into(),
            trigger_reason: None,
            actual_context: "fresh".into(),
            context_fallback_reason: None,
            child_name: name,
            task_summary: "read fixture".into(),
            usage_request_key: id.into(),
            dispatched_child: Some(id.into()),
            done_when: None,
        };
        HotChild {
            child_id: id.into(),
            parent_id: parent.into(),
            recipe,
            terminal,
            job: job.map(|j| (j.id, j.origin_run)),
            resident: false,
            timeout_ms: 10000,
            timeout_at: Some(auth::now_ms() + 10000),
            started_at: auth::now_ms(),
            resume_fallback_reason: None,
            partial: Default::default(),
            changes: 0,
            notification: false,
            max_output: 4096,
            dispatch_seq,
        }
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_child_supervisor_joins_original_parent_callback_and_finishes_once() {
        let f = Fixture::new();
        let parent = f.create();
        let saved = admitted(&f, &parent, false);
        let id = saved.child_id.clone();
        let call = saved.terminal.call_id.clone();
        // Simulate keeper's opaque decode in a fresh brain. Preparation alone cannot send
        // a provider request, report a result, or run the child admission a second time.
        let prepared =
            f.service.hot_prepare_child(serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap()).unwrap();
        let runner = prepared.parent.clone();
        let wait = runner.hot_child_wait_ref(&call).expect("original callback");
        assert_eq!(wait["child_id"], id);
        runner.restore_hot_child_wait(&call, &wait).unwrap();
        let target = prepared.handle.snapshot().await.unwrap().active;
        let outcome = serde_json::from_value(json!({"run_id":"synthetic-original-run","status":"succeeded",
            "assistant_text":"verified artifact","final_assistant_text":"verified artifact","steps_executed":1,
            "effective_target":target,"post_turn_target":target,"baseline_target":target,"reverted_to_baseline":false,
            "squash_decision":{"action":"execute_squash","keep_hot_cache":false},"hot_cache_preserved":true,
            "squash_triggered":false,"applied_file_changes":1,"override_outcomes":[],"slump_escalations":[],
            "cache_downgrades":[],"warnings":[],"rejections":[],"tool_outputs":[],"events":[],"epoch_no":1}))
        .unwrap();
        let (tx, rx) = oneshot::channel();
        f.service.hot_finish_child(
            prepared,
            turns::PendingSubmission::new(f.service.pending_submissions.clone(), id.clone()),
            rx,
        );
        tx.send(Ok(outcome)).unwrap();
        let reply = runner
            .foreground_child_wait(call.clone(), json!({"task":"must never dispatch this"}), CancellationToken::new())
            .await;
        assert!(!reply.is_error, "{}", reply.output);
        assert_eq!(reply.applied_file_changes, 1);
        assert!(reply.output.contains("verified artifact"));
        assert!(reply.output.contains(&format!("[subagent_id: {id}]")));
        let done = f.events(&parent, "subagent.completed");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["call_id"], call.as_str());
        assert!(f.events(&parent, "subagent.started").is_empty());
        assert!(f.model.started_requests.lock().unwrap().is_empty());
        assert!(!runner.hot_child_replies.lock().unwrap().contains_key(call.as_str()));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_child_supervisor_expired_original_deadline_settles_same_background_job_once() {
        let f = Fixture::new();
        let parent = f.create();
        let mut saved = admitted(&f, &parent, true);
        saved.timeout_at = Some(auth::now_ms() - 1000);
        let id = saved.child_id.clone();
        let prepared = f.service.hot_prepare_child(saved).unwrap();
        let monitor = prepared.state.clone();
        let (tx, rx) = oneshot::channel();
        f.service.hot_finish_child(
            prepared,
            turns::PendingSubmission::new(f.service.pending_submissions.clone(), id.clone()),
            rx,
        );
        // The idle timeout has already expired in transit. The collector awaits the
        // actor's cancellation reply rather than inventing a fresh full timeout.
        let mut gate = monitor.phase.subscribe();
        tokio::time::timeout(Duration::from_secs(5), gate.wait_for(|p| *p == DeadlineGate::Stopping))
            .await
            .unwrap()
            .unwrap();
        tx.send(Err(RuntimeError::ActorClosed)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !f.service.registry.subagent_runs.lock().unwrap().contains_key(&id) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let failed = f.events(&parent, "subagent.failed");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["child_id"], id);
        assert_eq!(failed[0]["timed_out"], true);
        let (state,reports):(String,i64)=f.service.store.read_with(|db| Ok(db.query_row(
            "SELECT state,(SELECT count(*) FROM job_notification WHERE id='notif-subagent-synthetic-job') FROM job WHERE id='synthetic-job'",
            [],|r|Ok((r.get(0)?,r.get(1)?)))?)).unwrap();
        assert_eq!(state, "failed");
        assert_eq!(reports, 1);
    }
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;
    use std::sync::mpsc;

    fn metered(f: &Fixture, parent: &str) -> Execution {
        let identity = json!({"call_id":"call","usage_request_key":"call","trigger":"manual","tier":"low",
            "provider":"test","model":"one"});
        let meter = ChildUsageMeter::new(f.service.store.clone(), parent.into(), None, identity, auth::now_ms());
        Execution { meter: Some(meter), ..Execution::default() }
    }

    fn output(tokens: u64) -> TokenUsage {
        TokenUsage { output_tokens: tokens, ..Default::default() }
    }

    #[harness_fixture_test::test]
    async fn a_child_keeps_streaming_while_another_write_holds_the_store() {
        let f = Fixture::new();
        let parent = f.create();
        let execution = metered(&f, &parent);
        let (release, held) = mpsc::channel::<()>();
        let (entered, ready) = mpsc::channel();
        let store = f.service.store.clone();
        let writer = std::thread::spawn(move || {
            store.write_with(move |_, _| {
                entered.send(()).unwrap();
                let _ = held.recv();
                Ok(())
            })
        });
        ready.recv().unwrap();
        let (done, observed) = mpsc::channel();
        let registry = f.service.registry.clone();
        let child = std::thread::spawn(move || {
            execution.observe("child", &registry, &ModelEvent::PartialUsage { usage: output(7) });
            execution.observe("child", &registry, &ModelEvent::Usage { usage: output(9) });
            done.send(()).unwrap();
        });
        let returned = observed.recv_timeout(Duration::from_secs(5)).is_ok();
        drop(release);
        writer.join().unwrap().unwrap();
        child.join().unwrap();
        assert!(returned, "a usage event waited for the other write");
        f.service.store.flush_stream_parts().unwrap();
        assert_eq!(stored_output(&f), 9);
    }

    #[harness_fixture_test::test]
    async fn interim_usage_needs_few_commits_and_the_final_count_is_stored() {
        let f = Fixture::new();
        let parent = f.create();
        let execution = metered(&f, &parent);
        let before = f.service.store.write_generation();
        for tokens in 1..=50 {
            execution.observe("child", &f.service.registry, &ModelEvent::PartialUsage { usage: output(tokens) });
        }
        execution.observe("child", &f.service.registry, &ModelEvent::Usage { usage: output(60) });
        f.service.store.flush_stream_parts().unwrap();
        let commits = f.service.store.write_generation() - before;
        assert!(commits <= 5, "{commits} commits for one request");
        assert_eq!(stored_output(&f), 60);
    }

    #[harness_fixture_test::test]
    async fn interim_usage_is_stored_once_per_second() {
        let f = Fixture::new();
        let parent = f.create();
        let meter = metered(&f, &parent).meter.unwrap();
        let start = Instant::now();
        let due_after = |ms| meter.interim_due(start + Duration::from_millis(ms));
        assert_eq!([0, 1, 999, 1000, 1001, 2500].map(due_after), [true, false, false, true, false, true]);
    }

    fn stored_output(f: &Fixture) -> i64 {
        f.service
            .store
            .read_with(
                |c| Ok(c.query_row("SELECT output_total FROM usage WHERE request_key='call'", [], |r| r.get(0))?),
            )
            .unwrap()
    }
}
