//! Provider and per-session implementations of the runtime backend.

use super::*;
use harness_types::backend::StableDeveloperPrefix;
use harness_types::text::clip_chars;
use harness_types::{is_agy_kind, is_claude_kind};
use stored_settings::{machine_features, session_features};

mod agy_gateway;
mod agy_native;
mod agy_route;
mod api_wire;
mod claude;
mod cli_conversation;
mod history_text;
mod native_api;
mod plan;
mod step;

#[cfg(test)]
use agy_route::agy_route_key;
use agy_route::load_agy_last_route;
use api_wire::{sync_native_tool_surface, wire_system_prompt};
use cli_conversation::Conversation;
pub(super) use history_text::message_text;
use history_text::{
    conversation_text, native_user_prompt, native_user_text, note_context_rebuilt,
    summarize_gateway_history_for_native_switch, unseen_history, with_unseen_history,
};
#[cfg(test)]
pub(super) use native_api::append_team_offer;
use plan::StepPlan;
use step::{push_note, Step};

type StepResult<T> = std::result::Result<T, ProviderError>;

pub(super) fn make_retry_observer(
    dispatcher: Dispatcher,
    session_id: String,
    run_id: String,
    step_id: String,
    provider_id: String,
    model_id: String,
) -> harness_providers::stream::RetryObserver {
    Arc::new(move |notice: harness_providers::stream::RetryNotice| {
        eprintln!(
            "[provider-retry] session={} run={} step={} provider={} model={} attempt={}/{} delay_ms={} reason={}",
            session_id,
            run_id,
            step_id,
            provider_id,
            model_id,
            notice.attempt,
            notice.max_retries,
            notice.delay_ms,
            notice.reason
        );
        let message = format!(
            "{}，正在重试（第 {}/{} 次） / Retrying ({}/{})",
            notice.reason, notice.attempt, notice.max_retries, notice.attempt, notice.max_retries
        );
        // Called between two attempts: the notice must not hold up the retry.
        let queued = persistence::queue_event(
            &dispatcher,
            &session_id,
            "provider.warning",
            &run_id,
            json!({
                "code": "PROVIDER_RETRYING",
                "provider_id": provider_id,
                "model_id": model_id,
                "step_id": step_id,
                "attempt": notice.attempt,
                "max_retries": notice.max_retries,
                "delay_ms": notice.delay_ms,
                "reason": notice.reason,
                "message": message,
            }),
            |saved| {
                if let Err(error) = saved {
                    eprintln!("could not save a retry notice: {error}");
                }
            },
        );
        if let Err(error) = queued {
            eprintln!("could not queue a retry notice: {error}");
        }
    })
}

/// Global single-switch lookup for universal automatic mistake notes (`scope = 'machine'`).
fn machine_mistake_notes_enabled(store: &Store) -> bool {
    machine_features(store).ok().flatten().is_some_and(|f| f.enable_mistake_notes)
}

/// Tell the user about something unusual at the start of a step.
async fn warn(dispatcher: &Dispatcher, session_id: &str, run_id: &str, payload: Value) {
    persistence::observe_stream_event(dispatcher, session_id, "provider.warning", run_id, payload).await;
}

/// Puts the Ultra rules last in the system layers if the session runs in Ultra mode, and says whether it does.
pub(super) fn append_ultra_rules(request: &mut PreparedRequest, store: Option<&Store>) -> bool {
    let enabled = store.is_some_and(|store| crate::agy_mcp::team::ultra_enabled(store, request.session_id.as_str()));
    place_ultra_rules(request, enabled);
    enabled
}

/// Safe to repeat: a copy inside a resumed prefix is removed first.
fn place_ultra_rules(request: &mut PreparedRequest, enabled: bool) {
    use harness_context::sandwich::{ultra_system_suffix, ULTRA_ORCHESTRATION_RULES};
    let suffix = ultra_system_suffix();
    for layer in &mut request.system_layers {
        if layer.contains(&suffix) {
            *layer = layer.replace(&format!("\n\n{suffix}"), "").replace(&suffix, "");
        }
        if layer.contains(ULTRA_ORCHESTRATION_RULES) {
            *layer =
                layer.replace(&format!("\n\n{ULTRA_ORCHESTRATION_RULES}"), "").replace(ULTRA_ORCHESTRATION_RULES, "");
        }
    }
    request.system_layers.retain(|layer| !layer.is_empty());
    if enabled {
        request.system_layers.push(suffix);
    }
}

impl RuntimeBackend for SessionBackend {
    fn discard_step_output(&self, run: &RunId, text: &str, reasoning: &str) {
        let live = self.registry.run_live_states.lock().expect("run_live").get(run.as_str()).cloned();
        let Some(live) = live else {
            return;
        };
        let mut st = live.lock().expect("live_state");
        if !text.is_empty() && st.text.ends_with(text) {
            // Strip only the separator inserted by LiveBridgeStream, not a prior step's text.
            let prefix = &st.text[..st.text.len() - text.len()];
            let end = prefix.strip_suffix('\n').unwrap_or(prefix).len();
            st.text.truncate(end);
        }
        if let Some(prefix) = st.reasoning.strip_suffix(reasoning) {
            let end = prefix.len();
            st.reasoning.truncate(end);
        }
        st.thinking_tokens = None;
        st.rev += 1;
        // append_live only accepts growing prefixes. A retry needs a replacement frame.
        let _ = self.registry.dispatcher.set_live(LiveBlock {
            session_id: st.session_id.clone(),
            message_id: st.message_id.clone(),
            rev: st.rev.to_string(),
            text: st.text.clone(),
            reasoning: st.reasoning.clone(),
            thinking_tokens: None,
            updated_at_ms: Some(auth::now_ms()),
        });
    }

    fn streamed_assistant_text(&self, run: &RunId) -> Option<String> {
        let states = self.registry.run_live_states.lock().expect("run_live");
        states.get(run.as_str()).map(|st| st.lock().expect("live_state").text.clone())
    }

    fn cache_keepalive_policy(&self, r: &PreparedRequest) -> Option<harness_runtime::cache_keepalive::Policy> {
        (!self.registry.cache_keepalive.hot_probes.closed.load(Ordering::Acquire)
            && self.api_child.is_none()
            && r.thinking != ThinkingLevel::Persistent)
            .then(|| self.registry.keeper_policy(r))
    }
    fn cache_keepalive_quota(&self, r: &PreparedRequest) -> Option<f64> {
        self.registry.keeper_quota(r)
    }
    fn cache_keepalive_quota_wake(&self, r: &PreparedRequest) -> Option<u64> {
        self.registry.keeper_quota_wake(r)
    }
    fn cache_keepalive(
        &self,
        r: PreparedRequest,
        c: CancellationToken,
    ) -> BoxFuture<std::result::Result<harness_runtime::cache_keepalive::Probe, ProviderError>> {
        self.registry.keeper_probe(r, c)
    }
    fn cache_keepalive_status(&self, s: &SessionId, v: Value) {
        self.registry.keeper_status(s, v);
    }
    fn cache_keepalive_restore(
        &self,
        session: &SessionId,
    ) -> Option<(PreparedRequest, harness_runtime::cache_keepalive::SavedKeeper)> {
        (!self.registry.cache_keepalive.hot_probes.closed.load(Ordering::Acquire) && self.api_child.is_none())
            .then(|| self.registry.load_keeper(session.as_str()))
            .flatten()
    }
    fn cache_keepalive_save(
        &self,
        request: &PreparedRequest,
        keeper: harness_runtime::cache_keepalive::SavedKeeper,
        fresh: bool,
    ) {
        if self.api_child.is_none() {
            self.registry.save_keeper(request, keeper, fresh);
        }
    }
    fn cache_keepalive_invalidate(&self, session: &SessionId) {
        if self.api_child.is_none() {
            self.registry.invalidate_keeper(session.as_str());
        }
    }
    fn arm_safety_window_switch(&self, session: &SessionId) -> bool {
        if self.api_child.as_ref().is_some_and(|child| child.claude.is_none())
            || self
                .registry
                .claude_bridge()
                .is_none_or(|bridge| bridge.channel() == harness_providers::ClaudeChannel::InteractiveCli)
        {
            return false;
        }
        self.registry.safety_window_switch.lock().expect("safety_window_switch").insert(session.as_str().to_owned());
        true
    }
    fn early_stop_enabled(&self) -> bool {
        self.api_child.is_none() && self.registry.decision.config().early_stop
    }
    fn early_stop_threshold(&self) -> f64 {
        self.registry.decision.config().early_stop_threshold
    }
    fn decide_early_stop(
        &self,
        context: harness_runtime::early_stop::EarlyStopContext,
    ) -> BoxFuture<harness_runtime::early_stop::EarlyStopDecision> {
        let registry = Arc::clone(&self.registry);
        Box::pin(async move {
            match registry.decision.early_stop(context.session_id.0, &context.user_input, &context.final_text).await {
                harness_providers::decision::DecisionResult::Available(probability) => {
                    harness_runtime::early_stop::EarlyStopDecision {
                        probability: Some(probability),
                        reason: if probability >= registry.decision.config().early_stop_threshold {
                            "unfinished_without_required_input"
                        } else {
                            "below_threshold_or_requires_user_input"
                        }
                        .into(),
                        duration_ms: 0,
                    }
                }
                harness_providers::decision::DecisionResult::Unavailable(reason) => {
                    harness_runtime::early_stop::EarlyStopDecision::unavailable(reason)
                }
            }
        })
    }
    fn record_early_stop(
        &self,
        context: &harness_runtime::early_stop::EarlyStopContext,
        decision: &harness_runtime::early_stop::EarlyStopDecision,
        resumed: bool,
        reason: &str,
    ) {
        let next = context
            .step_id
            .0
            .rsplit_once("-step-")
            .and_then(|(prefix, n)| n.parse::<usize>().ok().map(|n| format!("{prefix}-step-{}", n + 1)));
        append_observed_event(
            &self.registry.dispatcher,
            context.session_id.as_str(),
            "early_stop.decision",
            Some(context.run_id.as_str()),
            json!({
                "run_id":context.run_id, "step_id":context.step_id, "request_key":context.step_id,
                "continuation_request_key":if resumed { next } else { None },
                "probability":decision.probability, "threshold":self.early_stop_threshold(), "structural_signal":harness_types::early_stop::has_continuation_signal(&context.final_text), "resumed":resumed, "reason":reason, "duration_ms":decision.duration_ms,
                "backend":"gemini", "decision_model":self.registry.decision.config().model,
            }),
            None,
            auth::now_ms(),
        );
    }
    fn auto_thresholds(&self) -> (f64, f64, u8) {
        let c = self.registry.decision.config();
        (c.tier_upgrade_threshold, c.tier_downgrade_threshold, c.tier_slump_protection_turns)
    }
    fn map_auto_effort(&self, provider: &ProviderId, model: &str, effort: ThinkingLevel) -> Option<ThinkingLevel> {
        let kind = self.tier_cache_provider_kind(provider);
        if is_claude_kind(&kind) {
            if let Some(capability) = self.registry.thinking_capability(provider.as_str(), model) {
                if capability["supports_effort"] != true {
                    return None;
                }
                if effort == ThinkingLevel::Off {
                    return Some(effort);
                }
                if matches!(effort, ThinkingLevel::Max | ThinkingLevel::XHigh) {
                    let table = self.registry.capability_table();
                    if let Some(mapped) = table.resolve(provider.as_str(), &kind, model).and_then(|cap| {
                        harness_providers::capabilities::advertised_upper_effort(&cap.supported_thinking_levels, effort)
                    }) {
                        return Some(mapped);
                    }
                }
                let raw = serde_json::to_value(effort).ok()?;
                return capability["effort_levels"].as_array().is_some_and(|v| v.contains(&raw)).then_some(effort);
            }
        }
        harness_providers::auto_effort::map_effort(&kind, model, effort)
    }
    fn auto_selection_still_enabled(&self, session: &SessionId, mode: harness_types::auto_tier::AutoTierMode) -> bool {
        let config = self.registry.decision.config();
        config.auto_tier
            && config.auto_tier_mode == mode
            && self
                .registry
                .store()
                .and_then(|s| auto_selection::load(&s, session.as_str()))
                .is_some_and(|s| s.enabled(mode))
    }
    fn at_cache_rebuild(&self, provider: &ProviderId) -> BoxFuture<()> {
        let session = self.registry.chatgpt.clone();
        let is_chatgpt = self.tier_cache_provider_kind(provider) == "chatgpt";
        Box::pin(async move {
            if is_chatgpt {
                let _ = session.rotate_at_cache_boundary().await;
            }
        })
    }

    fn tier_cache_provider_kind(&self, provider: &ProviderId) -> String {
        self.registry.get_provider(provider.as_str()).map(|p| p.kind).unwrap_or_else(|| "unknown".into())
    }
    fn record_tier_decision(
        &self,
        session: &SessionId,
        run: &RunId,
        message: Option<&harness_types::MessageId>,
        target: &harness_runtime::ResolvedModelTarget,
        decision: &harness_types::auto_tier::TierDecision,
    ) {
        let mut payload = serde_json::to_value(decision).expect("tier decision");
        payload["input_id"] = json!(decision.advice.input_id);
        payload["message_id"] = json!(message);
        payload["run_id"] = json!(run);
        payload["provider_id"] = json!(target.provider_id);
        payload["model_id"] = json!(target.model_id);
        payload["score_kind"] = json!("direction_confidence");
        payload["decision_model"] = json!(self.registry.decision.config().model);
        if !decision.advice.shadow
            && decision.reason != "explicit_selection"
            && decision.reason != "anti_slump_priority"
        {
            if let Some(store) = self.registry.store() {
                let sid = session.as_str().to_owned();
                let selected = serde_json::to_value(decision.selected).unwrap();
                let effort = serde_json::to_value(decision.selected_effort).unwrap();
                let mode = decision.advice.mode;
                let model = target.model_id.clone();
                let provider = target.provider_id.as_str().to_owned();
                let written = store.write_with(move|tx,_| {
                    let previous: Option<String> = tx.query_row("SELECT baseline_tier FROM session WHERE id=?1",[&sid],|r|r.get(0)).ok();
                    tx.execute("UPDATE session SET baseline_tier=?1,active_tier=?1,current_thinking=COALESCE(?2,current_thinking),settings_json=json_set(settings_json,'$.tier',?1,'$.thinking',COALESCE(?2,json_extract(settings_json,'$.thinking'))) WHERE id=?3",(selected.as_str(),effort.as_str(),&sid))?;
                    tx.execute("UPDATE session SET model_id=?1,backend_id=?2 WHERE id=?3",(&model,&provider,&sid))?;
                    if mode==harness_types::auto_tier::AutoTierMode::Tier {tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.explicit_model',NULL) WHERE id=?1",[&sid])?;}
                    Ok(previous)
                });
                // Overwriting the persisted baseline must be visible in the decision event, and a failed write must not be silent.
                match written {
                    Ok(previous) => {
                        let now = payload["selected"].as_str().map(str::to_owned);
                        payload["previous_baseline_tier"] = json!(previous);
                        payload["baseline_overwritten"] = json!(previous.is_some() && previous != now);
                    }
                    Err(error) => {
                        payload["baseline_write_error"] = json!(error.to_string());
                        eprintln!(
                            "tier decision could not persist the baseline for session {}: {error}",
                            session.as_str()
                        );
                    }
                }
            }
        }
        append_observed_event(
            &self.registry.dispatcher,
            session.as_str(),
            if decision.advice.shadow { "tier.shadow" } else { "tier.decision" },
            Some(run.as_str()),
            payload,
            None,
            auth::now_ms(),
        );
    }
    fn on_turn_start(
        &self,
        session: &SessionId,
        run: &RunId,
        events: &[PersistentEvent],
        user_turn: bool,
    ) -> std::result::Result<(), RuntimeError> {
        self.observations.begin(run.as_str());
        if user_turn && self.api_child.is_none() {
            turn_quota::on_turn_start(&self.registry, session.as_str(), run.as_str(), events);
        }
        for event in events {
            if matches!(event,PersistentEvent::EffortChanged{reason,..} if reason=="SLUMP_GUARD_ESCALATED") {
                commit_persistent_event(&self.registry.dispatcher, session.as_str(), Some(run.as_str()), event)
                    .map_err(|e| RuntimeError::Store(e.to_string()))?;
            }
        }
        Ok(())
    }
    fn quota_pause_confirmed(
        &self,
        session: &SessionId,
        run: &RunId,
        target: &harness_runtime::ResolvedModelTarget,
        wrap: Option<&Value>,
    ) -> bool {
        self.api_child.is_none()
            && quota_automation::quota_pause_confirmed(&self.registry, session.as_str(), run.as_str(), target, wrap)
                .unwrap_or(false)
    }

    fn schedule_quota_recovery(&self, session: &SessionId, run: &RunId, error: &ProviderError) -> bool {
        if self.api_child.is_some()
            && !self
                .registry
                .store()
                .is_some_and(|store| quota_automation::team::is_member(&store, session.as_str()).unwrap_or(false))
        {
            return false;
        }
        match quota_automation::schedule_rejection(&self.registry, session.as_str(), run.as_str(), error) {
            Ok(scheduled) => scheduled,
            Err(error) => {
                eprintln!("could not schedule quota recovery for {session}: {error}");
                false
            }
        }
    }

    fn validate_rewind_target(
        &self,
        session: &SessionId,
        provider: &ProviderId,
        anchor: &str,
    ) -> std::result::Result<(), RuntimeError> {
        let unavailable =
            || RuntimeError::InvalidArgument("UNSAFE_REWIND_ANCHOR: missing Claude provider or store".into());
        let entry = self.registry.get_provider(provider.as_str()).ok_or_else(unavailable)?;
        let bridge = self.registry.claude_bridge().ok_or_else(unavailable)?;
        let store = self.registry.store.lock().expect("registry store").clone().ok_or_else(unavailable)?;
        checkpoints::validate_claude_checkpoint_anchor(&store, &bridge, &entry.kind, session.as_str(), anchor)
    }
    fn context_window_for(&self, provider: &ProviderId, model: &str) -> Option<u64> {
        self.registry.model_window(provider.as_str(), model)
    }
    fn max_output_for(&self, provider: &ProviderId, model: &str) -> Option<u64> {
        let entry = self.registry.get_provider(provider.as_str())?;
        // The Claude bridge manages its own output limit.
        if is_claude_kind(&entry.kind) {
            return None;
        }
        self.registry.capability_table().resolve(provider.as_str(), &entry.kind, model).map(|cap| cap.max_output_tokens)
    }
    fn take_completed_tools(&self, session: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        self.registry.agy_mcp.take_completed(session.as_str())
    }
    fn session_data_bytes(&self, session: &SessionId) -> u64 {
        self.registry.agy_bridge().map(|b| b.session_data_bytes(session.as_str())).unwrap_or(0)
    }
    fn capabilities_for(&self, provider_id: &ProviderId) -> RequestCapabilities {
        match self.registry.get_provider(provider_id.as_str()) {
            Some(e) if is_claude_kind(&e.kind) => self
                .registry
                .claude_bridge()
                .map(|b| b.session_capabilities(&self.session_id))
                .unwrap_or_else(RequestCapabilities::claude_subscription),
            Some(e) if is_agy_kind(&e.kind) => {
                if self.registry.session_agy_gateway_enabled(&self.session_id) {
                    self.registry.agy_gateway().capabilities()
                } else {
                    RequestCapabilities::agy_cli()
                }
            }
            Some(e) => e.provider.map(|p| p.capabilities()).unwrap_or_default(),
            None => RequestCapabilities::default(),
        }
    }

    fn discovered_models_for_explicit_lookup(&self) -> Option<Vec<ModelPoolItem>> {
        // Private children retain their narrower launch contract. Root
        // actors can pick up an explicitly requested, newly discovered model
        // without automatically changing their existing route or warm prefix.
        (self.api_child.is_none() && self.registry.initial_catalog_discovery_started())
            .then(|| self.registry.available_models())
    }

    fn capabilities(&self) -> RequestCapabilities {
        // The lock ends with this line: the capabilities can read the database.
        let id = ProviderId::new(self.provider.lock().expect("provider").clone());
        self.capabilities_for(&id)
    }
    fn input_boundary(&self, sid: &SessionId, provider: &ProviderId, run: &RunId) -> harness_runtime::InputBoundary {
        use harness_runtime::InputBoundary;
        match self.registry.get_provider(provider.as_str()) {
            Some(entry) if is_claude_kind(&entry.kind) => {
                if self
                    .registry
                    .claude_bridge()
                    .is_some_and(|c| c.channel() != harness_providers::ClaudeChannel::InteractiveCli)
                {
                    InputBoundary::ClaudeSdk
                } else {
                    InputBoundary::NextTurn
                }
            }
            Some(entry) if is_agy_kind(&entry.kind) => {
                let pinned = self
                    .registry
                    .run_live_states
                    .lock()
                    .expect("run_live")
                    .get(run.as_str())
                    .and_then(|st| st.lock().expect("live_state").agy_gateway_route);
                let gateway = pinned.unwrap_or_else(|| self.registry.session_agy_gateway_enabled(sid.as_str()));
                if gateway {
                    InputBoundary::Api
                } else {
                    InputBoundary::NextTurn
                }
            }
            Some(entry) if entry.provider.is_some() => InputBoundary::Api,
            _ => InputBoundary::NextTurn,
        }
    }

    fn run_shadow_consult(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        self.registry.run_isolated_consult(request, cancel)
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        self.run_step_with_dispatch(request, cancel, None, Default::default(), None)
    }

    fn run_step_with_dispatch(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
        dispatch: Option<Arc<harness_runtime::StepDispatch>>,
        input_control: Arc<harness_runtime::TurnInputControl>,
        stable_prefix: Option<StableDeveloperPrefix>,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        *self.provider.lock().expect("provider") = request.provider_id.as_str().to_owned();
        let Some(child) = &self.api_child else {
            return self.registry.run_step_after_initial_check(
                request,
                cancel,
                None,
                dispatch,
                input_control,
                stable_prefix,
            );
        };
        let child = Arc::clone(child);
        let registry = Arc::clone(&self.registry);
        let id = self.session_id.clone();
        child.begin_step();
        let resident_baseline = if child.resident {
            // A rejected request did not write a cache prefix. Keep the last
            // accepted baseline and its original TTL if this start hits 429.
            registry.stop_child_keeper_for_request(&id);
            Some((request.clone(), harness_runtime::clock_util::now(registry.clock.as_ref())))
        } else {
            registry.child_cache_start(request.clone());
            None
        };
        let stream = registry.run_step_after_initial_check(
            request,
            cancel,
            Some(Arc::clone(&child)),
            dispatch,
            input_control,
            None,
        );
        Box::pin(async move {
            let stream = stream.await?;
            if let Some((request, started)) = resident_baseline {
                registry.child_cache_baseline(request, started);
            }
            Ok(Box::pin(stream.inspect(move |event| {
                if let Ok(event) = event {
                    child.observe(&id, &registry, event);
                }
            })) as ModelStream)
        })
    }
}

impl RuntimeBackend for ProviderRegistry {
    fn run_shadow_consult(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        self.run_isolated_consult(request, cancel)
    }

    fn capabilities(&self) -> RequestCapabilities {
        let map = self.providers.lock().expect("providers");
        if let Some(caps) = map.values().find_map(|e| e.entry.provider.as_ref().map(|p| p.capabilities())) {
            return caps;
        }
        for registered in map.values() {
            let e = &registered.entry;
            if is_claude_kind(&e.kind) {
                return self
                    .claude_bridge()
                    .map(|cb| cb.capabilities())
                    .unwrap_or_else(RequestCapabilities::claude_subscription);
            }
            if is_agy_kind(&e.kind) {
                return RequestCapabilities::agy_cli();
            }
        }
        RequestCapabilities::default()
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        self.run_step_with_origin(request, cancel, None, None, Default::default(), None)
    }
}

impl ProviderRegistry {
    fn run_step_after_initial_check(
        self: &Arc<Self>,
        request: PreparedRequest,
        cancel: CancellationToken,
        child: Option<Arc<subagent::api::Execution>>,
        dispatch: Option<Arc<harness_runtime::StepDispatch>>,
        input_control: Arc<harness_runtime::TurnInputControl>,
        stable_prefix: Option<StableDeveloperPrefix>,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        let Some(mut checked) = self.initial_provider_check(request.provider_id.as_str()) else {
            return self.run_step_with_origin(request, cancel, child, dispatch, input_control, stable_prefix);
        };
        let registry = Arc::clone(self);
        Box::pin(async move {
            // Admission/replay locks are not held here. An interrupted turn
            // must never send a request when the selected probe later finishes.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = checked.changed() => {}
                // Only restored, ordinary subscription routes can use local
                // readiness. Persistent requires an explicit live policy.
                true = registry.chatgpt.local_account_ready(),
                    if request.provider_id.as_str() == "chatgpt"
                        && request.thinking != ThinkingLevel::Persistent
                        && registry.get_provider("chatgpt")
                            .is_some_and(|entry| entry.models.contains(&request.model_id)) => {}
            }
            registry.run_step_with_origin(request, cancel, child, dispatch, input_control, stable_prefix).await
        })
    }

    fn run_isolated_consult(
        &self,
        mut request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        if request.thinking == ThinkingLevel::Persistent {
            return Box::pin(async {
                Err(ProviderError::CapabilityUnsupported {
                    capability: "Persistent is not an isolated consultation effort".into(),
                })
            });
        }
        let provider = self.get_provider(request.provider_id.as_str()).and_then(|entry| {
            // These routes can resume a native transcript or execute tools.
            if is_agy_kind(&entry.kind) || is_claude_kind(&entry.kind) {
                return None;
            }
            let table = self.capability_table();
            request.model_id = table.expand_model(&entry.id, &entry.kind, &request.model_id, request.thinking);
            entry.provider.map(|provider| (provider, table))
        });
        Box::pin(async move {
            let (provider, table) = provider.ok_or_else(|| ProviderError::CapabilityUnsupported {
                capability: format!("isolated shadow consultation for {}", request.provider_id.0),
            })?;
            let mut wire = provider.prepare_with_capability_table(request, &table)?;
            if wire.payload.get("max_output_tokens").is_some() {
                wire.payload["store"] = json!(false);
            }
            provider.start(wire, cancel).await
        })
    }

    fn run_step_with_origin(
        &self,
        mut request: PreparedRequest,
        cancel: CancellationToken,
        child: Option<Arc<subagent::api::Execution>>,
        dispatch: Option<Arc<harness_runtime::StepDispatch>>,
        input_control: Arc<harness_runtime::TurnInputControl>,
        mut stable_prefix: Option<StableDeveloperPrefix>,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        let plan = match StepPlan::resolve(self, &mut request, child.is_some()) {
            Ok(plan) => plan,
            Err(error) => return Box::pin(async { Err(error) }),
        };

        Box::pin(async move {
            let step = Step::begin(plan, child, dispatch.as_deref(), &mut request).await?;
            if is_claude_kind(&step.plan.entry.kind) {
                return claude::start(step, request, input_control, cancel).await;
            }
            let gateway = step.plan.agy_gateway.clone();
            if is_agy_kind(&step.plan.entry.kind) && gateway.is_none() {
                return agy_native::start(step, request, input_control, cancel).await;
            }
            api_wire::prepare_tools(&step, &mut request, &mut stable_prefix);
            match gateway {
                Some(gateway) => agy_gateway::start(step, gateway, request, dispatch, cancel).await,
                None => native_api::start(step, request, stable_prefix, dispatch, input_control, cancel).await,
            }
        })
    }
}

#[cfg(test)]
mod step_start_tests;

#[cfg(test)]
mod wire_prompt_tests {
    use super::*;

    #[test]
    fn makefun_wire_prompt_reads_native_api_system_fields() {
        assert_eq!(
            wire_system_prompt(
                &json!({"messages":[{"role":"system","content":"primary"},{"role":"user","content":"not system"}]})
            )
            .as_deref(),
            Some("primary")
        );
        assert_eq!(
            wire_system_prompt(&json!({"system":[{"type":"text","text":"a"},{"type":"text","text":"b"}]})).as_deref(),
            Some("a\n\nb")
        );
        assert_eq!(wire_system_prompt(&json!({"input":[{"role":"developer","content":[{"type":"input_text","text":"standing"}]}],"instructions":"run specific"})).as_deref(), Some("standing\n\nrun specific"));
        assert_eq!(
            wire_system_prompt(&json!({"systemInstruction":{"parts":[{"text":"Gemini rules"}]}})).as_deref(),
            Some("Gemini rules")
        );
        assert_eq!(wire_system_prompt(&json!({"messages":[{"role":"user","content":"hi"}]})), None);
    }
}
