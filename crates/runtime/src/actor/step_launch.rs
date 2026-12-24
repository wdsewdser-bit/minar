//! Prepares the next request of a turn and starts it.

use super::window::handoff_reason_label;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    // All continuations (including early-stop rescue, error fallback and rollover) join
    // here, after the previous step has settled and before taking Once or numbering a request.
    pub(super) fn before_next_step(&mut self, turn: &mut ActiveTurn) {
        if turn.native_arm.is_some() {
            turn.phase = InFlightPhase::BeforeNextStep(turn.cancel.clone());
            return;
        }
        if let Some(text) = turn.pending_verdict.take() {
            turn.messages.push(self.make_message(
                Role::User,
                vec![Block::HarnessNote { source: "hot_deploy".into(), text }],
                Provenance::CoreSynthetic,
            ));
        }
        self.launch_next_step(turn);
    }

    /// Whether moving between these targets rewrites the prefix the provider has cached.
    pub(super) fn switch_breaks_cache(&self, from: &ResolvedModelTarget, to: &ResolvedModelTarget) -> bool {
        let binding = |target: &ResolvedModelTarget| harness_types::TierBindingTarget {
            provider_id: target.provider_id.clone(),
            model_id: target.model_id.clone(),
            default_thinking: target.thinking,
        };
        harness_types::auto_tier::tier_switch_breaks_cache(
            &self.backend.tier_cache_provider_kind(&from.provider_id),
            &binding(from),
            &binding(to),
        )
    }

    /// Capabilities for routing `selector`. A provider declares one value for all its models, so an
    /// effort change that keeps the prefix has to be recognised from the two targets; otherwise a
    /// large window sends it to a shadow consult and the main line never changes level.
    pub(super) fn switch_capabilities(&self, selector: &ModelSelector) -> RequestCapabilities {
        let mut caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
        if let Ok(preview) = self.tier_router.preview_override(selector, &caps, self.estimated_window_tokens) {
            caps.lossless_thinking_switch |= !self.switch_breaks_cache(&preview.previous, &preview.active);
        }
        caps
    }

    pub(super) fn launch_next_step(&mut self, turn: &mut ActiveTurn) {
        if let Some(pending_once) = self.pending_once_override.take() {
            let caps = self.switch_capabilities(&pending_once);
            match self.tier_router.apply_override(pending_once, &caps, self.estimated_window_tokens) {
                Ok(outcome) => {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if outcome.previous != outcome.active {
                        turn.events.push(outcome.event.clone());
                    }
                    turn.shadowed_target = None;
                    turn.override_outcomes.push(outcome);
                }
                Err(rej) => {
                    turn.rejections.push(rej);
                }
            }
        }
        let routed = self.tier_router.active().clone();
        turn.step_routing_mode = std::mem::replace(&mut self.next_step_routing_mode, RoutingMode::InPlace);
        if turn.step_routing_mode == RoutingMode::ShadowConsultAndInject {
            let request = self.shadow_consult_request(turn, &routed);
            let store = self.metered_store();
            turn.step_provider_id = self.tier_router.baseline().provider_id.clone();
            turn.phase = InFlightPhase::ShadowConsult(
                routed,
                tokio::spawn(execute_shadow_consult(
                    Arc::clone(&self.backend),
                    request,
                    turn.cancel.child_token(),
                    store,
                    self.clock.clone(),
                )),
            );
            return;
        }
        let target =
            if turn.shadowed_target.as_ref() == Some(&routed) { self.tier_router.baseline().clone() } else { routed };
        self.launch_main_step(turn, target);
    }

    pub(super) fn launch_main_step(&mut self, turn: &mut ActiveTurn, active: ResolvedModelTarget) {
        let boundary = std::mem::take(&mut turn.tool_boundary);
        let injection_allowed = boundary
            && turn.last_executed_target.as_ref() == Some(&active)
            && turn.step_routing_mode == RoutingMode::InPlace
            && !turn.cancel.is_cancelled()
            && turn.request.job_notification_meta.is_none()
            && turn.deferred_job_receipts.as_ref().is_none_or(|(_, ids)| ids.is_empty())
            && self.backend.input_boundary(&self.session_id, &active.provider_id, &turn.run_id) == InputBoundary::Api
            && self.tower_engine.is_some();
        turn.last_executed_target = Some(active.clone());
        turn.step_provider_id = active.provider_id.clone();
        turn.step_model_id = active.model_id.clone();
        turn.step_ran_with_once = self.tier_router.active_override_duration() == Some(OverrideDuration::Once);
        if turn.steps_executed == 0 {
            if let Some(PersistentEvent::RunStarted { tier, backend, model, thinking, .. }) =
                turn.events.iter_mut().find(|event| matches!(event, PersistentEvent::RunStarted { .. }))
            {
                *tier = active.tier;
                *backend = active.provider_id.0.clone();
                *model = active.model_id.clone();
                *thinking = active.thinking;
            }
        }
        let target = &active;
        let window = self.backend.context_window_for(&target.provider_id, &target.model_id);
        let native_bytes = self.backend.session_data_bytes(&self.session_id);
        let serialized_bytes =
            if window.is_some() { estimate_serialized_window_bytes(&self.window_messages) } else { 0 };
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.update_routed_context(window, native_bytes.max(serialized_bytes));
        }
        let step_num = turn.steps_executed + 1;
        let caps = self.backend.capabilities_for(&active.provider_id);

        // 回合首步请求组装前评估真实空闲缓存 TTL，防止缓存静默失效继续冷扩。
        if turn.steps_executed == 0 && self.in_turn_rollover_limit.is_none() {
            if let Some(engine_ref) = self.tower_engine.as_ref() {
                let idle_secs = self
                    .last_cache_activity_ms
                    .map(|last_ms| ((self.clock.now_ms() - last_ms).max(0) / 1000) as u64)
                    .unwrap_or(0);
                let (usage_tokens, usage_source) = self.effective_window_input_tokens();
                let decision = engine_ref.evaluate_handoff(usage_tokens, &self.features, &caps, Some(idle_secs));
                let decision = if self.model_managed_window(&target.provider_id) {
                    engine_ref.soften_for_model_managed(decision, &self.features, &caps, Some(idle_secs))
                } else {
                    decision
                };
                let force_reason = match decision.action {
                    HandoffAction::ForceHandoff { reason } => Some(reason),
                    HandoffAction::MicroWindowRebuild => Some(HandoffReason::AgyMicroWindow),
                    _ => None,
                };
                let auto_force = engine_ref.config().auto_handoff_on_force
                    && !self.handoff_blocked_by_background(&target.provider_id);
                if let Some(reason) = force_reason {
                    if auto_force {
                        let engine_mut = self.tower_engine.as_mut().expect("checked");
                        let handoff_opt = {
                            let trigger = harness_types::HandoffTrigger {
                                handoff_reason: handoff_reason_label(reason).to_string(),
                                usage_tokens: Some(usage_tokens),
                                usage_source: Some(
                                    match usage_source {
                                        WindowUsageSource::ReportedCanonical => "reported_canonical",
                                        WindowUsageSource::LocalEstimated => "local_estimated",
                                    }
                                    .to_string(),
                                ),
                                effective_limit: Some(decision.effective_limit),
                                idle_secs: self.last_cache_activity_ms.map(|_| idle_secs),
                            };
                            match crate::rewind::execute_store_skeletal_handoff_with_trigger(
                                &self.store,
                                &self.session_id,
                                engine_mut,
                                &self.features,
                                &self.window_messages,
                                reason,
                                self.last_file_change_cut,
                                Some(trigger),
                            ) {
                                Ok(out) => {
                                    for (_, ev) in out.persisted_events {
                                        turn.events.push(ev);
                                    }
                                    apply_checkpoint_sealed(
                                        &mut self.checkpoints,
                                        &mut self.active_checkpoint,
                                        &mut self.tx_start_checkpoint,
                                        out.sealed_checkpoint,
                                    );
                                    Some(out.handoff)
                                }
                                Err(err) => {
                                    turn.warnings.push(EphemeralNotification::ServerWarning {
                                        code: "HANDOFF_PERSIST_ERROR".to_string(),
                                        message: err.to_string(),
                                    });
                                    None
                                }
                            }
                        };
                        if let Some(handoff) = handoff_opt {
                            self.window_messages = handoff.retained_messages;
                            self.tx_start_checkpoint = None;
                            self.exploration_basis_checkpoint = None;
                            self.cumulative_tx_exploration_tokens = 0;
                            self.cumulative_tx_thinking_tokens = 0;
                            self.last_cache_activity_ms = None;
                            self.invalidate_cache("context_changed");
                            self.last_canonical_input_usage = None;
                            self.estimated_window_tokens = 0;
                            self.window_usage_source = WindowUsageSource::LocalEstimated;
                            self.tier_router.notify_all_context_compacted();
                            self.hot_cache_preserved = false;
                            turn.pre_request_handoff_decision = Some(decision);
                        }
                    } else if decision.action != HandoffAction::None {
                        turn.pre_request_handoff_decision = Some(decision);
                    }
                } else if decision.action != HandoffAction::None {
                    turn.pre_request_handoff_decision = Some(decision);
                }
            }
        }

        let mcp_tools = self.tools.mcp_tools_schema();
        let route_kind = self.backend.tier_cache_provider_kind(&active.provider_id);
        let native_api =
            self.backend.input_boundary(&self.session_id, &active.provider_id, &turn.run_id) == InputBoundary::Api;
        let deploy_schema = native_api.then(|| self.tools.hot_deploy_tool_schema()).flatten();
        let measure_native_finalization = deploy_schema.is_some();
        let (system_layers, mut req_messages, tools_schema, stable_prefix) =
            if let Some(engine) = self.tower_engine.as_mut() {
                // The only copy of the prompt in this step; the request owns it from here on.
                let mut combined_window = Vec::with_capacity(self.window_messages.len() + turn.messages.len());
                combined_window.extend_from_slice(&self.window_messages);
                combined_window.extend_from_slice(&turn.messages);
                let mcp_skills = self.tools.mcp_skills_entries();
                // An inherited prompt keeps the tool catalog of its own run, so this one host
                // tool is patched in afterwards.
                let mut assembled = engine.assemble_request_with_mcp_and_tools_patch(
                    &self.features,
                    &caps,
                    combined_window,
                    &turn.request.prefetched_slices,
                    self.completed_turns == 0,
                    &mcp_tools,
                    &mcp_skills,
                    |schema| {
                        if native_api {
                            hot::apply_deploy_catalog(schema, deploy_schema.as_ref());
                        }
                    },
                );
                // Only freshly assembled standing layers are classified. An inherited
                // prompt can be one flattened layer of unknown provenance.
                let stable_prefix = (engine.state().inherited_prompt_prefix.is_none()
                    && route_kind == "responses"
                    && self.in_turn_rollover_limit.is_none())
                .then(|| StableDeveloperPrefix::capture(&assembled.system_layers))
                .flatten();
                // The prompt moves into the request. Later readers need only the hashes and the budget.
                let mut layers = std::mem::take(&mut assembled.system_layers);
                layers.extend(turn.request.system_layers.iter().cloned());
                let msgs = std::mem::take(&mut assembled.messages);
                let schema = std::mem::take(&mut assembled.tools_schema);
                turn.last_assembled = Some(assembled.clone());
                self.last_assembled = Some(assembled);
                (layers, msgs, schema, stable_prefix)
            } else {
                let mut schema = tool_surface_for_features(&self.features);
                harness_context::sandwich::append_sorted_extra_tools(&mut schema, &mcp_tools);
                if native_api {
                    hot::apply_deploy_catalog(&mut schema, deploy_schema.as_ref());
                }
                (turn.request.system_layers.clone(), turn.messages.clone(), schema, None)
            };

        let bg_context_sink = if self.features.soft_gate {
            let context_tokens = turn
                .last_usage
                .as_ref()
                .map(|u| compute_handoff_input_usage(u).total_input_tokens)
                .unwrap_or_else(|| self.effective_window_input_tokens().0);
            let subagent_exposed = tools_schema
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|t| t.get("name").and_then(Value::as_str) == Some("subagent")));
            self.tools.on_behavior_gate_context(context_tokens, subagent_exposed);
            if let Some(gate) = &self.behavior_gate {
                gate.lock().expect("behavior gate").begin_model_response(
                    self.session_id.as_str(),
                    window,
                    self.current_epoch_no(),
                );
            }
            self.tools.behavior_gate_context_sink()
        } else {
            None
        };
        let step_id = StepId(format!("{}-step-{}", turn.run_id.0, step_num));
        // These layers are appended outside of the canonical cache envelope. Budget
        // their actual contents before admitting any queued user inputs.
        let base_estimate = turn.last_assembled.as_ref().map(|assembled| {
            assembled.budget.total_tokens
                + turn.request.system_layers.iter().map(|text| estimate_tokens(text)).sum::<u64>()
        });
        let message_count = req_messages.len();
        let dispatch = if injection_allowed {
            self.plan_step_input(turn, &mut req_messages, &active, &step_id, window, base_estimate.unwrap_or(0))
        } else {
            None
        };
        // This is a host estimate; the adapter may add/remove context. Do not
        // change cached fingerprints or present these estimates as provider usage.
        turn.prepared_input_estimate = base_estimate.map(|base| {
            base + req_messages[message_count..].iter().map(harness_context::estimate_message_tokens).sum::<u64>()
        });
        let req = PreparedRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            step_id,
            provider_id: active.provider_id.clone(),
            model_id: active.model_id.clone(),
            tier: active.tier,
            thinking: active.thinking,
            quota_bucket_id: QuotaBucketId(format!("{}:default", active.provider_id.0)),
            system_layers,
            messages: req_messages,
            tools_schema,
            // 不人为压低输出上限：有模型声明就用它，窗口预留仍按请求值计算。
            // Never cap output below the model's declared maximum; window reserve still uses the request value.
            max_output_tokens: self
                .backend
                .max_output_for(&active.provider_id, &active.model_id)
                .filter(|&n| n > 0)
                .map_or(turn.request.max_output_tokens, |n| n.max(turn.request.max_output_tokens)),
        };

        let policy = self.backend.cache_keepalive_policy(&req);
        let ttl_secs = policy
            .as_ref()
            .map_or_else(|| self.backend.capabilities_for(&req.provider_id).cache_ttl_secs, |p| p.ttl_secs);
        if ttl_secs > 0
            && self
                .last_cache_activity_ms
                .is_some_and(|last| self.clock.now_ms().saturating_sub(last) as u64 >= ttl_secs.saturating_mul(1_000))
        {
            // The prefix has expired, so a miss on this request says nothing about the effort change.
            self.tier_router.cache_guard_mut().clear_pending();
        }
        let cache_rebuild = native_api
            && route_kind == "chatgpt"
            && step_num == 1
            && (self.last_cache_activity_ms.is_none()
                || policy.as_ref().zip(self.last_cache_activity_ms).is_some_and(|(p, last)| {
                    self.clock.now_ms().saturating_sub(last) as u64 >= p.ttl_secs.saturating_mul(1_000)
                })
                || self.cache_request.as_ref().is_some_and(|(prior, _)| {
                    let binding = |r: &PreparedRequest| harness_types::TierBindingTarget {
                        provider_id: r.provider_id.clone(),
                        model_id: r.model_id.clone(),
                        default_thinking: r.thinking,
                    };
                    harness_types::auto_tier::tier_switch_breaks_cache(&route_kind, &binding(prior), &binding(&req))
                }));
        // Defer invalidating/replacing the live cache baseline until this step actually produces
        // usage or succeeds, so a 429 or transient network error never destroys a live 1h cache.
        let req = Arc::new(req);
        self.pending_cache_request = Some((Arc::clone(&req), crate::clock_util::now(self.clock.as_ref()), policy));
        self.publish_cache_status(true);
        let backend = Arc::clone(&self.backend);
        let cancel = turn.cancel.child_token();
        // Keep the last measured window size across the per-step reset: a step that fails before
        // reporting usage must not erase the previous request's provider-reported occupancy.
        let previous_sample = turn.context_sample.swap(0, std::sync::atomic::Ordering::Relaxed);
        if previous_sample > 0 {
            turn.last_reported_sample = previous_sample;
        }
        let context_sample = Arc::clone(&turn.context_sample);
        // The parent subagent event owns the aggregate usage of a private delegation.
        let meter_store = self.metered_store();
        let (observations, receiver) = mpsc::channel(8);
        turn.cache_observations = Some(receiver);
        let handle = tokio::spawn(execute_backend_step(
            backend,
            req,
            cancel,
            meter_store,
            self.current_epoch_no(),
            bg_context_sink,
            context_sample,
            dispatch,
            turn.input_control.clone(),
            self.clock.clone(),
            observations,
            turn.fence.clone(),
            measure_native_finalization,
            cache_rebuild,
            stable_prefix,
        ));
        turn.phase = InFlightPhase::RunningStep(handle);
    }
}
