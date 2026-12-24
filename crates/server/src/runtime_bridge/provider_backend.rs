//! Provider and per-session implementations of the runtime backend.

use super::*;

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
        append_observed_event(
            &dispatcher,
            &session_id,
            "provider.warning",
            Some(&run_id),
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
            None,
            auth::now_ms(),
        );
    })
}
use harness_types::backend::StableDeveloperPrefix;

/// Take only the system/developer text actually present on the prepared API wire.
pub(super) fn wire_system_prompt(payload: &Value) -> Option<String> {
    makefun_atif::wire_system_prompt(payload)
}

/// Global single-switch lookup for universal automatic mistake notes (`scope = 'machine'`).
fn machine_mistake_notes_enabled(store: &Store) -> bool {
    store
        .read_with(|db| {
            use rusqlite::OptionalExtension;
            let raw: Option<String> = db
                .query_row(
                    "SELECT json_extract(body_json, '$.features') FROM config_entry WHERE scope='machine' AND owner_id='default'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(raw
                .and_then(|j| serde_json::from_str::<HarnessFeatures>(&j).ok())
                .is_some_and(|f| f.enable_mistake_notes))
        })
        .unwrap_or(false)
}

pub(super) fn record_wire_system_prompt(
    store: &Store,
    dispatcher: &Dispatcher,
    session: &str,
    run: &str,
    step: &str,
    prompt: &str,
) -> Result<()> {
    let hash = harness_types::BlobRef::from_bytes(prompt.as_bytes(), "text/plain").blake3;
    let previous: Option<String> = store.read_with(|db| {
        use rusqlite::OptionalExtension;
        Ok(db.query_row("SELECT json_extract(payload_json,'$.prompt_hash') FROM event WHERE stream_id=?1 AND type='system.prompt' ORDER BY seq DESC LIMIT 1", [session], |r| r.get(0)).optional()?)
    })?;
    if previous.as_deref() == Some(hash.as_str()) {
        return Ok(());
    }
    let blob = store.put_blob(prompt.as_bytes(), "text/plain")?;
    append_internal_event(
        dispatcher,
        session,
        "system.prompt",
        Some(run),
        json!({"prompt_hash":blob.blake3,"output_ref":blob,"step_id":step}),
        None,
        auth::now_ms(),
    )?;
    Ok(())
}

/// Name the tools bound after the prompt was assembled (window, jobs, team), as the bridges do.
/// API children keep their inherited prefix untouched.
/// The stable developer prefix is verified by content, so recapture it over the same layers.
fn sync_native_tool_surface(request: &mut PreparedRequest, stable_prefix: &mut Option<StableDeveloperPrefix>) {
    let Some(tools) = request.tools_schema["tools"].as_array() else { return };
    let standing = stable_prefix
        .as_ref()
        .and_then(|prefix| prefix.split_verified(&request.system_layers))
        .map(|(standing, _)| standing.len());
    harness_context::apply_bridge_tool_surface(&mut request.system_layers, tools);
    if let Some(count) = standing {
        *stable_prefix = StableDeveloperPrefix::capture(&request.system_layers[..count]);
    }
}

fn prepare_native_tools(request: &mut PreparedRequest, jobs_available: bool) {
    let classic = request.tools_schema["mode"] == "classic_tools";
    if let Some(tools) = request.tools_schema["tools"].as_array_mut() {
        if classic {
            // Drop legacy stubs; the session window installs the executable history schema below.
            tools.retain(|tool| {
                tool["name"].as_str().is_some_and(|name| {
                    matches!(name, "effort" | "subagent" | "report" | "report_blocker" | "report_safety_block")
                        || is_supported_gateway_tool(name)
                        || harness_tools::mcp::is_mcp_tool_name(name)
                })
            });
        }
        crate::agy_mcp::advertise_subagent_rollover_budget(tools, "parameters");
        if jobs_available {
            crate::agy_mcp::jobs::extend_catalog(tools, "parameters");
        }
    }
}

/// 按会话开关把 Ultra 编排规则放在系统层末尾；可重复调用，续用的原生会话前缀里已有的规则先去掉。
/// Puts the session's Ultra rules last in the system layers. Safe to repeat: a copy inside a resumed prefix is removed first.
pub(super) fn append_ultra_rules(request: &mut PreparedRequest, store: Option<&Store>) -> bool {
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
    let enabled = store.is_some_and(|store| {
        store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT COALESCE(json_type(settings_json,'$.ultra')='true' AND COALESCE(json_extract(features_json,'$.enable_subagents'),1)<>0,0) FROM session WHERE id=?1",
                    [request.session_id.as_str()],
                    |row| row.get::<_, bool>(0),
                )?)
            })
            .unwrap_or(false)
    });
    if enabled {
        request.system_layers.push(suffix);
    }
    enabled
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
        if matches!(kind.as_str(), "claude" | "claude-bridge") {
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
        // Claude 通道由 SDK 自己管理输出上限 / The Claude bridge manages its own output limit.
        if entry.kind.starts_with("claude") {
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
            Some(e) if e.kind.starts_with("claude") => self
                .registry
                .claude_bridge()
                .map(|b| b.session_capabilities(&self.session_id))
                .unwrap_or_else(RequestCapabilities::claude_subscription),
            Some(e) if e.kind == "agy" => {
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
        let id = self.provider.lock().expect("provider");
        match self.registry.get_provider(&id) {
            Some(e) if e.kind.starts_with("claude") => self
                .registry
                .claude_bridge()
                .map(|b| b.session_capabilities(&self.session_id))
                .unwrap_or_else(RequestCapabilities::claude_subscription),
            Some(e) if e.kind == "agy" => {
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
    fn input_boundary(&self, sid: &SessionId, provider: &ProviderId, run: &RunId) -> harness_runtime::InputBoundary {
        use harness_runtime::InputBoundary;
        match self.registry.get_provider(provider.as_str()) {
            Some(entry) if matches!(entry.kind.as_str(), "claude" | "claude-bridge") => {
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
            Some(entry) if entry.kind == "agy" => {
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
            if e.kind == "claude-bridge" || e.kind == "claude" {
                return self
                    .claude_bridge()
                    .map(|cb| cb.capabilities())
                    .unwrap_or_else(RequestCapabilities::claude_subscription);
            }
            if e.kind == "agy" {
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
            if matches!(entry.kind.as_str(), "agy" | "claude" | "claude-bridge") {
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
        let api_child = child.is_some();
        let persistent = request.thinking == ThinkingLevel::Persistent;
        if persistent
            && (api_child
                || request.provider_id.as_str() != "chatgpt"
                || request.model_id != harness_providers::chatgpt::persistent::MODEL)
        {
            return Box::pin(async {
                Err(ProviderError::CapabilityUnsupported {
                    capability: "Persistent requires a root GPT-6.3 Astra ChatGPT subscription session".into(),
                })
            });
        }
        if self.provider_deleted(request.provider_id.as_str()) {
            return Box::pin(async {
                Err(ProviderError::Transport {
                    message: "供应商已删除，请重新选择 / PROVIDER_DELETED_RESELECT".into(),
                    retryable: false,
                })
            });
        }
        // A wrap may already be in history when the pool changes accounts.
        // Replace its stop instruction, without altering durable history or touching real user input.
        if request.provider_id.as_str() == "chatgpt" {
            for message in request.messages.iter_mut().filter(|message| message.role == Role::User) {
                let mut replacement = None;
                message.native_items.retain(|item| {
                    if item.kind != "job_notification" || item.payload["kind"] != "quota.wrap" { return true; }
                    if quota_automation::stale_chatgpt_wrap(self, &item.payload) ||
                    (!persistent && item.payload["quota_account"].as_str().is_some_and(|account|
                        quota_automation::has_quota_alternate(self, "chatgpt", account))) {
                        replacement = Some("【Harness】如已切换 ChatGPT 订阅账号或有可用备用账号，旧账号的额度收尾指令已撤销；请从当前进度继续原任务，无需等待旧账号重置。");
                        false
                    } else { true }
                });
                if let Some(text) = replacement {
                    message.blocks = vec![Block::Text { text: text.to_owned() }];
                }
            }
        }
        let quota_notice = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .and_then(|message| {
                message.native_items.iter().find(|item| {
                    item.kind == "job_notification"
                        && item.payload["kind"].as_str().is_some_and(|kind| kind.starts_with("quota."))
                })
            })
            .map(|item| &item.payload);
        if quota_notice.is_some_and(|payload| {
            !quota_automation::route_matches(self, payload)
                || (payload["kind"] != "quota.resume" && payload["provider_id"] != request.provider_id.as_str())
        }) {
            return Box::pin(async {
                Err(ProviderError::AuthRequired {
                    message: "未投递额度通知：订阅账号或会话路由已变化".into()
                })
            });
        }
        use crate::agy_mcp::window::{AutoHandoff, AUTO_WAKE_KIND};
        let auto_handoff =
            request.messages.iter().rev().find(|message| message.role == Role::User).and_then(|message| {
                message
                    .native_items
                    .iter()
                    .find(|item| item.kind == "job_notification" && item.payload["kind"] == AUTO_WAKE_KIND)
            });
        let auto_handoff = if let Some(item) = auto_handoff {
            match serde_json::from_value::<AutoHandoff>(item.payload.clone()) {
                Ok(wake)
                    if !api_child
                        && wake.provider_id == request.provider_id.as_str()
                        && wake.model_id == request.model_id =>
                {
                    Some(wake)
                }
                _ => {
                    return Box::pin(async {
                        Err(ProviderError::Protocol { message: "Automatic handoff route changed".into() })
                    })
                }
            }
        } else {
            None
        };
        let mut fallback_reason = None;
        if !persistent
            && !api_child
            && quota_notice.is_none()
            && auto_handoff.is_none()
            && self.catalog_definitely_unavailable(request.provider_id.as_str())
        {
            if let Some(store) = self.store() {
                // A pinned model may coincide with a tier primary. Only tier routing
                // consents to fallback; fail closed if the selection cannot be read.
                let explicit = store
                    .read_with(|c| {
                        Ok(c.query_row(
                    "SELECT json_extract(settings_json,'$.explicit_model') IS NOT NULL FROM session WHERE id=?1",
                    [request.session_id.as_str()], |r| r.get::<_, bool>(0),
                )?)
                    })
                    .unwrap_or(true);
                if explicit {
                    let message = format!(
                        "显式指定的模型 {}/{} 不可用，请检查供应商状态或重新选择模型",
                        request.provider_id, request.model_id
                    );
                    return Box::pin(async move { Err(ProviderError::Transport { message, retryable: false }) });
                }
                let route:Option<(String,String,String,String,String)>=store.read_with(|c|{
                    let mut q=c.prepare("SELECT primary_provider_id,primary_model_id,fallback_provider_id,fallback_model_id,fallback_thinking FROM tier_binding WHERE tier=?1 AND ((scope='machine' AND owner_id='default') OR (scope='project' AND owner_id=(SELECT workspace_id FROM session WHERE id=?2))) AND fallback_provider_id IS NOT NULL ORDER BY CASE scope WHEN 'project' THEN 0 ELSE 1 END LIMIT 1")?;
                    let mut rows=q.query((tier_to_str(request.tier),request.session_id.as_str()))?;
                    Ok(if let Some(r)=rows.next()?{Some((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))}else{None})
                }).ok().flatten();
                if let Some((primary, model, provider, alternative, thinking)) = route {
                    if primary == request.provider_id.as_str()
                        && model == request.model_id
                        && self.catalog_available(&provider) == Some(true)
                    {
                        fallback_reason=Some(format!("主供应商 {primary} 检测不可用，本回合由备用 {provider} / {alternative} 回答 / Primary unavailable; using configured fallback"));
                        request.provider_id = ProviderId::new(provider);
                        request.model_id = alternative;
                        if let Ok(level) = parse_thinking(&thinking) {
                            request.thinking = level;
                        }
                    }
                }
            }
        }
        let provider = self.provider_registration(request.provider_id.as_str());
        let dispatcher = self.dispatcher.clone();
        let run_live_states = Arc::clone(&self.run_live_states);
        let safety_switch =
            self.safety_window_switch.lock().expect("safety_window_switch").remove(request.session_id.as_str());
        let agy_bridge = self.agy_bridge();
        let registry_for_gw = self.agy_gateway.lock().expect("agy_gateway").clone();
        let gw_sidecar = self.agy_gateway_sidecar.clone();
        let keeper_http = self.keeper_http();
        let native_stream_tracker = Arc::clone(&self.native_stream_tracker);
        let gw_cfg_snapshot = self.agy_gateway_config.lock().expect("agy_gateway_config").clone();
        let claude_bridge = self.claude_bridge();
        let agy_mcp = Arc::clone(&self.agy_mcp);
        let resume_store = self.store();
        let catalog = Arc::clone(&self.catalog);
        let keeper = Arc::clone(&self.cache_keepalive);
        let keeper_policy = self.keeper_policy(&request);
        let cap_table = self.capability_table();
        let expanded_model = provider
            .as_ref()
            .map(|(entry, _)| cap_table.expand_model(&entry.id, &entry.kind, &request.model_id, request.thinking))
            .unwrap_or_else(|| request.model_id.clone());

        let claude_supports_effort = provider.as_ref().is_some_and(|(entry, _)| {
            matches!(entry.kind.as_str(), "claude" | "claude-bridge")
                && self.thinking_capability(&entry.id, &expanded_model).map_or_else(
                    || {
                        harness_providers::auto_effort::map_effort(&entry.kind, &expanded_model, ThinkingLevel::High)
                            .is_some_and(|level| level != ThinkingLevel::Off)
                    },
                    |capability| capability["supports_effort"] == true,
                )
        });
        let resolved_window =
            provider.as_ref().map(|(entry, _)| self.resolve_context_window(&entry.id, &request.model_id));
        let context_window = resolved_window.map(|r| r.tokens);
        let context_window_source = resolved_window.map(|r| r.source.as_str().to_owned());
        let physical_window = resolved_window.and_then(|r| r.physical_window);
        let clamped = resolved_window.is_some_and(|r| r.clamped);

        Box::pin(async move {
            let (entry, cache_registration) = provider.ok_or_else(|| ProviderError::CapabilityUnsupported {
                capability: format!("provider:{}", request.provider_id.as_str()),
            })?;
            // Append at the wire boundary, after routing and the epoch-locked system layers.
            let ultra_root = !api_child && append_ultra_rules(&mut request, resume_store.as_ref());
            let session_id = request.session_id.as_str().to_owned();
            let run_id = request.run_id.as_str().to_owned();
            let step_id = request.step_id.as_str().to_owned();
            let message_id = format!("msg_{run_id}");
            let run_id_ev = run_id.clone();
            let live_state = {
                let mut map = run_live_states.lock().expect("run_live");
                Arc::clone(map.entry(run_id.clone()).or_insert_with(|| {
                    Arc::new(Mutex::new(TurnLiveState {
                        session_id: session_id.clone(),
                        agy_gateway_route: None,
                        message_id,
                        last_step_id: String::new(),
                        step_has_emitted: false,
                        run_started_emitted: false,
                        hot_persist_failed: false,
                        rev: 0,
                        text: String::new(),
                        reasoning: String::new(),
                        thinking_tokens: None,
                    }))
                }))
            };
            // 回合开始时读一次 agy_gateway 开关并锁死在 TurnLiveState 中，整轮工具循环保持路由不变。
            let (agy_gateway_enabled, emit_started) = {
                let mut st = live_state.lock().expect("live_state");
                let pinned_gw = if entry.kind == "agy" {
                    *st.agy_gateway_route.get_or_insert_with(|| {
                        resume_store
                            .as_ref()
                            .is_some_and(|s| provider_registry::session_agy_gateway_from_store(s, &session_id))
                    })
                } else {
                    false
                };
                let first_step = if st.run_started_emitted {
                    false
                } else {
                    st.run_started_emitted = true;
                    true
                };
                (pinned_gw, first_step)
            };
            let vision = if agy_gateway_enabled && resume_store.is_some() {
                true
            } else {
                tool_images::visible_with_table(&cap_table, &entry, &request.model_id, false)
            };
            let vision = vision
                && (child.as_ref().is_none_or(|child| child.claude.is_none())
                    || claude_bridge.as_ref().is_none_or(|bridge| bridge.capabilities().supports_vision));
            if !vision {
                tool_images::downgrade(&mut request);
            }
            agy_mcp.set_image_delivery(request.session_id.as_str(), resume_store.clone(), vision);
            let cache_ttl_secs = keeper_policy.ttl_secs;
            use harness_types::UsageBillingProfile as Profile;
            let billing_profile = if entry.kind == "chatgpt" {
                Profile::ChatGptSubscription
            } else {
                harness_providers::direct_usage_billing_profile(&entry.kind, &entry.base_url)
            };
            let route = if entry.kind == "chatgpt" { "chatgpt_oauth" } else { "api" };
            // Only the meter corrects a bucket inherited from the rejected route.
            // Never change request preparation, validation or routing for accounting.
            let metering_bucket = if fallback_reason.is_some() {
                harness_providers::resolve_quota_bucket(&request.provider_id, &expanded_model, None, None)
            } else {
                request.quota_bucket_id.clone()
            };
            let mut cache_identity = json!({"provider_id":entry.id,"kind":entry.kind,"ttl_secs":cache_ttl_secs,"model_id":request.model_id,"effective_model_id":expanded_model,"quota_bucket_id":metering_bucket,"context_window":context_window,"context_window_source":context_window_source,"physical_window":physical_window,"clamped":clamped,"thinking":request.thinking,"route":route,"billing_profile":billing_profile});

            if let Some(reason) = fallback_reason {
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "provider.warning",
                    Some(&run_id),
                    json!({"code":"PROVIDER_FALLBACK","message":reason}),
                    None,
                    auth::now_ms(),
                );
            }
            if emit_started {
                // The live event precedes the actor outcome: recover the accepted input ID
                // from the already-preserved user message, not a per-actor input counter.
                let input_ids: Vec<String> = request.messages.iter().rev()
                    .find(|m| m.starts_user_turn() || m.native_items.iter().any(|i| i.kind == "job_notification"))
                    .and_then(|message| {
                        let item = message.native_items.iter().find(|i| i.backend == "harness" && i.kind == "ingress_input");
                        if let Some(id) = item.and_then(|i| i.payload.as_str()) { return Some(id.to_owned()); }
                        resume_store.as_ref().and_then(|store| store.read_with(|c| {
                            let mut q = c.prepare("SELECT json_extract(payload_json,'$.input_id') FROM event WHERE stream_id=?1 AND type='input.enqueued' AND json_extract(payload_json,'$.message_id')=?2 ORDER BY gseq DESC LIMIT 1")?;
                            let mut rows = q.query((&session_id, message.id.as_str()))?;
                            Ok(if let Some(row) = rows.next()? { Some(row.get::<_, String>(0)?) } else { None })
                        }).ok().flatten())
                    }).into_iter().collect();
                // A failed log write must not let a request escape and then be replayed on restart.
                append_internal_event(
                    &dispatcher,
                    &session_id,
                    "run.started",
                    Some(&run_id_ev),
                    json!({
                        "run_id": run_id_ev,
                        "input_ids": input_ids,
                        "tier": request.tier,
                        "backend": request.provider_id.as_str(),
                        "model": request.model_id,
                        "thinking": request.thinking,
                    }),
                    None,
                    auth::now_ms(),
                )
                .map_err(|error| ProviderError::Protocol {
                    message: format!("could not persist run start: {error}"),
                })?;
            }
            if dispatch.is_some()
                && (matches!(entry.kind.as_str(), "claude-bridge" | "claude")
                    || (entry.kind == "agy" && !agy_gateway_enabled))
            {
                if let Some(dispatch) = &dispatch {
                    dispatch.remove_planned_messages(&mut request.messages);
                }
            } else if dispatch.is_some() && !api_child {
                // A user reply selected at an API tool boundary skips normal turn preparation.
                // A child only gets inputs from Harness, which answer no blocked task.
                // Add the hint to this wire request only, not the durable user message.
                if let Some(store) = resume_store.as_ref() {
                    if let Ok(Some(text)) = ledger_nudge::reminder(store, &session_id, false) {
                        request.messages.push(Message {
                            id: harness_types::MessageId::new(format!("ledger-{run_id_ev}-{step_id}")),
                            seq: request.messages.last().map_or(1, |m| m.seq + 1),
                            role: Role::User,
                            blocks: vec![Block::HarnessNote { source: "ledger".into(), text }],
                            source: Provenance::CoreSynthetic,
                            extracted_notes: vec![],
                            skeletal_summary: String::new(),
                            canonical_bytes_ref: None,
                            is_pinned: false,
                            complete: true,
                            native_items: vec![],
                        });
                    }
                }
            }
            if (auto_handoff.is_some() || safety_switch) && !matches!(entry.kind.as_str(), "claude-bridge" | "claude") {
                return Err(ProviderError::Protocol { message: "Automatic handoff requires Claude SDK".into() });
            }
            if !matches!(entry.kind.as_str(), "claude-bridge" | "claude") {
                agy_mcp.set_team_access(&session_id, false, false, false);
            }
            if entry.kind == "claude-bridge" || entry.kind == "claude" {
                // A host tool can stop the native provider without cancelling the actor step that drains it.
                let cancel = cancel.child_token();
                let claude = claude_bridge
                    .ok_or_else(|| ProviderError::CapabilityUnsupported { capability: "claude_bridge".to_owned() })?;
                let channel = claude.channel();
                let interactive = channel == harness_providers::ClaudeChannel::InteractiveCli;
                cache_identity["route"] = json!(format!("claude_{}", channel.as_str()));
                // Explicit SDK API-key mode is not subscription usage. Do not
                // inherit the subscription assumptions or guess its invoice.
                cache_identity["billing_profile"] = json!(if harness_providers::claude_bridge::claude_api_key_mode() {
                    Profile::Unknown
                } else {
                    Profile::ClaudeSubscription
                });
                let origin = request.messages.iter().rev().find(|message| {
                    matches!(message.source, Provenance::User { .. })
                        || message.native_items.iter().any(|item| item.kind == "job_notification")
                });
                let user_turn = origin.is_some_and(|message| matches!(message.source, Provenance::User { .. }));
                // 通知唤醒的回合同样会跑很久，一样要有回合内换窗 / Notification wakes run long too and need the window controller.
                let agent_turn = origin.is_some();
                if let Some(store) = resume_store.as_ref().filter(|_| user_turn) {
                    turn_quota::on_claude_route(&dispatcher, store, &session_id, &run_id_ev, &claude);
                }
                let (endpoint, token, ws_root) =
                    agy_mcp.session_env(&session_id).map_err(|message| ProviderError::Protocol { message })?;
                let agy_mcp_cb = Arc::clone(&agy_mcp);
                let sid_cb = session_id.clone();
                let run_cb = run_id_ev.clone();
                let turn_cancel_cb = cancel.clone();
                let claude_child = child.as_ref().and_then(|child| child.claude.as_ref());
                let fork_catalog = claude_child.and_then(|child| child.fork_catalog.as_ref());
                let team_child = !interactive && claude_child.is_some_and(|child| child.team);
                let team_lead = !interactive && child.as_ref().is_some_and(|child| child.team_lead);
                let team_root = !interactive
                    && child.is_none()
                    && resume_store
                        .as_ref()
                        .is_some_and(|store| crate::agy_mcp::team::ultra_enabled(store, &session_id));
                let team_updates_endpoint =
                    (team_child || team_root).then(|| endpoint.replace("/mcp/tool", "/mcp/team-updates"));
                agy_mcp.set_team_access(&session_id, team_root, team_child, team_lead);
                if team_root || team_child {
                    agy_mcp.set_team_dispatcher(&session_id, &dispatcher);
                }
                let catalog = if let Some(parent) = fork_catalog {
                    agy_mcp.adopt_catalog(&session_id, parent).map(|()| parent.clone())
                } else if claude_child.is_some() {
                    agy_mcp.pin_tools(&session_id, &request.tools_schema)
                } else if !interactive {
                    agy_mcp.pin_claude_turn_tools(&session_id, &request.tools_schema, claude_supports_effort)
                } else {
                    agy_mcp.pin_turn_tools(&session_id, &request.tools_schema, claude_supports_effort)
                }
                .map_err(|message| ProviderError::Protocol { message })?;
                let features = resume_store
                    .as_ref()
                    .map(|store| -> std::result::Result<HarnessFeatures, ProviderError> {
                        let serialized = store
                            .read_with(|c| {
                                Ok(c.query_row("SELECT features_json FROM session WHERE id=?1", [&session_id], |r| {
                                    r.get::<_, String>(0)
                                })?)
                            })
                            .map_err(|e| ProviderError::Protocol { message: e.to_string() })?;
                        serde_json::from_str(&serialized)
                            .map_err(|e| ProviderError::Protocol { message: e.to_string() })
                    })
                    .transpose()?;
                let global_mistake_notes = resume_store.as_ref().map(machine_mistake_notes_enabled).unwrap_or(false);
                let mut window_catalog = None;
                let window_features = features.as_ref().filter(|f| {
                    !interactive
                        && f.enable_claude_in_turn_handoff
                        && f.enable_skeletal_handoff
                        && (agent_turn || auto_handoff.is_some())
                });
                let window = if let Some(window_features) = window_features {
                    agy_mcp
                        .pin_claude_window(&session_id, &catalog, global_mistake_notes)
                        .map(|(id, mistake_trial)| {
                            window_catalog = agy_mcp.pinned_catalog(&session_id, &id);
                            crate::agy_mcp::window::WindowTurn::new(
                                id,
                                session_id.clone(),
                                run_id_ev.clone(),
                                entry.kind.clone(),
                                resume_store.as_ref().expect("features require store").clone(),
                                dispatcher.clone(),
                                context_window,
                            )
                            .and_then(|turn| {
                                turn.with_route(
                                    request.provider_id.0.clone(),
                                    request.model_id.clone(),
                                    auto_handoff.clone(),
                                )
                                .with_features(window_features)
                                .with_mistake_trial(mistake_trial)
                                .with_rollover_budget(claude_child.map(|child| child.max_rollovers))
                            })
                            .map(Arc::new)
                            .map_err(|message| ProviderError::Protocol { message })
                        })
                        .transpose()?
                } else {
                    None
                };
                if auto_handoff.is_some() && window.is_none() {
                    return Err(ProviderError::Protocol {
                        message: "Automatic handoff requires an enabled Claude SDK window".into(),
                    });
                }
                if fork_catalog.is_none() {
                    harness_context::apply_bridge_tool_surface(&mut request.system_layers, &catalog.tools);
                }
                keeper.parents.lock().expect("cache parents").insert(
                    session_id.clone(),
                    crate::cache_keepalive::ParentTurnSnapshot {
                        provider_id: request.provider_id.0.clone(),
                        model_id: request.model_id.clone(),
                        tier: request.tier,
                        thinking: request.thinking,
                        system_layers: request.system_layers.clone(),
                        tools_schema: request.tools_schema.clone(),
                        sealed_at_ms: auth::now_ms(),
                        supports_fork: !interactive,
                        fallback_reason: interactive.then(|| "claude_interactive_cli_unsupported".to_owned()),
                        supports_effort: claude_supports_effort,
                        catalog: Some(window_catalog.unwrap_or_else(|| catalog.clone())),
                    },
                );
                // The managed Claude child needs the same ephemeral call identity as its
                // parent so an Ultra lead waiting on a member can reattach. Keep child
                // input-boundary and deploy permissions unchanged.
                let managed_child =
                    claude_child.is_some() && claude.supports_hot_attach() && agy_mcp.hot_managed_callbacks();
                let scope = if interactive || (api_child && !managed_child) {
                    None
                } else {
                    Some((
                        auth::random_secret().map_err(|_| ProviderError::Protocol {
                            message: "could not create Claude run credential".into(),
                        })?,
                        input_control.clone(),
                    ))
                };
                let input_boundary_endpoint = scope
                    .as_ref()
                    .filter(|_| !api_child)
                    .and_then(|_| endpoint.strip_suffix("/mcp/tool"))
                    .map(|base| format!("{base}/mcp/input-boundary"));
                let token = scope.as_ref().map_or(token, |(token, _)| token.clone());
                let window_cb = window.clone();
                let readonly_child = claude_child.is_some_and(|child| child.readonly && fork_catalog.is_none());
                let mcp_env = ClaudeMcpSessionEnv {
                    readonly: readonly_child,
                    allow_session_logs: readonly_child,
                    disable_subagent: claude_child.is_some() && fork_catalog.is_none() && !team_lead,
                    disable_browser: claude_child.is_some_and(|child| !child.parent_browser_enabled || readonly_child),
                    catalog_id: Some(catalog.id),
                    catalog_tools: catalog
                        .tools
                        .iter()
                        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                        .collect(),
                    endpoint,
                    token,
                    tool_activity: agy_mcp.tool_activity(&session_id),
                    on_turn_tool_cancel: Some(Arc::new(move |tc| {
                        agy_mcp_cb.bind_bridge_turn(&sid_cb, run_cb.clone(), &turn_cancel_cb, tc, scope.clone());
                        agy_mcp_cb.set_bridge_window(&sid_cb, window_cb.clone());
                    })),
                    ..Default::default()
                };
                let mut user_prompt = native_user_text(&request.messages);
                // 重启续接：从 store 读回该会话的 claude_session_id 并传入本回合初始化。
                let resume_ref =
                    resume_store.as_ref().and_then(|store| load_backend_resume(store, &entry.kind, &session_id));
                let transition = resume_store
                    .as_ref()
                    .map(|s| pending_backend_context(s, &session_id, &entry.kind))
                    .transpose()?
                    .flatten();
                let mut reset = false;
                let mut pending_rewind = None;
                let mut handed_over: &[Message] = &[];
                if let Some((_, spec)) = &transition {
                    handed_over = &spec.active_messages;
                    if matches!(
                        spec.reason,
                        harness_types::events::ContextActivationReason::Revert
                            | harness_types::events::ContextActivationReason::RewindSquash
                    ) && claude.capabilities().rewind_available
                    {
                        let native = spec.rewound_to_checkpoint_id.as_ref().and_then(|cp| {
                            resume_store.as_ref().and_then(|s| checkpoint_native_ref(s, &session_id, cp.as_str()))
                        });
                        let prepared = (|| {
                            let (anchor, cut) =
                                native.ok_or_else(|| "no deliverable sealed native checkpoint".to_owned())?;
                            let native =
                                resume_ref.as_deref().ok_or_else(|| "no persisted native Claude session".to_owned())?;
                            if claude.claude_session_id(&session_id).as_deref().is_some_and(|live| live != native) {
                                return Err("the live and persisted native Claude sessions differ".to_owned());
                            }
                            claude.validate_transcript_rewind(native, &ws_root, &anchor).map_err(|e| e.to_string())?;
                            let delta = spec
                                .active_messages
                                .iter()
                                .filter(|m| m.role == Role::System || m.seq > cut)
                                .map(message_text)
                                .collect::<Vec<_>>()
                                .join("\n");
                            Ok((anchor, delta))
                        })();
                        if let Err(reason) = prepared {
                            // 只恢复已持久接受的激活，不放宽 RPC 锚点校验 / Recover accepted activations only; keep RPC anchor validation.
                            claude.close_session(&session_id);
                            reset = true;
                            user_prompt = format!(
                                "[Rewind-Squash Summary]\n{}\n\n{user_prompt}",
                                conversation_text(spec.active_messages.iter(), context_window)
                            );
                            append_observed_event(
                                &dispatcher,
                                &session_id,
                                "provider.warning",
                                Some(&run_id_ev),
                                json!({"code":"REWIND_RECOVERED","message":format!("已用 Squash 上下文新开 Claude 会话 / Rebuilt Claude conversation with Squash context: {reason}"),"reason":reason}),
                                None,
                                auth::now_ms(),
                            );
                        } else {
                            pending_rewind = prepared.ok();
                        }
                    } else {
                        claude.close_session(&session_id);
                        reset = true;
                        request.system_layers.push(conversation_text(spec.active_messages.iter(), context_window));
                        append_observed_event(
                            &dispatcher,
                            &session_id,
                            "provider.warning",
                            Some(&run_id_ev),
                            json!({"code":"BACKEND_CONTEXT_RESET","message":"闪回不可用或抽骨换窗：新建 Claude 会话并带上下文前缀 / New Claude conversation with context prefix"}),
                            None,
                            auth::now_ms(),
                        );
                    }
                }
                // A native resume carries the previous model's thinking/signatures. Never reuse it across models.
                let model_key = format!("claude_native_model:{session_id}");
                let previous_model = resume_store
                    .as_ref()
                    .and_then(|store| {
                        store
                            .read_with(|c| {
                                let mut q = c.prepare("SELECT value_json FROM meta WHERE key=?1")?;
                                let mut rows = q.query([&model_key])?;
                                Ok(if let Some(row) = rows.next()? {
                                    serde_json::from_str::<String>(&row.get::<_, String>(0)?).ok()
                                } else {
                                    None
                                })
                            })
                            .ok()
                            .flatten()
                    })
                    .or_else(|| {
                        request.messages.iter().rev().find_map(|m| match &m.source {
                            Provenance::Model { provider_id, model_id, .. } if provider_id == &request.provider_id => {
                                Some(model_id.clone())
                            }
                            _ => None,
                        })
                    });
                let switched_model = previous_model.as_deref().is_some_and(|old| old != request.model_id);
                if switched_model {
                    claude.close_session(&session_id);
                    reset = true;
                    // The dropped native rewind was going to carry the accepted context.
                    if pending_rewind.take().is_some() {
                        handed_over = &[];
                    }
                }
                // The prior conversation travels as ordinary prompt text, not as a system layer: the system
                // prefix stays stable and the history becomes normal, cacheable session history.
                let continues = !reset && (resume_ref.is_some() || claude.claude_session_id(&session_id).is_some());
                let (first_unseen, unseen) = unseen_history(
                    &request.messages,
                    transition.is_some().then_some(handed_over),
                    continues,
                    &entry.kind,
                    context_window,
                );
                user_prompt = with_unseen_history(user_prompt, &unseen);
                // An activation reports itself above; this notice is about other models.
                if switched_model || (transition.is_none() && !unseen.is_empty()) {
                    note_context_rebuilt(&dispatcher, &session_id, &run_id_ev, continues);
                }
                if let Some(store) = &resume_store {
                    let model = json!(request.model_id).to_string();
                    store.write_with(move |tx,_|{tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(model_key,model))?;Ok(())}).map_err(|e|ProviderError::Protocol{message:e.to_string()})?;
                }
                if !reset {
                    if let (Some(store), Some(native_ref)) = (resume_store.as_ref(), resume_ref.as_deref()) {
                        let live_ref = claude.claude_session_id(&session_id);
                        if live_ref.as_deref().is_none_or(|id| id == native_ref) {
                            if let Some(prefix) = checkpoints::load_claude_resume_system_prompt(
                                store,
                                &entry.kind,
                                &session_id,
                                native_ref,
                            ) {
                                request.system_layers = vec![prefix];
                                if !api_child {
                                    append_ultra_rules(&mut request, Some(store));
                                }
                            }
                        }
                    }
                }
                let mut opts = ClaudeTurnOptions::with_thinking(request.thinking);
                opts.poll_quota =
                    resume_store.as_ref().is_some_and(|store| turn_quota::enabled(store, Some(&session_id)));
                opts.effort_levels = cap_table
                    .resolve(&entry.id, &entry.kind, &expanded_model)
                    .map(|cap| cap.supported_thinking_levels.clone());
                opts.capture_cache_baseline = keeper_policy.enabled && keeper_policy.blocked_reason.is_none();
                opts.cache_ttl_secs =
                    if matches!(keeper_policy.ttl_secs, 300 | 3600) { Some(keeper_policy.ttl_secs) } else { None };
                opts.image_content = native_user_prompt(
                    resume_store.as_ref(),
                    &request.messages[first_unseen.unwrap_or(0)..],
                    first_unseen.is_some(),
                )?;
                // Idle transcript stripping must not rewrite a window owned by handoff or squash.
                opts.enable_thinking_tail_strip = features
                    .as_ref()
                    .map(|f| f.enable_thinking_tail_strip && !f.enable_skeletal_handoff && !f.enable_rewind_squash);
                let live_native = claude.claude_session_id(&session_id);
                let native = (!reset && pending_rewind.is_none())
                    .then(|| live_native.as_deref().or(resume_ref.as_deref()))
                    .flatten();
                // Never fall back to sending a safety retry in the blocked native window.
                if safety_switch && (window.is_none() || native.is_none()) {
                    return Err(ProviderError::Protocol {
                        message: "安全拦截后无法切换新窗口，已停止重试 / Safety handoff unavailable; retry stopped"
                            .into(),
                    });
                }
                if let Some(window) = &window {
                    let mut handoff_options = window.bridge_options(&mcp_env.endpoint, native).await;
                    if safety_switch {
                        handoff_options["safety_switch"] = serde_json::json!(true);
                    }
                    opts.context_handoff =
                        Some(harness_providers::claude_bridge::ClaudeContextHandoff(handoff_options));
                }
                opts.input_boundary_endpoint = input_boundary_endpoint;
                opts.team_updates_endpoint = team_updates_endpoint;
                opts.team_resume = claude_child.is_some_and(|child| child.team_resume);
                opts.team_root = team_root;
                if !reset {
                    if let Some((anchor, delta)) = pending_rewind {
                        opts.resume_session_at = Some(anchor);
                        opts.system_squash = Some(delta);
                    }
                }
                opts.mcp_env = Some(mcp_env);
                opts.restore_session_id = if reset { None } else { resume_ref.clone() };
                let stream = claude
                    .run_turn_with_options(
                        &session_id,
                        &run_id_ev,
                        &expanded_model,
                        ws_root.to_string_lossy().into_owned(),
                        request.system_layers,
                        &user_prompt,
                        opts,
                        cancel,
                    )
                    .await?;
                let claude_cb = Arc::clone(&claude);
                let claude_sid_cb = session_id.clone();
                let resume_ref_of: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> =
                    Arc::new(move |_raw: &str| claude_cb.claude_session_id(&claude_sid_cb));
                let checkpoint_sink = resume_store.as_ref().map(|store| BackendCheckpointSink {
                    store: store.clone(),
                    session_id: session_id.clone(),
                    backend_kind: entry.kind.clone(),
                });
                let inner: ModelStream = Box::pin(AgyModelStreamAdapter {
                    inner: ready_deltas::backend(stream),
                    dispatcher: dispatcher.clone(),
                    session_id: session_id.clone(),
                    run_id: run_id_ev.clone(),
                    expected_resume_ref: if reset { None } else { resume_ref },
                    resume_ref_of,
                    checkpoint_sink,
                    persisted_ref: None,
                    warned_divergence: false,
                    checkpoints_committed: true,
                    pending_context_ack: transition.as_ref().map(|(seq, _)| *seq),
                });
                let wrapped: ModelStream = Box::pin(LiveBridgeStream {
                    inner,
                    dispatcher,
                    session_id,
                    step_id,
                    live_state,
                    provider_id: cache_identity["provider_id"].as_str().unwrap_or("").into(),
                    model_id: cache_identity["model_id"].as_str().unwrap_or("").into(),
                    context_window: cache_identity["context_window"].as_u64(),
                    context_window_source: cache_identity["context_window_source"].as_str().map(str::to_owned),
                    physical_window: cache_identity["physical_window"].as_u64(),
                    clamped: cache_identity["clamped"].as_bool().unwrap_or(false),
                    run_id: run_id_ev.clone(),
                    has_context_snapshot: false,
                    hot_durable: true,
                    part_failure: None,
                    pending_event: None,
                    stream_open: Arc::new(AtomicBool::new(true)),
                });
                let stream = with_request_backend(wrapped, cache_identity);
                let stream = stream.map(move |event| {
                    // Let the bridge capture the last prefix before reporting the delegation as incomplete.
                    if matches!(event, Ok(ModelEvent::Finished { .. })) {
                        if let Some(window) = window.as_ref().filter(|w| w.budget_exhausted()) {
                            return Err(ProviderError::Protocol { message: window.budget_message() });
                        }
                    }
                    event
                });
                return Ok(Box::pin(stream) as ModelStream);
            }
            // One surface for all actor-driven API codecs, including gateway and delegation requests.
            if entry.kind != "agy" || agy_gateway_enabled {
                if !api_child {
                    prepare_native_tools(&mut request, agy_mcp.supports_native_jobs(&session_id));
                }
                if let Some(store) = &resume_store {
                    let turn = crate::agy_mcp::window::WindowTurn::automatic(
                        String::new(),
                        session_id.clone(),
                        run_id_ev.clone(),
                        store.clone(),
                        dispatcher.clone(),
                        context_window,
                    )
                    .with_mistake_trial(machine_mistake_notes_enabled(store));
                    let features: Option<HarnessFeatures> = store
                        .read_with(|c| {
                            Ok(c.query_row("SELECT features_json FROM session WHERE id=?1", [&session_id], |r| {
                                r.get::<_, String>(0)
                            })?)
                        })
                        .ok()
                        .and_then(|s| serde_json::from_str(&s).ok());
                    agy_mcp.bind_api_window(&session_id, &mut request.tools_schema, turn, features.as_ref());
                }
                if !api_child {
                    sync_native_tool_surface(&mut request, &mut stable_prefix);
                }
            }
            if entry.kind == "agy" && agy_gateway_enabled {
                let prev_route = load_agy_last_route(resume_store.as_ref(), &session_id, &request.messages);
                let has_prior_assistant = request.messages.iter().any(|m| m.role == Role::Assistant);
                if prev_route == Some("agy_native") || (prev_route.is_none() && has_prior_assistant) {
                    eprintln!(
                        "warning: [agy] route_switch session={} run={} direction=off_to_on: converting pre-switch non-Gemini history to plain text parts",
                        session_id, run_id_ev
                    );
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "provider.warning",
                        Some(&run_id_ev),
                        json!({
                            "code": "AGY_ROUTE_SWITCH",
                            "direction": "off_to_on",
                            "message": "AGY 路由切换（原生→网关）：切换前的工具与思考历史已转为普通文本上下文 / Switched to AGY gateway; earlier non-Gemini history converted to plain text"
                        }),
                        None,
                        auth::now_ms(),
                    );
                }
                persist_agy_last_route(resume_store.as_ref(), &session_id, "agy_gateway");
                let agy_gateway_provider = match registry_for_gw {
                    Some(p) => p,
                    None => {
                        let mut p = harness_providers::GeminiNativeProvider::new(gw_cfg_snapshot);
                        if let Some(sidecar) = gw_sidecar {
                            p = p.with_agy_gateway_sidecar(sidecar);
                        }
                        if let Some(ref st) = resume_store {
                            p = p.with_image_resolver(Arc::new(crate::image_resolver::StoreImageResolver(st.clone())));
                        }
                        Arc::new(p)
                    }
                };
                let gw_url = agy_gateway_provider.config().base_url.clone();
                eprintln!(
                    "[agy] session={} run={} step={} model={} thinking={:?} route=agy_gateway url={}",
                    session_id, run_id_ev, step_id, request.model_id, request.thinking, gw_url
                );
                keeper.parents.lock().expect("cache parents").insert(
                    session_id.clone(),
                    crate::cache_keepalive::ParentTurnSnapshot {
                        provider_id: request.provider_id.0.clone(),
                        model_id: request.model_id.clone(),
                        tier: request.tier,
                        thinking: request.thinking,
                        system_layers: request.system_layers.clone(),
                        tools_schema: request.tools_schema.clone(),
                        sealed_at_ms: auth::now_ms(),
                        supports_fork: true,
                        fallback_reason: None,
                        supports_effort: false,
                        catalog: None,
                    },
                );
                let provider: Arc<dyn RequestProvider> = agy_gateway_provider;
                let wire = provider.prepare_with_capability_table(request, &cap_table)?;
                let sent_prompt = wire_system_prompt(&wire.payload);
                // AGY explicitly disallows cache keepalive, including on this gateway.
                // 开关打开时网关失败必须直接报错，严禁静默回退到原生 AGY。
                if let Some(dispatch) = &dispatch {
                    dispatch.begin()?;
                }
                let retry_observer = make_retry_observer(
                    dispatcher.clone(),
                    session_id.clone(),
                    run_id_ev.clone(),
                    step_id.clone(),
                    "agy".to_owned(),
                    cache_identity["model_id"].as_str().unwrap_or("").to_owned(),
                );
                let gw_start =
                    harness_providers::stream::with_retry_observer(retry_observer, provider.start(wire, cancel));
                let inner = ready_deltas::model(match keeper_http.clone() {
                    Some(client) => {
                        let ctx = harness_providers::keeper_http::NativeStreamContext {
                            session_id: session_id.clone(),
                            run_id: run_id_ev.clone(),
                            client,
                            tracker: Arc::clone(&native_stream_tracker),
                            agy_gen_id: None,
                        };
                        harness_providers::keeper_http::with_native_stream_context(ctx, gw_start).await?
                    }
                    None => gw_start.await?,
                });
                if let (Some(store), Some(prompt)) = (resume_store.as_ref(), sent_prompt.as_deref()) {
                    record_wire_system_prompt(store, &dispatcher, &session_id, &run_id_ev, &step_id, prompt).map_err(
                        |e| ProviderError::Protocol { message: format!("system prompt was sent but not saved: {e}") },
                    )?;
                }
                let mut gw_identity = cache_identity;
                gw_identity["route"] = json!("agy_gateway");
                let wrapped: ModelStream = Box::pin(LiveBridgeStream {
                    inner,
                    dispatcher,
                    session_id,
                    step_id,
                    live_state,
                    provider_id: gw_identity["provider_id"].as_str().unwrap_or("").into(),
                    model_id: gw_identity["model_id"].as_str().unwrap_or("").into(),
                    context_window: gw_identity["context_window"].as_u64(),
                    context_window_source: gw_identity["context_window_source"].as_str().map(str::to_owned),
                    physical_window: gw_identity["physical_window"].as_u64(),
                    clamped: gw_identity["clamped"].as_bool().unwrap_or(false),
                    run_id: run_id_ev.clone(),
                    has_context_snapshot: false,
                    hot_durable: true,
                    part_failure: None,
                    pending_event: None,
                    stream_open: Arc::new(AtomicBool::new(true)),
                });
                return Ok(with_request_backend(wrapped, gw_identity));
            }
            if entry.kind == "agy" {
                cache_identity["route"] = json!("agy_native");
                let cancel = cancel.child_token();
                request.model_id = expanded_model;
                if request.messages.iter().flat_map(|m| &m.blocks).any(|b| matches!(b, Block::Image { .. })) {
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "provider.warning",
                        Some(&run_id_ev),
                        json!({"code":"AGY_IMAGES_SKIPPED", "message":"图片未送达：AGY 已跳过图片以保护本地会话上限 / Images skipped to protect AGY local data limit"}),
                        None,
                        auth::now_ms(),
                    );
                }
                let agy = agy_bridge
                    .ok_or_else(|| ProviderError::CapabilityUnsupported { capability: "agy_bridge".to_owned() })?;
                let (endpoint, token, ws_root) =
                    agy_mcp.session_env(&session_id).map_err(|message| ProviderError::Protocol { message })?;
                let agy_mcp_cb = Arc::clone(&agy_mcp);
                let sid_cb = session_id.clone();
                let run_cb = run_id_ev.clone();
                let turn_cancel_cb = cancel.clone();
                let input_control_cb = input_control.clone();
                // 每回合按思考档位展开模型 ID 传给 --model；实测续接 --conversation 时采用新档位，故可下发 effort。
                // Each turn passes the level-expanded model ID; resumed conversations honor it (verified 2026-11-18).
                let catalog = agy_mcp
                    .pin_turn_tools(&session_id, &request.tools_schema, true)
                    .map_err(|message| ProviderError::Protocol { message })?;
                let (catalog, window) = match &resume_store {
                    Some(store) => agy_mcp.pin_agy_window(
                        &session_id,
                        catalog,
                        run_id_ev.clone(),
                        store.clone(),
                        dispatcher.clone(),
                        context_window,
                        machine_mistake_notes_enabled(store),
                    ),
                    None => (catalog, None),
                };
                harness_context::apply_bridge_tool_surface(&mut request.system_layers, &catalog.tools);
                let mcp_env = AgyMcpSessionEnv {
                    catalog_id: Some(catalog.id),
                    tool_definitions: catalog.tools,
                    endpoint,
                    token,
                    tool_cancel: None,
                    tool_activity: agy_mcp.tool_activity(&session_id),
                    on_turn_tool_cancel: Some(Arc::new(move |tc| {
                        agy_mcp_cb.set_bridge_turn_with_control(
                            &sid_cb,
                            run_cb.clone(),
                            &turn_cancel_cb,
                            tc,
                            Some(input_control_cb.clone()),
                        );
                        agy_mcp_cb.set_bridge_window(&sid_cb, window.clone());
                    })),
                };
                let mut user_prompt = native_user_text(&request.messages);
                let prev_route = load_agy_last_route(resume_store.as_ref(), &session_id, &request.messages);
                let switched_from_gateway = prev_route == Some("agy_gateway");
                // 重启续接：从 store 读回该会话的 AGY conversation_id 并注入会话状态；
                // 若刚从 agy_gateway 切回原生 AGY（开→关），必须丢弃旧 CLI conversation 并附带网关阶段摘要新开会话。
                let mut resume_ref =
                    resume_store.as_ref().and_then(|store| load_backend_resume(store, &entry.kind, &session_id));
                if switched_from_gateway {
                    agy.close_session(&session_id);
                    if let Some(store) = resume_store.as_ref() {
                        checkpoints::clear_backend_resume(store, &entry.kind, &session_id);
                    }
                    resume_ref = None;
                    let summary = summarize_gateway_history_for_native_switch(&request.messages);
                    if !summary.is_empty() {
                        user_prompt = format!("[AGY Gateway Route-Switch Summary]\n{summary}\n\n{user_prompt}");
                    }
                    eprintln!(
                        "warning: [agy] route_switch session={} run={} direction=on_to_off: opened new CLI conversation with bounded gateway summary ({} chars)",
                        session_id,
                        run_id_ev,
                        summary.len()
                    );
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "provider.warning",
                        Some(&run_id_ev),
                        json!({
                            "code": "AGY_ROUTE_SWITCH",
                            "direction": "on_to_off",
                            "message": "AGY 路由切换（网关→原生）：已新建 CLI 会话并附带网关阶段对话摘要 / Switched back to native AGY CLI; started new conversation with gateway summary"
                        }),
                        None,
                        auth::now_ms(),
                    );
                }
                persist_agy_last_route(resume_store.as_ref(), &session_id, "agy_native");
                keeper.parents.lock().expect("cache parents").insert(
                    session_id.clone(),
                    crate::cache_keepalive::ParentTurnSnapshot {
                        provider_id: request.provider_id.0.clone(),
                        model_id: request.model_id.clone(),
                        tier: request.tier,
                        thinking: request.thinking,
                        system_layers: request.system_layers.clone(),
                        tools_schema: request.tools_schema.clone(),
                        sealed_at_ms: auth::now_ms(),
                        supports_fork: false,
                        fallback_reason: Some("agy_channel_unsupported".to_owned()),
                        supports_effort: false,
                        catalog: None,
                    },
                );
                let transition = resume_store
                    .as_ref()
                    .map(|s| pending_backend_context(s, &session_id, &entry.kind))
                    .transpose()?
                    .flatten();
                let mut handed_over: Option<&[Message]> = None;
                if let Some((_, spec)) = &transition {
                    agy.close_session(&session_id);
                    request.system_layers.push(conversation_text(spec.active_messages.iter(), context_window));
                    handed_over = Some(&spec.active_messages);
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "provider.warning",
                        Some(&run_id_ev),
                        json!({"code":"AGY_HANDOFF_REBUILD","message":"AGY 不支持闪回：新建 conversation 并带上下文前缀 / AGY rebuilds a new conversation with context prefix"}),
                        None,
                        auth::now_ms(),
                    );
                }
                // The gateway summary above already covers every earlier turn.
                if !switched_from_gateway {
                    let continues = transition.is_none()
                        && (resume_ref.is_some() || agy.session_conversation_id(&session_id).is_some());
                    let (_, unseen) =
                        unseen_history(&request.messages, handed_over, continues, &entry.kind, context_window);
                    if !unseen.is_empty() {
                        user_prompt = with_unseen_history(user_prompt, &unseen);
                        if transition.is_none() {
                            note_context_rebuilt(&dispatcher, &session_id, &run_id_ev, continues);
                        }
                    }
                }
                if let Some(ref persisted) = resume_ref.as_ref().filter(|_| transition.is_none()) {
                    if !agy.restore_conversation(&session_id, persisted) {
                        append_observed_event(
                            &dispatcher,
                            &session_id,
                            "provider.warning",
                            Some(&run_id_ev),
                            json!({
                                "message": format!(
                                    "AGY_RESUME_IGNORED: 内存中已有另一个 AGY conversation，本回合沿用内存值而非持久化值 {persisted}"
                                ),
                                "persisted_session_ref": persisted,
                            }),
                            None,
                            auth::now_ms(),
                        );
                    }
                }

                let mut agy_resident = false;
                if let Some(store) = resume_store.as_ref() {
                    if let Ok(serialized) = store.read_with(|c| {
                        Ok(c.query_row("SELECT features_json FROM session WHERE id=?1", [&session_id], |r| {
                            r.get::<_, String>(0)
                        })?)
                    }) {
                        if let Ok(features) = serde_json::from_str::<HarnessFeatures>(&serialized) {
                            agy_resident = features.agy_resident;
                        }
                    }
                }
                eprintln!(
                    "[agy] session={} run={} step={} model={} route=agy_native resident={}",
                    session_id, run_id_ev, step_id, request.model_id, agy_resident
                );
                if !agy_resident || !agy.has_resident_process(&session_id) {
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "provider.warning",
                        Some(&run_id_ev),
                        json!({"code":"AGY_STARTING","message":"AGY 回合已提交；启动或输出超时将失败，可重试 / AGY request submitted; bounded startup and output waits"}),
                        None,
                        auth::now_ms(),
                    );
                }
                let stream = agy
                    .run_turn_with_options(
                        &session_id,
                        &run_id_ev,
                        &request.model_id,
                        ws_root.to_string_lossy().into_owned(),
                        request.system_layers,
                        &user_prompt,
                        harness_providers::AgyTurnOptions { mcp_env: Some(mcp_env), resident: agy_resident },
                        cancel,
                    )
                    .await?;
                let resume_ref_of: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> =
                    Arc::new(|raw: &str| Some(raw.trim().to_owned()).filter(|s| !s.is_empty()));
                let checkpoint_sink = resume_store.as_ref().map(|store| BackendCheckpointSink {
                    store: store.clone(),
                    session_id: session_id.clone(),
                    backend_kind: entry.kind.clone(),
                });
                let inner: ModelStream = Box::pin(AgyModelStreamAdapter {
                    inner: ready_deltas::backend(stream),
                    dispatcher: dispatcher.clone(),
                    session_id: session_id.clone(),
                    run_id: run_id_ev.clone(),
                    expected_resume_ref: resume_ref,
                    resume_ref_of,
                    checkpoint_sink,
                    persisted_ref: None,
                    warned_divergence: false,
                    checkpoints_committed: true,
                    pending_context_ack: transition.as_ref().map(|(seq, _)| *seq),
                });
                let wrapped: ModelStream = Box::pin(LiveBridgeStream {
                    inner,
                    dispatcher,
                    session_id,
                    step_id,
                    live_state,
                    provider_id: cache_identity["provider_id"].as_str().unwrap_or("").into(),
                    model_id: cache_identity["model_id"].as_str().unwrap_or("").into(),
                    context_window: cache_identity["context_window"].as_u64(),
                    context_window_source: cache_identity["context_window_source"].as_str().map(str::to_owned),
                    physical_window: cache_identity["physical_window"].as_u64(),
                    clamped: cache_identity["clamped"].as_bool().unwrap_or(false),
                    run_id: run_id_ev.clone(),
                    has_context_snapshot: false,
                    hot_durable: true,
                    part_failure: None,
                    pending_event: None,
                    stream_open: Arc::new(AtomicBool::new(true)),
                });
                return Ok(with_request_backend(wrapped, cache_identity));
            }

            let provider = entry.provider.ok_or_else(|| ProviderError::AuthRequired {
                message: format!("API key missing for provider {}", entry.id),
            })?;
            // A new Ultra root may deliberately start on a native API tier.
            let team_root = ultra_root;
            let team_child = child.as_ref().is_some_and(|c| c.native_team);
            let team_lead = child.as_ref().is_some_and(|c| c.team_lead);
            agy_mcp.set_team_access(&session_id, team_root, team_child, team_lead);
            crate::agy_mcp::team::extend_native_schema(&mut request.tools_schema, team_root, team_child, team_lead);
            if !api_child {
                sync_native_tool_surface(&mut request, &mut stable_prefix);
            }
            let pending_team = if team_root || team_child {
                if let Some(store) = resume_store.as_ref() {
                    // This may be the only API send after a handoff. Do not leave item 9 behind.
                    let offer = store
                        .read_with(|db| harness_store::team::offer_window(db, &session_id))
                        .map_err(team_delivery_error)?;
                    append_team_offer(&mut request, offer)
                } else {
                    None
                }
            } else {
                None
            };
            keeper.parents.lock().expect("cache parents").insert(
                session_id.clone(),
                crate::cache_keepalive::ParentTurnSnapshot {
                    provider_id: request.provider_id.0.clone(),
                    model_id: request.model_id.clone(),
                    tier: request.tier,
                    thinking: request.thinking,
                    system_layers: request.system_layers.clone(),
                    tools_schema: request.tools_schema.clone(),
                    sealed_at_ms: auth::now_ms(),
                    supports_fork: true,
                    fallback_reason: None,
                    supports_effort: false,
                    catalog: None,
                },
            );
            // Only the actual primary native API step can see the current confirmed rule.
            // The parent fork snapshot above, bridge transcripts and shadow consults do not.
            let constraint =
                match resume_store.as_ref().filter(|_| !api_child && session_constraint::compatible_route(&entry.kind))
                {
                    Some(store) => session_constraint::load(store, &session_id, None).map_err(|_| {
                        ProviderError::Protocol { message: "Could not load confirmed session constraint".into() }
                    })?,
                    None => None,
                };
            let mut cache_identity = cache_identity;
            let has_constraint = constraint.is_some();
            if let Some(constraint) = constraint {
                cache_identity["session_constraint_revision"] = json!(constraint.revision());
                constraint.attach(&mut request);
            }
            request.model_id = expanded_model;
            let mut wire = match (entry.kind.as_str(), stable_prefix) {
                ("responses", Some(prefix)) => {
                    provider.prepare_with_stable_developer_prefix(request, &cap_table, &prefix)?
                }
                _ => provider.prepare_with_capability_table(request, &cap_table)?,
            };
            let sent_prompt = wire_system_prompt(&wire.payload);
            crate::cache_keepalive::set_wire_ttl(&entry.kind, &mut wire.payload, keeper_policy.ttl_secs);
            if wire.payload.get("max_output_tokens").is_some() {
                wire.payload["store"] = json!(false);
            }
            // Confirmed rules are sent only on real requests, never via idle wire replay.
            // A dormant cache probe must never replay a real Persistent inference request.
            if persistent {
                keeper.native.lock().expect("cache native").remove(&session_id);
            }
            let mut exact_wire = (!has_constraint && !persistent).then(|| wire.clone());
            if !child.as_ref().is_some_and(|c| c.resident) {
                if let Some(exact) = exact_wire.take() {
                    keeper.remember_native(session_id.clone(), cache_registration.clone(), exact);
                }
            }
            // Reading the user key may start a process on Windows; keep it off the async worker.
            let fingerprint = {
                let catalog = Arc::clone(&catalog);
                let id = entry.id.clone();
                tokio::task::spawn_blocking(move || catalog.fingerprint(&id)).await.unwrap_or_default()
            };
            if let Some(dispatch) = &dispatch {
                dispatch.begin()?;
            }
            let retry_observer = make_retry_observer(
                dispatcher.clone(),
                session_id.clone(),
                run_id_ev.clone(),
                step_id.clone(),
                entry.id.clone(),
                cache_identity["model_id"].as_str().unwrap_or("").to_owned(),
            );
            let std_start =
                harness_providers::stream::with_retry_observer(retry_observer, provider.start(wire, cancel));
            let started = match keeper_http.filter(|_| !persistent) {
                Some(client) => {
                    let ctx = harness_providers::keeper_http::NativeStreamContext {
                        session_id: session_id.clone(),
                        run_id: run_id_ev.clone(),
                        client,
                        tracker: Arc::clone(&native_stream_tracker),
                        agy_gen_id: None,
                    };
                    harness_providers::keeper_http::with_native_stream_context(ctx, std_start).await
                }
                None => std_start.await,
            };
            let inner = match started {
                Ok(stream) => stream,
                Err(error) => {
                    catalog.observe(
                        &entry.id,
                        &fingerprint,
                        &Err(error.clone()),
                        resume_store.as_ref(),
                        &dispatcher,
                        &session_id,
                    );
                    return Err(error);
                }
            };
            if let (Some(store), Some(prompt)) = (resume_store.as_ref(), sent_prompt.as_deref()) {
                record_wire_system_prompt(store, &dispatcher, &session_id, &run_id_ev, &step_id, prompt).map_err(
                    |e| ProviderError::Protocol { message: format!("system prompt was sent but not saved: {e}") },
                )?;
            }
            if let Some(exact_wire) = exact_wire {
                keeper.remember_native(session_id.clone(), cache_registration, exact_wire);
            }
            // start returned the response stream for this exact prepared wire.
            // A prepare failure, rejected send, preview or prefetch never advances the cursor.
            if let Some((through, note)) = pending_team {
                input_control.record_sent_team_note(note);
                let sid = session_id.clone();
                if let Err(error) = resume_store
                    .as_ref()
                    .expect("team delivery store")
                    .write_with(move |tx, _| harness_store::team::advance(tx, &sid, through))
                {
                    // The sent response is still valid. Keep it, as on the SDK path.
                    eprintln!("Ultra team delivery cursor was not saved: {error}");
                }
            }
            let inner: ModelStream = Box::pin(crate::provider_catalog::HealthStream {
                inner: ready_deltas::model(inner),
                catalog,
                provider_id: entry.id,
                fingerprint,
                store: resume_store,
                dispatcher: dispatcher.clone(),
                session_id: session_id.clone(),
            });
            let wrapped: ModelStream = Box::pin(LiveBridgeStream {
                inner,
                dispatcher,
                session_id,
                step_id,
                live_state,
                provider_id: cache_identity["provider_id"].as_str().unwrap_or("").into(),
                model_id: cache_identity["model_id"].as_str().unwrap_or("").into(),
                context_window: cache_identity["context_window"].as_u64(),
                context_window_source: cache_identity["context_window_source"].as_str().map(str::to_owned),
                physical_window: cache_identity["physical_window"].as_u64(),
                clamped: cache_identity["clamped"].as_bool().unwrap_or(false),
                run_id: run_id_ev.clone(),
                has_context_snapshot: false,
                hot_durable: true,
                part_failure: None,
                pending_event: None,
                stream_open: Arc::new(AtomicBool::new(true)),
            });
            Ok(with_request_backend(wrapped, cache_identity))
        })
    }
}

fn team_delivery_error(error: harness_store::StoreError) -> ProviderError {
    ProviderError::Protocol { message: format!("Ultra team delivery: {error}") }
}

pub(super) fn append_team_offer(
    request: &mut PreparedRequest,
    offer: Option<harness_store::team::TeamOffer>,
) -> Option<(i64, Message)> {
    let offer = offer?;
    let note = Message {
        id: harness_types::MessageId::new(format!("team-{}-{}", request.session_id.as_str(), offer.through)),
        seq: request.messages.last().map_or(1, |m| m.seq + 1),
        role: Role::User,
        blocks: vec![Block::HarnessNote { source: "team".into(), text: offer.text }],
        source: Provenance::CoreSynthetic,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    request.messages.push(note.clone());
    Some((offer.through, note))
}

/// 真实预取决策模型适配器：调用 low 档位 RequestProvider 并解析 JSON 切片决策。
fn with_request_backend(stream: ModelStream, identity: Value) -> ModelStream {
    let item = harness_types::NativeItem {
        backend: identity["kind"].as_str().unwrap_or("").into(),
        kind: "request_backend".into(),
        payload: identity,
    };
    Box::pin(futures_util::stream::once(async move { Ok(ModelEvent::NativeItemCaptured { item }) }).chain(stream))
}

fn native_user_prompt(
    store: Option<&Store>,
    messages: &[Message],
    restore_history: bool,
) -> std::result::Result<Vec<Value>, ProviderError> {
    crate::image_resolver::native_images(store, messages, restore_history)
}

fn native_user_text(messages: &[Message]) -> String {
    let Some(last) = messages
        .iter()
        .rposition(|m| m.role == Role::User || (m.role == Role::System && message_text(m).starts_with("[ANTI-SLUMP:")))
    else {
        return String::new();
    };
    let mut first = last;
    while first > 0 && messages[first - 1].role == Role::User {
        first -= 1;
    }
    messages[first..=last].iter().map(message_text).collect::<Vec<_>>().join("\n")
}

pub(super) fn message_text(m: &Message) -> String {
    m.blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(text.clone()),
            Block::SystemSquash { summary, .. } => Some(summary.clone()),
            Block::PrefetchedContext { slices } => Some(
                slices
                    .iter()
                    .map(|s| {
                        format!(
                            "<prefetched_slice path=\"{}\" lines=\"{}-{}\" rev=\"{}\">\n{}\n</prefetched_slice>",
                            s.path, s.start_line, s.end_line, s.rev_short, s.verbatim_lines
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Block::HarnessNote { source, text } => Some(harness_types::format_harness_note(source, text)),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 本回合用户消息的起点 / Where the current group of user messages starts.
fn current_turn_start(messages: &[Message]) -> usize {
    messages.iter().rposition(|m| m.role == Role::User).map_or(messages.len(), |mut first| {
        while first > 0 && messages[first - 1].role == Role::User {
            first -= 1;
        }
        first
    })
}

/// 原生会话还没见过的历史：起点和正文。新会话缺全部；续接的会话缺别的后端回答的那几轮；
/// 刚按持久激活重建的会话（`handed_over`）只缺激活之后的消息。
/// Earlier messages a native conversation has not seen: where they start, and their text. A new one has seen
/// nothing, a resumed one missed the turns another backend answered since its own last answer, and one rebuilt
/// from an accepted activation (`handed_over`) only what came after it.
fn unseen_history(
    messages: &[Message],
    handed_over: Option<&[Message]>,
    continues: bool,
    kind: &str,
    context_window: Option<u64>,
) -> (Option<usize>, String) {
    let prior = &messages[..current_turn_start(messages)];
    // request_backend names the backend that really answered; `source` keeps the primary after a fallback.
    let last_answer = |own: bool| {
        prior.iter().rposition(|m| {
            m.native_items.iter().any(|item| item.kind == "request_backend" && (item.backend == kind) == own)
        })
    };
    let first = if handed_over.is_some() || !continues {
        Some(0)
    } else {
        last_answer(false).and_then(|other| match last_answer(true) {
            Some(own) if own > other => None,
            own => Some(own.map_or(0, |index| index + 1)),
        })
    };
    let text = first.map_or_else(String::new, |first| {
        let seen = handed_over.unwrap_or_default();
        conversation_text(prior[first..].iter().filter(|m| !seen.iter().any(|s| s.id == m.id)), context_window)
    });
    (first, text)
}

fn with_unseen_history(user_prompt: String, unseen: &str) -> String {
    if unseen.is_empty() {
        return user_prompt;
    }
    format!("[Accepted public conversation so far, for context only]\n{unseen}\n\n[Current request]\n{user_prompt}")
}

fn note_context_rebuilt(dispatcher: &Dispatcher, session_id: &str, run_id: &str, continues: bool) {
    let message = if continues {
        "切换模型：已把其他模型回答的内容补给原来的会话 / Model switched; added the turns other models answered"
    } else {
        "切换模型：已使用公开正文重建独立原生会话，不转交前一模型的 thinking / Model switched with public text only"
    };
    append_observed_event(
        dispatcher,
        session_id,
        "provider.warning",
        Some(run_id),
        json!({"code":"MODEL_SWITCH_CONTEXT_REBUILT","message":message}),
        None,
        auth::now_ms(),
    );
}

/// 历史消息写成提示正文：保留角色，工具往来各压成一行；超过窗口一半时省略最旧的并写明。
/// Earlier messages as prompt text. Roles stay and tool traffic becomes one line each; beyond half of the
/// context window the oldest messages are left out, and the text says so.
fn conversation_text<'a>(
    messages: impl DoubleEndedIterator<Item = &'a Message>,
    context_window: Option<u64>,
) -> String {
    let mut left = context_window.unwrap_or(200_000) / 2;
    let mut omitted = 0;
    let mut lines = Vec::new();
    for message in messages.rev() {
        let mut parts = vec![message_text(message)];
        parts.extend(message.blocks.iter().filter_map(tool_line));
        parts.retain(|part| !part.trim().is_empty());
        if parts.is_empty() {
            continue;
        }
        if left == 0 {
            omitted += 1;
            continue;
        }
        let line = format!("{:?}: {}", message.role, parts.join("\n"));
        let tokens = harness_context::estimate_tokens(&line);
        lines.push(harness_context::truncate_to_token_budget(&line, left));
        left = left.saturating_sub(tokens);
    }
    if omitted > 0 {
        lines.push(format!("[更早的 {omitted} 条消息因长度省略 / {omitted} earlier messages omitted for length]"));
    }
    lines.reverse();
    lines.join("\n")
}

fn tool_line(block: &Block) -> Option<String> {
    match block {
        Block::ToolUse { name, input, .. } => {
            let args = serde_json::to_string(input).unwrap_or_default();
            Some(format!("[tool call {name}({})]", clip_summary_snippet(&args, 120)))
        }
        Block::ToolResult { content, is_error, .. } => {
            let status = if *is_error { "error" } else { "ok" };
            Some(format!("[tool result ({status}): {}]", clip_summary_snippet(content, 160)))
        }
        _ => None,
    }
}

fn load_agy_last_route(store: Option<&Store>, session_id: &str, messages: &[Message]) -> Option<&'static str> {
    if let Some(s) = store {
        let key = format!("agy_route:{session_id}");
        if let Ok(Some(val)) = s.read_with(move |c| {
            let mut q = c.prepare("SELECT value_json FROM meta WHERE key=?1")?;
            let mut rows = q.query([&key])?;
            Ok(if let Some(row) = rows.next()? {
                serde_json::from_str::<String>(&row.get::<_, String>(0)?).ok()
            } else {
                None
            })
        }) {
            match val.as_str() {
                "agy_gateway" => return Some("agy_gateway"),
                "agy_native" => return Some("agy_native"),
                _ => {}
            }
        }
    }
    messages.iter().rev().find(|m| m.role == Role::Assistant).and_then(|m| {
        if m.native_items.iter().any(|i| {
            i.backend == harness_providers::gemini_native::GEMINI_NATIVE_BACKEND
                || (i.kind == "request_backend"
                    && i.payload.get("route").and_then(Value::as_str) == Some("agy_gateway"))
        }) {
            Some("agy_gateway")
        } else if matches!(&m.source, Provenance::Model { provider_id, .. } if provider_id.as_str() == "agy") {
            Some("agy_native")
        } else {
            None
        }
    })
}

fn persist_agy_last_route(store: Option<&Store>, session_id: &str, route: &str) {
    let Some(s) = store else {
        return;
    };
    let key = format!("agy_route:{session_id}");
    let val = json!(route).to_string();
    let _ = s.write_with(move |tx, _| {
        tx.execute(
            "INSERT INTO meta(key,value_json) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
            (&key, &val),
        )?;
        Ok(())
    });
}

fn clip_summary_snippet(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}...")
    }
}

fn summarize_gateway_history_for_native_switch(messages: &[Message]) -> String {
    let cutoff = match messages
        .iter()
        .rposition(|m| m.role == Role::User || (m.role == Role::System && message_text(m).starts_with("[ANTI-SLUMP:")))
    {
        Some(mut first) => {
            while first > 0 && messages[first - 1].role == Role::User {
                first -= 1;
            }
            first
        }
        None => messages.len(),
    };
    let history = &messages[..cutoff];
    if history.is_empty() {
        return String::new();
    }
    const MAX_RECENT_MESSAGES: usize = 16;
    let start = history.len().saturating_sub(MAX_RECENT_MESSAGES);
    let mut lines = Vec::new();
    for m in &history[start..] {
        let role_label = match m.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "Tool",
            Role::System => "System",
        };
        let mut parts = Vec::new();
        for b in &m.blocks {
            match b {
                Block::Text { text } if !text.trim().is_empty() => {
                    parts.push(clip_summary_snippet(text, 300));
                }
                Block::SystemSquash { summary, .. } if !summary.trim().is_empty() => {
                    parts.push(clip_summary_snippet(summary, 300));
                }
                other => parts.extend(tool_line(other)),
            }
        }
        if !parts.is_empty() {
            lines.push(format!("{role_label}: {}", parts.join(" | ")));
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    harness_context::truncate_to_token_budget(&lines.join("\n"), 1200)
}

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
