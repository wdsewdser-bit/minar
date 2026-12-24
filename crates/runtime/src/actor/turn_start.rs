//! Starts a turn from a request or from the queue.

use super::tool_batch::prune_read_reports;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn try_start_turn(&mut self, mut queued: QueuedTurn) -> bool {
        if !queued.request.job_notification_ids.is_empty() {
            let store = Arc::clone(&self.store);
            let sid = self.session_id.to_string();
            let mut request = queued.request;
            let now = clock::now_ms();
            let checked = tokio::task::spawn_blocking(move || {
                if let Err(error) = prune_read_reports(&store, &sid, &mut request) {
                    return (request, Some(error));
                }
                let is_resume = request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "quota.resume");
                let eligible = store.read_with(|c| {
                    harness_store::job_notifications::job_wake_allowed(
                        c,
                        &sid,
                        &request.job_notification_ids,
                        request.job_notification_route.as_ref().map(|(a, p, m)| (a.as_str(), p.as_str(), m.as_str())),
                        is_resume,
                        now,
                    )
                });
                let rejection = match eligible {
                    Ok(true) => None,
                    Ok(false) => Some(RuntimeError::JobWakeDeferred),
                    Err(error) => Some(error.into()),
                };
                (request, rejection)
            })
            .await;
            let (request, rejection) = match checked {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = queued.reply.send(Err(RuntimeError::Store(format!("job wake check task failed: {error}"))));
                    return false;
                }
            };
            queued.request = request;
            if let Some(error) = rejection {
                let _ = queued.reply.send(Err(error));
                return false;
            }
        }
        if queued.request.user_input.trim().is_empty()
            && !queued.request.user_content.iter().any(|b| matches!(b, Block::Image { .. }))
        {
            // 空输入边界拒绝，同时清理任何孤立的临时借调 / Reject empty input & clear dangling temp overrides.
            let _ = self.tier_router.on_turn_finished();
            self.next_step_routing_mode = RoutingMode::InPlace;
            self.state = SessionActorState::Idle;
            let _ = queued.reply.send(Err(RuntimeError::EmptyTurnInput));
            return false;
        }

        let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
        let mut initial_events = Vec::new();
        let mut initial_overrides = Vec::new();
        let mut effective_selector = queued.request.override_selector.clone().or_else(|| {
            if self.tier_router.active_override_duration().is_none() {
                self.pending_once_override.take()
            } else {
                None
            }
        });
        // Decide after earlier queued turns finish, never on a stale server snapshot.
        use harness_types::auto_tier::AutoTierMode;
        let advice = queued
            .request
            .tier_advice
            .clone()
            .filter(|a| a.shadow || self.backend.auto_selection_still_enabled(&self.session_id, a.mode));
        let user_explicit = effective_selector.is_some();
        let protected = self.pending_slump || self.auto_slump_protection > 0;
        self.set_auto_slump_protection(self.auto_slump_protection.saturating_sub(1));
        let mut tier_decision = advice.map(|mut advice| {
            let explicit = effective_selector.is_some();
            let previous = self.tier_router.active();
            let (up, down, _) = self.backend.auto_thresholds();
            if let Some(raw) = advice.direction.clone() {
                let direction =
                    harness_types::auto_tier::accepted_direction(&raw, advice.confidence, up, down, protected);
                match advice.mode {
                    AutoTierMode::Tier => {
                        advice.suggested = Some(harness_types::auto_tier::relative_tier(previous.tier, direction))
                    }
                    AutoTierMode::Effort => {
                        advice.suggested_effort =
                            Some(harness_types::auto_tier::relative_effort(previous.thinking, direction))
                    }
                }
                if raw != direction {
                    advice.reason = if protected && raw == "down" {
                        "防滑坡保护期，禁止自动下降"
                    } else {
                        "置信度不足，保持当前"
                    }
                    .into();
                }
            }
            if protected && advice.direction.is_none() {
                if advice.baseline_tier < previous.tier {
                    advice.baseline_tier = previous.tier;
                }
                if advice.baseline_effort < previous.thinking {
                    advice.baseline_effort = previous.thinking;
                }
            }
            let mapped = advice
                .suggested_effort
                .and_then(|e| self.backend.map_auto_effort(&previous.provider_id, &previous.model_id, e));
            let selector = match advice.mode {
                AutoTierMode::Tier => ModelSelector {
                    tier: Some(advice.suggested.unwrap_or(advice.baseline_tier)),
                    explicit_model: None,
                    thinking: None,
                    duration: OverrideDuration::Pinned,
                },
                AutoTierMode::Effort => ModelSelector {
                    tier: None,
                    explicit_model: None,
                    thinking: Some(mapped.unwrap_or(advice.baseline_effort)),
                    duration: OverrideDuration::Pinned,
                },
            };
            let preview = self.tier_router.preview_override(&selector, &caps, self.estimated_window_tokens).ok();
            let cost = preview.as_ref().is_none_or(|p| {
                self.tier_router.cache_guard().is_downgraded(&previous.provider_id, &previous.model_id)
                    || self.switch_breaks_cache(previous, &p.active)
            });
            let shadow = advice.shadow;
            let mut shadow_history = harness_types::auto_tier::TierHistory::default();
            let history = if shadow { &mut shadow_history } else { &mut self.tier_history };
            let mut d = match advice.mode {
                AutoTierMode::Tier => history.decide_with_cache(previous.tier, explicit && !shadow, advice, cost),
                AutoTierMode::Effort => {
                    history.decide_effort(previous.tier, previous.thinking, mapped, explicit && !shadow, advice, cost)
                }
            };
            if shadow {
                d.adopted = false;
                d.reason = "shadow_only".into();
            }
            d
        });
        if tier_decision.is_none() {
            self.tier_history.reset();
        }
        if let Some(d) = &mut tier_decision {
            if !d.advice.shadow
                && (d.adopted || d.reason == "api_unavailable_baseline")
                && (d.selected != d.previous
                    || d.selected_effort.is_some_and(|e| e != self.tier_router.active().thinking))
            {
                let selector = match d.advice.mode {
                    AutoTierMode::Tier => ModelSelector {
                        tier: Some(d.selected),
                        explicit_model: None,
                        thinking: None,
                        duration: OverrideDuration::Pinned,
                    },
                    AutoTierMode::Effort => ModelSelector {
                        tier: None,
                        explicit_model: None,
                        thinking: d.selected_effort,
                        duration: OverrideDuration::Pinned,
                    },
                };
                match self.tier_router.preview_override(&selector, &caps, self.estimated_window_tokens) {
                    Ok(p) if d.switch_breaks_cache && p.requires_skeletal_handoff => {
                        d.adopted = false;
                        d.selected = d.previous;
                        d.selected_effort = d.previous_effort;
                        d.reason = "large_cache_rebuild_requires_explicit_selection".into();
                        self.tier_history.reset();
                    }
                    Ok(_) => {
                        d.cache_rebuild = d.switch_breaks_cache;
                        effective_selector = Some(selector);
                    }
                    Err(_) => {
                        d.adopted = false;
                        d.selected = d.previous;
                        d.selected_effort = d.previous_effort;
                        d.reason = "unavailable_target".into();
                        self.tier_history.reset();
                    }
                }
            }
        }
        let mut slump_borrowed = false;
        if self.pending_slump {
            self.set_pending_slump(false);
            if !user_explicit
                && !self.tier_router.has_explicit_model()
                && self.features.enable_anti_slump
                && self.features.anti_slump_mode == harness_types::features::AntiSlumpMode::Borrow
                && self.tier_router.active_override_duration().is_none()
            {
                let caps = self.switch_capabilities(&ModelSelector {
                    tier: Some(Tier::Med),
                    explicit_model: None,
                    thinking: None,
                    duration: OverrideDuration::Turn,
                });
                if let Some(outcome) = self.tier_router.escalate_from_slump(&caps, self.estimated_window_tokens) {
                    // Preserve ShadowConsultAndInject on large windows instead of forcing InPlace.
                    self.next_step_routing_mode = outcome.routing_mode;
                    initial_events.push(outcome.event.clone());
                    initial_overrides.push(outcome);
                    slump_borrowed = true;
                    effective_selector = None;
                    self.set_auto_slump_protection(self.backend.auto_thresholds().2);
                    if let Some(d) = &mut tier_decision {
                        d.adopted = false;
                        d.cache_rebuild = false;
                        d.reason = "anti_slump_priority".into();
                    }
                }
            }
        }
        if let Some(selector) = effective_selector {
            if user_explicit {
                self.include_discovered_model(&selector);
            }
            let result = if let Some(d) =
                tier_decision.as_ref().filter(|d| !d.advice.shadow && d.reason != "explicit_selection")
            {
                self.tier_router.apply_auto_selection(
                    selector,
                    &caps,
                    self.estimated_window_tokens,
                    d.switch_breaks_cache,
                )
            } else {
                let caps = self.switch_capabilities(&selector);
                self.tier_router.apply_override(selector, &caps, self.estimated_window_tokens)
            };
            match result {
                Ok(outcome) => {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if outcome.previous != outcome.active {
                        initial_events.push(outcome.event.clone());
                    }
                    initial_overrides.push(outcome);
                }
                Err(rej) => {
                    let _ = self.tier_router.on_turn_finished();
                    self.next_step_routing_mode = RoutingMode::InPlace;
                    self.state = SessionActorState::Idle;
                    let _ = queued.reply.send(Err(RuntimeError::Rejected(rej)));
                    return false;
                }
            }
        }

        let run_id = RunId(format!("{}-run-{}", self.session_id.0, self.next_run_seq));
        self.next_run_seq += 1;
        if let Some(d) = &mut tier_decision {
            d.selected = self.tier_router.active().tier;
            d.selected_effort = Some(self.tier_router.active().thinking);
            self.backend.record_tier_decision(
                &self.session_id,
                &run_id,
                queued.request.accepted_message_id.as_ref(),
                self.tier_router.active(),
                d,
            );
        }
        self.tools.on_turn_start();
        self.tools.on_turn_context(queued.request.user_input.clone(), self.tier_router.active().tier);

        let active = self.tier_router.active().clone();
        initial_events.push(PersistentEvent::RunStarted {
            run_id: run_id.clone(),
            input_ids: vec![queued.input_id.clone()],
            epoch_id: self.current_epoch_id(),
            tier: active.tier,
            backend: active.provider_id.0.clone(),
            model: active.model_id.clone(),
            thinking: active.thinking,
            budget_ref: BlobRef::from_bytes(b"{}", "application/json"),
            authorization_ref: "local".to_string(),
        });

        let initial_warnings = if !self.startup_warnings_emitted {
            self.startup_warnings_emitted = true;
            self.tier_router.cache_guard().startup_warnings().to_vec()
        } else {
            Vec::new()
        };

        let mut user_msg = self.make_message_with_id(
            Role::User,
            queued.request.content_blocks(),
            if queued.request.job_notification_meta.is_some() {
                Provenance::CoreSynthetic
            } else {
                Provenance::User { device_id: queued.device_id.clone() }
            },
            queued.request.accepted_message_id.clone(),
        );
        if queued.request.accepted_message_id.is_some() {
            user_msg.native_items.push(harness_types::NativeItem {
                backend: "harness".into(),
                kind: "ingress_input".into(),
                payload: serde_json::json!(queued.input_id),
            });
        }
        if let Some(payload) = &queued.request.job_notification_meta {
            user_msg.native_items.push(harness_types::NativeItem {
                backend: "harness".to_owned(),
                kind: "job_notification".to_owned(),
                payload: payload.clone(),
            });
        }
        let deferred_job_receipts = if queued.request.job_notification_meta.is_none()
            && queued.request.accepted_message_id.is_some()
            && self.in_turn_rollover_limit.is_none()
        {
            Some(self.attach_deferred_job_results(&mut user_msg))
        } else {
            None
        };
        user_msg.is_pinned = self.in_turn_rollover_limit.is_some();
        let mut initial_turn_messages = vec![user_msg];
        let initial_note_blocks: Vec<Block> = queued
            .request
            .harness_notes
            .iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(source, text)| Block::HarnessNote { source: source.clone(), text: text.clone() })
            .collect();
        if !initial_note_blocks.is_empty() {
            initial_turn_messages.push(self.make_message(Role::User, initial_note_blocks, Provenance::CoreSynthetic));
        }
        let cancel = CancellationToken::new();
        let notified_changes = queued
            .request
            .job_notification_meta
            .as_ref()
            .and_then(|value| value["applied_file_changes"].as_u64())
            .unwrap_or(0) as usize;
        let explicit_squash = queued.request.explicit_squash_requested;
        if queued.request.job_notification_meta.is_none() {
            self.safety_retry_count = 0;
            self.safety_window_switched = false;
            self.safety_switch_pending = false;
        }
        let mut turn = ActiveTurn {
            fence: FenceSlot::default(),
            native_arm: None,
            pending_verdict: None,
            run_id,
            request: queued.request,
            deferred_job_receipts,
            tool_boundary: false,
            input_control: Default::default(),
            end_reason: None,
            truncation: None,
            auto_continues: 0,
            safety_retries: self.safety_retry_count,
            cancel_deadline: None,
            interrupted_text: String::new(),
            closed_for_steer: false,
            dispatching: None,
            provider_failed: false,
            quota_recovery_scheduled: false,
            reply: Some(queued.reply),
            cancel,
            phase: InFlightPhase::RunningStep(tokio::spawn(async {
                Err(ProviderError::Protocol { message: "uninitialized".to_string() }.into())
            })),
            cache_observations: None,
            messages: initial_turn_messages,
            assistant_text: String::new(),
            final_assistant_text: String::new(),
            reasoning_text: String::new(),
            last_usage: None,
            context_sample: Default::default(),
            last_reported_sample: 0,
            rollovers: 0,
            stalled_windows: 0,
            window_start_changes: notified_changes,
            window_start_notes: self.distinct_note_count(),
            note_only_without_rollover: false,
            last_assembled: None,
            prepared_input_estimate: None,
            pre_request_handoff_decision: None,
            steps_executed: 0,
            applied_file_changes: notified_changes,
            explicit_squash_requested: explicit_squash,
            preflight_status: None,
            step_provider_id: active.provider_id,
            step_model_id: active.model_id,
            step_ran_with_once: false,
            step_routing_mode: RoutingMode::InPlace,
            reverted_in_turn: false,
            reverted_tier_name: None,
            shadowed_target: None,
            last_executed_target: None,
            override_outcomes: initial_overrides,
            slump_escalations: Vec::new(),
            cache_downgrades: Vec::new(),
            warnings: initial_warnings,
            rejections: Vec::new(),
            tool_outputs: Vec::new(),
            tool_failure_streak: None,
            events: initial_events,
            slump_borrowed,
            slump_fallback_used: false,
            early_stop_resumed: false,
        };

        // Inputs accepted before this run started must not wait for its natural end either.
        if !self.pending_turns.is_empty()
            && self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id)
                != InputBoundary::NextTurn
        {
            turn.input_control.enqueue(false);
            if self.pending_turns.iter().any(|queued| queued.request.job_notification_meta.is_none()) {
                turn.input_control.mark_user_waiting();
            }
        }
        if let Err(error) = self.backend.on_turn_start(
            &self.session_id,
            &turn.run_id,
            &turn.events,
            turn.request.job_notification_meta.is_none(),
        ) {
            self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
            return true;
        }
        // The accepted member notice already has an inbox record. Don't put it into
        // the delegation checkpoint before the lead processes it successfully.
        if self.in_turn_rollover_limit.is_some() && !self.is_lead_member_wake(&turn.request) {
            if let Err(error) = self.persist_delegation_segment(&mut turn).await {
                self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                return true;
            }
        }
        self.launch_next_step(&mut turn);
        self.state = SessionActorState::Running;
        self.active_turn = Some(turn);
        true
    }

    pub(super) async fn start_next_queued_turn(&mut self) {
        debug_assert!(self.preparing.is_none() && self.cache_probe.is_none());
        while let Some(mut next) = self.pending_turns.pop_front() {
            if let Some(input) = next.deferred.take() {
                if input.disposition.send(InputDisposition::Prepare).is_ok() {
                    self.preparing = Some((next, input.prepared));
                    break;
                }
                let _ = next.reply.send(Err(RuntimeError::ActorClosed));
                continue;
            }
            if self.try_start_turn(next).await {
                break;
            }
        }
    }
}
