//! A step over the Claude bridge: the Agent SDK, or the interactive CLI on the subscription of the user.

use super::*;
use crate::bridge_mcp::{team::TeamNews, window::WindowTurn, CatalogOptions, PinnedBridgeCatalog};
use harness_providers::claude_bridge::ClaudeContextHandoff;
use harness_runtime::{ContextSpecPayload, TurnInputControl};
use harness_types::{events::ContextActivationReason, UsageBillingProfile};
use rule::confirm_rule;
use std::path::{Path, PathBuf};
use team::{confirm_news, Team};

pub(super) async fn start(
    mut step: Step,
    mut request: PreparedRequest,
    dispatch: Option<Arc<harness_runtime::StepDispatch>>,
    input_control: Arc<TurnInputControl>,
    cancel: CancellationToken,
) -> StepResult<ModelStream> {
    // A host tool can stop the native provider without cancelling the actor step that drains it.
    let cancel = cancel.child_token();
    let claude = step
        .plan
        .claude_bridge
        .clone()
        .ok_or_else(|| ProviderError::CapabilityUnsupported { capability: "claude_bridge".to_owned() })?;
    step.identity.route = format!("claude_{}", claude.channel().as_str());
    // An API key is not the subscription. Do not assume its terms, and do not guess the invoice.
    step.identity.billing_profile = if harness_providers::claude_bridge::claude_api_key_mode() {
        UsageBillingProfile::Unknown
    } else {
        UsageBillingProfile::ClaudeSubscription
    };
    let by_user = |message: &Message| matches!(message.source, Provenance::User { .. });
    let origin =
        request.messages.iter().rev().find(|message| {
            by_user(message) || message.native_items.iter().any(|item| item.kind == "job_notification")
        });
    // The turn of a notification runs long too and needs the window controller.
    let (user_turn, agent_turn) = (origin.is_some_and(by_user), origin.is_some());
    if let Some(store) = step.store().filter(|_| user_turn) {
        turn_quota::on_claude_route(&step.plan.dispatcher, store, &step.ids.session, &step.ids.run, &claude).await;
    }

    let interactive = step.plan.channel == ChannelKind::ClaudeInteractive;
    // The bridge of the SDK changes the window inside its turn. On the command line another step goes on.
    let begins = interactive.then(|| step.reads(&request.messages));
    let unread = step.unread_from(&request.messages);
    // The SDK asks for the news of the team itself, after every batch of tool calls.
    let news = if interactive { step.team_news(&mut request)? } else { None };
    let tools = TurnTools::pin(&step, &mut request, interactive, agent_turn).await?;
    let offered = tools.window_catalog.clone().unwrap_or_else(|| tools.catalog.clone());
    step.remember_parent(&request, interactive.then_some("claude_interactive_cli_unsupported"), Some(offered));
    let access = tools.access(&step, &claude, input_control.clone(), news.clone(), &cancel)?;
    let activity = access.0.tool_activity.clone();
    // Capture the structured current rules before Course restores the old native
    // window's byte-stable opening prompt. Only a fresh SDK candidate uses this.
    let handoff_system = handoff_system_prompt(&request.system_layers);
    let course = Course::settle(&step, &claude, &mut request, unread, &tools.workspace).await?;
    let mut options = turn_options(&step, &claude, &request, &tools, access, &course).await?;
    if let (Some(handoff), Some(system)) = (options.context_handoff.as_mut(), handoff_system) {
        handoff.0["candidate_system_prompt"] = json!(system);
    }

    step.begin_inputs(dispatch.as_deref())?;
    let events = claude
        .run_turn_with_options(
            &step.ids.session,
            &step.ids.run,
            &step.plan.expanded_model,
            tools.workspace.to_string_lossy().into_owned(),
            request.system_layers,
            &course.conversation.prompt,
            options,
            cancel.clone(),
        )
        .await?;
    let events = match begins {
        Some(begins) => end_for_input(events, input_control, activity, cancel, begins),
        None => events,
    };
    let events = confirm_news(events, news);
    let conversation = {
        let sid = step.ids.session.clone();
        move || claude.claude_session_id(&sid)
    };
    let resume_ref_of: backend_streams::ResumeRefOf = {
        let conversation = conversation.clone();
        Arc::new(move |_raw: &str| conversation())
    };
    let resumed = course.resumed().map(str::to_owned);
    let events = confirm_rule(events, course.conversation.rule, conversation);
    let answer = step.cli_events(events, resumed, resume_ref_of, course.conversation.activation);
    let window = tools.window;
    let events = step.into_events(answer).then(move |event| {
        // Let the bridge capture the last prefix before the delegation is reported as incomplete.
        let ended = window.clone().filter(|_| matches!(event, Ok(ModelEvent::Finished { .. })));
        async move {
            if let Some(window) = ended {
                if let Some(message) = window.unfinished().await {
                    return Err(ProviderError::Protocol { message });
                }
            }
            event
        }
    });
    Ok(Box::pin(events))
}

/// The tools of one Claude turn: what the bridge offers, who may use the team, and the window it works in.
struct TurnTools {
    endpoint: String,
    token: String,
    workspace: PathBuf,
    catalog: PinnedBridgeCatalog,
    features: Option<HarnessFeatures>,
    window: Option<Arc<WindowTurn>>,
    /// The catalog together with the tools of a window that the bridge can hand over itself inside the turn.
    window_catalog: Option<PinnedBridgeCatalog>,
    team: Team,
}

impl TurnTools {
    async fn pin(step: &Step, request: &mut PreparedRequest, interactive: bool, agent_turn: bool) -> StepResult<Self> {
        let protocol_error = |message| ProviderError::Protocol { message };
        let (plan, sid, bridge_mcp) = (&step.plan, &step.ids.session, &step.plan.bridge_mcp);
        let (endpoint, token, workspace) = bridge_mcp.session_env(sid).map_err(protocol_error)?;
        let child = step.child.as_ref().and_then(|child| child.claude.as_ref());

        let fork = child.and_then(|child| child.fork_catalog.as_ref());
        let schema = &request.tools_schema;
        let mut catalog = match (fork, child) {
            (Some(parent), _) => bridge_mcp.adopt_catalog(sid, parent).map(|()| parent.clone()),
            (None, Some(_)) => bridge_mcp.pin_tools(sid, schema),
            (None, None) => {
                let effort = plan.claude_supports_effort;
                let options = CatalogOptions { effort, jobs: true, child_budget: true };
                bridge_mcp.pin_catalog(sid, schema, options)
            }
        }
        .map_err(protocol_error)?;

        let features = match step.store() {
            Some(store) => session_features(store, sid).map_err(checkpoints::store_error)?,
            None => None,
        };
        let mistake_notes = step.store().is_some_and(machine_mistake_notes_enabled);
        let in_turn = features
            .as_ref()
            .filter(|features| features.changes_window_in_turn() && (agent_turn || plan.auto_handoff.is_some()));
        // The bridge of the SDK opens the new window itself. The step of the command line ends for one.
        let (by_bridge, by_actor) = if interactive { (None, in_turn) } else { (in_turn, None) };
        let pinned = by_bridge.and_then(|features| {
            let (mode, numbered) = (plan.channel.window_mode(true), features.numbered_experience);
            let (tools, mistake_trial) = bridge_mcp.pin_window_tools(sid, &catalog, mode, mistake_notes, numbered)?;
            Some((features, tools, mistake_trial))
        });
        let mut window_catalog = None;
        let line;
        let window = match pinned {
            Some((features, mut tools, mistake_trial)) => {
                (tools, line) = step.keep_catalog(tools).await;
                let turn = WindowTurn::new(
                    tools.id.clone(),
                    sid.clone(),
                    step.ids.run.clone(),
                    plan.entry.kind.clone(),
                    step.store().expect("features require store").clone(),
                    plan.dispatcher.clone(),
                    step.context_window(),
                )
                .and_then(|turn| {
                    let (provider, model) = (request.provider_id.0.clone(), request.model_id.clone());
                    turn.with_route(provider, model, plan.auto_handoff.clone())
                        .with_features(features)
                        .with_mistake_trial(mistake_trial)
                        .with_rollover_budget(child.map(|child| child.max_rollovers))
                });
                window_catalog = Some(tools);
                Some(Arc::new(turn.map_err(protocol_error)?))
            }
            None if plan.auto_handoff.as_ref().is_some_and(|wake| !wake.by_actor) => {
                return Err(protocol_error("Automatic handoff requires an enabled Claude SDK window".into()));
            }
            None => {
                let window;
                (catalog, line, window) = step.window_of_client(catalog, features.as_ref(), by_actor.is_some()).await;
                window
            }
        };
        if let Some(line) = line.filter(|_| fork.is_none()) {
            harness_context::set_tool_surface_line(&mut request.system_layers, &line);
        }
        Ok(Self { endpoint, token, workspace, catalog, features, window, window_catalog, team: step.team() })
    }

    /// How the bridge reaches these tools, and where it asks for new inputs at a tool boundary.
    fn access(
        &self,
        step: &Step,
        claude: &ClaudeBridge,
        input_control: Arc<TurnInputControl>,
        news: Option<Arc<TeamNews>>,
        cancel: &CancellationToken,
    ) -> StepResult<(ClaudeMcpSessionEnv, Option<String>)> {
        let bridge_mcp = Arc::clone(&step.plan.bridge_mcp);
        let child = step.child.as_ref().and_then(|child| child.claude.as_ref());
        let interactive = step.plan.channel == ChannelKind::ClaudeInteractive;
        // A managed child needs the same short-lived call identity as its parent, so that an Ultra lead that waits for
        // a member can attach again after a hot switch. It still has no input boundary of its own.
        let managed_child = child.is_some() && claude.supports_hot_attach() && bridge_mcp.hot_managed_callbacks();
        let scope = if interactive || (step.child.is_some() && !managed_child) {
            None
        } else {
            let secret = auth::random_secret()
                .map_err(|_| ProviderError::Protocol { message: "could not create Claude run credential".into() })?;
            Some((secret, input_control))
        };
        let base = self.endpoint.strip_suffix("/mcp/tool").filter(|_| scope.is_some() && step.child.is_none());
        let input_boundary = base.map(|base| format!("{base}/mcp/input-boundary"));

        let forked = child.is_some_and(|child| child.fork_catalog.is_some());
        let readonly = child.is_some_and(|child| child.readonly && !forked);
        let (sid, run, cancel, window) =
            (step.ids.session.clone(), step.ids.run.clone(), cancel.clone(), self.window.clone());
        let env = ClaudeMcpSessionEnv {
            readonly,
            allow_session_logs: readonly,
            disable_subagent: child.is_some() && !forked && !self.team.lead,
            disable_browser: child.is_some_and(|child| !child.parent_browser_enabled || readonly),
            catalog_id: Some(self.catalog.id.clone()),
            catalog_tools: self
                .catalog
                .tools
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect(),
            endpoint: self.endpoint.clone(),
            token: scope.as_ref().map_or_else(|| self.token.clone(), |(secret, _)| secret.clone()),
            tool_activity: bridge_mcp.tool_activity(&sid),
            on_turn_tool_cancel: Some(Arc::new(move |tool_cancel| {
                bridge_mcp.bind_bridge_turn(&sid, run.clone(), &cancel, tool_cancel, scope.clone());
                bridge_mcp.set_bridge_window(&sid, window.clone());
                bridge_mcp.set_team_news(&sid, news.clone());
            })),
        };
        Ok((env, input_boundary))
    }
}

/// The course this turn takes with the native conversation of the session.
struct Course {
    conversation: Conversation,
    /// The old native conversation is closed; this turn opens a new one.
    reset: bool,
    /// Go back to this message of the native conversation first, and add this text there.
    rewind: Option<(String, String)>,
    /// The first message that the native conversation has not seen.
    first_unseen: Option<usize>,
}

impl Course {
    /// The native conversation this turn goes on with.
    fn resumed(&self) -> Option<&str> {
        self.conversation.resume_ref.as_deref().filter(|_| !self.reset)
    }

    async fn settle(
        step: &Step,
        claude: &ClaudeBridge,
        request: &mut PreparedRequest,
        unread: Option<usize>,
        workspace: &Path,
    ) -> StepResult<Self> {
        let (plan, sid) = (&step.plan, &step.ids.session);
        let mut prompt = native_user_text(&request.messages);
        let resume_ref = step.load_resume_ref()?;
        let activation = step.load_activation()?;
        let mut reset = false;
        let mut rewind = None;
        let mut handed_over: &[Message] = &[];
        if let Some((_, spec)) = &activation {
            handed_over = &spec.active_messages;
            let goes_back =
                matches!(spec.reason, ContextActivationReason::Revert | ContextActivationReason::RewindSquash);
            if !goes_back || !claude.capabilities().rewind_available {
                claude.close_session(sid);
                reset = true;
                request.system_layers.push(conversation_text(spec.active_messages.iter(), step.context_window()));
                step.warn(json!({"code":"BACKEND_CONTEXT_RESET","message":"A new Claude session starts with the context so far (no rewind possible, or a new window)"})).await;
            } else {
                match prepare_rewind(step, claude, spec, resume_ref.as_deref(), workspace) {
                    Ok(prepared) => rewind = Some(prepared),
                    Err(reason) => {
                        // Only an accepted activation is recovered like this; the RPC still checks its anchor.
                        claude.close_session(sid);
                        reset = true;
                        let earlier = conversation_text(spec.active_messages.iter(), step.context_window());
                        prompt = format!("[Rewind-Squash Summary]\n{earlier}\n\n{prompt}");
                        step.warn(json!({"code":"REWIND_RECOVERED","message":format!("A new Claude session starts with the folded context: {reason}"),"reason":reason})).await;
                    }
                }
            }
        }

        // A native resume carries the thinking and the signatures of the previous model. Never reuse it for another.
        let recorded = match step.store() {
            Some(store) => checkpoints::native_model(store, sid).map_err(checkpoints::store_error)?,
            None => None,
        };
        let claimed = recorded.as_ref() == Some(&request.model_id);
        let previous = recorded.or_else(|| last_model(request));
        let switched = previous.is_some_and(|previous| previous != request.model_id);
        if switched {
            claude.close_session(sid);
            reset = true;
            // The dropped rewind was going to carry the accepted context.
            if rewind.take().is_some() {
                handed_over = &[];
            }
        }
        // Earlier turns travel as ordinary prompt text, not as a system layer: the system prefix stays stable, and
        // they become normal, cacheable history of the session.
        let continues = !reset && (resume_ref.is_some() || claude.claude_session_id(sid).is_some());
        // A step that was cut without a word leaves no answer between the messages of the user.
        if let Some(from) = unread.filter(|_| continues) {
            prompt = native_user_text(&request.messages[from..]);
        }
        let goes_on = claude.claude_session_id(sid).or_else(|| resume_ref.clone()).filter(|_| continues);
        let rule = step.tell_rule(&mut prompt, goes_on, rewind.is_some())?;
        let handed_over = activation.is_some().then_some(handed_over);
        let (first_unseen, unseen) =
            unseen_history(&request.messages, handed_over, continues, &plan.entry.kind, step.context_window());
        prompt = with_unseen_history(prompt, &unseen);
        // An activation was reported above; this notice is about other models.
        if switched || (activation.is_none() && !unseen.is_empty()) {
            note_context_rebuilt(&plan.dispatcher, sid, &step.ids.run, continues).await;
        }
        if let Some(store) = step.store().filter(|_| !claimed) {
            checkpoints::claim_native_model(store, &plan.entry.kind, sid, &request.model_id, switched)
                .await
                .map_err(checkpoints::store_error)?;
        }
        if !reset {
            keep_opening_prompt(step, claude, request, resume_ref.as_deref())?;
        }
        let activation = activation.map(|(seq, _)| seq);
        Ok(Self { conversation: Conversation { prompt, resume_ref, activation, rule }, reset, rewind, first_unseen })
    }
}

/// The model that wrote the last answer of this provider.
fn last_model(request: &PreparedRequest) -> Option<String> {
    request.messages.iter().rev().find_map(|m| match &m.source {
        Provenance::Model { provider_id, model_id, .. } if provider_id == &request.provider_id => {
            Some(model_id.clone())
        }
        _ => None,
    })
}

/// The message to go back to and the text to add there, or why this native conversation cannot go back.
fn prepare_rewind(
    step: &Step,
    claude: &ClaudeBridge,
    spec: &ContextSpecPayload,
    resume_ref: Option<&str>,
    workspace: &Path,
) -> std::result::Result<(String, String), String> {
    let sid = &step.ids.session;
    let checkpoint = spec.rewound_to_checkpoint_id.as_ref().zip(step.store());
    let (anchor, cut) = checkpoint
        .and_then(|(checkpoint, store)| checkpoint_native_ref(store, sid, checkpoint.as_str()))
        .ok_or("no deliverable sealed native checkpoint")?;
    let native = resume_ref.ok_or("no persisted native Claude session")?;
    if claude.claude_session_id(sid).is_some_and(|live| live != native) {
        return Err("the live and persisted native Claude sessions differ".to_owned());
    }
    claude.validate_transcript_rewind(native, workspace, &anchor).map_err(|error| error.to_string())?;
    let added = spec.active_messages.iter().filter(|m| m.role == Role::System || m.seq > cut);
    Ok((anchor, added.map(message_text).collect::<Vec<_>>().join("\n")))
}

/// The server's handoff packet already carries the newly assembled tower,
/// ledger, and history lookup. Only remove the host-assembled L3 slot, never
/// parse a flattened/inherited prompt or discard additional standing layers.
fn handoff_system_prompt(layers: &[String]) -> Option<String> {
    if !layers.first()?.starts_with("[Layer 1: ") || !layers.get(1)?.starts_with("[Layer 2: ") {
        return None;
    }
    let mut standing = layers.to_vec();
    if standing.get(2).is_some_and(|layer| harness_context::skeletal_tower::is_tower(layer)) {
        standing.remove(2);
    }
    Some(standing.join("\n\n"))
}

/// A window that was handed over keeps the system prompt it was opened with, whatever Harness would write now.
fn keep_opening_prompt(
    step: &Step,
    claude: &ClaudeBridge,
    request: &mut PreparedRequest,
    resume_ref: Option<&str>,
) -> StepResult<()> {
    let (Some(store), Some(native_ref)) = (step.store(), resume_ref) else {
        return Ok(());
    };
    let sid = &step.ids.session;
    if claude.claude_session_id(sid).is_some_and(|live| live != native_ref) {
        return Ok(());
    }
    let opened = checkpoints::load_claude_resume_system_prompt(store, &step.plan.entry.kind, sid, native_ref)
        .map_err(checkpoints::store_error)?;
    if let Some(prompt) = opened {
        request.system_layers = vec![prompt];
        if step.child.is_none() {
            place_ultra_rules(request, step.ultra_root);
        }
    }
    Ok(())
}

async fn turn_options(
    step: &Step,
    claude: &ClaudeBridge,
    request: &PreparedRequest,
    tools: &TurnTools,
    (mcp_env, input_boundary_endpoint): (ClaudeMcpSessionEnv, Option<String>),
    course: &Course,
) -> StepResult<ClaudeTurnOptions> {
    let (plan, sid) = (&step.plan, &step.ids.session);
    let child = step.child.as_ref().and_then(|child| child.claude.as_ref());
    let mut options = ClaudeTurnOptions::with_thinking(request.thinking);
    options.poll_quota = step.store().is_some_and(|store| turn_quota::enabled(store, Some(sid)));
    options.effort_levels = plan
        .cap_table
        .resolve(&plan.entry.id, &plan.entry.kind, &plan.expanded_model)
        .map(|model| model.supported_thinking_levels.clone());
    options.capture_cache_baseline = plan.keeper_policy.enabled && plan.keeper_policy.blocked_reason.is_none();
    options.cache_ttl_secs = Some(plan.keeper_policy.ttl_secs).filter(|ttl| matches!(ttl, 300 | 3600));
    let unseen = &request.messages[course.first_unseen.unwrap_or(0)..];
    let images = native_user_prompt(step.store(), unseen, course.first_unseen.is_some())?;
    if plan.channel.image_delivery() == ImageDelivery::Everywhere {
        options.image_content = images;
    } else if !images.is_empty() {
        step.warn(json!({"code":"CLAUDE_IMAGES_SKIPPED", "message":"The images were not sent: the command line of Claude takes none"})).await;
    }
    // Idle transcript stripping must not rewrite a window owned by handoff or squash.
    options.enable_thinking_tail_strip = tools.features.as_ref().map(|features| {
        features.enable_thinking_tail_strip && !features.enable_skeletal_handoff && !features.enable_rewind_squash
    });

    let live = claude.claude_session_id(sid);
    let native = live.as_deref().or(course.resumed()).filter(|_| !course.reset && course.rewind.is_none());
    let own_window = tools.window.as_ref().filter(|_| tools.window_catalog.is_some());
    // Never fall back to sending a safety retry in the blocked native window.
    if plan.safety_switch && (own_window.is_none() || native.is_none()) {
        return Err(ProviderError::Protocol {
            message: "No new window can be opened after the safety block; it is not tried again".into(),
        });
    }
    if let Some(window) = own_window {
        let mut handoff = window.bridge_options(&tools.endpoint, native).await;
        if plan.safety_switch {
            handoff["safety_switch"] = json!(true);
        }
        if step.program_pictures {
            handoff["draw_programs"] = json!(true);
        }
        options.context_handoff = Some(ClaudeContextHandoff(handoff));
    }
    options.input_boundary_endpoint = input_boundary_endpoint;
    options.team_updates_endpoint = (plan.channel == ChannelKind::ClaudeSdk && tools.team.joined())
        .then(|| tools.endpoint.replace("/mcp/tool", "/mcp/team-updates"));
    options.team_resume = child.is_some_and(|child| child.team_resume);
    options.team_root = tools.team.root;
    if let Some((anchor, added)) = &course.rewind {
        options.resume_session_at = Some(anchor.clone());
        options.system_squash = Some(added.clone());
    }
    options.mcp_env = Some(mcp_env);
    options.restore_session_id = course.resumed().map(str::to_owned);
    Ok(options)
}

#[cfg(test)]
mod handoff_system_tests {
    use super::handoff_system_prompt;

    #[test]
    fn fresh_candidate_replaces_only_structured_tower() {
        let layers = [
            "[Layer 1: rules]\nkeep",
            "[Layer 2: project]\n[L3.1 example inside project instructions]",
            "[L3.1 old tower]\nOLD_HISTORY",
            "Extra standing rules",
        ]
        .map(str::to_owned);
        assert_eq!(
            handoff_system_prompt(&layers).unwrap(),
            [&layers[0], &layers[1], &layers[3]].map(String::as_str).join("\n\n")
        );
        assert!(handoff_system_prompt(&[layers.join("\n\n")]).is_none());
        assert_eq!(
            handoff_system_prompt(&[layers[0].clone(), layers[1].clone(), layers[3].clone()]).unwrap(),
            [&layers[0], &layers[1], &layers[3]].map(String::as_str).join("\n\n")
        );
    }
}
