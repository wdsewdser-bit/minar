//! The run of a child: an actor of its own, on every channel.

use super::execution::ChildUsageMeter;
use super::hot_child::ActorRecipe;
use super::supervise::First;
use super::*;
use harness_types::ChannelKind;

// The rest of the bridge knows these by the path of this module.
pub(in crate::runtime_bridge) use super::execution::Execution;
pub(in crate::runtime_bridge) use super::hot_child::{HotChild, OwnedChild, PreparedChild};
pub(in crate::runtime_bridge) use super::settings::ChildSettings;

/// What a child starts with.
pub(super) struct Dispatch<'a> {
    pub plan: &'a Plan,
    pub route: Route,
    /// The number of this run of the child: 1 for a fresh child.
    pub run_seq: u64,
    pub terminal: &'a mut Terminal,
    pub cancel: CancellationToken,
    pub background: Option<&'a mut BackgroundDispatch>,
    pub approvals: Option<Arc<PermissionManager>>,
}

impl Dispatch<'_> {
    /// The job of a child in the background.
    fn job(&self) -> Option<&subagent_background::Job> {
        self.background.as_ref().and_then(|bg| bg.job.as_ref())
    }

    /// The tools of a child with a context of its own. Nobody answers the questions of one that the server started.
    fn own_tools(&self, settings: ChildSettings, features: &HarnessFeatures, external_mcp_tools: &[Value]) -> Value {
        let mut schema = settings.schema_with_mcp(features, external_mcp_tools);
        if self.plan.request.automatic {
            schema["tools"].as_array_mut().expect("child tool schema").retain(|tool| tool["name"] != "ask_parent");
        }
        schema
    }

    /// The card of the child in its parent, as soon as the child has a name.
    fn started_event(&self) -> Value {
        let (plan, route) = (self.plan, &self.route);
        json!({
            "call_id": self.terminal.call_id,
            "child_id": plan.child_id,
            "child_session": true,
            "tier": route.tier,
            "provider": route.provider_id,
            "model": route.model_id,
            "thinking": route.thinking,
            "readonly": plan.readonly,
            "automatic": plan.request.automatic,
            "trigger": plan.trigger,
            "trigger_reason": plan.trigger_reason,
            "brief": bounded(&plan.request.task, 12000),
            "subagent_name": self.terminal.child_name,
            "task_summary": plan.request.task_summary,
            "state": "running",
            "context": route.context,
            "context_fallback_reason": route.context_fallback_reason,
            "resumed": plan.resumes(),
            "background": self.background.is_some(),
        })
    }

    /// Stores the session row of a new child, or what changes for one that goes on. Returns the dispatch number of its
    /// job and its name.
    fn store_child(
        &self,
        runner: &SessionToolRunner,
        features: &HarnessFeatures,
        limits: ChildSettings,
    ) -> Result<(Option<u64>, String)> {
        let (plan, route, request) = (self.plan, &self.route, &self.plan.request);
        let run = sessions::ChildRun {
            provider: &route.provider_id,
            model: &route.model_id,
            tier: route.tier,
            thinking: route.thinking,
            features,
            limits,
            job: self.job().cloned(),
        };
        if !plan.insert_row {
            let (task, summary) = (&request.task, &request.task_summary);
            return sessions::touch_resumed_child_session(
                &runner.dispatcher,
                &plan.child_id,
                run,
                plan.readonly,
                task,
                summary,
            );
        }
        let meta = sessions::ChildSessionMeta {
            name_base: &plan.name,
            task_summary: &request.task_summary,
            call_id: self.terminal.call_id.as_str(),
            trigger: &plan.trigger,
            trigger_reason: plan.trigger_reason.as_deref(),
            brief: &request.task,
            readonly: plan.readonly,
            automatic: request.automatic,
        };
        let parent = &runner.session_id;
        sessions::insert_child_session(&runner.dispatcher, parent, &plan.child_id, run, meta, route.team_kind)
    }
}

pub(super) struct Report {
    pub output: std::result::Result<String, String>,
    pub changes: usize,
    pub usage: Option<TokenUsage>,
    pub usage_is_partial: bool,
    pub actual_model: Option<String>,
    pub timed_out: bool,
    pub cancelled: bool,
    /// The error as it was raised. The settlement makes the failure reason for the reader of it.
    pub raw_error: Option<String>,
    pub partial: bool,
    pub child_session: bool,
    pub resume_fallback_reason: Option<String>,
    /// The messages that came too late for the child to read them.
    pub unread: Vec<String>,
}

impl Report {
    pub fn error(error: impl ToString) -> Self {
        Self {
            output: Err(error.to_string()),
            changes: 0,
            usage: None,
            usage_is_partial: false,
            actual_model: None,
            timed_out: false,
            cancelled: false,
            raw_error: None,
            partial: false,
            child_session: false,
            resume_fallback_reason: None,
            unread: Vec::new(),
        }
    }
}

/// Takes the tools away from a child when its run ends in this process.
pub(super) struct ChildMcpRegistration {
    mcp: Arc<crate::bridge_mcp::BridgeMcpServer>,
    id: String,
    detached: Arc<AtomicBool>,
}

impl ChildMcpRegistration {
    pub fn new(registry: &ProviderRegistry, id: &str, child: &OwnedChild) -> Self {
        Self { mcp: registry.bridge_mcp(), id: id.to_owned(), detached: Arc::clone(&child.detached) }
    }
}

impl Drop for ChildMcpRegistration {
    fn drop(&mut self) {
        // Revoke tool execution and the WindowTurn nonce now. An in-process
        // keeper can still need this exact tools/list catalog for its SDK fork;
        // ChildGuard or the keeper unregisters it when the native session closes.
        if !self.detached.load(Ordering::Acquire) {
            self.mcp.retire_subagent_turn(&self.id);
        }
    }
}

/// What a child knows when it starts.
struct Opening {
    context: Option<harness_runtime::ReconstructedSessionContext>,
    brief: String,
    /// Why a resumed child reads a summary in place of its own conversation.
    fallback_reason: Option<String>,
}

impl SessionToolRunner {
    pub(super) async fn run_api_child(&self, dispatch: Dispatch<'_>) -> Report {
        self.api_child(dispatch).await.unwrap_or_else(Report::error)
    }

    /// Admits the child, starts its actor and follows it to its report. An error means that no turn was sent.
    async fn api_child(&self, mut dispatch: Dispatch<'_>) -> std::result::Result<Report, String> {
        let plan = dispatch.plan;
        let child_id = &plan.child_id;
        let registry = Arc::clone(&dispatch.route.registry);
        let started_at = auth::now_ms();
        let (settings, continues) = self.child_settings(&dispatch)?;
        let submissions = registry.pending_submissions.lock().expect("pending submissions host").upgrade();
        let submissions = submissions.ok_or("subagent session host unavailable")?;
        let pending = |id: &str| turns::PendingSubmission::new(Arc::clone(&submissions), id.to_owned());
        // A parent that waits for its child is busy until the child is settled.
        let _parent_pending = dispatch.background.is_none().then(|| pending(&self.session_id));
        let first_pending = pending(child_id);

        let features = self.child_features(&dispatch, settings);
        let team_job = self.open_child_session(&mut dispatch, settings, &features)?;
        self.announce_child(&mut dispatch);
        let opening = self.opening(&dispatch, settings, &features, continues)?;
        let (recipe, fork_catalog) = self.actor_recipe(&mut dispatch, settings, features, team_job);
        let request = self.first_request(&dispatch, &recipe, opening.brief);

        let resident = dispatch.route.team_kind == Some(TeamKind::Resident);
        let job = dispatch.job().map(|job| (job.id.clone(), job.origin_run.clone()));
        // Native residents can also span several real requests per resume;
        // reuse the same live snapshot and final overwrite as the Claude path.
        let meter = (settings.calls_tools_itself() || resident).then(|| {
            let job = job.as_ref().map(|(job, _)| job.clone());
            ChildUsageMeter::new(self.store.clone(), self.session_id.clone(), job, dispatch.terminal, started_at)
        });
        let execution =
            Arc::new(Execution::new(&recipe, resident, fork_catalog, meter, SubagentPartialState::default()));
        let approvals = dispatch.approvals.take().unwrap_or_else(|| Arc::clone(&self.permissions));
        let (handle, runner) = self.spawn_child_actor(
            child_id,
            &recipe,
            Arc::clone(&registry),
            Arc::clone(&execution),
            approvals,
            dispatch.run_seq,
            opening.context,
        )?;
        let movable = self.can_move(&dispatch, &recipe, resident);
        let saved = HotChild {
            child_id: child_id.clone(),
            parent_id: self.session_id.clone(),
            recipe,
            terminal: dispatch.terminal.clone(),
            job,
            resident,
            timeout_ms: plan.timeout.as_millis() as u64,
            timeout_at: None,
            started_at,
            resume_fallback_reason: opening.fallback_reason,
            partial: SubagentPartialState::default(),
            changes: 0,
            notification: false,
            max_output: request.max_output_tokens,
            dispatch_seq: None,
        };
        let child = Arc::new(OwnedChild::new(saved, handle, runner, execution));
        let _registration = ChildMcpRegistration::new(&registry, child_id, &child);
        if movable {
            if let Some(run) = registry.subagent_runs.lock().unwrap().get_mut(child_id) {
                run.hot = Some(Arc::clone(&child));
            }
        }
        let first = First::Start(request);
        Ok(self.supervise_child(&registry, child, dispatch.cancel, first_pending, first).await)
    }

    /// The limits of the child, and whether its command line client still has the conversation of a resumed child.
    fn child_settings(&self, dispatch: &Dispatch<'_>) -> std::result::Result<(ChildSettings, bool), String> {
        let (plan, route) = (dispatch.plan, &dispatch.route);
        let max_rollovers = match plan.request.input.get("max_rollovers").filter(|v| !v.is_null()) {
            None => crate::bridge_mcp::DEFAULT_SUBAGENT_MAX_ROLLOVERS,
            Some(value) => value.as_u64().ok_or("max_rollovers must be a non-negative integer")?,
        };
        let (registry, child) = (&route.registry, plan.child_id.as_str());
        let channel = registry.channel(&route.provider_id, Some(&self.session_id));
        let settings = ChildSettings { readonly: plan.readonly, max_rollovers, channel };
        let live = match channel {
            Some(ChannelKind::AgyCli) => registry.agy_bridge().and_then(|agy| agy.session_conversation_id(child)),
            _ if settings.is_claude() => registry.claude_bridge().and_then(|bridge| bridge.claude_session_id(child)),
            _ => None,
        };
        let entry = registry.get_provider(&route.provider_id).filter(|_| settings.calls_tools_itself());
        let continues = live.is_some()
            // A failed read is not a missing conversation: the step that resumes it reports the error.
            || entry.is_some_and(|entry| !matches!(load_backend_resume(&self.store, &entry.kind, child), Ok(None)));
        let resident = route.team_kind == Some(TeamKind::Resident);
        if plan.resumes() && resident && settings.is_claude() && !continues {
            return Err("The resident's native Claude session is unavailable; dispatch a fresh resident instead of silently resetting it".into());
        }
        Ok((settings, continues))
    }

    fn child_features(&self, dispatch: &Dispatch<'_>, settings: ChildSettings) -> HarnessFeatures {
        let mut features = self.features.lock().expect("features").clone();
        settings.restrict(&mut features);
        if settings.calls_tools_itself() {
            features.enable_thinking_tail_strip = false;
            features.enable_browser &= self.browser.enabled();
        }
        // The switch of the parent chose the channel. The steps of the child go by the row of the child.
        if settings.channel.is_some_and(ChannelKind::is_agy) {
            features.agy_gateway = settings.channel == Some(ChannelKind::AgyGateway);
        }
        // A process that waits for the next turn would outlive the child.
        features.agy_resident = false;
        if !settings.readonly && self.needs_exact_pytest(dispatch) {
            features.targeted_verify = true;
        }
        features
    }

    /// Whether the card of the child has a frozen test that the child has to run itself.
    fn needs_exact_pytest(&self, dispatch: &Dispatch<'_>) -> bool {
        use harness_store::team::{needs_exact_pytest, TeamAcceptance};
        let card = dispatch.job().and_then(|job| job.team.as_ref()).and_then(|team| team.acceptance.as_ref());
        if matches!(card, Some(TeamAcceptance::NamedTest { exact_pytest: Some(_), .. })) {
            return true;
        }
        let plan = dispatch.plan;
        plan.resumes() && self.store.read_with(|db| needs_exact_pytest(db, &plan.child_id)).unwrap_or(false)
    }

    /// Writes the session row of the child, or refreshes it for a resume. Returns the job of its team card.
    fn open_child_session(
        &self,
        dispatch: &mut Dispatch<'_>,
        settings: ChildSettings,
        features: &HarnessFeatures,
    ) -> std::result::Result<Option<String>, String> {
        let (plan, route) = (dispatch.plan, &dispatch.route);
        let child_id = &plan.child_id;
        let job_id = dispatch.job().map(|job| job.id.clone());
        let (seq, name) = dispatch.store_child(self, features, settings).map_err(|error| error.to_string())?;
        dispatch.terminal.child_name = name;
        set_dispatch_seq(&route.registry, child_id, seq);
        let team_job = job_id.filter(|_| {
            self.store.read_with(|db| harness_store::team::team_for_child(db, child_id)).ok().flatten().is_some()
        });
        if route.team_kind == Some(TeamKind::Lead) && team_job.is_some() && plan.resumes() {
            // An explicit resume, unlike a member completion, can retry a failed
            // notification turn. Keep the open receipt and use the same next wake.
            let key = format!("job_wake_paused:{child_id}");
            self.store.write_with(move |tx, _| meta::delete(tx, &key)).map_err(|error| error.to_string())?;
        }
        Ok(team_job)
    }

    /// Shows the child in its parent and answers a caller that does not wait for it.
    fn announce_child(&self, dispatch: &mut Dispatch<'_>) {
        let (started, now) = (dispatch.started_event(), auth::now_ms());
        observe_event(&self.dispatcher, &self.session_id, "subagent.started", None, started, None, now);
        if dispatch.route.team_kind == Some(TeamKind::Resident) {
            self.resident_board_changed();
        }
        if let Some(bg) = dispatch.background.as_deref_mut() {
            let receipt = self.makefun_receipt(dispatch.route.context);
            bg.admit(&dispatch.terminal.child_name, &dispatch.plan.request.task_summary, receipt);
        }
    }

    /// The conversation a resumed child continues. If nothing else brings it back, a summary of it goes in front of the
    /// brief.
    fn opening(
        &self,
        dispatch: &Dispatch<'_>,
        settings: ChildSettings,
        features: &HarnessFeatures,
        continues: bool,
    ) -> std::result::Result<Opening, String> {
        let (plan, brief) = (dispatch.plan, dispatch.route.brief.clone());
        let Some(resumed) = &plan.resumed else {
            return Ok(Opening { context: None, brief, fallback_reason: None });
        };
        let context = if plan.insert_row {
            None
        } else {
            let context = reconstruct_session_context_from_events(&self.store, &SessionId::new(&plan.child_id));
            Some(context.map_err(|error| error.to_string())?)
        };
        let reason = match settings.channel {
            Some(ChannelKind::AgyCli) => "native_agy_conversation_unavailable_reconstructed_from_history",
            _ if settings.is_claude() => "native_claude_session_unavailable_reconstructed_from_history",
            _ => "native_api_child_history_unavailable_reconstructed_from_summary",
        };
        // Every API request carries the rebuilt messages, and the step of an AGY child hands over those that its new
        // conversation has not seen. A turn of the SDK sends only the last prompt, so there they do not help.
        let rebuilt = context.as_ref().is_some_and(|c| !c.window_messages.is_empty() || c.completed_turns != 0);
        let remembers = continues || (rebuilt && !settings.is_claude());
        let conversation_lost = settings.calls_tools_itself() && !continues;
        let fallback_reason = (conversation_lost || !remembers).then(|| reason.to_owned());
        let mut parts = Vec::new();
        if !remembers {
            let summary = build_child_history_fallback_summary(&self.store, &plan.child_id, &resumed.legacy_events);
            if !summary.is_empty() {
                parts.push(format!("[Resumed Subagent Context Fallback]\n{summary}"));
            }
        }
        // The messages of a client are without its calls, and so without what it wrote into its ledger.
        if conversation_lost {
            let numbered = features.numbered_experience;
            let ledger = crate::bridge_mcp::window::ledger_text(&self.store, &plan.child_id, numbered)?;
            parts.extend(ledger.map(|ledger| format!("[Task ledger (latest per task)]\n{ledger}")));
        }
        if parts.is_empty() {
            return Ok(Opening { context, brief, fallback_reason });
        }
        parts.push(format!("[Follow-up Task]\n{brief}"));
        Ok(Opening { context, brief: parts.join("\n\n"), fallback_reason })
    }

    fn actor_recipe(
        &self,
        dispatch: &mut Dispatch<'_>,
        settings: ChildSettings,
        features: HarnessFeatures,
        team_job: Option<String>,
    ) -> (ActorRecipe, Option<crate::bridge_mcp::PinnedBridgeCatalog>) {
        let mut tools = dispatch.own_tools(settings, &features, &self.mcp_model_tools_schema());
        let route = &mut dispatch.route;
        // A closed lead can still read its members' reports on an explicit resume. Only its
        // currently bound team job can admit another member; see dispatch_subagent.
        let team_lead = route.team_kind == Some(TeamKind::Lead);
        if team_lead {
            let mut dispatch_tool = harness_types::features::subagent_tool_schema();
            harness_types::features::apply_rationale_schema(&mut dispatch_tool);
            tools["tools"].as_array_mut().expect("child tool schema").push(dispatch_tool);
        }
        let (fork_prefix, fork_catalog) =
            route.fork.take().map_or((None, None), |fork| (Some(fork.prefix), fork.catalog));
        let resident = route.team_kind == Some(TeamKind::Resident);
        let recipe = ActorRecipe {
            provider_id: route.provider_id.clone(),
            model_id: route.model_id.clone(),
            thinking: route.thinking,
            persistent_account: if route.thinking == ThinkingLevel::Persistent && route.provider_id == "chatgpt" {
                route.registry.chatgpt.current_account_key()
            } else {
                None
            },
            tier: route.tier,
            features,
            settings,
            window: route.registry.resolve_context_window(&route.provider_id, &route.model_id).tokens,
            fork_prefix,
            sends_whole_list: true,
            tools,
            team_resume: team_job.is_some() && dispatch.plan.resumes() && resident,
            team_job,
            team_lead,
            parent_browser_enabled: self.browser.enabled(),
            fork_catalog: fork_catalog.as_ref().map(|c| (c.id.clone(), c.tools.to_vec())),
        };
        (recipe, fork_catalog)
    }

    /// The first message of the child: its brief, the terms of its team card, and how to work across windows.
    fn first_request(&self, dispatch: &Dispatch<'_>, recipe: &ActorRecipe, brief: String) -> TurnRequest {
        // Its conversation has the first message already, and its model asks for a new window itself.
        let client = recipe.settings.calls_tools_itself();
        let brief = match &recipe.team_job {
            Some(job) => {
                format!("{brief}\n\n[Team card]\n{}", self.team_terms(&dispatch.plan.child_id, job, recipe.team_lead))
            }
            None => brief,
        };
        let text = if client && dispatch.plan.resumes() {
            brief
        } else {
            let guidance = if client {
                "换窗前请用 ledger_append 保存关键发现与下一步；换窗后用 ledger_read 和 history 查阅。调查完成后只提交一份最终报告。"
            } else {
                "自动换窗前请用 ledger_append 保存关键发现与下一步，换窗后用 ledger_read 和 history 查阅。调查完成后只提交一份最终报告。"
            };
            let progress_rule = "连续两窗无进展会中断。";
            format!("{brief}\n\n{guidance}{progress_rule}")
        };
        let mut request = TurnRequest::new(text);
        let registry = &dispatch.route.registry;
        let listed = registry.get_provider(&recipe.provider_id).and_then(|entry| {
            registry
                .capability_table()
                .resolve(&recipe.provider_id, &entry.kind, &recipe.model_id)
                .map(|cap| cap.max_output_tokens)
        });
        request.max_output_tokens =
            listed.filter(|&n| n > 0).unwrap_or(8_192).min((recipe.window / 4).clamp(1, 16_384));
        request
    }

    /// The check that the host makes at the end of a team card, and for a lead what it may do with members.
    fn team_terms(&self, child_id: &str, job: &str, lead: bool) -> String {
        use harness_store::team::{exact_check, named_check};
        let exact = self.store.read_with(|db| exact_check(db, child_id, job)).ok().flatten();
        let named = self.store.read_with(|db| named_check(db, child_id, job)).ok().flatten();
        let check = match (exact, named) {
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
        let members = if lead {
            "\nYou may dispatch fresh one_shot or resident members. Their reports arrive as direct task notifications; don't poll. Resume a resident by ID with the next task on the same route; board changes do not wake it. Your residents stay attached during verification and rework. They are released when your card is accepted or you are stopped."
        } else {
            ""
        };
        format!("{check}{members}")
    }

    /// Whether a hot switch can take the child along. A Claude child moves with its SDK process, if the caller
    /// can explicitly join the original UUID. A plain background API child has no live caller to rejoin: its
    /// terminal is the job notification, which the same HotChild snapshot re-issues on the new version. The process of
    /// an AGY child ends with this server.
    fn can_move(&self, dispatch: &Dispatch<'_>, recipe: &ActorRecipe, resident: bool) -> bool {
        let background = dispatch.background.is_some();
        let settings = recipe.settings;
        if !settings.is_claude() {
            let plain = recipe.team_job.is_none() && !recipe.team_lead && !resident;
            return background && plain && !settings.calls_tools_itself();
        }
        let call_id = dispatch.terminal.call_id.as_str();
        dispatch.route.registry.manages_child_handoffs()
            && (background || self.hot_child_replies.lock().unwrap().contains_key(call_id))
    }

    pub(super) fn spawn_child_actor(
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
        if settings.is_claude() {
            registry.configure_keeper_bash(&runner);
        }
        runner.window_server = Arc::downgrade(&registry.bridge_mcp());
        runner.parent_registry = Some(Arc::downgrade(&registry));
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
        let backend = Arc::new(SessionBackend {
            registry: Arc::clone(&registry),
            session_id: child_id.clone(),
            provider: Mutex::new(recipe.provider_id.clone()),
            api_child: Some(Arc::clone(&execution)),
            observations: Default::default(),
        });
        let runner = Arc::new(runner);
        let handle = match SessionActorHandle::spawn(cfg, backend, runner.clone()) {
            Ok(handle) => handle,
            Err(error) => return Err(error.to_string()),
        };

        let mcp = registry.bridge_mcp();
        mcp.unregister_session(child_id);
        mcp.register_session(child_id, self.workspace_root.clone(), runner.clone())
            .map_err(|error| error.to_string())?;
        mcp.attach_actor(child_id, &handle);
        mcp.update_access(child_id, |access| {
            access.browser_enabled = features.enable_browser;
            access.disable_subagent = !team_lead;
            access.is_subagent = true;
        });
        mcp.set_team_job(child_id, team_job.clone());
        mcp.set_tool_activity(child_id, execution.activity.clone());
        registry.return_daemons(&runner);
        Ok((handle, runner))
    }
}
