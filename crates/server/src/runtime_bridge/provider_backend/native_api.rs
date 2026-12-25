//! A step over the HTTP API of its provider: Messages, Responses, chat completions or the ChatGPT subscription.

use super::*;

pub(super) async fn start(
    mut step: Step,
    mut request: PreparedRequest,
    mut stable_prefix: Option<StableDeveloperPrefix>,
    dispatch: Option<Arc<harness_runtime::StepDispatch>>,
    input_control: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
) -> StepResult<ModelStream> {
    let sid = step.ids.session.clone();
    let provider = step.plan.entry.provider.clone().ok_or_else(|| ProviderError::AuthRequired {
        message: format!("API key missing for provider {}", step.plan.entry.id),
    })?;
    let team_note = join_team(&step, &mut request, &mut stable_prefix)?;
    step.remember_parent(&request, None, None);
    let constrained = attach_constraint(&mut step, &mut request)?;
    request.model_id = step.plan.expanded_model.clone();
    let plan = &step.plan;
    let mut wire = match (plan.entry.kind.as_str(), stable_prefix) {
        ("responses", Some(prefix)) => {
            provider.prepare_with_stable_developer_prefix(request, &plan.cap_table, &prefix)?
        }
        _ => provider.prepare_with_capability_table(request, &plan.cap_table)?,
    };
    let prompt = harness_providers::wire_system_prompt(&wire.payload);
    crate::cache_keepalive::set_wire_ttl(&plan.entry.kind, &mut wire.payload, plan.keeper_policy.ttl_secs);
    if wire.payload.get("max_output_tokens").is_some() {
        wire.payload["store"] = json!(false);
    }
    // The cache keeper replays the wire of the last request. A confirmed rule goes out with real requests only, and
    // a Persistent request must never be sent again.
    if plan.persistent {
        plan.keeper.native.lock().expect("cache native").remove(&sid);
    }
    let mut baseline = (!constrained && !plan.persistent).then(|| wire.clone());
    let keep = |wire| plan.keeper.remember_native(sid.clone(), Arc::clone(&plan.cache_registration), wire);
    // A resident child keeps its old baseline until this request is accepted.
    if !step.child.as_ref().is_some_and(|child| child.resident) {
        if let Some(wire) = baseline.take() {
            keep(wire);
        }
    }
    // Reading the user key may start a process on Windows; keep it off the async worker.
    let fingerprint = {
        let (catalog, id) = (Arc::clone(&plan.catalog), plan.entry.id.clone());
        tokio::task::spawn_blocking(move || catalog.fingerprint(&id)).await.unwrap_or_default()
    };
    if let Some(dispatch) = &dispatch {
        dispatch.begin()?;
    }
    let answer = match step.send(provider, wire, cancel).await {
        Ok(answer) => answer,
        Err(error) => {
            let seen = Err(error.clone());
            plan.catalog.observe(&plan.entry.id, &fingerprint, &seen, step.store(), &plan.dispatcher, &sid);
            return Err(error);
        }
    };
    step.record_prompt(prompt).await?;
    if let Some(wire) = baseline {
        keep(wire);
    }
    // The answer to exactly this wire has begun. A request that was refused or never sent does not move the cursor.
    if let Some((through, note)) = team_note {
        input_control.record_sent_team_note(note);
        let store = step.store().expect("team delivery store");
        let team_session = sid.clone();
        let advanced =
            persistence::write_in_order(store, move |tx| harness_store::team::advance(tx, &team_session, through));
        if let Err(error) = advanced.await {
            // The sent response is still valid. Keep it, as on the SDK path.
            eprintln!("Ultra team delivery cursor was not saved: {error}");
        }
    }
    let answer: ModelStream = Box::pin(crate::provider_catalog::HealthStream {
        inner: ready_deltas::model(answer),
        catalog: Arc::clone(&plan.catalog),
        provider_id: plan.entry.id.clone(),
        fingerprint,
        store: plan.store.clone(),
        dispatcher: plan.dispatcher.clone(),
        session_id: sid,
    });
    Ok(step.into_events(answer))
}

/// Gives a member of an Ultra team its tools and what the others left for it. An Ultra session may start on an API
/// tier on purpose. This can be the only request after a handoff, so nothing that waits may be left behind.
fn join_team(
    step: &Step,
    request: &mut PreparedRequest,
    stable_prefix: &mut Option<StableDeveloperPrefix>,
) -> StepResult<Option<(i64, Message)>> {
    let sid = &step.ids.session;
    let root = step.ultra_root;
    let member = step.child.as_ref().is_some_and(|child| child.native_team);
    let lead = step.child.as_ref().is_some_and(|child| child.team_lead);
    step.plan
        .bridge_mcp
        .update_access(sid, |access| (access.team_root, access.team_child, access.team_lead) = (root, member, lead));
    crate::bridge_mcp::team::extend_native_schema(&mut request.tools_schema, root, member, lead);
    if step.child.is_none() {
        sync_native_tool_surface(request, stable_prefix);
    }
    let Some(store) = step.store().filter(|_| root || member) else {
        return Ok(None);
    };
    let offer = store
        .read_with(|db| harness_store::team::offer_window(db, sid))
        .map_err(|error| ProviderError::Protocol { message: format!("Ultra team delivery: {error}") })?;
    Ok(append_team_offer(request, offer))
}

pub(in crate::runtime_bridge) fn append_team_offer(
    request: &mut PreparedRequest,
    offer: Option<harness_store::team::TeamOffer>,
) -> Option<(i64, Message)> {
    let offer = offer?;
    let id = format!("team-{}-{}", request.session_id.as_str(), offer.through);
    Some((offer.through, push_note(request, id, "team", offer.text)))
}

/// Only the real API step of the session itself sees the confirmed rule of the user: no fork of it, no transcript of a
/// bridge and no shadow consultation. Returns whether there is one.
fn attach_constraint(step: &mut Step, request: &mut PreparedRequest) -> StepResult<bool> {
    let applies = step.child.is_none() && session_constraint::compatible_route(&step.plan.entry.kind);
    let Some(store) = step.store().filter(|_| applies) else {
        return Ok(false);
    };
    let constraint = session_constraint::load(store, &step.ids.session, None)
        .map_err(|_| ProviderError::Protocol { message: "Could not load confirmed session constraint".into() })?;
    let Some(constraint) = constraint else {
        return Ok(false);
    };
    step.identity.session_constraint_revision = Some(constraint.revision().to_owned());
    constraint.attach(request);
    Ok(true)
}
