//! Prepares the next request of a turn and starts it.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    // All continuations (including early-stop rescue, error fallback and rollover) join
    // here, after the previous step has settled and before taking Once or numbering a request.
    pub(super) async fn before_next_step(&mut self, turn: &mut ActiveTurn) {
        if std::mem::take(&mut turn.step_ends_for_deployment) {
            self.ask_for_next_step(turn);
        }
        if turn.native_arm.is_some() {
            turn.phase = InFlightPhase::BeforeNextStep(turn.cancel.clone());
            return;
        }
        if let Some(text) = turn.pending_verdict.take() {
            self.push_note(turn, "hot_deploy", text);
        }
        self.launch_next_step(turn).await;
    }

    pub(super) async fn go_on(&mut self, mut turn: ActiveTurn) {
        self.before_next_step(&mut turn).await;
        self.active_turn = Some(turn);
    }

    /// Whether moving between these targets rewrites the prefix the provider has cached.
    pub(super) fn switch_breaks_cache(&self, from: &ResolvedModelTarget, to: &ResolvedModelTarget) -> bool {
        let binding = |target: &ResolvedModelTarget| harness_types::TierBindingTarget {
            provider_id: target.provider_id.clone(),
            model_id: target.model_id.clone(),
            default_thinking: target.thinking,
        };
        harness_types::auto_tier::tier_switch_breaks_cache(
            self.backend.channel(&self.session_id, &from.provider_id),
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

    pub(super) async fn launch_next_step(&mut self, turn: &mut ActiveTurn) {
        if let Some(pending_once) = self.pending_once_override.take() {
            let caps = self.switch_capabilities(&pending_once);
            match self.tier_router.apply_override(pending_once, &caps, self.estimated_window_tokens) {
                Ok(outcome) => {
                    self.next_step_routing_mode = outcome.routing_mode;
                    turn.note_override(outcome);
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
        self.launch_main_step(turn, target).await;
    }

    pub(super) async fn launch_main_step(&mut self, turn: &mut ActiveTurn, active: ResolvedModelTarget) {
        let injection_allowed = self.may_take_waiting_input(turn, &active);
        turn.route_to(&active);
        turn.step_ran_with_once = self.tier_router.active_override_duration() == Some(OverrideDuration::Once);
        let window = self.update_routed_window(&active);
        let step_num = turn.steps_executed + 1;
        let caps = self.backend.capabilities_for(&active.provider_id);

        // After a long pause the provider's cache is gone, and the turn would write a large window again in full.
        if turn.steps_executed == 0 && self.in_turn_rollover_limit.is_none() {
            if let Some(check) = self.check_window(&active.provider_id, &caps) {
                let reason = if turn.request.new_window.is_some() {
                    // The end of the last turn may have changed a full window already. Then nobody has used this one.
                    self.last_cache_activity_ms.map(|_| HandoffReason::UrgeThreshold)
                } else {
                    check.forced
                };
                let changed = match reason {
                    Some(reason) => self.change_window(turn, reason, Some(check.trigger(reason))).await,
                    None => check.decision.action != HandoffAction::None,
                };
                if changed {
                    turn.pre_request_handoff_decision = Some(check.decision);
                }
            }
            if let Some(text) = turn.request.new_window.take() {
                self.push_note(turn, "context_window", text);
            }
        }

        let channel = self.backend.channel(&self.session_id, &active.provider_id);
        let native_api = channel.is_some_and(|channel| !channel.calls_tools_itself());
        let deploy_schema = native_api.then(|| self.tools.hot_deploy_tool_schema()).flatten();
        let measure_native_finalization = deploy_schema.is_some();
        let StepPrompt { system_layers, mut messages, tools_schema, stable_prefix } =
            self.assemble_prompt(turn, &caps, channel, |schema| {
                if native_api {
                    hot::apply_deploy_catalog(schema, deploy_schema.as_ref());
                }
            });
        let gate_context = self.announce_to_behavior_gate(turn, &tools_schema, window);

        let step_id = StepId(format!("{}-step-{}", turn.run_id.0, step_num));
        // These layers are appended outside of the canonical cache envelope. Budget
        // their actual contents before admitting any queued user inputs.
        let base_estimate = turn.last_assembled.as_ref().map(|assembled| {
            assembled.budget.total_tokens
                + turn.request.system_layers.iter().map(|text| estimate_tokens(text)).sum::<u64>()
        });
        let message_count = messages.len();
        let dispatch = if injection_allowed {
            self.plan_step_input(turn, &mut messages, &active, &step_id, window, base_estimate.unwrap_or(0))
        } else {
            None
        };
        // This is a host estimate; the adapter may add/remove context. Do not
        // change cached fingerprints or present these estimates as provider usage.
        turn.prepared_input_estimate = base_estimate.map(|base| {
            base + messages[message_count..].iter().map(harness_context::estimate_message_tokens).sum::<u64>()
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
            messages,
            tools_schema,
            // Never cap output below the model's declared maximum; window reserve still uses the request value.
            max_output_tokens: self
                .backend
                .max_output_for(&active.provider_id, &active.model_id)
                .map_or(turn.request.max_output_tokens, |n| n.max(turn.request.max_output_tokens)),
        };

        let policy = self.backend.cache_keepalive_policy(&req);
        let ttl_secs = policy.as_ref().map_or(caps.cache_ttl_secs, |policy| policy.ttl_secs);
        if ttl_secs > 0 && self.cache_is_older_than(ttl_secs) {
            // The prefix has expired, so a miss on this request says nothing about the effort change.
            self.tier_router.cache_guard_mut().clear_pending();
        }
        let cache_rebuild = native_api
            && channel == Some(ChannelKind::ChatGpt)
            && step_num == 1
            && self.rebuilds_cache(&req, policy.as_ref(), channel);
        // Defer invalidating/replacing the live cache baseline until this step actually produces
        // usage or succeeds, so a 429 or transient network error never destroys a live 1h cache.
        let req = Arc::new(req);
        self.pending_cache_request = Some((Arc::clone(&req), crate::clock_util::now(self.clock.as_ref()), policy));
        self.publish_cache_status(true);
        // Keep the last measured window size across the per-step reset: a step that fails before
        // reporting usage must not erase the previous request's provider-reported occupancy.
        let previous_sample = turn.context_sample.swap(0, std::sync::atomic::Ordering::Relaxed);
        if previous_sample > 0 {
            turn.last_reported_sample = previous_sample;
        }
        let (cache_observations, receiver) = mpsc::channel(8);
        turn.cache_observations = Some(receiver);
        let links = StepLinks {
            cancel: turn.cancel.child_token(),
            store: self.metered_store(),
            gate_context,
            context_sample: Arc::clone(&turn.context_sample),
            clock: self.clock.clone(),
            cache_observations,
            fence: turn.fence.clone(),
        };
        let delivery = StepDelivery {
            epoch: self.current_epoch_no(),
            dispatch,
            input_control: turn.input_control.clone(),
            measure_native_finalization,
            cache_rebuild,
            stable_prefix,
        };
        let backend = Arc::clone(&self.backend);
        turn.phase = InFlightPhase::RunningStep(tokio::spawn(execute_backend_step(backend, req, links, delivery)));
    }

    /// Whether inputs that wait may go out with this request: only between two steps of a user turn whose model stays
    /// the same.
    fn may_take_waiting_input(&self, turn: &mut ActiveTurn, active: &ResolvedModelTarget) -> bool {
        std::mem::take(&mut turn.tool_boundary)
            && turn.last_executed_target.as_ref() == Some(active)
            && turn.step_routing_mode == RoutingMode::InPlace
            && !turn.cancel.is_cancelled()
            && turn.request.job_notification_meta.is_none()
            && turn.deferred_job_receipts.as_ref().is_none_or(|(_, ids)| ids.is_empty())
            && self.steps_take_input(&active.provider_id)
            && self.tower_engine.is_some()
    }

    fn assemble_prompt(
        &mut self,
        turn: &mut ActiveTurn,
        caps: &RequestCapabilities,
        channel: Option<ChannelKind>,
        add_host_tools: impl Fn(&mut Value),
    ) -> StepPrompt {
        let mcp_tools = self.tools.mcp_tools_schema();
        let Some(engine) = self.tower_engine.as_mut() else {
            let mut tools_schema = tool_surface_for_features(&self.features);
            harness_context::sandwich::append_sorted_extra_tools(&mut tools_schema, &mcp_tools);
            add_host_tools(&mut tools_schema);
            return StepPrompt {
                system_layers: turn.request.system_layers.clone(),
                messages: turn.messages.clone(),
                tools_schema,
                stable_prefix: None,
            };
        };
        // The only copy of the prompt in this step; the request owns it from here on.
        let mut window = Vec::with_capacity(self.window_messages.len() + turn.messages.len());
        window.extend_from_slice(&self.window_messages);
        window.extend_from_slice(&turn.messages);
        let mcp_skills = self.tools.mcp_skills_entries();
        // An inherited prompt keeps the tool catalog of its own run, so the host's
        // own tools are patched in afterwards.
        let mut assembled = engine.assemble_request_with_mcp_and_tools_patch(
            &self.features,
            caps,
            window,
            &turn.request.prefetched_slices,
            self.completed_turns == 0,
            &mcp_tools,
            &mcp_skills,
            add_host_tools,
        );
        // Only freshly assembled standing layers are classified. An inherited
        // prompt can be one flattened layer of unknown provenance.
        let stable_prefix = (engine.state().inherited_prompt_prefix.is_none()
            && channel == Some(ChannelKind::Responses)
            && self.in_turn_rollover_limit.is_none())
        .then(|| StableDeveloperPrefix::capture(&assembled.system_layers))
        .flatten();
        // The prompt moves into the request. Later readers need only the hashes and the budget.
        let mut system_layers = std::mem::take(&mut assembled.system_layers);
        system_layers.extend(turn.request.system_layers.iter().cloned());
        let messages = std::mem::take(&mut assembled.messages);
        let tools_schema = std::mem::take(&mut assembled.tools_schema);
        turn.last_assembled = Some(assembled.clone());
        self.last_assembled = Some(assembled);
        StepPrompt { system_layers, messages, tools_schema, stable_prefix }
    }

    /// Tells the behavior gate that the model answers next. Returns where the gate reads the size of the window.
    fn announce_to_behavior_gate(
        &mut self,
        turn: &ActiveTurn,
        tools_schema: &Value,
        window: Option<u64>,
    ) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        if !self.features.soft_gate {
            return None;
        }
        let context_tokens = match &turn.last_usage {
            Some(usage) => compute_handoff_input_usage(usage).total_input_tokens,
            None => self.effective_window_input_tokens().0,
        };
        let subagent_exposed = tools_schema["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"].as_str() == Some("subagent")));
        self.tools.on_behavior_gate_context(context_tokens, subagent_exposed);
        if let Some(gate) = &self.behavior_gate {
            gate.lock().expect("behavior gate").begin_model_response(
                self.session_id.as_str(),
                window,
                self.current_epoch_no(),
            );
        }
        self.tools.behavior_gate_context_sink()
    }

    fn cache_is_older_than(&self, secs: u64) -> bool {
        self.last_cache_activity_ms
            .is_some_and(|last| self.clock.now_ms().saturating_sub(last) as u64 >= secs.saturating_mul(1_000))
    }

    /// Whether the provider has to write the whole prompt into its cache: it never did, what it wrote has expired, or
    /// the request goes to another model than the last one.
    fn rebuilds_cache(
        &self,
        req: &PreparedRequest,
        policy: Option<&crate::cache_keepalive::Policy>,
        channel: Option<ChannelKind>,
    ) -> bool {
        let binding = |r: &PreparedRequest| harness_types::TierBindingTarget {
            provider_id: r.provider_id.clone(),
            model_id: r.model_id.clone(),
            default_thinking: r.thinking,
        };
        self.last_cache_activity_ms.is_none()
            || policy.is_some_and(|policy| self.cache_is_older_than(policy.ttl_secs))
            || self.cache_request.as_ref().is_some_and(|(prior, _)| {
                harness_types::auto_tier::tier_switch_breaks_cache(channel, &binding(prior), &binding(req))
            })
    }
}

/// What a request says to the model.
struct StepPrompt {
    system_layers: Vec<String>,
    messages: Vec<Message>,
    tools_schema: Value,
    stable_prefix: Option<StableDeveloperPrefix>,
}
