//! AGY over its HTTP gateway. While the switch is on, a failure of the gateway is an error of the step: it never falls
//! back to the CLI on its own. AGY forbids cache keepalive, so no request of this channel is kept for it.

use super::*;

pub(super) async fn start(
    mut step: Step,
    mut request: PreparedRequest,
    dispatch: Option<Arc<harness_runtime::StepDispatch>>,
    input_control: Arc<harness_runtime::TurnInputControl>,
    cancel: CancellationToken,
) -> StepResult<ModelStream> {
    let gateway = step
        .plan
        .agy_gateway
        .clone()
        .ok_or_else(|| ProviderError::Protocol { message: "AGY gateway unavailable".into() })?;
    let StepIds { session: sid, run, step: step_id } = step.ids.clone();
    let last_route = load_agy_last_route(step.store(), &sid, &request.messages).map_err(checkpoints::store_error)?;
    let answered_before = request.messages.iter().any(|m| m.role == Role::Assistant);
    if last_route.route == Some("agy_native") || (last_route.route.is_none() && answered_before) {
        eprintln!("warning: [agy] route_switch session={sid} run={run} direction=off_to_on: converting pre-switch non-Gemini history to plain text parts");
        step.warn(json!({
            "code": "AGY_ROUTE_SWITCH",
            "direction": "off_to_on",
            "message": "AGY 路由切换（原生→网关）：切换前的工具与思考历史已转为普通文本上下文 / Switched to AGY gateway; earlier non-Gemini history converted to plain text"
        })).await;
    }
    last_route.persist(step.store(), &sid, "agy_gateway").await;
    eprintln!(
        "[agy] session={sid} run={run} step={step_id} model={} thinking={:?} route=agy_gateway url={}",
        request.model_id,
        request.thinking,
        gateway.config().base_url
    );
    let team_note = native_api::team_offer(&step, &mut request)?;
    step.remember_parent(&request, None, None);
    if let Some(rule) = step.rule.take() {
        rule.attach(&mut request);
    }
    let provider: Arc<dyn RequestProvider> = gateway;
    let wire = provider.prepare_with_capability_table(request, &step.plan.cap_table)?;
    let prompt = harness_providers::wire_system_prompt(&wire.payload);
    if let Some(dispatch) = &dispatch {
        dispatch.begin()?;
    }
    let answer = step.send(provider, wire, cancel).await?;
    step.record_prompt(prompt).await?;
    native_api::team_offer_arrived(&step, &input_control, team_note).await;
    step.identity.route = "agy_gateway".to_owned();
    Ok(step.into_events(ready_deltas::model(answer)))
}
