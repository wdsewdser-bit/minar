//! AGY through its own command line tool. The tool keeps the conversation; it cannot be rewound, so every change of the
//! context or of the route opens a new one.

use super::*;
use crate::bridge_mcp::{window::WindowTurn, CatalogOptions};

/// What a new conversation offers its model. A conversation keeps the revision it was opened with, because a change costs
/// the cache of every request so far. The revisions, each with everything of the one before:
/// 0: the tools as older versions opened a conversation; they recorded no revision.
/// 1: `context` opens a new window before the turn is over.
const TOOL_SURFACE: u64 = 1;

pub(super) async fn start(
    mut step: Step,
    mut request: PreparedRequest,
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
    let found = Found::of(&step, &agy, &request)?;
    let surface = tool_surface(&step, found.continues).await;
    let in_turn = (surface >= 1).then_some(&features);
    let (mcp_env, workspace) = pin_tools(&step, &mut request, in_turn, input_control, cancel.clone())?;
    let conversation = go_on(&step, &agy, &mut request, found).await?;

    let resident = features.agy_resident;
    eprintln!(
        "[agy] session={sid} run={} step={} model={} route=agy_native resident={resident}",
        step.ids.run, step.ids.step, request.model_id
    );
    if !resident || !agy.has_resident_process(&sid) {
        step.warn(json!({"code":"AGY_STARTING","message":"AGY 回合已提交；启动或输出超时将失败，可重试 / AGY request submitted; bounded startup and output waits"})).await;
    }
    let events = agy
        .run_turn_with_options(
            &sid,
            &step.ids.run,
            &request.model_id,
            workspace.to_string_lossy().into_owned(),
            request.system_layers,
            &conversation.prompt,
            harness_providers::AgyTurnOptions { mcp_env: Some(mcp_env), resident },
            cancel,
        )
        .await?;
    let resume_ref_of: backend_streams::ResumeRefOf =
        Arc::new(|raw: &str| Some(raw.trim().to_owned()).filter(|s| !s.is_empty()));
    let answer = step.cli_events(events, conversation.resume_ref, resume_ref_of, conversation.activation);
    Ok(step.into_events(answer))
}

/// What the step finds of the conversation that the tool keeps for the session.
struct Found {
    last_route: agy_route::LastAgyRoute,
    resume_ref: Option<String>,
    /// The accepted change of the context that the tool was not told about yet.
    activation: Option<(u64, harness_runtime::ContextSpecPayload)>,
    /// The step goes on with that conversation. Otherwise it opens a new one.
    continues: bool,
}

impl Found {
    fn of(step: &Step, agy: &AgyBridge, request: &PreparedRequest) -> StepResult<Self> {
        let sid = &step.ids.session;
        let last_route = load_agy_last_route(step.store(), sid, &request.messages).map_err(checkpoints::store_error)?;
        let native = last_route.route != Some("agy_gateway");
        let resume_ref = step.load_resume_ref()?.filter(|_| native);
        let activation = step.load_activation()?;
        let known = resume_ref.is_some() || agy.session_conversation_id(sid).is_some();
        Ok(Self { continues: native && known && activation.is_none(), last_route, resume_ref, activation })
    }
}

/// The revision of the tools that this conversation was opened with, or is opened with now.
async fn tool_surface(step: &Step, continues: bool) -> u64 {
    let Some(store) = step.store() else { return 0 };
    let key = format!("agy_tool_surface:{}", step.ids.session);
    if continues {
        return store.read_with(|c| harness_store::meta::get(c, &key)).ok().flatten().unwrap_or(0);
    }
    let saved = persistence::write_in_order(store, move |tx| harness_store::meta::set(tx, &key, &TOOL_SURFACE)).await;
    if let Err(error) = saved {
        eprintln!("could not record the tools of the conversation of session {}: {error}", step.ids.session);
        return 0;
    }
    TOOL_SURFACE
}

/// The tools of this turn as the MCP server of the tool offers them, and the workspace they work in.
fn pin_tools(
    step: &Step,
    request: &mut PreparedRequest,
    in_turn: Option<&HarnessFeatures>,
    input_control: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
) -> StepResult<(AgyMcpSessionEnv, PathBuf)> {
    let protocol_error = |message| ProviderError::Protocol { message };
    let (sid, run, bridge_mcp) = (step.ids.session.clone(), step.ids.run.clone(), Arc::clone(&step.plan.bridge_mcp));
    let (endpoint, token, workspace) = bridge_mcp.session_env(&sid).map_err(protocol_error)?;
    let options = CatalogOptions { effort: true, jobs: true, claude_sdk: false };
    let catalog = bridge_mcp.pin_catalog(&sid, &request.tools_schema, options).map_err(protocol_error)?;
    let (catalog, window) = match step.store() {
        Some(store) => {
            let (store, dispatcher) = (store.clone(), step.plan.dispatcher.clone());
            let notes = machine_mistake_notes_enabled(&store);
            let limit = step.context_window();
            let turn = WindowTurn::automatic(String::new(), sid.clone(), run.clone(), store, dispatcher, limit);
            bridge_mcp.bind_agy_window(&sid, catalog, turn.with_mistake_trial(notes), in_turn)
        }
        None => (catalog, None),
    };
    harness_context::apply_bridge_tool_surface(&mut request.system_layers, &catalog.tools);
    let env = AgyMcpSessionEnv {
        catalog_id: Some(catalog.id),
        tool_definitions: catalog.tools,
        endpoint,
        token,
        tool_cancel: None,
        tool_activity: bridge_mcp.tool_activity(&sid),
        on_turn_tool_cancel: Some(Arc::new(move |tool_cancel| {
            let control = Some(input_control.clone());
            bridge_mcp.set_bridge_turn(&sid, run.clone(), &cancel, tool_cancel, control);
            bridge_mcp.set_bridge_window(&sid, window.clone());
        })),
    };
    Ok((env, workspace))
}

/// Goes on with the conversation of the session, or opens a new one that gets the earlier turns as text.
async fn go_on(step: &Step, agy: &AgyBridge, request: &mut PreparedRequest, found: Found) -> StepResult<Conversation> {
    let (sid, run) = (&step.ids.session, &step.ids.run);
    let mut prompt = native_user_text(&request.messages);
    let Found { last_route, resume_ref, activation, continues } = found;
    let from_gateway = last_route.route == Some("agy_gateway");
    if from_gateway {
        agy.close_session(sid);
        if let Some(store) = step.store() {
            checkpoints::clear_backend_resume(store, &step.plan.entry.kind, sid).await;
        }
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

    if let Some((_, spec)) = &activation {
        agy.close_session(sid);
        request.system_layers.push(conversation_text(spec.active_messages.iter(), step.context_window()));
        step.warn(json!({"code":"AGY_HANDOFF_REBUILD","message":"AGY 不支持闪回：新建 conversation 并带上下文前缀 / AGY rebuilds a new conversation with context prefix"})).await;
    }
    // The summary of the gateway turns already covers every earlier turn.
    if !from_gateway {
        let handed_over = activation.as_ref().map(|(_, spec)| spec.active_messages.as_slice());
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
