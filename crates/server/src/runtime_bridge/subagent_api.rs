//! Private child-session admission and completion for API and Claude delegations.
use super::*;
use harness_providers::tool_activity::ToolActivity;
use harness_runtime::rollover::ROLLOVER_PAUSE_PREFIX;

/// 子会话账本里每个任务的最新状态，只列未结束的 / Latest state per child ledger task, unfinished ones only.
fn unfinished_tasks(store: &harness_store::Store, child_id: &str) -> String {
    let rows = store.read_with(|c| {
        let mut stmt = c.prepare("SELECT task_key,status,content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 200")?;
        let rows = stmt.query_map([child_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    for (key, status, content) in rows {
        if key.as_ref().is_some_and(|key| !seen.insert(key.clone())) { continue; }
        if matches!(status.as_deref(), Some("done" | "revoked")) { continue; }
        let detail = match serde_json::from_str::<Value>(&content) {
            Ok(entry) if entry["title"].is_string() => format!("{} — 下一步：{}",
                entry["title"].as_str().unwrap_or(""), entry["next_step"].as_str().filter(|v| !v.is_empty()).unwrap_or("未写")),
            _ => content,
        };
        lines.push(format!("- [{}] {}", key.as_deref().unwrap_or("note"), bounded(&detail, 600)));
        if lines.len() == 12 { break; }
    }
    if lines.is_empty() { "账本里没有未结束的任务记录；按完成条件逐条核对。".into() } else { lines.join("\n") }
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
            subagent::build_writable_subagent_schema(features, external_mcp_tools)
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
    pub team_lead: bool,
    pub activity: ToolActivity,
    pub claude: Option<ClaudeChild>,
    partial: Mutex<SubagentPartialState>,
    meter: Option<ChildUsageMeter>,
}

struct ChildUsageMeter {
    store: harness_store::Store,
    parent: String,
    job: Option<String>,
    identity: Value,
    started_at: i64,
}

impl ChildUsageMeter {
    fn checkpoint(&self, state: &SubagentPartialState) {
        let mut payload = self.identity.clone();
        payload["usage"] = json!(state.total_usage());
        payload["actual_model"] = json!(state.actual_model);
        let now = auth::now_ms();
        payload["duration_ms"] = json!(now.saturating_sub(self.started_at));
        let parent = self.parent.clone();
        let job = self.job.clone();
        if let Err(error) = self.store.write_with(move |tx, _| {
            if let Some(job) = job {
                let live = tx.execute("UPDATE job SET spec_json=json_set(spec_json,'$.usage_request_key',?2) WHERE id=?1 AND state='running'",
                    (&job, payload["usage_request_key"].as_str()))?;
                if live == 0 { return Ok(()); }
            }
            harness_store::metering::project_subagent_usage_in_tx(tx, &parent, &payload, now, None)
        }) {
            eprintln!("child usage checkpoint failed for {}: {error}", self.identity["usage_request_key"]);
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
}

impl Drop for ChildMcpRegistration<'_> {
    fn drop(&mut self) {
        // Revoke tool execution and the WindowTurn nonce now. An in-process
        // keeper can still need this exact tools/list catalog for its SDK fork;
        // ChildGuard or the keeper unregisters it when the native session closes.
        self.mcp.retire_subagent_turn(self.id);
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
        self.activity.touch();
        let mut partial = self.partial.lock().expect("partial");
        match event {
            ModelEvent::TextDelta { text } => partial.push_delta(text),
            ModelEvent::NativeItemCaptured { item } if item.kind == "actual_model" => {
                partial.actual_model = item.payload["model"].as_str().map(str::to_owned);
            }
            ModelEvent::NativeItemCaptured { item } if item.backend == "claude-bridge" && item.kind == "window_handoff" => {
                partial.finish_step_text();
                registry.child_cache_new_window(id);
            }
            ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens } if self.claude.is_some() => {
                registry.child_cache_request_usage(id, *cache_read_tokens, *cache_write_tokens);
            }
            ModelEvent::PartialUsage { usage } if self.meter.is_some() => {
                if let Some(meter) = &self.meter {
                    partial.step_usage = Some((usage.clone(), true));
                    meter.checkpoint(&partial);
                }
            }
            ModelEvent::Usage { usage } => {
                registry.child_cache_usage(id, usage);
                if let Some(meter) = &self.meter {
                    partial.step_usage = Some((usage.clone(), false));
                    meter.checkpoint(&partial);
                } else {
                    partial.add_usage(usage.clone());
                }
            }
            _ => {}
        }
    }

    pub fn tool_finding(&self, name: &str, input: &Value, result: &ToolExecResult) {
        self.partial
            .lock()
            .expect("partial")
            .push_tool_finding(name, input, &result.output);
    }
}

pub(super) struct Dispatch<'a> {
    pub registry: Arc<ProviderRegistry>,
    pub child_id: String,
    pub call_id: &'a CallId,
    pub usage_request_key: &'a str,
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
    pub background: Option<&'a mut super::BackgroundDispatch>,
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
    if !claude { return 0; }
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
        let is_claude = registry.get_provider(&dispatch.provider_id)
            .is_some_and(|entry| matches!(entry.kind.as_str(), "claude" | "claude-bridge"));
        let has_native_resume = is_claude && registry.get_provider(&dispatch.provider_id).is_some_and(|entry| {
            registry.claude_bridge().and_then(|bridge| bridge.claude_session_id(child_id)).is_some()
                || super::checkpoints::load_backend_resume(&self.store, &entry.kind, child_id).is_some()
        });
        if dispatch.is_resume && dispatch.team_kind == Some(TeamKind::Resident) && is_claude && !has_native_resume {
            return Report::error("The resident's native Claude session is unavailable; dispatch a fresh resident instead of silently resetting it");
        }
        let settings = ChildSettings { readonly: dispatch.readonly, max_rollovers, native_claude: is_claude };
        let Some(submissions) = registry
            .pending_submissions
            .lock()
            .expect("pending submissions host")
            .upgrade()
        else {
            return Report::error("subagent session host unavailable");
        };
        let _parent_pending = dispatch.background.is_none().then(||
            turns::PendingSubmission::new(Arc::clone(&submissions), self.session_id.clone()));
        let pending = || turns::PendingSubmission::new(Arc::clone(&submissions), child_id.clone());
        let mut first_pending = Some(pending());
        let mut features = self.features.lock().expect("features").clone();
        settings.restrict(&mut features);
        if is_claude {
            features.enable_thinking_tail_strip = false;
            features.enable_browser &= self.browser.enabled();
        }
        if dispatch.provider_id == "agy"
            || registry
                .get_provider(&dispatch.provider_id)
                .is_some_and(|e| e.kind == "agy")
        {
            features.agy_gateway = true;
        }
        let job = dispatch.background.as_ref().and_then(|bg| bg.job.clone());
        let admitted_job_id = job.as_ref().map(|job| job.id.clone());
        let meter = is_claude.then(|| ChildUsageMeter {
            store: self.store.clone(),
            parent: self.session_id.clone(),
            job: job.as_ref().map(|job| job.id.clone()),
            identity: json!({"call_id":dispatch.call_id,"usage_request_key":dispatch.usage_request_key,
                "trigger":dispatch.trigger,"tier":dispatch.tier,"provider":dispatch.provider_id,"model":dispatch.model_id}),
            started_at: auth::now_ms(),
        });
        let prep = if dispatch.insert_row {
            sessions::insert_api_child_session(
                &self.dispatcher, &self.session_id, child_id, &dispatch.provider_id, &dispatch.model_id,
                dispatch.tier, dispatch.thinking, &features, settings,
                sessions::ChildSessionMeta {
                    call_id: dispatch.call_id.as_str(), trigger: dispatch.trigger, trigger_reason: dispatch.trigger_reason,
                    brief: dispatch.task, readonly: dispatch.readonly, automatic: dispatch.automatic,
                    name_base: dispatch.name_base, task_summary: dispatch.task_summary,
                }, job, dispatch.team_kind,
            )
        } else {
            sessions::touch_resumed_child_session(
                &self.dispatcher, child_id, &dispatch.provider_id, &dispatch.model_id, dispatch.tier,
                dispatch.thinking, &features, dispatch.readonly, Some(settings), dispatch.task, dispatch.task_summary, job,
            )
        };
        match prep {
            Ok((seq, name)) => {
                *dispatch.child_name = name;
                super::set_dispatch_seq(registry, child_id, seq);
            }
            Err(error) => return Report::error(error),
        }
        let team_job = admitted_job_id.filter(|_| self.store.read_with(|db| {
            harness_store::team::team_for_child(db, child_id)
        }).ok().flatten().is_some());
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
        append_observed_event(
            &self.dispatcher,
            &self.session_id,
            "subagent.started",
            None,
            info,
            None,
            now,
        );
        if dispatch.team_kind == Some(TeamKind::Resident) { self.resident_board_changed(); }
        if let Some(bg) = dispatch.background.as_deref_mut() { bg.admit(dispatch.child_name, dispatch.task_summary); }
        let initial_run_seq = if dispatch.is_resume {
            sessions::next_run_seq_for_stream(&self.store, child_id)
        } else {
            1
        };
        let mut resume_fallback_reason: Option<String> = None;
        let mut effective_brief = dispatch.brief.clone();
        let reconstructed = if dispatch.is_resume && !dispatch.insert_row {
            match harness_runtime::reconstruct_session_context_from_events(
                &self.store,
                &SessionId::new(child_id),
            ) {
                Ok(ctx) => Some(ctx),
                Err(error) => return Report::error(error),
            }
        } else {
            None
        };
        // Rebuilt Harness messages are supplied directly to API providers. An
        // SDK turn without a native session sends only the latest user prompt,
        // so it still needs the public history fallback even if replay succeeded.
        let needs_fallback = dispatch.is_resume && !has_native_resume
            && (is_claude || reconstructed.as_ref()
                .is_none_or(|c| c.window_messages.is_empty() && c.completed_turns == 0));
        if needs_fallback {
            let summary = sessions::build_child_history_fallback_summary(
                &self.store,
                child_id,
                &dispatch.legacy_events,
            );
            if !summary.is_empty() {
                effective_brief = format!(
                    "[Resumed Subagent Context Fallback]\n{summary}\n\n[Follow-up Task]\n{}",
                    dispatch.brief,
                );
            }
            resume_fallback_reason = Some(if is_claude {
                "native_claude_session_unavailable_reconstructed_from_history"
            } else {
                "native_api_child_history_unavailable_reconstructed_from_summary"
            }.to_owned());
        }
        let window = registry
            .resolve_context_window(&dispatch.provider_id, &dispatch.model_id)
            .tokens;
        let target = TierBindingTarget {
            provider_id: ProviderId::new(&dispatch.provider_id),
            model_id: dispatch.model_id.clone(),
            default_thinking: dispatch.thinking,
        };
        let mut tools = settings.schema_with_mcp(&features, &self.mcp_tools_schema());
        if team_lead {
            let mut dispatch_tool = harness_types::features::subagent_tool_schema();
            harness_types::features::apply_rationale_schema(&mut dispatch_tool);
            tools["tools"].as_array_mut().expect("child tool schema").push(dispatch_tool);
        }
        let mut cfg = SessionActorConfig::new(
            SessionId::new(child_id),
            features.clone(),
            TierRouterConfig {
                session_id: SessionId::new(child_id),
                baseline_tier: dispatch.tier,
                tier_bindings: vec![TierBindingInfo {
                    tier: dispatch.tier,
                    primary: target,
                    fallback: None,
                }],
                enabled_pool: Vec::new(),
            },
        )
        .with_initial_run_seq(initial_run_seq)
        .with_clock(Arc::clone(&registry.clock))
        .with_store(Arc::new(self.store.clone()))
        .with_workspace(
            WorkspaceId::new(&self.workspace_id),
            self.workspace_root.clone(),
        )
        .with_context_config(settings.context(window))
        .with_in_turn_rollovers(
            settings.max_rollovers,
            dispatch.fork_prefix.take(),
            tools,
        );
        if let Some(ctx) = reconstructed {
            cfg = cfg.with_reconstructed_context(ctx);
        }
        let execution = Arc::new(Execution {
            native_team: team && !is_claude,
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
        let mut runner = SessionToolRunner::new(
            child_id.clone(),
            self.workspace_id.clone(),
            self.workspace_root.clone(),
            self.store.clone(),
            Arc::new(Mutex::new(features.clone())),
            Arc::clone(&self.policy_id),
            self.dispatcher.clone(),
            dispatch.approvals.take().unwrap_or_else(|| Arc::clone(&self.permissions)),
        );
        registry.configure_keeper_tool_runner(&mut runner);
        settings.apply_runner(&mut runner, self.session_id.clone());
        if team_lead { runner.subagent_registry = Some(Arc::downgrade(registry)); }
        if !settings.readonly {
            if let Some(host) = &self.mcp_host {
                runner.attach_mcp_host(Arc::clone(host));
            }
        }
        runner.team_job = team_job.clone();
        runner.api_child = Some(Arc::clone(&execution));
        runner.quota_notes = Some(Arc::clone(&registry.cache_keepalive.child_quota_notes));
        let backend = Arc::new(SessionBackend {
            registry: Arc::clone(registry),
            session_id: child_id.clone(),
            provider: Mutex::new(dispatch.provider_id.clone()),
            api_child: Some(Arc::clone(&execution)),
        });
        let runner = Arc::new(runner);
        let handle = match SessionActorHandle::spawn(cfg, backend, runner.clone()) {
            Ok(handle) => handle,
            Err(error) => return Report::error(error),
        };

        let _registration = is_claude.then(|| {
            let mcp = registry.agy_mcp();
            mcp.unregister_session(child_id);
            mcp.register_session(child_id, self.workspace_root.clone(), runner);
            mcp.attach_actor(child_id, &handle);
            mcp.set_browser_enabled(child_id, features.enable_browser);
            mcp.set_disable_subagent(child_id, !team_lead);
            mcp.set_is_subagent(child_id, true);
            mcp.set_team_job(child_id, team_job.clone());
            mcp.set_tool_activity(child_id, execution.activity.clone());
            ChildMcpRegistration { mcp, id: child_id }
        });
        let progress_rule = "连续两窗无进展会中断。";
        let guidance = if is_claude {
            "换窗前请用 ledger_append 保存关键发现与下一步；换窗后用 ledger_read 和 history 查阅。调查完成后只提交一份最终报告。"
        } else {
            "换窗前请用 <note kind=\"progress\">…</note> 保存关键发现。调查完成后只提交一份最终报告。"
        };
        let effective_brief = if let Some(job) = team_job.as_deref() {
            let check = self.store.read_with(|db| harness_store::team::named_check(db, child_id, job))
                .ok().flatten();
            let instructions = match check {
                Some((command, cwd)) => format!(
                    "Run the frozen host bash check after your final write. Use the exact cmd and cwd below; the host, not the final report, records the result.\n{}",
                    json!({"cmd":command,"cwd":cwd})
                ),
                None => "For a judgment deliverable, read the actual artifact and cite its host-printed evidence handle in a team fact or final report.".into(),
            };
            let members = if team_lead {
                "\nYou may dispatch fresh one_shot or resident members. Their reports arrive as direct task notifications; don't poll. Resume a resident by ID with the next task on the same route; board changes do not wake it. Your residents stay attached during verification and rework. They are released when your card is accepted or you are stopped."
            } else { "" };
            format!("{effective_brief}\n\n[Team card]\n{instructions}{members}")
        } else { effective_brief };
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
        let max_output = request.max_output_tokens;
        let mut timed_out = false;
        let mut stopped = None;
        let mut changes = 0;
        let mut failure;
        let mut notification = false;
        let outcome = loop {
            let guard = first_pending.take().unwrap_or_else(&pending);
            let mut reply = match handle.submit_turn_channel(request).await {
                Ok(reply) => reply,
                Err(error) => {
                    let _ = handle.shutdown().await;
                    let mut report = Report::error(error);
                    report.child_session = true;
                    report.changes = changes;
                    return report;
                }
            };
            execution.activity.touch();
            let idle = super::subagent_timeout(&execution.activity, dispatch.timeout, dispatch.automatic);
            tokio::pin!(idle);
            let response = tokio::select! {
                result = &mut reply => result,
                _ = dispatch.cancel.cancelled() => {
                    stopped = Some("子代理已取消 / cancelled");
                    let _ = handle.cancel_active_turn().await;
                    reply.await
                }
                _ = &mut idle => {
                    timed_out = true;
                    stopped = Some("未完成：子代理超时 / deadline exceeded");
                    let _ = handle.cancel_active_turn().await;
                    reply.await
                }
            };
            let response = response.map_err(|e| e.to_string()).and_then(|r| r.map_err(|e| e.to_string()));
            let mut outcome = match response {
                Ok(outcome) => outcome,
                Err(error) => {
                    let _ = handle.shutdown().await;
                    let mut report = Report::error(stopped.unwrap_or(&error));
                    report.changes = changes + uncollected_changes(registry, child_id, is_claude);
                    report.timed_out = timed_out;
                    report.cancelled = !timed_out && dispatch.cancel.is_cancelled();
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
                if outcome.assistant_text.ends_with(raw) { String::new() } else { raw.to_owned() }
            };
            if is_claude {
                if let Some(error) = stopped.or(outcome.error.as_deref()).filter(|error| !error.contains(ROLLOVER_PAUSE_PREFIX)) {
                    let _ = append_internal_event(&self.dispatcher, child_id, "error.recorded", Some(run_id.as_str()), json!({
                        "code": if timed_out { "TIMEOUT" } else if dispatch.cancel.is_cancelled() { "CANCELLED" } else { "SUBAGENT_FAILED" },
                        "scope": "subagent", "session_id": child_id, "run_id": run_id,
                        "message_key": error, "retryable": false, "terminal": true,
                    }), None, auth::now_ms());
                }
            }
            failure = turns::finalize_turn_outcome(&self.dispatcher, &self.store, registry, child_id,
                run_id.as_str(), &features, &mut outcome, guard, notification, Some(&uncommitted))
                .err().map(|error| error.to_string());
            changes += outcome.applied_file_changes;
            if !team_lead || team_job.is_none() || stopped.is_some() || failure.is_some() || outcome.status != RunStatus::Succeeded {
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
                    let members: Vec<_> = registry.subagent_runs.lock().expect("subagent runs")
                        .values().filter(|run| run.parent == *child_id).map(|run| run.done.clone()).collect();
                    let rows = self.store.pending_subagent_notifications(child_id, auth::now_ms())?;
                    if !rows.is_empty() {
                        return super::job_notifications::accept_lead_notifications(&self.store, &self.dispatcher,
                            registry, child_id, &dispatch.provider_id, &dispatch.model_id, &rows);
                    }
                    if members.is_empty() { return Ok(None); }
                    futures_util::future::select_all(members.into_iter()
                        .map(CancellationToken::cancelled_owned).map(Box::pin)).await;
                }
            };
            match tokio::select! {
                biased;
                _ = dispatch.cancel.cancelled() => { stopped = Some("子代理已取消 / cancelled"); Ok(None) },
                next = follow_up => next,
            } {
                Ok(Some(mut next)) => {
                    next.max_output_tokens = max_output;
                    request = next;
                    notification = true;
                }
                Ok(None) => {
                    if stopped.is_none() {
                        match self.store.read_with(|db| harness_store::team::lead_has_pending_members(db, child_id)) {
                            Ok(false) => {}
                            Ok(true) => failure = Some("Lead has unprocessed member results; resume the lead when its route is available.".into()),
                            Err(err) => failure = Some(err.to_string()),
                        }
                    }
                    break outcome;
                }
                Err(err) => { failure = Some(err.to_string()); break outcome; }
            }
        };
        let _ = handle.shutdown().await;
        // On cancellation the actor may have stopped collecting before the MCP batch ended.
        changes += uncollected_changes(registry, child_id, is_claude);
        let partial = execution.partial.lock().expect("partial");
        let clean =
            |text: &str| extract_notes_with_seqs(text, &features, &BTreeSet::new()).cleaned_text;
        let report = clean(&outcome.final_assistant_text);
        let error = stopped
            .map(str::to_owned)
            .or(failure)
            .or_else(|| {
                if outcome.status != RunStatus::Succeeded {
                    Some(
                        outcome
                            .error
                            .clone()
                            .unwrap_or_else(|| "子代理回合未完成".into()),
                    )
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
                sections.push(format!("未结束的账本任务和下一步：\n{}", bounded(&unfinished_tasks(&self.store, child_id), 6000)));
            }
            let last_text = std::iter::once(&partial.current_text)
                .chain(partial.completed_texts.iter().rev())
                .map(|text| clean(text))
                .find(|text| !text.trim().is_empty());
            if let Some(text) = last_text {
                let label = if paused { "阶段总结（中断前的最后文本，不代表验收通过）" } else { "最后文本" };
                sections.push(format!("{label}：\n{}", bounded(&text, 6000)));
            }
            if !ledger.trim().is_empty() {
                sections.push(format!("子会话账本：\n{}", bounded(&ledger, 8000)));
            }
            if !partial.tool_findings.is_empty() {
                let label = if dispatch.readonly {
                    "已收集只读工具证据"
                } else {
                    "已收集工具证据"
                };
                sections.push(format!(
                    "{label}：\n{}",
                    bounded(&partial.tool_findings.join("\n\n"), 8000)
                ));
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
            resume_fallback_reason,
        }
    }
}
