//! An accepted input on its way to the actor: admission, prefetch, and the advice about the tier.

use super::*;

impl RuntimeService {
    pub(in crate::runtime_bridge) fn schedule_accepted_input(
        &self,
        session_id: &str,
        handle: SessionActorHandle,
        request: TurnRequest,
        policy: harness_runtime::InputPolicy,
        device_id: DeviceId,
        skip_prefetch: bool,
    ) -> Result<()> {
        use harness_runtime::InputDisposition;
        let (workspace_id, workspace_root, session_tool_runner) = {
            let map = self.sessions.lock().expect("sessions");
            let st = map.get(session_id).ok_or_else(Error::not_found)?;
            (st.workspace_id.clone(), st.workspace_root.clone(), Arc::clone(&st.session_tool_runner))
        };
        let inp_id = request.input_id.clone().ok_or_else(Error::invalid)?;
        let accepted_message_id = request.accepted_message_id.clone().ok_or_else(Error::invalid)?;
        let blocks = request.user_content.clone();
        let user_text = request.user_input.clone();
        let override_sel = request.override_selector.clone();
        let dispatcher = self.dispatcher.clone();
        let store = self.store.clone();
        let registry = Arc::clone(&self.registry);
        let tier_cfg = self.load_tier_config(session_id, Tier::Med, Some(&workspace_id))?;
        let price_tier_config = override_sel
            .as_ref()
            .and_then(|sel| sel.tier)
            .map(|tier| self.load_tier_config(session_id, tier, Some(&workspace_id)))
            .transpose()?;
        let sid = session_id.to_owned();
        let features = self.load_features("session", session_id)?;
        let prefetch_slots = Arc::clone(&self.prefetch_slots);
        let pending = PendingSubmission::new(Arc::clone(&self.pending_submissions), sid.clone());
        // The caller serializes admission (update_gate or startup), not network preparation.
        let channels = handle.try_admit_turn(request, policy, device_id);
        let service = self.clone();
        tokio::spawn(async move {
            let (disposition, prepared, reply_rx) = match channels {
                Ok(channels) => channels,
                Err(error) => {
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "input.cancelled",
                        None,
                        json!({"input_id":inp_id,"reason":error.to_string()}),
                        None,
                        auth::now_ms(),
                    );
                    return;
                }
            };
            match disposition.await {
                Ok(InputDisposition::Prepare) => {}
                Ok(InputDisposition::Injected | InputDisposition::Uncertain) => return,
                Err(_) => {
                    let reason = match reply_rx.await {
                        Ok(Err(RuntimeError::ActorClosed)) | Err(_) => return, // durable pending survives host shutdown
                        Ok(Err(error)) => error.to_string(),
                        Ok(Ok(_)) => return,
                    };
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "input.cancelled",
                        None,
                        json!({"input_id":inp_id,"reason":reason}),
                        None,
                        auth::now_ms(),
                    );
                    return;
                }
            }
            // 1. Real prefetch decision with workspace hot files, ledger notes, and recent turns.
            let snapshot = match handle.snapshot().await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    drop(prepared);
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "input.cancelled",
                        None,
                        json!({"input_id":inp_id,"reason":error.to_string()}),
                        None,
                        auth::now_ms(),
                    );
                    return;
                }
            };
            let mut main_price_key = format!("{}/{}", snapshot.active.provider_id, snapshot.active.model_id);
            if let Some(sel) = &override_sel {
                if let Some(model) = &sel.explicit_model {
                    main_price_key = if model.contains('/') { model.clone() } else { String::new() };
                } else if sel.tier.is_some() {
                    if let Ok(r) = TierRouter::new(price_tier_config.unwrap_or_else(|| tier_cfg.clone())) {
                        main_price_key = format!("{}/{}", r.active().provider_id, r.active().model_id);
                    }
                }
            }
            let pf_total_start = std::time::Instant::now();
            let clock = registry.clock.as_ref();
            let manual_start = clock.is_manual().then(|| harness_runtime::clock_util::now(clock));
            let pre_turn_elapsed = || match manual_start {
                Some(start) => harness_runtime::clock_util::elapsed(clock, start),
                None => pf_total_start.elapsed(),
            };
            let timings = Arc::new(Mutex::new(PrefetchStageTimings {
                input_id: inp_id.clone(),
                main_model: main_price_key,
                ..Default::default()
            }));
            let decision_config = registry.decision.config();
            let decision_model = Arc::new(ProviderPrefetchModel {
                registry: Arc::clone(&registry),
                session_id: sid.clone(),
                workspace_root: workspace_root.clone(),
                timings: Arc::clone(&timings),
                tool_runner: Some(Arc::clone(&session_tool_runner)),
            });
            let prefetcher = SmartSlicePrefetcher::new(decision_model.clone(), Arc::new(NoopPrefetchEvents))
                .with_clock(Arc::clone(&registry.clock));
            let touched_snapshot = session_tool_runner.touched_files_snapshot();
            let collect_start = std::time::Instant::now();
            let store_bg = store.clone();
            let sid_bg = sid.clone();
            let inp_bg = inp_id.clone();
            let reg_bg = Arc::clone(&registry);
            let need_tail = decision_config.auto_tier || decision_config.auto_tier_shadow;
            let collect_history = features.enable_prefetch && !skip_prefetch;
            // The actor window is authoritative after revert, squash and handoff. The message
            // table also contains discarded history and the newly enqueued (unprepared) input.
            let window = if need_tail || collect_history {
                handle.context_snapshot().await.ok().map(|ctx| ctx.window_messages).unwrap_or_default()
            } else {
                Vec::new()
            };
            let tail = if need_tail { auto_selection::assistant_tail(&window) } else { String::new() };
            let recent_turns =
                if collect_history { prefetch_context::prefetch_recent_turns(&window) } else { Vec::new() };
            drop(window);
            let (
                prefetch_context::PrefetchInputs {
                    hot_files,
                    ledger_and_notes: ledger_text,
                    recent_turns,
                    tool_outputs: recent_tool_outputs,
                    fs_ms: collect_fs_ms,
                    db_ms: collect_db_ms,
                },
                prep_res,
            ) = tokio::join!(
                collect_prefetch_bounded(
                    &features,
                    skip_prefetch,
                    store.clone(),
                    sid.clone(),
                    workspace_root.clone(),
                    touched_snapshot,
                    harness_runtime::prefetch_precise::has_explicit_request(&user_text),
                    recent_turns,
                    prefetch_slots,
                ),
                tokio::task::spawn_blocking(move || {
                    let sel = auto_selection::load(&store_bg, &sid_bg);
                    let auto_off = reg_bg.check_prefetch_auto_off(&sid_bg, Some(&inp_bg));
                    let reminder = ledger_nudge::reminder(&store_bg, &sid_bg, true).unwrap_or_else(|error| {
                        eprintln!("ledger reminder unavailable: {error}");
                        None
                    });
                    (sel, auto_off, reminder)
                })
            );
            let (loaded_sel, auto_off, ledger_reminder) = prep_res.unwrap_or_default();
            let selection = loaded_sel.unwrap_or_else(|| {
                harness_types::auto_tier::AutoSelection::manual(snapshot.active.tier, snapshot.active.thinking)
            });
            let selection_enabled = decision_config.auto_tier
                && selection.enabled(decision_config.auto_tier_mode)
                && override_sel.is_none();
            let shadow = decision_config.auto_tier_shadow && !selection_enabled;
            let auto_mode = (selection_enabled || shadow).then_some(decision_config.auto_tier_mode);
            let collect_total_ms = collect_start.elapsed().as_millis() as u64;
            {
                let mut t = timings.lock().expect("timings");
                t.auto_mode = auto_mode;
                t.auto_off_checked = true;
                if auto_off.is_some() {
                    t.skip_decision_reason = Some("net_negative_auto_off".into());
                }
                t.collect_fs_ms = collect_fs_ms;
                t.collect_db_ms = collect_db_ms;
                t.collect_total_ms = collect_total_ms;
            }
            // Exactly one logical pre-turn API call. It runs even for first turns, skip_prefetch,
            // disabled prefetch; manual selection adds no question unless shadow mode is enabled.
            if auto_mode.is_some() {
                let decision_text = harness_types::auto_tier::decision_input(
                    snapshot.active.tier,
                    snapshot.active.thinking,
                    &user_text,
                    &tail,
                );
                let prompt = PrefetchPrompt {
                    target: snapshot.active.clone(),
                    user_text: decision_text,
                    ledger_and_notes: ledger_text.clone(),
                    hot_files: hot_files.clone(),
                    recent_text_turns: recent_turns.clone(),
                    recent_tool_outputs: recent_tool_outputs.clone(),
                };
                let start = std::time::Instant::now();
                let result = decision_model.request_merged(&prompt).await;
                let mut t = timings.lock().expect("timings");
                t.decision_api_ms = start.elapsed().as_millis() as u64;
                t.turn_decision = Some(result);
            }
            let prefetch_mode_name = registry.decision.config().prefetch_mode;
            let mut prefetched_slices = Vec::new();
            let mut outcome_slices = Vec::new();
            let mut prefetch_harness_notes = Vec::new();
            let mut prefetch_agent_meta = None;
            if let Ok(router) = TierRouter::new(tier_cfg) {
                let run_start = std::time::Instant::now();
                let pre_out = prefetcher.run(
                    &features,
                    &router,
                    PrefetchInput {
                        input_id: InputId::new(&inp_id),
                        skip_prefetch,
                        workspace_root,
                        ledger_and_notes: ledger_text,
                        hot_files,
                        recent_text_turns: recent_turns,
                        recent_tool_outputs,
                        user_text: user_text.clone(),
                        screenshots: vec![],
                        main_supports_vision: false,
                    },
                );
                // Auto tier does not add another pre-turn latency window.
                let pre_out = if auto_mode.is_some() {
                    let budget = harness_runtime::prefetch::HARD_TIMEOUT;
                    if let Some(start) = manual_start {
                        harness_runtime::clock_util::timeout_at(clock, start + budget, pre_out).await.ok()
                    } else {
                        tokio::time::timeout(budget.saturating_sub(pre_turn_elapsed()), pre_out).await.ok()
                    }
                } else {
                    Some(pre_out.await)
                };
                if let Some(mut pre_out) = pre_out {
                    let run_ms = run_start.elapsed().as_millis() as u64;
                    prefetch_next::annotate_completion(&timings, &mut pre_out.event);
                    if let Err(e) = commit_persistent_event(&dispatcher, &sid, None, &pre_out.event) {
                        record_runtime_error(&dispatcher, &sid, None, "prefetch.event", &e.to_string());
                    }
                    if features.enable_prefetch && !skip_prefetch {
                        let mut t = timings.lock().expect("timings").clone();
                        t.prefetch_run_ms = run_ms;
                        t.materialize_ms = run_ms.saturating_sub(
                            t.rules_ms + t.decision_api_ms + t.low_locate_ms + t.locate_ms + t.subagent_duration_ms,
                        );
                        t.total_ms = pre_turn_elapsed().as_millis() as u64;
                        t.action = format!("{:?}", pre_out.action).to_lowercase();
                        if t.resolved_path.is_empty() {
                            t.resolved_path = if t.action == "skipped" { "skipped" } else { "fallback" }.into();
                        }
                        append_observed_event(
                            &dispatcher,
                            &sid,
                            "prefetch.timing",
                            None,
                            serde_json::to_value(&t).unwrap_or(Value::Null),
                            None,
                            auth::now_ms(),
                        );
                    }
                    prefetched_slices = pre_out.slices;
                    outcome_slices = pre_out.outcome_slices;
                    prefetch_harness_notes = pre_out.harness_notes;
                    prefetch_agent_meta = pre_out.agent_meta;
                } else {
                    append_observed_event(
                        &dispatcher,
                        &sid,
                        "prefetch.timeout",
                        None,
                        json!({"input_id":inp_id,"reason":"shared_pre_turn_deadline"}),
                        None,
                        auth::now_ms(),
                    );
                }
            }
            let mut req = TurnRequest::new(crate::attachments::plain_text(&blocks))
                .with_input_id(inp_id.clone())
                .with_content(blocks);
            if auto_mode.is_some() {
                let result = timings.lock().expect("timings").turn_decision.clone();
                let (direction, confidence, reason) = match result {
                    Some(harness_providers::decision::DecisionResult::Available(d)) => {
                        let reason = match d.direction.as_deref() {
                            Some("up") => "持续任务需要更深入推理",
                            Some("down") => "难任务已结束且后续更简单",
                            _ => "保持当前，避免短跟进误降",
                        };
                        (d.direction, d.confidence, reason.to_owned())
                    }
                    Some(harness_providers::decision::DecisionResult::Unavailable(r)) => (None, None, r),
                    None => (None, None, "decision_not_run".into()),
                };
                req.tier_advice = Some(harness_types::auto_tier::TierAdvice {
                    input_id: inp_id.clone(),
                    mode: auto_mode.unwrap(),
                    suggested: None,
                    suggested_effort: None,
                    baseline_tier: selection.baseline_tier,
                    baseline_effort: selection.baseline_effort,
                    score: confidence,
                    reason,
                    downgrade_confirmations: decision_config.tier_downgrade_confirmations,
                    shadow,
                    direction,
                    confidence,
                });
            }
            req.accepted_message_id = Some(accepted_message_id);
            if let Some(sel) = override_sel {
                req = req.with_override(sel);
            }
            // Keep this turn's injected slices for the outcome comparison at turn end.
            req.prefetched_slices = prefetched_slices.clone();
            if let Some(text) = ledger_reminder {
                prefetch_harness_notes.push(("ledger".into(), text));
            }
            if !prefetch_harness_notes.is_empty() {
                req = req.with_harness_notes(prefetch_harness_notes);
            }

            // 2. Submit turn to SessionActor; commit terminal input.cancelled if QueueFull/closed.
            let user = Arc::new(UserEpilogue {
                input_id: inp_id,
                features,
                prefetch_mode: prefetch_mode_name,
                slices: outcome_slices,
                agent: prefetch_agent_meta,
            });
            // Publish supervisor identity before actor admission. Only the keeper-mode path
            // needs a second reference at the batch fence.
            service.track_user_epilogue(&sid, &user);
            let _ = prepared.send(req);
            service.finish_user_reply(sid, handle, user, pending, reply_rx).await;
        });
        Ok(())
    }
}
