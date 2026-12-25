//! AGY through its own command line tool. The tool keeps the conversation; it cannot be rewound, so every change of the
//! context or of the route opens a new one.

use super::*;
use crate::bridge_mcp::{team::TeamNews, CatalogOptions};
use harness_providers::tool_activity::ToolActivity;

pub(super) async fn start(
    mut step: Step,
    mut request: PreparedRequest,
    dispatch: Option<Arc<harness_runtime::StepDispatch>>,
    input_control: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
) -> StepResult<ModelStream> {
    step.identity.route = "agy_native".to_owned();
    let cancel = cancel.child_token();
    // Each turn passes the level-expanded model ID; resumed conversations honor it (verified 2026-11-18).
    request.model_id = step.plan.expanded_model.clone();
    if request.messages.iter().flat_map(|m| &m.blocks).any(|b| matches!(b, Block::Image { .. })) {
        step.warn(json!({"code":"AGY_IMAGES_SKIPPED", "message":"图片未送达：AGY 已跳过图片以保护本地会话上限 / Images skipped to protect AGY local data limit"})).await;
    }
    let agy = step
        .plan
        .agy_bridge
        .clone()
        .ok_or_else(|| ProviderError::CapabilityUnsupported { capability: "agy_bridge".to_owned() })?;
    let sid = step.ids.session.clone();
    let features = step.store().and_then(|store| session_features(store, &sid).ok().flatten()).unwrap_or_default();
    let news = team_news(&step, &mut request)?;
    let turn = Turn { input_control: input_control.clone(), news: news.clone(), cancel: cancel.clone() };
    let (mcp_env, workspace) = pin_tools(&step, &mut request, &features, turn).await?;
    let activity = mcp_env.tool_activity.clone();
    let conversation = go_on(&step, &agy, &mut request).await?;

    let resident = features.agy_resident;
    eprintln!(
        "[agy] session={sid} run={} step={} model={} route=agy_native resident={resident}",
        step.ids.run, step.ids.step, request.model_id
    );
    if !resident || !agy.has_resident_process(&sid) {
        step.warn(json!({"code":"AGY_STARTING","message":"AGY 回合已提交；启动或输出超时将失败，可重试 / AGY request submitted; bounded startup and output waits"})).await;
    }
    // The prompt of this turn holds the inputs of a child; no other turn has any, see `Step::place_inputs`.
    if let Some(dispatch) = dispatch.filter(|_| step.child.is_some()) {
        dispatch.begin()?;
    }
    let begins = step.reads(&request.messages);
    let events = agy
        .run_turn_with_options(
            &sid,
            &step.ids.run,
            &request.model_id,
            workspace.to_string_lossy().into_owned(),
            request.system_layers,
            &conversation.prompt,
            harness_providers::AgyTurnOptions { mcp_env: Some(mcp_env), resident },
            cancel.clone(),
        )
        .await?;
    let events = end_for_input(events, input_control, activity, cancel, begins);
    let events = confirm_news(events, news);
    let resume_ref_of: backend_streams::ResumeRefOf =
        Arc::new(|raw: &str| Some(raw.trim().to_owned()).filter(|s| !s.is_empty()));
    let answer = step.cli_events(events, conversation.resume_ref, resume_ref_of, conversation.activation);
    Ok(step.into_events(answer))
}

/// Ends the turn of the tool between two tool calls when the next step has an input for the model: the tool reads its
/// prompt only once, at the start. Calls `begins` when the model begins to answer: until then, the conversation may not
/// hold the prompt.
fn end_for_input(
    events: BackendStream,
    input_control: Arc<harness_runtime::TurnInputControl>,
    activity: ToolActivity,
    cancel: CancellationToken,
    begins: impl FnOnce() + Send + 'static,
) -> BackendStream {
    let state = (events, input_control, activity, cancel, Some(begins));
    Box::pin(futures_util::stream::unfold(state, |(mut events, control, activity, cancel, mut begins)| async move {
        loop {
            let between_tools = async {
                control.step_has_to_end().await;
                activity.wait_inactive().await;
            };
            tokio::select! {
                event = events.next() => {
                    let event = event?;
                    let answers = matches!(&event, Ok(BackendEvent::Model(event))
                        if !matches!(event, ModelEvent::NativeItemCaptured { .. }));
                    if let Some(begins) = begins.take_if(|_| answers) {
                        begins();
                    }
                    return Some((event, (events, control, activity, cancel, begins)));
                }
                () = between_tools, if begins.is_none() && !cancel.is_cancelled() => cancel.cancel(),
            }
        }
    }))
}

/// Puts what the others of its Ultra team left for this session into the prompt. What they leave during the step goes out
/// with the results of its tool calls.
fn team_news(step: &Step, request: &mut PreparedRequest) -> StepResult<Option<Arc<TeamNews>>> {
    let in_prompt = native_api::team_offer(step, request)?.map(|(through, _)| through);
    let member = step.child.as_ref().is_some_and(|child| child.native_team);
    let store = step.store().filter(|_| step.ultra_root || member);
    Ok(store.map(|store| Arc::new(TeamNews::new(store.clone(), step.ids.session.clone(), in_prompt))))
}

/// Notes which news the model has read: a request that ends has read its prompt and every result before it.
fn confirm_news(events: BackendStream, news: Option<Arc<TeamNews>>) -> BackendStream {
    let Some(news) = news else { return events };
    Box::pin(events.then(move |event| {
        let news = Arc::clone(&news);
        async move {
            match &event {
                Ok(BackendEvent::Model(ModelEvent::PartialUsage { .. })) => news.request_ended(false).await,
                Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop" => {
                    news.request_ended(true).await;
                }
                _ => {}
            }
            event
        }
    }))
}

/// What the calls of a turn need besides their tools.
struct Turn {
    input_control: Arc<harness_runtime::TurnInputControl>,
    news: Option<Arc<TeamNews>>,
    cancel: CancellationToken,
}

/// The tools of this turn as the MCP server of the tool offers them, and the workspace they work in.
async fn pin_tools(
    step: &Step,
    request: &mut PreparedRequest,
    features: &HarnessFeatures,
    turn: Turn,
) -> StepResult<(AgyMcpSessionEnv, PathBuf)> {
    let protocol_error = |message| ProviderError::Protocol { message };
    let (sid, run, bridge_mcp) = (step.ids.session.clone(), step.ids.run.clone(), Arc::clone(&step.plan.bridge_mcp));
    let (endpoint, token, workspace) = bridge_mcp.session_env(&sid).map_err(protocol_error)?;
    join_team(step);
    // A child has only the tools of its own list.
    let root = step.child.is_none();
    let options = CatalogOptions { effort: root, jobs: root, child_budget: root, claude_sdk: false };
    let catalog = bridge_mcp.pin_catalog(&sid, &request.tools_schema, options).map_err(protocol_error)?;
    let (catalog, line, window) = step.window_of_client(catalog, Some(features)).await;
    if let Some(line) = line {
        harness_context::set_tool_surface_line(&mut request.system_layers, &line);
    }
    let env = AgyMcpSessionEnv {
        catalog_id: Some(catalog.id),
        tool_definitions: catalog.tools,
        signatures_only: !step.describes_tools(),
        endpoint,
        token,
        tool_cancel: None,
        tool_activity: bridge_mcp.tool_activity(&sid),
        on_turn_tool_cancel: Some(Arc::new(move |tool_cancel| {
            let control = Some(turn.input_control.clone());
            bridge_mcp.set_bridge_turn(&sid, run.clone(), &turn.cancel, tool_cancel, control);
            bridge_mcp.set_bridge_window(&sid, window.clone());
            bridge_mcp.set_team_news(&sid, turn.news.clone());
        })),
    };
    Ok((env, workspace))
}

/// Gives the root and the members of an Ultra team its tools, before the catalog of the step is made.
fn join_team(step: &Step) {
    let (sid, bridge_mcp) = (&step.ids.session, &step.plan.bridge_mcp);
    let root = step.ultra_root;
    let member = step.child.as_ref().is_some_and(|child| child.native_team);
    let lead = step.child.as_ref().is_some_and(|child| child.team_lead);
    bridge_mcp
        .update_access(sid, |access| (access.team_root, access.team_child, access.team_lead) = (root, member, lead));
    if root || member {
        bridge_mcp.set_team_dispatcher(sid, &step.plan.dispatcher);
    }
}

/// Goes on with the conversation of the session, or opens a new one that gets the earlier turns as text.
async fn go_on(step: &Step, agy: &AgyBridge, request: &mut PreparedRequest) -> StepResult<Conversation> {
    let (sid, run) = (&step.ids.session, &step.ids.run);
    let mut prompt = native_user_text(&request.messages);
    let last_route = load_agy_last_route(step.store(), sid, &request.messages).map_err(checkpoints::store_error)?;
    let from_gateway = last_route.route == Some("agy_gateway");
    let mut resume_ref = step.load_resume_ref()?;
    if from_gateway {
        agy.close_session(sid);
        if let Some(store) = step.store() {
            checkpoints::clear_backend_resume(store, &step.plan.entry.kind, sid).await;
        }
        resume_ref = None;
        let summary = summarize_gateway_history_for_native_switch(&request.messages);
        if !summary.is_empty() {
            prompt = format!("[AGY Gateway Route-Switch Summary]\n{summary}\n\n{prompt}");
        }
        eprintln!(
            "warning: [agy] route_switch session={sid} run={run} direction=on_to_off: opened new CLI conversation with bounded gateway summary ({} chars)",
            summary.len()
        );
        step.warn(json!({
            "code": "AGY_ROUTE_SWITCH",
            "direction": "on_to_off",
            "message": "AGY 路由切换（网关→原生）：已新建 CLI 会话并附带网关阶段对话摘要 / Switched back to native AGY CLI; started new conversation with gateway summary"
        })).await;
    }
    last_route.persist(step.store(), sid, "agy_native").await;
    step.remember_parent(request, Some("agy_channel_unsupported"), None);

    let activation = step.load_activation()?;
    if let Some((_, spec)) = &activation {
        agy.close_session(sid);
        request.system_layers.push(conversation_text(spec.active_messages.iter(), step.context_window()));
        step.warn(json!({"code":"AGY_HANDOFF_REBUILD","message":"AGY 不支持闪回：新建 conversation 并带上下文前缀 / AGY rebuilds a new conversation with context prefix"})).await;
    }
    // The summary of the gateway turns already covers every earlier turn.
    if !from_gateway {
        let continues = activation.is_none() && (resume_ref.is_some() || agy.session_conversation_id(sid).is_some());
        let handed_over = activation.as_ref().map(|(_, spec)| spec.active_messages.as_slice());
        // A step that was cut without a word leaves no answer between the messages of the user.
        if let Some(new) = step.unread_text(&request.messages).filter(|_| continues) {
            prompt = new;
        }
        let kind = &step.plan.entry.kind;
        let (_, unseen) = unseen_history(&request.messages, handed_over, continues, kind, step.context_window());
        if !unseen.is_empty() {
            prompt = with_unseen_history(prompt, &unseen);
            if activation.is_none() {
                note_context_rebuilt(&step.plan.dispatcher, sid, run, continues).await;
            }
        }
    }
    // A change of the context opens a new conversation, so nobody expects the old one.
    let resume_ref = resume_ref.filter(|_| activation.is_none());
    if let Some(stored) = &resume_ref {
        if !agy.restore_conversation(sid, stored) {
            step.warn(json!({
                "message": format!("AGY_RESUME_IGNORED: 内存中已有另一个 AGY conversation，本回合沿用内存值而非持久化值 {stored}"),
                "persisted_session_ref": stored,
            })).await;
        }
    }
    Ok(Conversation { prompt, resume_ref, activation: activation.map(|(seq, _)| seq) })
}
