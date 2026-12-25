//! AGY through its own command line tool. The tool keeps the conversation; it cannot be rewound, so every change of the
//! context or of the route opens a new one.

use super::*;
use crate::bridge_mcp::{team::TeamNews, CatalogOptions};
use rule::confirm_rule;
use team::confirm_news;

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
        step.warn(json!({"code":"AGY_IMAGES_SKIPPED", "message":"The images were not sent: AGY skipped them because of the size limit of its local session"})).await;
    }
    let agy = step
        .plan
        .agy_bridge
        .clone()
        .ok_or_else(|| ProviderError::CapabilityUnsupported { capability: "agy_bridge".to_owned() })?;
    let sid = step.ids.session.clone();
    let features = step.store().and_then(|store| session_features(store, &sid).ok().flatten()).unwrap_or_default();
    let (begins, unread) = (step.reads(&request.messages), step.unread_from(&request.messages));
    let news = step.team_news(&mut request)?;
    let turn = Turn { input_control: input_control.clone(), news: news.clone(), cancel: cancel.clone() };
    let (mcp_env, workspace) = pin_tools(&step, &mut request, &features, turn).await?;
    let activity = mcp_env.tool_activity.clone();
    let conversation = go_on(&step, &agy, &mut request, unread).await?;

    let resident = features.agy_resident;
    eprintln!(
        "[agy] session={sid} run={} step={} model={} route=agy_native resident={resident}",
        step.ids.run, step.ids.step, request.model_id
    );
    if !resident || !agy.has_resident_process(&sid) {
        step.warn(json!({"code":"AGY_STARTING","message":"The turn was handed to AGY; if it does not start or answer in time it fails and can be tried again"})).await;
    }
    step.begin_inputs(dispatch.as_deref())?;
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
    let events = confirm_rule(events, conversation.rule, move || agy.session_conversation_id(&sid));
    let resume_ref_of: backend_streams::ResumeRefOf =
        Arc::new(|raw: &str| Some(raw.trim().to_owned()).filter(|s| !s.is_empty()));
    let answer = step.cli_events(events, conversation.resume_ref, resume_ref_of, conversation.activation);
    Ok(step.into_events(answer))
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
    // A child has only the tools of its own list.
    let root = step.child.is_none();
    let options = CatalogOptions { effort: root, jobs: root, child_budget: root };
    let catalog = bridge_mcp.pin_catalog(&sid, &request.tools_schema, options).map_err(protocol_error)?;
    let in_turn = features.changes_window_in_turn();
    let (catalog, line, window) = step.window_of_client(catalog, Some(features), in_turn).await;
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

/// Goes on with the conversation of the session, or opens a new one that gets the earlier turns as text.
async fn go_on(
    step: &Step,
    agy: &AgyBridge,
    request: &mut PreparedRequest,
    unread: Option<usize>,
) -> StepResult<Conversation> {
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
        eprintln!(
            "warning: [agy] route_switch session={sid} run={run} direction=on_to_off: opened a new CLI conversation"
        );
        step.warn(json!({
            "code": "AGY_ROUTE_SWITCH",
            "direction": "on_to_off",
            "message": "Switched from the AGY gateway to the AGY CLI: a new conversation starts with the earlier turns as text"
        })).await;
    }
    last_route.persist(step.store(), sid, "agy_native").await;
    step.remember_parent(request, Some("agy_channel_unsupported"), None);

    let activation = step.load_activation()?;
    if let Some((_, spec)) = &activation {
        agy.close_session(sid);
        request.system_layers.push(conversation_text(spec.active_messages.iter(), step.context_window()));
        step.warn(json!({"code":"AGY_HANDOFF_REBUILD","message":"AGY cannot rewind: a new conversation starts with the context so far"})).await;
    }
    // The gateway answers under the same name, so its turns do not show that the CLI missed them.
    let continues =
        !from_gateway && activation.is_none() && (resume_ref.is_some() || agy.session_conversation_id(sid).is_some());
    let handed_over = activation.as_ref().map(|(_, spec)| spec.active_messages.as_slice());
    // A step that was cut without a word leaves no answer between the messages of the user.
    if let Some(from) = unread.filter(|_| continues) {
        prompt = native_user_text(&request.messages[from..]);
    }
    let goes_on = agy.session_conversation_id(sid).or_else(|| resume_ref.clone()).filter(|_| continues);
    let rule = step.tell_rule(&mut prompt, goes_on, false)?;
    let kind = &step.plan.entry.kind;
    let (_, unseen) = unseen_history(&request.messages, handed_over, continues, kind, step.context_window());
    prompt = with_unseen_history(prompt, &unseen);
    // An activation and a change of the route were reported above; this notice is about other models.
    if activation.is_none() && !from_gateway && !unseen.is_empty() {
        note_context_rebuilt(&step.plan.dispatcher, sid, run, continues).await;
    }
    // A change of the context opens a new conversation, so nobody expects the old one.
    let resume_ref = resume_ref.filter(|_| activation.is_none());
    if let Some(stored) = &resume_ref {
        if !agy.restore_conversation(sid, stored) {
            step.warn(json!({
                "message": format!("AGY_RESUME_IGNORED: another AGY conversation is in memory; this turn uses it, not the stored one {stored}"),
                "persisted_session_ref": stored,
            })).await;
        }
    }
    Ok(Conversation { prompt, resume_ref, activation: activation.map(|(seq, _)| seq), rule })
}
