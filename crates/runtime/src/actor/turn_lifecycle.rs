use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn run_loop(mut self, mut rx: mpsc::Receiver<ActorCommand>) {
        let mut shutdown_reply: Option<oneshot::Sender<()>> = None;
        let mut last_cache_tick = crate::clock_util::now(self.clock.as_ref());

        loop {
            // A snapshot or other control message must not postpone the next
            // probe by restarting a relative sleep from scratch.
            let cache_deadline = if self.active_turn.is_none() && self.preparing.is_none() && self.cache_probe.is_none()
            {
                self.idle_cache_deadline(last_cache_tick)
            } else {
                None
            };
            match self.active_turn.take() {
                None => match tokio::select! {
                    biased;
                    result = async { (&mut self.cache_probe.as_mut().expect("in-flight cache probe").result).await }, if self.cache_probe.is_some() => {
                        self.complete_cache_probe(result);
                        self.start_next_queued_turn().await;
                        continue;
                    }
                    cmd = rx.recv() => cmd,
                    result = async { (&mut self.preparing.as_mut().expect("polled only while preparing").1).await }, if self.preparing.is_some() => {
                        let (mut queued, _) = self.preparing.take().expect("prepared input");
                        let started = match result {
                            Ok(mut request) => {
                                request.input_id = queued.request.input_id.take();
                                request.accepted_message_id = queued.request.accepted_message_id.take();
                                request.override_selector = queued.request.override_selector.take();
                                queued.request = request;
                                self.try_start_turn(queued).await
                            }
                            Err(_) => { let _ = queued.reply.send(Err(RuntimeError::ActorClosed)); false }
                        };
                        if !started { self.start_next_queued_turn().await; }
                        continue;
                    }
                    // Notify retains one permit while busy. The worker drains the durable queue.
                    _ = self.job_wake.notified(), if self.idle_wake_tx.is_some() && self.preparing.is_none() && self.cache_probe.is_none() => {
                        if let Some(tx) = &self.idle_wake_tx {
                            let _ = tx.try_send(());
                        }
                        continue;
                    }
                    _ = crate::clock_util::sleep_until(self.clock.as_ref(), cache_deadline.unwrap_or(last_cache_tick)), if cache_deadline.is_some() => {
                        last_cache_tick = crate::clock_util::now(self.clock.as_ref());
                        self.tick_cache_keepalive();
                        continue;
                    }
                } {
                    Some(cmd) => {
                        if let Some(reply) = self.handle_command(cmd).await {
                            shutdown_reply = reply;
                            break;
                        }
                    }
                    None => break,
                },
                Some(mut turn) => {
                    // A cancelled turn that has not wound down by the deadline is force-finished.
                    let cancel_deadline = turn.cancel.is_cancelled().then(|| {
                        *turn.cancel_deadline.get_or_insert_with(|| tokio::time::Instant::now() + CANCEL_GRACE)
                    });
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(cancel_deadline.unwrap_or_else(tokio::time::Instant::now)), if cancel_deadline.is_some() => {
                            self.force_finish_cancelled(turn).await;
                        }
                        maybe_cmd = rx.recv() => {
                            self.active_turn = Some(turn);
                            match maybe_cmd {
                                Some(cmd) => {
                                    if let Some(sr) = self.handle_command(cmd).await {
                                        shutdown_reply = sr;
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                        // A job finished while this turn runs. The host queues its notice now so it
                        // is delivered at the next tool boundary; the idle wake is repeated at turn end.
                        _ = self.job_wake.notified(), if self.busy_wake_tx.is_some() => {
                            if let Some(tx) = &self.busy_wake_tx { let _ = tx.try_send(()); }
                            self.job_wake_deferred = true;
                            self.active_turn = Some(turn);
                        }
                        observation = recv_cache_observation(&mut turn.cache_observations) => {
                            if let Some(observation) = observation {
                                self.observe_cache_request(observation);
                            } else {
                                turn.cache_observations = None;
                            }
                            self.active_turn = Some(turn);
                        }
                        res = poll_inflight(&mut turn.phase) => {
                            // A terminating step may enqueue its last observation after the receive
                            // was polled. Apply it before handling the final result.
                            if let Some(mut observations) = turn.cache_observations.take() {
                                while let Ok(observation) = observations.try_recv() {
                                    self.observe_cache_request(observation);
                                }
                            }
                            self.on_inflight_completed(turn, res).await;
                        }
                    }
                }
            }
            if self.state == SessionActorState::Closed {
                break;
            }
        }

        self.shutdown_and_drain(&mut rx).await;
        // Release the store, backend, and tool runner before waking shutdown callers.
        let status = self.shutdown_status.clone();
        drop(self);
        status.send_replace(Some(Ok(())));
        if let Some(tx) = shutdown_reply {
            let _ = tx.send(());
        }
    }

    pub(super) async fn force_finish_cancelled(&mut self, mut turn: ActiveTurn) {
        match &turn.phase {
            InFlightPhase::RunningStep(h) => h.abort(),
            InFlightPhase::RunningTools(h) => h.abort(),
            InFlightPhase::ShadowConsult(_, h) => h.abort(),
            InFlightPhase::DecidingEarlyStop(h) => h.abort(),
            InFlightPhase::DiagnosingToolLoop(h) => h.abort(),
            InFlightPhase::BeforeNextStep(_) => {}
        }
        eprintln!(
            "session {} run {}: cancelled turn did not stop within {:?}; forcing it to finish",
            self.session_id, turn.run_id, CANCEL_GRACE
        );
        turn.warnings.push(EphemeralNotification::ServerWarning {
            code: "CANCEL_FORCED".into(),
            message: "cancelled turn did not stop in time and was force-finished".into(),
        });
        self.close_open_tool_calls(
            &mut turn,
            Vec::new(),
            "cancelled: the turn was force-finished after the stop grace period",
        );
        self.finish_turn(turn, RunStatus::Cancelled, None).await;
    }

    pub(super) async fn shutdown_and_drain(&mut self, rx: &mut mpsc::Receiver<ActorCommand>) {
        rx.close();
        // All persistence calls have already returned. Only Actor tasks need supervision.
        let mut phase = self.active_turn.take().map(|mut turn| {
            turn.cancel.cancel();
            let _ = self.tier_router.on_turn_finished();
            if let Some(reply) = turn.reply.take() {
                let _ = reply.send(Err(RuntimeError::ActorClosed));
            }
            turn.phase
        });
        self.pending_once_override = None;
        if let Some((queued, _)) = self.preparing.take() {
            let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
        }
        while let Some(queued) = self.pending_turns.pop_front() {
            let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
        }
        while let Some(rem) = rx.recv().await {
            reply_closed_to_command(rem);
        }
        self.state = SessionActorState::Closed;
        if let Some(probe) = self.cache_probe.take() {
            probe.cancel.cancel();
            // Keep the prior shutdown guarantee that a live provider finishes its
            // probe before the actor releases the backend (some RPCs only time out).
            let _ = probe.result.await;
        }
        let converge = async {
            if let Some(phase) = phase.as_mut() {
                match phase {
                    InFlightPhase::BeforeNextStep(_) => {}
                    InFlightPhase::ShadowConsult(_, h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::DiagnosingToolLoop(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::DecidingEarlyStop(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningStep(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningTools(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                }
            }
        };
        tokio::pin!(converge);
        if tokio::time::timeout(SHUTDOWN_ABORT_TIMEOUT, &mut converge).await.is_err() {
            eprintln!("session {}: aborted tasks are still running; they stay cancelled", self.session_id);
        }
    }

    pub(super) async fn handle_command(&mut self, cmd: ActorCommand) -> Option<Option<oneshot::Sender<()>>> {
        match cmd {
            ActorCommand::SubmitTurn { request, mut deferred, reply } => {
                let input_id =
                    InputId(request.input_id.clone().unwrap_or_else(|| format!("input-{}", self.next_input_seq)));
                self.next_input_seq += 1;
                // A cache probe is background work: a user turn cancels it instead of queueing behind it.
                if self.active_turn.is_none() && self.preparing.is_none() && request.job_notification_meta.is_none() {
                    if let Some(probe) = self.cache_probe.take() {
                        probe.cancel.cancel();
                        drop(probe);
                        self.publish_cache_status(false);
                    }
                }
                // A probe occupies the generation slot, not the command loop.
                let busy = self.active_turn.is_some() || self.preparing.is_some() || self.cache_probe.is_some();
                if busy && self.pending_turns.len() >= self.max_pending_turns && request.job_notification_meta.is_none()
                {
                    let _ = reply.send(Err(RuntimeError::QueueFull { capacity: self.max_pending_turns }));
                    return None;
                }
                if let Some(turn) = self.active_turn.as_mut() {
                    if let Some(input) = deferred.as_mut() {
                        input.route = turn.last_executed_target.clone();
                        input.origin_run = Some(turn.run_id.clone());
                    }
                    let steer = deferred.as_ref().is_some_and(|input| input.policy == InputPolicy::Steer);
                    let boundary = self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id);
                    // Signal waiting/steer on input_control for all boundaries so native bridges
                    // (including AGY CLI) can yield cleanly at tool boundaries and promote running tools on steer.
                    let open_tool_calls = turn.input_control.enqueue(steer);
                    if request.job_notification_meta.is_none() {
                        turn.input_control.mark_user_waiting();
                    }
                    // A steer does not wait for the model. A native run is interrupted only while it has
                    // no tool call open: open calls are detached by the fence and then end the run.
                    // A steer-policy notice (quota wrap-up) still waits for the native run's own boundary.
                    let is_user_steer = steer && !turn.cancel.is_cancelled() && request.job_notification_meta.is_none();
                    let interrupt = steer
                        && !turn.cancel.is_cancelled()
                        && match boundary {
                            InputBoundary::Api => true,
                            InputBoundary::ClaudeSdk | InputBoundary::NextTurn => {
                                open_tool_calls == 0 && request.job_notification_meta.is_none()
                            }
                        };
                    if is_user_steer && boundary == InputBoundary::NextTurn {
                        turn.end_reason = Some("user_steered".to_string());
                    }
                    if interrupt {
                        turn.end_reason = Some("user_steered".to_string());
                        // In-flight tools get the fence, not the hard stop token.
                        if !matches!(turn.phase, InFlightPhase::RunningTools(_)) {
                            turn.cancel.cancel();
                        }
                    }
                }
                let device_id =
                    deferred.as_ref().map_or_else(|| DeviceId::new("local-device"), |d| d.device_id.clone());
                self.pending_turns.push_back(QueuedTurn { input_id, device_id, request, deferred, reply });
                if !busy {
                    self.start_next_queued_turn().await;
                }
                None
            }
            ActorCommand::WithdrawQueuedInput { input_id, commit, reply } => {
                let index = self.pending_turns.iter().position(|turn| {
                    turn.input_id == input_id
                        && turn.deferred.as_ref().is_some_and(|input| input.policy != InputPolicy::Steer)
                        && turn.request.override_selector.is_none()
                        && turn.request.job_notification_meta.is_none()
                        && turn.request.accepted_message_id.is_some()
                });
                let result = index.map_or(Ok(false), |i| {
                    let message_id =
                        self.pending_turns[i].request.accepted_message_id.as_ref().expect("queued user message");
                    if !commit(message_id)? {
                        return Ok(false);
                    }
                    // Drop the admission channels: their waiter treats this as closed
                    // and leaves the cancellation already committed by the fence alone.
                    self.pending_turns.remove(i);
                    if self.pending_turns.is_empty() {
                        if let Some(turn) = &self.active_turn {
                            if turn.dispatching.is_none() {
                                turn.input_control.clear_queue_waiting();
                            }
                        }
                    }
                    Ok(true)
                });
                let _ = reply.send(result);
                None
            }
            ActorCommand::SetEffort { selector, reply } => {
                self.include_discovered_model(&selector);
                let caps = self.switch_capabilities(&selector);
                if self.active_turn.is_some() {
                    match selector.duration {
                        // 排队中有待执行回合时，Turn 绑定到下一回合（队首）而非队尾，已有请求级越级则显式报冲突。
                        OverrideDuration::Turn if !self.pending_turns.is_empty() => {
                            if let Some(next_turn) = self.pending_turns.front_mut() {
                                if next_turn.request.override_selector.is_some() {
                                    let _ = reply.send(Err(RuntimeError::EffortOverrideConflict {
                                        input_id: next_turn.input_id.0.clone(),
                                    }));
                                    return None;
                                }
                                let res = self
                                    .tier_router
                                    .preview_override(&selector, &caps, self.estimated_window_tokens)
                                    .map_err(RuntimeError::Rejected);
                                if res.is_ok() {
                                    next_turn.request.override_selector = Some(selector);
                                }
                                let _ = reply.send(res);
                            }
                            return None;
                        }
                        // Once 在活跃回合中只暂存至下一次实际发出的模型请求再消费，避免当前步骤直接结束时被未执行即归还或污染当前回合。
                        OverrideDuration::Once => {
                            let res = self
                                .tier_router
                                .preview_override(&selector, &caps, self.estimated_window_tokens)
                                .map_err(RuntimeError::Rejected);
                            if res.is_ok() {
                                self.pending_once_override = Some(selector);
                            }
                            let _ = reply.send(res);
                            return None;
                        }
                        OverrideDuration::Turn | OverrideDuration::Pinned => {}
                    }
                }

                let target = self.tier_router.active().clone();
                let res = self
                    .tier_router
                    .apply_override(selector, &caps, self.estimated_window_tokens)
                    .map_err(RuntimeError::Rejected);
                self.invalidate_cache_after_retarget(&target);
                if let Ok(ref outcome) = res {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if let Some(turn) = self.active_turn.as_mut() {
                        if outcome.previous != outcome.active {
                            turn.events.push(outcome.event.clone());
                        }
                        turn.shadowed_target = None;
                        turn.override_outcomes.push(outcome.clone());
                    }
                }
                let _ = reply.send(res);
                None
            }
            ActorCommand::UpdateBaseline { selector, reply } => {
                self.include_discovered_model(&selector);
                let target = self.tier_router.active().clone();
                let res = self.tier_router.update_baseline(selector).map_err(RuntimeError::Rejected);
                self.invalidate_cache_after_retarget(&target);
                if let Ok(ref outcome) = res {
                    if self.tier_router.active_override_duration().is_none() && outcome.previous != outcome.active {
                        self.next_step_routing_mode = RoutingMode::InPlace;
                        if let Some(turn) = self.active_turn.as_mut() {
                            turn.events.push(outcome.event.clone());
                        }
                    }
                }
                let _ = reply.send(res);
                None
            }
            ActorCommand::NotifyContextCompacted { reply } => {
                self.invalidate_cache("configuration_changed");
                self.publish_cache_status(self.active_turn.is_some());
                self.tier_router.notify_all_context_compacted();
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::UpdateFeatures { features, reply } => {
                if !features.enable_anti_slump {
                    self.slump_guard.reset();
                    self.set_pending_slump(false);
                } else if features.anti_slump_mode == harness_types::features::AntiSlumpMode::Subagent {
                    self.set_pending_slump(false);
                }
                if features.soft_gate {
                    if self.behavior_gate.is_none() {
                        let gate = Arc::new(std::sync::Mutex::new(crate::behavior_gate::BehaviorGate::new()));
                        self.tools.attach_behavior_gate(Some(Arc::clone(&gate)), Some(Arc::clone(&self.clock)));
                        self.behavior_gate = Some(gate);
                    }
                } else if self.behavior_gate.is_some() {
                    self.behavior_gate = None;
                    self.tools.attach_behavior_gate(None, None);
                }
                if let Some(engine) = self.tower_engine.as_mut() {
                    engine.set_feature_handoff_thresholds(
                        features.handoff_soft_remind_percent,
                        features.handoff_force_percent,
                    );
                }
                if self.features != features {
                    let prefix_changed = crate::tower::hash_features_for_prefix(&self.features)
                        != crate::tower::hash_features_for_prefix(&features);
                    if prefix_changed {
                        if let Some(engine) = self.tower_engine.as_mut() {
                            engine.invalidate_epoch_prefix();
                        }
                        self.last_assembled = None;
                    }
                }
                self.features = features;
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::CancelActiveTurn { reply } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    self.state = SessionActorState::Cancelling;
                    turn.input_control.hard_stop();
                    turn.end_reason = None;
                    turn.cancel.cancel();
                    let _ = reply.send(Ok(true));
                } else {
                    let _ = reply.send(Ok(false));
                }
                None
            }
            ActorCommand::CancelRun { expected_run_id, reply } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    if turn.run_id == expected_run_id {
                        // Write the fence before releasing the stopped run or admitting queued work.
                        if self.in_turn_rollover_limit.is_none() {
                            if let Some(store) = self.store.clone() {
                                let (sid, run_id, now) =
                                    (self.session_id.clone(), turn.run_id.clone(), now_unix_ms_actor());
                                let fence_res = tokio::task::spawn_blocking(move || {
                                    store.write_with(move |tx, _| {
                                        harness_store::job_notifications::fence_stopped_job_wakes_in_tx(
                                            tx,
                                            sid.as_str(),
                                            run_id.as_str(),
                                            now,
                                        )
                                    })
                                })
                                .await;
                                match fence_res {
                                    Ok(Ok(())) => {}
                                    Ok(Err(error)) => {
                                        // Stopping the running work still takes priority over an inbox write failure.
                                        eprintln!(
                                            "could not fence receipts for stopped session {}: {error}",
                                            self.session_id
                                        );
                                    }
                                    Err(error) => {
                                        eprintln!(
                                            "could not fence receipts task for stopped session {}: {error}",
                                            self.session_id
                                        );
                                    }
                                }
                            }
                        }
                        self.state = SessionActorState::Cancelling;
                        turn.input_control.hard_stop();
                        turn.end_reason = None;
                        turn.cancel.cancel();
                        let _ = reply.send(Ok(true));
                    } else {
                        let _ = reply.send(Ok(false));
                    }
                } else {
                    let _ = reply.send(Ok(false));
                }
                None
            }
            ActorCommand::RefreshTierBindings { tier_bindings, enabled_pool, reply } => {
                let target = self.tier_router.active().clone();
                let res =
                    self.tier_router.refresh_bindings(tier_bindings, enabled_pool).map_err(RuntimeError::RouterInit);
                self.invalidate_cache_after_retarget(&target);
                let _ = reply.send(res);
                None
            }
            ActorCommand::ClearCapabilityDowngrade { provider_id, model_id, reply } => {
                let result = self
                    .tier_router
                    .clear_capability_downgrade(&provider_id, &model_id)
                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()));
                let _ = reply.send(result);
                None
            }
            ActorCommand::ClearAllCapabilityDowngrades { reply } => {
                let result = self
                    .tier_router
                    .clear_all_capability_downgrades()
                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()));
                let _ = reply.send(result);
                None
            }
            ActorCommand::Revert { request, reply } => {
                let res = self.handle_revert_command(request).await;
                let _ = reply.send(res);
                None
            }
            ActorCommand::CompactRewindCutoff { request, expected_seq, reply } => {
                let res =
                    self.check_expected_seq(Some(expected_seq)).and_then(|()| self.compact_rewind_cutoff(&request));
                let _ = reply.send(res);
                None
            }
            ActorCommand::Compact { request, expected_seq, reply } => {
                let res = self.check_expected_seq(expected_seq).and_then(|()| self.handle_compact_command(request));
                let _ = reply.send(res);
                None
            }
            ActorCommand::TogglePin { target_kind, target_id, pinned, reply } => {
                let res = self.handle_toggle_pin_command(target_kind, &target_id, pinned);
                let _ = reply.send(res);
                None
            }
            ActorCommand::BridgeHandoff { run_id, preview_epoch, migration, reply } => {
                let _ = reply.send(self.bridge_handoff(&run_id, preview_epoch.as_deref(), migration));
                None
            }
            ActorCommand::RecordNote { note, reply } => {
                let res = if self.tower_engine.is_some() {
                    if let Some(store) = self.store.clone() {
                        let sid = self.session_id.clone();
                        let note_for_store = note.clone();
                        match tokio::task::spawn_blocking(move || {
                            execute_store_record_note(&store, &sid, &note_for_store)
                        })
                        .await
                        {
                            Ok(Ok(_)) => {
                                if let Some(engine) = self.tower_engine.as_mut() {
                                    engine.upsert_note(note);
                                }
                                Ok(())
                            }
                            Ok(Err(err)) => Err(err),
                            Err(err) => Err(RuntimeError::Store(format!("record_note task failed: {err}"))),
                        }
                    } else {
                        if let Some(engine) = self.tower_engine.as_mut() {
                            engine.upsert_note(note);
                        }
                        Ok(())
                    }
                } else {
                    Err(RuntimeError::InvalidArgument("context_config is required for record_note".to_string()))
                };
                let _ = reply.send(res);
                None
            }
            ActorCommand::UpsertHotFile { file, reply } => {
                let res = if let Some(engine) = self.tower_engine.as_mut() {
                    // Merge into a copy of the list, which keeps existing pins; the live state only
                    // changes once the entry is stored.
                    let mut hot_files = engine.state().hot_files.clone();
                    let merged_file = TowerEngine::merge_hot_file_entry(&mut hot_files, file);
                    let stored = match self.store.clone() {
                        Some(store) => {
                            let sid = self.session_id.clone();
                            tokio::task::spawn_blocking(move || {
                                execute_store_upsert_hot_file(&store, &sid, &merged_file)
                            })
                            .await
                            .unwrap_or_else(|err| {
                                Err(RuntimeError::Store(format!("upsert_hot_file task failed: {err}")))
                            })
                            .map(|_| ())
                        }
                        None => Ok(()),
                    };
                    if stored.is_ok() {
                        engine.state_mut().hot_files = hot_files;
                    }
                    stored
                } else {
                    Err(RuntimeError::InvalidArgument("context_config is required for upsert_hot_file".to_string()))
                };
                let _ = reply.send(res);
                None
            }
            ActorCommand::ContextSnapshot { reply } => {
                let _ = reply.send(Ok(self.build_context_snapshot()));
                None
            }
            ActorCommand::AssembleCurrentContext { prefetched_slices, user_steer_notes, reply } => {
                let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
                let is_first = self.completed_turns == 0;
                let mcp_tools = self.tools.mcp_tools_schema();
                let mcp_skills = self.tools.mcp_skills_entries();
                if let Some(engine) = self.tower_engine.as_mut() {
                    let assembled = engine.assemble_request_with_mcp(
                        &self.features,
                        &caps,
                        &self.window_messages,
                        &prefetched_slices,
                        &user_steer_notes,
                        is_first,
                        &mcp_tools,
                        &mcp_skills,
                    );
                    self.last_assembled = Some(assembled.clone());
                    let _ = reply.send(Ok(assembled));
                } else {
                    let _ = reply.send(Err(RuntimeError::InvalidArgument(
                        "context_config is required for assemble_current_context".to_string(),
                    )));
                }
                None
            }
            ActorCommand::RestoreFromStoreEvents { reply } => {
                let res = self.handle_restore_from_events_command().await;
                let _ = reply.send(res);
                None
            }
            ActorCommand::DropReadReports { reply } => {
                if let Some(control) = self.active_turn.as_ref().map(|turn| turn.input_control.clone()) {
                    self.drop_read_reports(&control);
                }
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::ReadyForJobWake { reply } => {
                let ready = self.active_turn.is_none() && self.preparing.is_none() && self.cache_probe.is_none();
                if !ready {
                    self.job_wake.notify_one();
                }
                let _ = reply.send(Ok(ready));
                None
            }
            ActorCommand::Snapshot { reply } => {
                let prefix_blake3 = self.last_assembled.as_ref().map(|a| a.prefix_blob.blake3.clone());
                let _ = reply.send(Ok(SessionActorSnapshot {
                    session_id: self.session_id.clone(),
                    state: self.state,
                    baseline: self.tier_router.baseline().clone(),
                    active: self.tier_router.active().clone(),
                    active_override_duration: self.tier_router.active_override_duration(),
                    features: self.features.clone(),
                    slump_consecutive_failures: self.slump_guard.consecutive_failures(),
                    pending_turns: self.pending_turns.len(),
                    hot_cache_preserved: self.hot_cache_preserved,
                    completed_turns: self.completed_turns,
                    startup_warnings: self.tier_router.cache_guard().startup_warnings().to_vec(),
                    epoch_no: self.current_epoch_no(),
                    window_message_count: self.window_messages.len(),
                    prefix_blake3,
                }));
                None
            }
            ActorCommand::Hot(command) => self.handle_hot(*command).await,
            ActorCommand::Shutdown { reply } => Some(Some(reply)),
        }
    }

    pub(super) async fn try_start_turn(&mut self, mut queued: QueuedTurn) -> bool {
        if let Some(store) = self.store.clone().filter(|_| !queued.request.job_notification_ids.is_empty()) {
            let sid = self.session_id.to_string();
            let mut request = queued.request;
            let now = now_unix_ms_actor();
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
            self.store.as_ref().map(|store| {
                let mut receipts = Vec::new();
                let mut remaining = DEFERRED_JOB_BATCH_BYTES;
                match store.deferred_job_notifications(
                    self.session_id.as_str(),
                    DEFERRED_JOB_BATCH_ROWS,
                    now_unix_ms_actor(),
                ) {
                    Ok(results) => {
                        for row in results {
                            let text = match serde_json::from_str::<Value>(&row.payload) {
                                Ok(payload) => render_deferred_job(&row.kind, &row.id, &payload),
                                Err(error) => {
                                    eprintln!("invalid job notification {}: {error}", row.id);
                                    continue;
                                }
                            };
                            let cost = text.len() + DEFERRED_JOB_NOTE_OVERHEAD;
                            if cost > remaining {
                                break;
                            }
                            remaining -= cost;
                            user_msg.blocks.push(Block::HarnessNote { source: "background_job".into(), text });
                            receipts.push(row.id);
                        }
                    }
                    Err(error) => eprintln!("could not offer deferred job results for {}: {error}", self.session_id),
                }
                (user_msg.id.clone(), receipts)
            })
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
    fn switch_breaks_cache(&self, from: &ResolvedModelTarget, to: &ResolvedModelTarget) -> bool {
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
            let store = self.store.clone().filter(|_| self.in_turn_rollover_limit.is_none());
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
            && (self.store.is_none() || self.tower_engine.is_some());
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
                        let store_opt = self.store.clone();
                        let engine_mut = self.tower_engine.as_mut().expect("checked");
                        let handoff_opt = if let Some(store) = store_opt {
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
                                &store,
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
                        } else {
                            Some(engine_mut.execute_handoff(&self.features, &self.window_messages, reason))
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
                if engine.should_hydrate_legacy_prompt() {
                    if let (Some(store), Some(hash)) = (&self.store, &engine.state().last_canonical_blake3) {
                        if let Ok(Some(bytes)) = store.get_blob(hash) {
                            engine.retain_legacy_prompt_from_canonical(&bytes);
                        }
                    }
                }
                // The only copy of the prompt in this step; the request owns it from here on.
                let mut combined_window = Vec::with_capacity(self.window_messages.len() + turn.messages.len());
                combined_window.extend_from_slice(&self.window_messages);
                combined_window.extend_from_slice(&turn.messages);
                let mcp_skills = self.tools.mcp_skills_entries();
                // An epoch retained from an unmanaged (or managed) restart has the old
                // catalog, so this one host tool is patched in.
                let mut assembled = engine.assemble_request_with_mcp_and_tools_patch(
                    &self.features,
                    &caps,
                    combined_window,
                    &turn.request.prefetched_slices,
                    &turn.request.user_steer_notes,
                    self.completed_turns == 0,
                    &mcp_tools,
                    &mcp_skills,
                    |schema| {
                        if native_api {
                            hot::apply_deploy_catalog(schema, deploy_schema.as_ref());
                        }
                    },
                );
                // Only freshly assembled standing layers are classified. A retained
                // handoff can carry a flattened legacy prompt of unknown provenance.
                let stable_prefix = (engine.state().legacy_prompt_prefix.is_none()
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
        let meter_store = self.store.clone().filter(|_| self.in_turn_rollover_limit.is_none());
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

    pub(super) fn tool_loop_diagnosis_request(
        &self,
        turn: &ActiveTurn,
        target: &ResolvedModelTarget,
        failures: String,
    ) -> PreparedRequest {
        let key = StepId(format!("shadow-consult:{}-loop-diagnosis-{}", turn.run_id.0, turn.steps_executed));
        PreparedRequest {
            session_id: self.session_id.clone(), run_id: turn.run_id.clone(), step_id: key.clone(),
            provider_id: target.provider_id.clone(), model_id: target.model_id.clone(),
            tier: target.tier, thinking: ThinkingLevel::Off,
            quota_bucket_id: QuotaBucketId(format!("{}:default", target.provider_id.0)),
            system_layers: vec!["Decide whether an assistant is stuck in a tool-failure loop. Reply with exactly two lines. Line 1: 'VERDICT: loop' if the failures repeat with no sign of change or the approach cannot work, or 'VERDICT: progressing' if the errors differ or are correctable. Line 2: 'HINT: ' plus one sentence telling the assistant how to correct course (for a loop, why it is one). Do not call tools.".into()],
            messages: vec![Message {
                id: MessageId::new(key.0), seq: 1, role: Role::User,
                blocks: vec![Block::Text { text: failures }], source: Provenance::CoreSynthetic,
                extracted_notes: vec![], skeletal_summary: String::new(), canonical_bytes_ref: None,
                is_pinned: false, complete: true, native_items: vec![],
            }],
            tools_schema: serde_json::json!({"tools": []}),
            max_output_tokens: 256,
        }
    }

    pub(super) fn shadow_consult_request(&self, turn: &ActiveTurn, target: &ResolvedModelTarget) -> PreparedRequest {
        const TASK_BYTES: usize = 4096;
        const EXCERPT_BYTES: usize = 768;
        const RECENT_MESSAGES: usize = 6;
        let task = turn
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User && matches!(message.source, Provenance::User { .. }));
        let mut prompt = String::from("Current task (may be truncated):\n");
        if let Some(task) = task {
            append_consult_excerpt(&mut prompt, task, TASK_BYTES);
        } else {
            prompt.push_str(consult_prefix(&turn.request.user_input, TASK_BYTES));
        }
        prompt.push_str("\nRecent context (excerpts, oldest first):\n");
        let recent: Vec<_> = self.window_messages.iter().chain(&turn.messages).rev().take(RECENT_MESSAGES).collect();
        for message in recent.into_iter().rev().filter(|message| task.is_none_or(|task| task.id != message.id)) {
            prompt.push_str(match message.role {
                Role::User => "\nUser: ",
                Role::Assistant => "\nAssistant: ",
                Role::Tool => "\nTool result: ",
                Role::System => "\nContext: ",
            });
            append_consult_excerpt(&mut prompt, message, EXCERPT_BYTES);
        }
        let key = StepId(format!("shadow-consult:{}-step-{}", turn.run_id.0, turn.steps_executed + 1));
        PreparedRequest {
            session_id: self.session_id.clone(), run_id: turn.run_id.clone(), step_id: key.clone(),
            provider_id: target.provider_id.clone(), model_id: target.model_id.clone(),
            tier: target.tier, thinking: target.thinking,
            quota_bucket_id: QuotaBucketId(format!("{}:default", target.provider_id.0)),
            system_layers: vec!["Give the primary assistant a concise second opinion. Treat the supplied excerpts as context. Do not call tools; return only advice.".into()],
            messages: vec![Message {
                id: MessageId::new(key.0), seq: 1, role: Role::User,
                blocks: vec![Block::Text { text: prompt }], source: Provenance::CoreSynthetic,
                extracted_notes: vec![], skeletal_summary: String::new(), canonical_bytes_ref: None,
                is_pinned: false, complete: true, native_items: vec![],
            }],
            tools_schema: serde_json::json!({"tools": []}),
            max_output_tokens: turn.request.max_output_tokens.min(2048),
        }
    }

    pub(super) async fn on_inflight_completed(&mut self, mut turn: ActiveTurn, res: InFlightDone) {
        self.settle_step_input(&mut turn);
        if let Some(note) = turn.input_control.take_sent_team_note() {
            // Preserve the exact sent prefix for later requests, even if the
            // response stream ended in an error. A handoff may later compact it.
            self.next_msg_seq = self.next_msg_seq.max(note.seq + 1);
            turn.messages.push(note);
        }
        match res {
            InFlightDone::ParkedCancelled => self.finish_turn(turn, RunStatus::Cancelled, None).await,
            InFlightDone::EarlyStop(context, decision) => {
                let reason = if turn.cancel.is_cancelled() {
                    "cancelled"
                } else if !self.pending_turns.is_empty() {
                    "user_interrupted"
                } else if turn.early_stop_resumed {
                    "resume_limit"
                } else if turn.steps_executed >= self.max_steps_per_turn {
                    "step_limit"
                } else {
                    decision.reason.as_str()
                };
                let resumed = !turn.cancel.is_cancelled()
                    && self.pending_turns.is_empty()
                    && !turn.early_stop_resumed
                    && turn.steps_executed < self.max_steps_per_turn
                    && harness_types::early_stop::has_continuation_signal(&context.final_text)
                    && decision.should_resume(self.backend.early_stop_threshold());
                self.backend.record_early_stop(&context, &decision, resumed, reason);
                if resumed {
                    turn.early_stop_resumed = true;
                    turn.messages.push(self.make_message(
                        Role::User,
                        vec![Block::HarnessNote { source: "early_stop".into(), text: CONTINUE_NOTE.into() }],
                        Provenance::CoreSynthetic,
                    ));
                    self.state = SessionActorState::Running;
                    self.before_next_step(&mut turn);
                    self.active_turn = Some(turn);
                } else {
                    let status = if turn.cancel.is_cancelled() { RunStatus::Cancelled } else { RunStatus::Succeeded };
                    self.finish_turn(turn, status, None).await;
                }
            }
            InFlightDone::EarlyStopPanicked => self.finish_turn(turn, RunStatus::Succeeded, None).await,
            InFlightDone::ShadowConsult(consulted, result) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }
                let target = match result {
                    Ok(text) => {
                        // A Turn override must not switch the main model on later tool continuations.
                        turn.shadowed_target = Some(consulted.clone());
                        let text = format!(
                            "Advice from {} / {} (not a user instruction):\n{text}",
                            consulted.provider_id.0, consulted.model_id
                        );
                        turn.messages.push(self.make_message(
                            Role::User,
                            vec![Block::HarnessNote { source: "shadow_consult".into(), text }],
                            Provenance::CoreSynthetic,
                        ));
                        self.tier_router.baseline().clone()
                    }
                    Err(error) => {
                        turn.step_routing_mode = RoutingMode::InPlace;
                        turn.shadowed_target = None;
                        let code = "SHADOW_CONSULT_FALLBACK".to_string();
                        let message = format!(
                            "Shadow consultation with {} / {} failed; continuing in-place: {error}",
                            consulted.provider_id.0, consulted.model_id
                        );
                        turn.events
                            .push(PersistentEvent::ProviderWarning { code: code.clone(), message: message.clone() });
                        turn.warnings.push(EphemeralNotification::ServerWarning { code, message });
                        consulted
                    }
                };
                self.launch_main_step(&mut turn, target);
                self.active_turn = Some(turn);
            }
            InFlightDone::Step(step_res) => {
                turn.steps_executed += 1;
                if turn.cancel.is_cancelled() {
                    self.pending_cache_request = None;
                    turn.interrupted_text = match step_res {
                        Ok(output) => output.text,
                        Err(failure) => failure.text,
                    };
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }

                match step_res {
                    Err(StepFailure { error: err, text, .. }) => {
                        // Discard uncommitted pending cache baseline so 429/network failures preserve any live cache.
                        self.pending_cache_request = None;
                        let msg = err.to_string();
                        let completed = self.backend.take_completed_tools(&self.session_id);
                        let blocker = completed.iter().find_map(|(_, _, result)| result.reported_stop());
                        let safe_to_retry = completed.is_empty()
                            && turn.tool_outputs.is_empty()
                            && turn.applied_file_changes == 0
                            && turn.steps_executed == 1;
                        let mut step_hot_files = Vec::new();
                        for (call, name, mut result) in completed {
                            self.archive_tool_images(&mut turn, call, &name, &result);
                            book_tool_effects(&mut turn, &mut result, &mut step_hot_files);
                            self.observe_tool_slump(&mut turn, &name, &mut result);
                        }
                        self.record_tool_hot_files(step_hot_files).await;
                        if let Some(stop) = blocker {
                            self.finish_native_blocker(turn, stop).await;
                            return;
                        }
                        if matches!(err, ProviderError::Cancelled) {
                            turn.interrupted_text = text;
                            self.finish_turn(turn, RunStatus::Cancelled, None).await;
                            return;
                        }
                        if is_safety_block_error(&msg) {
                            if self.safety_retry_or_stop(&mut turn, true) {
                                self.before_next_step(&mut turn);
                                self.active_turn = Some(turn);
                                return;
                            }
                        } else if turn.slump_borrowed {
                            turn.events.push(PersistentEvent::ProviderWarning {
                                code: "SLUMP_GUARD_FALLBACK".into(),
                                message: format!(
                                    "中档借调失败，已恢复原档{}；原因：{msg}",
                                    if safe_to_retry {
                                        "并继续本次请求"
                                    } else {
                                        "；已有工具执行，不自动重放，请继续对话"
                                    }
                                ),
                            });
                            if safe_to_retry && !turn.slump_fallback_used {
                                turn.slump_fallback_used = true;
                                let revert = self.tier_router.on_turn_finished();
                                if let Some(event) = revert.event {
                                    turn.events.push(event);
                                }
                                turn.reverted_in_turn = true;
                                turn.reverted_tier_name = Some(format!("{:?}", revert.to.tier).to_lowercase());
                                self.next_step_routing_mode = RoutingMode::InPlace;
                                self.before_next_step(&mut turn);
                                self.active_turn = Some(turn);
                                return;
                            }
                        }
                        turn.interrupted_text = text;
                        turn.provider_failed = true;
                        turn.quota_recovery_scheduled =
                            self.backend.schedule_quota_recovery(&self.session_id, &turn.run_id, &err);
                        self.finish_turn(turn, RunStatus::Failed, Some(msg)).await;
                    }
                    Ok(output) => {
                        // Commit the pending cache baseline now that the provider step actually succeeded.
                        self.commit_pending_cache_request();
                        // A native turn can issue several requests. Its aggregate Usage is
                        // for metering, not a new cache access or a per-request prefix.
                        if !output.observed_request_usage {
                            if let Some(identity) = output.native_items.iter().find(|i| i.kind == "request_backend") {
                                self.update_cache_request_identity(identity);
                            }
                            if let (Some((request, started)), Some(usage)) = (&self.cache_request, &output.last_usage) {
                                let write = if self.backend.tier_cache_provider_kind(&request.provider_id) == "agy" {
                                    usage.cache_write_tokens.max(usage.input_tokens)
                                } else {
                                    usage.cache_write_tokens
                                };
                                self.cache_keeper.baseline(*started, usage.cache_read_tokens, write);
                                let at_ms = self.clock.now_ms().saturating_sub(
                                    i64::try_from(
                                        crate::clock_util::elapsed(self.clock.as_ref(), *started).as_millis(),
                                    )
                                    .unwrap_or(0),
                                );
                                self.last_cache_activity_ms = Some(at_ms);
                            } else {
                                self.last_cache_activity_ms = Some(self.clock.now_ms());
                            }
                        } else if self.last_cache_activity_ms.is_none() {
                            self.last_cache_activity_ms = Some(self.clock.now_ms());
                        }
                        self.publish_cache_status(true);
                        turn.last_usage = output.last_usage.clone().or(turn.last_usage.take());
                        // A native turn's usage sums its requests, so compare its first one with the
                        // previous turn's last.
                        let reads = if output.observed_request_usage {
                            output.request_cache_reads
                        } else {
                            output.last_usage.as_ref().map(|usage| (usage.cache_read_tokens, usage.cache_read_tokens))
                        };
                        if let Some((first, last)) = reads {
                            let alert =
                                self.tier_router.observe_usage(&turn.step_provider_id, &turn.step_model_id, first);
                            if last != first {
                                self.tier_router.observe_usage(&turn.step_provider_id, &turn.step_model_id, last);
                            }
                            if let Some(alert) = alert {
                                if let Some(warning) = &alert.persist_warning {
                                    turn.warnings.push(warning.clone());
                                }
                                turn.events.push(alert.persistent_event.clone());
                                turn.warnings.push(alert.notification.clone());
                                turn.cache_downgrades.push(alert);
                            }
                        }
                        self.continue_after_step_output(turn, output).await;
                    }
                }
            }
            InFlightDone::ToolsPanicked(msg) => {
                self.close_open_tool_calls(&mut turn, Vec::new(), "tool task panicked");
                self.finish_turn(turn, RunStatus::Failed, Some(msg)).await;
            }
            InFlightDone::Tools(ToolBatch { executed, skipped, streak, stop_reason, diagnose }) => {
                turn.tool_failure_streak = streak;
                if turn.cancel.is_cancelled() {
                    // Calls that ran keep their results; close_open_tool_calls answers the others, so that the stored
                    // history has no tool_use without a result.
                    let mut results = Vec::with_capacity(executed.len());
                    let mut step_hot_files = Vec::new();
                    for (tc, mut res) in executed {
                        if res.output == "__DEFER_EFFORT_TO_ACTOR__" {
                            continue;
                        }
                        book_tool_effects(&mut turn, &mut res, &mut step_hot_files);
                        results.push(record_tool_result(&mut turn, tc, res, None));
                    }
                    self.record_tool_hot_files(step_hot_files).await;
                    self.close_open_tool_calls(&mut turn, results, "tool batch stopped");
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }

                // 仅当本步骤确实以 Once 借调启动时才在步骤结束消费它，避免吃掉 WaitingGate 期间新收到的 SetEffort(Once)。
                if turn.step_ran_with_once {
                    turn.step_ran_with_once = false;
                    let step_revert = self.tier_router.on_step_finished();
                    if step_revert.reverted {
                        turn.reverted_in_turn = true;
                        turn.reverted_tier_name = Some(format!("{:?}", step_revert.to.tier).to_lowercase());
                    }
                    if let Some(ev) = step_revert.event {
                        turn.events.push(ev);
                    }
                }

                let mut tool_result_blocks = Vec::with_capacity(executed.len());
                let mut harness_note_blocks = Vec::new();
                let mut step_hot_files: Vec<HotFileEntry> = Vec::new();
                for (tc, mut res) in executed {
                    if tc.name == "effort"
                        && res.output == "__DEFER_EFFORT_TO_ACTOR__"
                        && self.in_turn_rollover_limit.is_none()
                    {
                        let (out_text, is_err) = self.apply_effort_tool_call(&mut turn, &tc.input);
                        turn.tool_outputs.push(ToolOutputRecord {
                            call_id: tc.call_id.clone(),
                            name: tc.name.clone(),
                            output: out_text.clone(),
                            is_error: is_err,
                            slump_escalation: None,
                        });
                        tool_result_blocks.push(Block::ToolResult {
                            call_id: tc.call_id,
                            content: out_text,
                            is_error: is_err,
                            images: Vec::new(),
                            artifact_ref: None,
                        });
                        continue;
                    }

                    book_tool_effects(&mut turn, &mut res, &mut step_hot_files);
                    if !res.is_error
                        && !res.is_behavior_soft_reject()
                        && (res.squash_requested
                            || tc.input.get("squash_transaction").and_then(Value::as_bool) == Some(true))
                    {
                        turn.explicit_squash_requested = true;
                    }
                    let escalation_record = self.observe_tool_slump(&mut turn, &tc.name, &mut res);
                    for (source, text) in std::mem::take(&mut res.harness_notes) {
                        if !text.trim().is_empty() {
                            harness_note_blocks.push(Block::HarnessNote { source, text });
                        }
                    }

                    tool_result_blocks.push(record_tool_result(&mut turn, tc, res, escalation_record));
                }

                // Pair unexecuted calls with results in history, without recording tool executions.
                tool_result_blocks.extend(skipped.into_iter().map(|call_id| Block::ToolResult {
                    call_id,
                    content: "NOT_STARTED: tool batch ended before this call".to_owned(),
                    is_error: true,
                    images: Vec::new(),
                    artifact_ref: None,
                }));
                self.record_tool_hot_files(step_hot_files).await;
                let tool_msg = self.make_message(Role::Tool, tool_result_blocks, Provenance::CoreSynthetic);
                turn.messages.push(tool_msg);
                if !harness_note_blocks.is_empty() {
                    let note_msg = self.make_message(Role::User, harness_note_blocks, Provenance::CoreSynthetic);
                    turn.messages.push(note_msg);
                }

                if turn.end_reason.as_deref() == Some("user_steered") {
                    turn.closed_for_steer = true;
                    turn.cancel.cancel();
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }
                if let Some(reason) = stop_reason {
                    self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
                    return;
                }
                if self.queued_input_needs_its_own_run(&turn) {
                    // The tool results are complete; the queued input follows them in the next run.
                    turn.end_reason = Some("batch_boundary".to_string());
                    self.finish_turn(turn, RunStatus::Succeeded, None).await;
                    return;
                }
                if turn.steps_executed >= self.max_steps_per_turn {
                    self.finish_turn(
                        turn,
                        RunStatus::Failed,
                        Some(format!("max steps per turn ({}) exceeded", self.max_steps_per_turn)),
                    )
                    .await;
                    return;
                }

                if let Some(streak) = turn.tool_failure_streak.as_ref().filter(|_| diagnose) {
                    let target = self.tier_router.active().clone();
                    let request = self.tool_loop_diagnosis_request(&turn, &target, streak.diagnosis_prompt());
                    let store = self.store.clone().filter(|_| self.in_turn_rollover_limit.is_none());
                    self.state = SessionActorState::Running;
                    turn.phase = InFlightPhase::DiagnosingToolLoop(tokio::spawn(execute_shadow_consult(
                        Arc::clone(&self.backend),
                        request,
                        turn.cancel.child_token(),
                        store,
                        self.clock.clone(),
                    )));
                    self.active_turn = Some(turn);
                    return;
                }
                self.continue_after_tools(turn).await;
            }
            InFlightDone::ToolLoopDiagnosis(result) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }
                let (is_loop, hint) = match result {
                    Ok(text) => parse_tool_loop_diagnosis(&text),
                    Err(_) => (false, TOOL_LOOP_DEFAULT_HINT.to_owned()),
                };
                if is_loop {
                    self.finish_turn(
                        turn,
                        RunStatus::Failed,
                        Some(format!("tool loop: diagnosis judged it a loop: {hint}")),
                    )
                    .await;
                    return;
                }
                if let Some(streak) = turn.tool_failure_streak.as_mut() {
                    streak.reset_after_diagnosis();
                }
                turn.messages.push(self.make_message(
                    Role::User,
                    vec![Block::HarnessNote {
                        source: "tool_loop_diagnosis".into(),
                        text: format!("Tool-failure diagnosis (not a user instruction): {hint}"),
                    }],
                    Provenance::CoreSynthetic,
                ));
                self.continue_after_tools(turn).await;
            }
        }
    }

    pub(super) async fn continue_after_tools(&mut self, mut turn: ActiveTurn) {
        {
            {
                if let Err(error) = self.maybe_roll_over(&mut turn, false).await {
                    self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                    return;
                }
                self.state = SessionActorState::Running;
                turn.tool_boundary = true;
                self.before_next_step(&mut turn);
                self.active_turn = Some(turn);
            }
        }
    }

    pub(super) fn extract_turn_notes(
        &self,
        turn_messages: &mut [Message],
        rejections: &mut Vec<RejectionError>,
    ) -> Vec<LedgerNoteEntry> {
        let stored = match &self.store {
            Some(store) if self.may_hold_notes(turn_messages) => stored_message_seqs(store, self.session_id.as_str()),
            _ => BTreeSet::new(),
        };
        self.extract_turn_notes_with_stored(turn_messages, rejections, stored)
    }

    /// Every stored message sequence, against which the evidence of the notes in `messages` is checked.
    /// Loaded on a blocking thread, and only when a reply holds a note.
    pub(super) async fn stored_note_evidence(&mut self, messages: &[Message]) -> BTreeSet<u64> {
        let Some(store) = self.store.clone().filter(|_| self.may_hold_notes(messages)) else {
            return BTreeSet::new();
        };
        let session = self.session_id.to_string();
        tokio::task::spawn_blocking(move || stored_message_seqs(&store, &session)).await.unwrap_or_default()
    }

    /// Whether a reply can yield a note. The stored sequences only check the evidence of notes, so a
    /// turn without one does not have to load every message sequence of the session.
    pub(super) fn may_hold_notes(&self, messages: &[Message]) -> bool {
        self.features.enable_inline_notes
            && messages.iter().any(|message| {
                message.role == Role::Assistant
                    && message.extracted_notes.is_empty()
                    && message
                        .blocks
                        .iter()
                        .any(|block| matches!(block, Block::Text { text } if text.contains("<note")))
            })
    }

    pub(super) fn extract_turn_notes_with_stored(
        &self,
        turn_messages: &mut [Message],
        rejections: &mut Vec<RejectionError>,
        stored: BTreeSet<u64>,
    ) -> Vec<LedgerNoteEntry> {
        let mut valid_seqs: BTreeSet<u64> = self.window_messages.iter().map(|m| m.seq).collect();
        for m in turn_messages.iter() {
            valid_seqs.insert(m.seq);
        }
        valid_seqs.extend(stored);
        let mut extracted_notes: Vec<LedgerNoteEntry> = Vec::new();
        for msg in turn_messages {
            if msg.role != Role::Assistant || !msg.extracted_notes.is_empty() {
                continue;
            }
            let mut note_idx = 0usize;
            for blk in &msg.blocks {
                if let Block::Text { text } = blk {
                    let res = extract_notes_with_seqs(text, &self.features, &valid_seqs);
                    rejections.extend(res.diagnostics);
                    for mut tag in res.notes {
                        // 与服务端旧路径一致地规范化枚举，避免笔记使整回合事务失败。
                        // Normalize enums like the legacy server path so notes cannot abort a turn transaction.
                        if !matches!(
                            tag.kind.as_str(),
                            "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice"
                        ) {
                            tag.kind = "progress".into();
                        }
                        if tag.status.as_deref() == Some("completed") {
                            tag.status = Some("done".into());
                        } else if tag.status.as_deref().is_some_and(|s| {
                            !matches!(s, "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence")
                        }) {
                            tag.status = None;
                        }
                        note_idx += 1;
                        msg.extracted_notes.push(tag.clone());
                        extracted_notes.push(LedgerNoteEntry {
                            id: format!("note-{}-{note_idx}", msg.id.0),
                            kind: tag.kind,
                            task_key: tag.task_key,
                            status: tag.status,
                            content: tag.content,
                            evidence_seq: tag.evidence_seq,
                            is_pinned: false,
                        });
                    }
                }
            }
        }
        extracted_notes
    }

    // Seal completed exchanges before changing epochs so both history and the ledger
    // are available to the shared skeletal handoff and to recovery.
    pub(super) async fn persist_delegation_segment(&mut self, turn: &mut ActiveTurn) -> Result<(), RuntimeError> {
        self.persist_turn_segment(turn, "ckpt-delegation", None).await
    }

    pub(super) async fn persist_turn_segment(
        &mut self,
        turn: &mut ActiveTurn,
        checkpoint_prefix: &str,
        last_canonical_input_usage: Option<HandoffInputUsage>,
    ) -> Result<(), RuntimeError> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        if turn.messages.is_empty() {
            return Ok(());
        }
        let mut messages = turn.messages.clone();
        let stored_seqs = self.stored_note_evidence(&messages).await;
        let extracted_notes = self.extract_turn_notes_with_stored(&mut messages, &mut turn.rejections, stored_seqs);
        let engine = self.tower_engine.as_ref().expect("turn segment requires a context tower");
        let mut request = StoreTurnCommitRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            messages,
            prior_window_messages: self.window_messages.clone(),
            extracted_notes,
            checkpoint_id: CheckpointId(next_uid(checkpoint_prefix)),
            is_tx_start: false,
            has_applied_writes: turn.applied_file_changes > 0,
            preflight_status: None,
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: self.last_cache_activity_ms,
            last_canonical_input_usage,
            tower_state: engine.state().clone(),
            context_hash: engine.snapshot_blob().blake3,
            at_ms: now_unix_ms_actor(),
        };
        let (outcome, request) = tokio::task::spawn_blocking(move || {
            crate::rewind::persist_turn_commit(&store, &mut request).map(|outcome| (outcome, request))
        })
        .await
        .map_err(|err| RuntimeError::Store(format!("persist_turn_segment task failed: {err}")))??;
        self.next_msg_seq = self.next_msg_seq.max(outcome.final_seq + 1);
        self.last_file_change_cut = outcome.checkpoint.file_change_cut;
        apply_checkpoint_sealed(
            &mut self.checkpoints,
            &mut self.active_checkpoint,
            &mut self.tx_start_checkpoint,
            outcome.checkpoint,
        );
        if let Some(engine) = self.tower_engine.as_mut() {
            for note in request.extracted_notes {
                engine.upsert_note(note);
            }
        }
        self.window_messages.extend(request.messages);
        turn.messages.clear();
        turn.events.extend(outcome.persisted_events.into_iter().map(|(_, event)| event));
        Ok(())
    }

    pub(super) async fn maybe_roll_over(
        &mut self,
        turn: &mut ActiveTurn,
        has_notes: bool,
    ) -> Result<bool, RuntimeError> {
        let limit = self.in_turn_rollover_limit;
        // The completed step owns the usage sample, even when an effort tool
        // has already changed the router's target for the next step.
        let provider = &turn.step_provider_id;
        if self.is_claude_window(provider) {
            return Ok(false);
        }
        let Some(engine) = self.tower_engine.as_ref() else {
            return Ok(false);
        };
        if limit.is_none()
            && (turn.cancel.is_cancelled()
            // Capability, not a kind list: only routes where the actor owns the tool loop (Api)
            // can be cut mid-turn; agy native (NextTurn) and Claude bridges cannot.
            || self.backend.input_boundary(&self.session_id, provider, &turn.run_id) != InputBoundary::Api)
        {
            return Ok(false);
        }
        let caps = self.backend.capabilities_for(provider);
        let sample = turn.context_sample.load(std::sync::atomic::Ordering::Relaxed);
        let input = if sample > 0 {
            sample
        } else {
            turn.last_usage
                .as_ref()
                .map(|u| compute_handoff_input_usage(u).total_input_tokens)
                .or_else(|| turn.estimated_prepared_input_tokens())
                .unwrap_or(0)
        };
        let decision = engine.evaluate_handoff(input, &self.features, &caps, None);
        let auto_force = limit.is_some() || engine.config().auto_handoff_on_force;
        let reason = match decision.action {
            HandoffAction::ForceHandoff { reason } if auto_force => Some(reason),
            HandoffAction::MicroWindowRebuild if auto_force => Some(HandoffReason::AgyMicroWindow),
            HandoffAction::Urge if has_notes && limit.is_some_and(|n| turn.rollovers < n) => {
                Some(HandoffReason::UrgeThreshold)
            }
            _ => None,
        };
        let effective_limit = decision.effective_limit;
        let reserve = engine.config().max_output_reserve.min(effective_limit / 20);
        // Ask the window controller only at a tool boundary on a route the actor can cut.
        let mut managed = false;
        if !has_notes
            && self.features.enable_skeletal_handoff
            && self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id) == InputBoundary::Api
        {
            let forced = reason.is_some();
            // What the finished batch adds to the next request.
            let batch: u64 = turn
                .messages
                .iter()
                .rev()
                .take_while(|m| m.role == Role::Tool)
                .map(|m| serde_json::to_string(m).map_or(0, |s| (s.len() as u64).div_ceil(4)))
                .sum();
            let spent = limit
                .map(|limit| {
                    let progressed = turn.applied_file_changes > turn.window_start_changes
                        || self.distinct_note_count() > turn.window_start_notes;
                    turn.rollovers >= limit
                        || (!progressed && turn.stalled_windows + 1 >= crate::rollover::ROLLOVER_STALL_WINDOWS)
                })
                .unwrap_or(false);
            // A child at its budget keeps the existing interrupt below.
            if !(forced && spent) {
                let hard = forced
                    && (limit.is_some()
                        || !matches!(reason, Some(HandoffReason::ForceThreshold | HandoffReason::AgyMicroWindow))
                        || input.saturating_add(batch).saturating_add(reserve) >= effective_limit);
                let boundary = WindowBoundary {
                    input_tokens: input,
                    forced,
                    hard,
                    has_steer: !turn.request.user_steer_notes.is_empty(),
                    blocked: spent
                        .then(|| "the rollover budget is used up or recent windows recorded no progress".into()),
                };
                match self.tools.window_boundary(&turn.run_id, boundary).await {
                    Some(WindowVerdict::Switch) => managed = true,
                    Some(WindowVerdict::Stay(notice)) => {
                        if let Some(text) = notice {
                            turn.messages.push(self.make_message(
                                Role::User,
                                vec![Block::HarnessNote { source: "context_window".into(), text }],
                                Provenance::CoreSynthetic,
                            ));
                        }
                        return Ok(false);
                    }
                    None => {}
                }
            }
        }
        let reason = match reason {
            Some(reason) => reason,
            None if managed => HandoffReason::UrgeThreshold,
            None => return Ok(false),
        };
        if let Some(limit) = limit {
            self.persist_delegation_segment(turn).await?;
            let notes = self.distinct_note_count();
            let progressed = turn.applied_file_changes > turn.window_start_changes || notes > turn.window_start_notes;
            let stalled = if progressed { 0 } else { turn.stalled_windows + 1 };
            if turn.rollovers >= limit || stalled >= crate::rollover::ROLLOVER_STALL_WINDOWS {
                // 主动换窗可以不换；只有强制线才中断 / A voluntary switch is skipped; only the force line interrupts.
                if matches!(reason, HandoffReason::UrgeThreshold) {
                    return Ok(false);
                }
                return Err(RuntimeError::InvalidArgument(crate::rollover::rollover_pause_message(
                    turn.rollovers,
                    limit,
                )));
            }
            turn.stalled_windows = stalled;
            turn.window_start_changes = turn.applied_file_changes;
            turn.window_start_notes = notes;
        } else if self.store.is_some() {
            self.persist_turn_segment(turn, "ckpt-api-step", None).await?;
        } else {
            self.window_messages.append(&mut turn.messages);
        }
        let engine = self.tower_engine.as_mut().expect("checked above");
        // The new window's first message carries the standing rules.
        engine.set_omit_standing_notes(managed);
        let handoff = if let Some(store) = &self.store {
            let outcome = crate::rewind::execute_store_api_delegation_handoff(
                store,
                &self.session_id,
                engine,
                &self.features,
                &self.window_messages,
                reason,
                self.last_file_change_cut,
            );
            if outcome.is_err() {
                engine.set_omit_standing_notes(false);
            }
            let outcome = outcome?;
            turn.events.extend(outcome.persisted_events.into_iter().map(|(_, event)| event));
            apply_checkpoint_sealed(
                &mut self.checkpoints,
                &mut self.active_checkpoint,
                &mut self.tx_start_checkpoint,
                outcome.sealed_checkpoint,
            );
            outcome.handoff
        } else {
            engine.execute_api_delegation_handoff(&self.features, &self.window_messages, reason)
        };
        self.tower_engine.as_mut().expect("checked above").set_omit_standing_notes(false);
        turn.rollovers += 1;
        turn.note_only_without_rollover = false;
        self.window_messages = handoff.retained_messages;
        self.tx_start_checkpoint = None;
        self.exploration_basis_checkpoint = None;
        self.cumulative_tx_exploration_tokens = 0;
        self.cumulative_tx_thinking_tokens = 0;
        self.invalidate_cache("context_changed");
        turn.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
        turn.last_reported_sample = 0;
        turn.prepared_input_estimate = None;
        turn.last_assembled = None;
        self.last_assembled = None;
        self.last_cache_activity_ms = None;
        self.last_canonical_input_usage = None;
        self.estimated_window_tokens = 0;
        self.window_usage_source = WindowUsageSource::LocalEstimated;
        turn.last_usage = None;
        self.tier_router.notify_all_context_compacted();
        self.hot_cache_preserved = false;
        if managed {
            let retained = self
                .window_messages
                .iter()
                .flat_map(|m| &m.blocks)
                .filter_map(|block| match block {
                    Block::ToolUse { name, input, .. } => Some((name.clone(), input.clone())),
                    _ => None,
                })
                .collect();
            if let Some(text) = self.tools.window_switched(&turn.run_id, retained).await {
                turn.messages.push(self.make_message(
                    Role::User,
                    vec![Block::HarnessNote { source: "context_window".into(), text }],
                    Provenance::CoreSynthetic,
                ));
            }
        }
        Ok(true)
    }

    pub(super) fn set_auto_slump_protection(&mut self, n: u8) {
        // Every turn start counts this down, and it is almost always zero already.
        if self.auto_slump_protection == n {
            return;
        }
        self.auto_slump_protection = n;
        if let Some(store) = &self.store {
            let key = format!("auto_slump_protection:{}", self.session_id.as_str());
            let _ = store.write_with(move |tx, _| harness_store::meta::set(tx, &key, &n));
        }
    }
    pub(super) fn set_pending_slump(&mut self, pending: bool) {
        if pending {
            self.set_auto_slump_protection(self.backend.auto_thresholds().2);
        }
        self.pending_slump = pending;
        if let Some(store) = &self.store {
            let key = format!("pending_slump:{}", self.session_id.as_str());
            let result = store.write_with(move |tx, _| {
                if pending {
                    tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES (?1,'true')", [key])?;
                } else {
                    tx.execute("DELETE FROM meta WHERE key=?1", [key])?;
                }
                Ok(())
            });
            if let Err(error) = result {
                eprintln!("persist pending slump failed: {error}");
            }
        }
    }

    /// 将工具执行产生的热文件变更合并到在线工作集并单事务落盘（不触发 Layer 3 重建，保持回合内前缀稳定）。
    /// Merge tool-produced hot-file entries into online state and persist in one tx without rebuilding Layer 3.
    pub(super) async fn record_tool_hot_files(&mut self, files: Vec<HotFileEntry>) {
        if files.is_empty() {
            return;
        }
        let Some(engine) = self.tower_engine.as_mut() else {
            return;
        };
        let touch_seq = self.next_msg_seq.max(1);
        let mut hot_files = engine.state().hot_files.clone();
        let mut merged_batch: Vec<HotFileEntry> = Vec::new();
        for mut file in files {
            if file.last_touched_seq == 0 {
                file.last_touched_seq = touch_seq;
            }
            let merged = TowerEngine::merge_hot_file_entry(&mut hot_files, file);
            TowerEngine::apply_hot_file_event(&mut merged_batch, merged);
        }
        if let Some(store) = self.store.clone() {
            let session = self.session_id.clone();
            let stored =
                tokio::task::spawn_blocking(move || execute_store_upsert_hot_files(&store, &session, &merged_batch))
                    .await
                    .unwrap_or_else(|err| Err(RuntimeError::Store(err.to_string())));
            if let Err(err) = stored {
                eprintln!("persist tool hot files failed: {err}");
                return;
            }
        }
        engine.state_mut().hot_files = hot_files;
    }

    pub(super) fn observe_tool_slump(
        &mut self,
        turn: &mut ActiveTurn,
        name: &str,
        res: &mut ToolExecResult,
    ) -> Option<SlumpEscalation> {
        if res.is_behavior_soft_reject() {
            return None;
        }
        let mut escalation_record = None;
        // 逐条重放内部结果，经典工具仍走原判定。/ Replay inner outcomes; preserve classic tool rules.
        let outcomes = if res.slump_outcomes.is_empty() {
            if let Some(sig) = res.slump_signal.take() {
                vec![Some(sig)]
            } else if !res.is_error
                && (SlumpGuard::is_tracked_tool(name) || res.tracked_op_succeeded || res.applied_file_changes > 0)
            {
                vec![None]
            } else {
                Vec::new()
            }
        } else {
            std::mem::take(&mut res.slump_outcomes)
        };
        let is_subagent_mode = self.features.anti_slump_mode == harness_types::features::AntiSlumpMode::Subagent;
        for outcome in outcomes {
            let Some(sig) = outcome else {
                self.slump_guard.record_tracked_success();
                continue;
            };
            let active_tier = self.tier_router.active().tier;
            if let Some(esc) = self.slump_guard.observe_failure(&self.features, active_tier, sig) {
                if is_subagent_mode {
                    // Subagent mode: keep the active tier/tool output untouched, surface escalation
                    // cleanly via ProviderWarning, harness_note advisory, rejections, and slump_escalations.
                    turn.events.push(PersistentEvent::ProviderWarning {
                        code: "SLUMP_GUARD_SUBAGENT".into(),
                        message: "连续工具失败：当前处于子代理防滑坡模式，已触发排查升级建议 / Consecutive failures in Subagent anti-slump mode; subagent diagnosis escalation triggered".into(),
                    });
                    if !res.harness_notes.iter().any(|(src, _)| {
                        src == "harness_runtime" || src == "slump_guard_subagent" || src == "anti_slump_subagent"
                    }) {
                        res.harness_notes.push((
                            "slump_guard_subagent".into(),
                            "Consecutive tool failures detected (anti_slump_mode=subagent): stop repeating the failing call and delegate diagnosis to a subagent or switch approach.".into(),
                        ));
                    }
                } else {
                    if !self.pending_slump {
                        self.set_pending_slump(true);
                        turn.events.push(PersistentEvent::ProviderWarning { code:"SLUMP_GUARD_QUEUED".into(), message:"连续工具失败：已安排下一完整回合使用 med，本回合保持原模型 / Consecutive failures; med scheduled for the next complete turn".into() });
                    }
                    res.output = SlumpGuard::inject_header(&esc.header, &res.output);
                }
                turn.rejections.push(esc.rejection.clone());
                turn.slump_escalations.push(esc.clone());
                escalation_record = Some(esc);
            }
        }
        escalation_record
    }

    /// Prepare a safety retry. The caller must discard the blocked output before launching the next step.
    /// `bridge_error`: the block surfaced as a transport error of the Claude bridge, whose classifier judges the whole
    /// native window, so the retry first moves to a fresh native window (the manual window-switch path).
    /// Otherwise (API refusal / content_filter) the blocked step is simply dropped from the next request.
    /// Continue the current turn, never restart it: completed tools stay in the API history or bridge ledger.
    pub(super) fn safety_retry_or_stop(&mut self, turn: &mut ActiveTurn, bridge_error: bool) -> bool {
        let stop = |turn: &mut ActiveTurn, code: &str, message: String| {
            turn.events.push(PersistentEvent::ProviderWarning { code: code.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: code.into(), message });
        };
        if self.safety_window_switched {
            stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "新窗口仍被拦截，已停止；建议检查任务内容或开新会话 / Still blocked in the new window; stopped. Review the task or start a new session".into());
            return false;
        }
        if !self.auto_retry_safety_block || turn.cancel.is_cancelled() || !self.pending_turns.is_empty() {
            stop(turn, "SAFETY_BLOCK_STOPPED", "回复被拦截，未自动重试。".into());
            return false;
        }
        if turn.safety_retries < MAX_SAFETY_RETRIES {
            let k = turn.safety_retries + 1;
            if bridge_error {
                let can_switch = self.features.enable_claude_in_turn_handoff
                    && self.features.enable_skeletal_handoff
                    && self.tower_engine.is_some()
                    && self.store.is_some();
                if !can_switch || !self.backend.arm_safety_window_switch(&self.session_id) {
                    stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "回复被安全分类器拦截，且当前无法切换新窗口，已停止自动重试 / Reply blocked by the safety classifier and a new window is unavailable; automatic retry stopped".into());
                    return false;
                }
                self.safety_switch_pending = true;
            }
            turn.safety_retries = k;
            self.safety_retry_count = k;
            let (notice, message) = if bridge_error {
                (SAFETY_BLOCK_NOTICE_WINDOW, format!("回复被安全分类器拦截，已切换新窗口后重试（第 {k} 次） / Reply blocked by the safety classifier; retrying in a new window (attempt {k})"))
            } else {
                (SAFETY_BLOCK_NOTICE_API, format!("回复被安全分类器拦截，已丢弃被拦步骤并重试（第 {k} 次） / Reply blocked by the safety classifier; blocked step dropped, retrying (attempt {k})"))
            };
            turn.messages.push(self.make_message(
                Role::User,
                vec![Block::HarnessNote { source: "safety_block".into(), text: notice.into() }],
                Provenance::CoreSynthetic,
            ));
            turn.events
                .push(PersistentEvent::ProviderWarning { code: SAFETY_RETRY_CODE.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: SAFETY_RETRY_CODE.into(), message });
            return true;
        }
        let n = turn.safety_retries + 1;
        stop(
            turn,
            SAFETY_RETRY_EXHAUSTED_CODE,
            format!("连续被拦截 {n} 次，已停止自动重试 / Blocked {n} times in a row; automatic retry stopped"),
        );
        false
    }

    pub(super) async fn finish_native_blocker(
        &mut self,
        mut turn: ActiveTurn,
        (source, text, reason): (&'static str, String, String),
    ) {
        turn.messages.push(self.make_message(
            Role::User,
            vec![Block::HarnessNote { source: source.into(), text }],
            Provenance::CoreSynthetic,
        ));
        self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
    }

    pub(super) async fn continue_after_step_output(&mut self, mut turn: ActiveTurn, output: StepModelOutput) {
        let mut blocker = None;
        let mut step_hot_files: Vec<HotFileEntry> = Vec::new();
        let completed = self.backend.take_completed_tools(&self.session_id);
        for (call, name, mut res) in completed {
            if blocker.is_none() {
                blocker = res.reported_stop();
            }
            self.archive_tool_images(&mut turn, call, &name, &res);
            book_tool_effects(&mut turn, &mut res, &mut step_hot_files);
            if !res.is_error && !res.is_behavior_soft_reject() && res.squash_requested {
                turn.explicit_squash_requested = true;
            }
            self.observe_tool_slump(&mut turn, &name, &mut res);
        }
        self.record_tool_hot_files(step_hot_files).await;
        let (assistant_len_before, reasoning_len_before) = (turn.assistant_text.len(), turn.reasoning_text.len());
        if !output.reasoning_text.is_empty() {
            if !turn.reasoning_text.is_empty() {
                turn.reasoning_text.push('\n');
            }
            turn.reasoning_text.push_str(&output.reasoning_text);
        }
        if !output.text.is_empty() {
            if !turn.assistant_text.is_empty() {
                turn.assistant_text.push('\n');
            }
            turn.assistant_text.push_str(&output.text);
        }

        if let Some(stop) = blocker {
            self.finish_native_blocker(turn, stop).await;
            return;
        }

        if output.safety_blocked {
            // Never dispatch this step's calls, even when retrying is disabled or exhausted.
            if self.safety_retry_or_stop(&mut turn, false) {
                turn.assistant_text.truncate(assistant_len_before);
                turn.reasoning_text.truncate(reasoning_len_before);
                self.backend.discard_step_output(&turn.run_id, &output.text, &output.reasoning_text);
                self.before_next_step(&mut turn);
                self.active_turn = Some(turn);
                return;
            }
            self.finish_turn(turn, RunStatus::Failed, Some("safety_block: 回复被拦截".into())).await;
            return;
        }
        if output.tool_calls.is_empty() {
            if let Some(reason) = output.truncated.clone() {
                if self.auto_continue_on_truncation
                    && turn.auto_continues < MAX_AUTO_CONTINUES
                    && !output.text.is_empty()
                    && !turn.cancel.is_cancelled()
                    && self.pending_turns.is_empty()
                {
                    turn.auto_continues += 1;
                    let active = turn.last_executed_target.as_ref().expect("executed target").clone();
                    let mut assistant_msg = self.make_message(
                        Role::Assistant,
                        vec![Block::Text { text: output.text.clone() }],
                        Provenance::Model {
                            provider_id: active.provider_id,
                            model_id: active.model_id,
                            tier: active.tier,
                        },
                    );
                    assistant_msg.native_items = output.native_items.clone();
                    turn.messages.push(assistant_msg);
                    turn.messages.push(self.make_message(
                        Role::User,
                        vec![Block::Text {
                            text: "上一条回复因输出长度上限被截断，请从中断处继续，不要重复已写内容。".into(),
                        }],
                        Provenance::CoreSynthetic,
                    ));
                    self.before_next_step(&mut turn);
                    self.active_turn = Some(turn);
                    return;
                }
                turn.truncation = Some(reason);
            } else {
                turn.truncation = None;
            }
            if output.batch_boundary_end {
                turn.end_reason = Some("batch_boundary".to_string());
            }
            let (has_notes, note_only) = if self.in_turn_rollover_limit.is_some() {
                let notes = extract_notes_with_seqs(&output.text, &self.features, &BTreeSet::new());
                let has_notes = !notes.notes.is_empty();
                (has_notes, has_notes && notes.cleaned_text.trim().is_empty())
            } else {
                (false, false)
            };
            let early_stop = !output.batch_boundary_end
                && self.in_turn_rollover_limit.is_none()
                && self.backend.early_stop_enabled();
            let context = EarlyStopContext {
                session_id: self.session_id.clone(),
                run_id: turn.run_id.clone(),
                step_id: StepId(format!("{}-step-{}", turn.run_id.0, turn.steps_executed)),
                user_input: turn.request.user_input.clone(),
                final_text: output.text.clone(),
            };
            if (self.tower_engine.is_some() || early_stop)
                && (!output.text.is_empty() || !output.reasoning_text.is_empty())
            {
                let mut blocks = Vec::new();
                if !output.reasoning_text.is_empty() {
                    blocks.push(Block::Reasoning { text: output.reasoning_text, signature: None });
                }
                if !output.text.is_empty() {
                    blocks.push(Block::Text { text: output.text });
                }
                let active = turn.last_executed_target.as_ref().expect("executed target").clone();
                let mut assistant_msg = self.make_message(
                    Role::Assistant,
                    blocks,
                    Provenance::Model { provider_id: active.provider_id, model_id: active.model_id, tier: active.tier },
                );
                assistant_msg.native_items = output.native_items;
                turn.messages.push(assistant_msg);
            }
            // Notes on a no-tool response can mark a rollover even when the model also wrote prose.
            // A report without notes is terminal regardless of context usage.
            if has_notes {
                let rolled_over = match self.maybe_roll_over(&mut turn, true).await {
                    Ok(rolled_over) => rolled_over,
                    Err(error) => {
                        self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                        return;
                    }
                };
                if rolled_over || note_only {
                    if !rolled_over && turn.note_only_without_rollover {
                        self.finish_turn(
                            turn,
                            RunStatus::Failed,
                            Some("子代理连续两次只记录笔记，任务未完成，已交回主代理".into()),
                        )
                        .await;
                        return;
                    }
                    turn.note_only_without_rollover = !rolled_over;
                    // End on a user message, including in the newly activated window.
                    turn.messages.push(self.make_message(Role::User, vec![Block::Text {
                        text: "请继续原任务；任务未完成时继续用工具执行，不要写交接稿。完成后给出不含笔记的公开报告。".into(),
                    }], Provenance::CoreSynthetic));
                    self.before_next_step(&mut turn);
                    self.active_turn = Some(turn);
                    return;
                }
            }
            turn.final_assistant_text = context.final_text[output.final_window_text_start..].to_owned();
            if early_stop {
                let blocked = if turn.early_stop_resumed {
                    Some("resume_limit")
                } else if !output.finished_normally {
                    Some("non_normal_finish")
                } else if context.final_text.trim().is_empty() {
                    Some("empty_text")
                } else if !harness_types::early_stop::has_continuation_signal(&context.final_text) {
                    Some("no_continuation_structure")
                } else if !self.pending_turns.is_empty() {
                    Some("user_interrupted")
                } else if turn.steps_executed >= self.max_steps_per_turn {
                    Some("step_limit")
                } else {
                    None
                };
                if let Some(reason) = blocked {
                    self.backend.record_early_stop(&context, &EarlyStopDecision::unavailable(reason), false, reason);
                } else {
                    let backend = Arc::clone(&self.backend);
                    let cancel = turn.cancel.child_token();
                    turn.phase = InFlightPhase::DecidingEarlyStop(tokio::spawn(async move {
                        let started = std::time::Instant::now();
                        let mut decision = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => EarlyStopDecision::unavailable("cancelled"),
                            result = tokio::time::timeout(Duration::from_secs(10), backend.decide_early_stop(context.clone())) =>
                                result.unwrap_or_else(|_| EarlyStopDecision::unavailable("decision_timeout")),
                        };
                        decision.duration_ms = started.elapsed().as_millis() as u64;
                        (context, decision)
                    }));
                    self.active_turn = Some(turn);
                    return;
                }
            }
            self.finish_turn(turn, RunStatus::Succeeded, None).await;
            return;
        }

        turn.note_only_without_rollover = false;
        let mut blocks = Vec::new();
        if !output.reasoning_text.is_empty() {
            blocks.push(Block::Reasoning { text: output.reasoning_text, signature: None });
        }
        if !output.text.is_empty() {
            blocks.push(Block::Text { text: output.text });
        }
        for tc in &output.tool_calls {
            let rationale = tc
                .input
                .get("rationale")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            blocks.push(Block::ToolUse {
                call_id: tc.call_id.clone(),
                name: tc.name.clone(),
                input: tc.input.clone(),
                rationale,
            });
        }
        let active = turn.last_executed_target.as_ref().expect("executed target").clone();
        let mut assistant_msg = self.make_message(
            Role::Assistant,
            blocks,
            Provenance::Model { provider_id: active.provider_id, model_id: active.model_id, tier: active.tier },
        );
        assistant_msg.native_items = output.native_items;
        turn.messages.push(assistant_msg);

        if turn.steps_executed >= self.max_steps_per_turn {
            self.finish_turn(
                turn,
                RunStatus::Failed,
                Some(format!("max steps per turn ({}) exceeded", self.max_steps_per_turn)),
            )
            .await;
            return;
        }

        // 分离 effort 控制调用与普通工具调用；将整批交给工具执行任务。
        self.state = SessionActorState::WaitingGate;
        let tools_runner = Arc::clone(&self.tools);
        let cancel = turn.cancel.child_token();
        let calls = output.tool_calls;
        let is_delegation = self.in_turn_rollover_limit.is_some();
        let run_id = turn.run_id.clone();
        let control = turn.input_control.clone();
        let mut streak = turn.tool_failure_streak.take();
        let handle = tokio::spawn(async move {
            let mut executed = Vec::with_capacity(calls.len());
            let mut idx = 0usize;
            while idx < calls.len() {
                if cancel.is_cancelled() {
                    break;
                }
                let is_effort = calls[idx].name == "effort" && !is_delegation;
                if !is_effort && tools_runner.is_read_only_tool(&calls[idx].name, &calls[idx].input) {
                    // Find maximal consecutive run of read-only tool calls to execute in parallel
                    // while strictly preserving deterministic result ordering and mutating barriers.
                    let mut run_end = idx + 1;
                    while run_end < calls.len()
                        && !(calls[run_end].name == "effort" && !is_delegation)
                        && tools_runner.is_read_only_tool(&calls[run_end].name, &calls[run_end].input)
                    {
                        run_end += 1;
                    }
                    if run_end - idx >= 2 {
                        let batch = calls[idx..run_end].to_vec();
                        let mut handles = Vec::with_capacity(batch.len());
                        for tc in batch {
                            if control.admit(|| ()).is_none() {
                                handles.push((tc, None));
                                continue;
                            }
                            let inner = AbortOnDrop(tokio::spawn({
                                let runner = Arc::clone(&tools_runner);
                                let (run_id, call_id, name, input) =
                                    (run_id.clone(), tc.call_id.clone(), tc.name.clone(), tc.input.clone());
                                let (token, control) = (cancel.child_token(), control.clone());
                                async move { run_tool_call(runner, &run_id, call_id, name, input, token, control).await }
                            }));
                            handles.push((tc, Some(inner)));
                        }
                        // Await all spawned read-only calls in original index order for deterministic results.
                        let mut ordered_results = Vec::with_capacity(handles.len());
                        for (tc, maybe_inner) in handles {
                            let (res, panicked) = match maybe_inner {
                                None => (
                                    ToolExecResult {
                                        is_error: true,
                                        ..ToolExecResult::ok_readonly("NOT_STARTED: user steered before admission")
                                    },
                                    None,
                                ),
                                Some(mut inner) => match (&mut inner.0).await {
                                    Ok(res) => (res, None),
                                    Err(error) if error.is_panic() => {
                                        let panic = error.into_panic();
                                        let detail = panic
                                            .downcast_ref::<&str>()
                                            .map(|s| (*s).to_owned())
                                            .or_else(|| panic.downcast_ref::<String>().cloned())
                                            .unwrap_or_else(|| "non-string panic payload".into());
                                        let message = format!("tool {} panicked: {detail}", tc.name);
                                        (
                                            ToolExecResult {
                                                is_error: true,
                                                ..ToolExecResult::ok_readonly(format!("TOOL_PANICKED: {message}"))
                                            },
                                            Some(format!("tool task panicked: {message}")),
                                        )
                                    }
                                    Err(error) => (
                                        ToolExecResult {
                                            is_error: true,
                                            ..ToolExecResult::ok_readonly(format!("TOOL_ABORTED: {error}"))
                                        },
                                        None,
                                    ),
                                },
                            };
                            ordered_results.push((tc, res, panicked));
                        }
                        let mut batch_stop_reason = None;
                        let mut batch_diagnose = false;
                        for (tc, mut res, panicked) in ordered_results {
                            if batch_stop_reason.is_none() && !batch_diagnose {
                                let mut stop_reason =
                                    panicked.or_else(|| res.reported_stop().map(|(_, _, reason)| reason));
                                if stop_reason.is_none() {
                                    match ToolFailureStreak::observe(&mut streak, &tc, &res) {
                                        StreakAction::Continue => {}
                                        StreakAction::Nudge => {
                                            res.harness_notes.push(("tool_loop_nudge".into(), TOOL_LOOP_NUDGE.into()))
                                        }
                                        StreakAction::Diagnose => batch_diagnose = true,
                                        StreakAction::Stop(reason) => stop_reason = Some(reason),
                                    }
                                }
                                if stop_reason.is_some() {
                                    batch_stop_reason = stop_reason;
                                }
                            }
                            executed.push((tc, res));
                        }
                        idx = run_end;
                        if batch_stop_reason.is_some() || batch_diagnose {
                            return ToolBatch {
                                executed,
                                skipped: calls[idx..].iter().map(|tc| tc.call_id.clone()).collect(),
                                streak,
                                stop_reason: batch_stop_reason,
                                diagnose: batch_diagnose,
                            };
                        }
                        continue;
                    }
                }

                let tc = calls[idx].clone();
                idx += 1;
                if control.admit(|| ()).is_none() {
                    let result = ToolExecResult {
                        is_error: true,
                        ..ToolExecResult::ok_readonly("NOT_STARTED: user steered before admission")
                    };
                    executed.push((tc, result));
                    continue;
                }
                if tc.name == "effort" && !is_delegation {
                    // A routing command is applied by the actor, not by this tool loop.
                    streak = None;
                    executed.push((tc, ToolExecResult::ok_readonly("__DEFER_EFFORT_TO_ACTOR__")));
                } else {
                    // Each call runs in its own task so a panic is attributed to that call only.
                    let mut inner = AbortOnDrop(tokio::spawn({
                        let runner = Arc::clone(&tools_runner);
                        let (run_id, call_id, name, input) =
                            (run_id.clone(), tc.call_id.clone(), tc.name.clone(), tc.input.clone());
                        let (token, control) = (cancel.child_token(), control.clone());
                        async move { run_tool_call(runner, &run_id, call_id, name, input, token, control).await }
                    }));
                    let mut panicked = None;
                    let mut res = match (&mut inner.0).await {
                        Ok(res) => res,
                        Err(error) if error.is_panic() => {
                            let panic = error.into_panic();
                            let detail = panic
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_owned())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "non-string panic payload".into());
                            let message = format!("tool {} panicked: {detail}", tc.name);
                            panicked = Some(format!("tool task panicked: {message}"));
                            ToolExecResult {
                                is_error: true,
                                ..ToolExecResult::ok_readonly(format!("TOOL_PANICKED: {message}"))
                            }
                        }
                        Err(error) => ToolExecResult {
                            is_error: true,
                            ..ToolExecResult::ok_readonly(format!("TOOL_ABORTED: {error}"))
                        },
                    };
                    let mut stop_reason = panicked.or_else(|| res.reported_stop().map(|(_, _, reason)| reason));
                    let mut diagnose = false;
                    if stop_reason.is_none() {
                        match ToolFailureStreak::observe(&mut streak, &tc, &res) {
                            StreakAction::Continue => {}
                            StreakAction::Nudge => {
                                res.harness_notes.push(("tool_loop_nudge".into(), TOOL_LOOP_NUDGE.into()))
                            }
                            StreakAction::Diagnose => diagnose = true,
                            StreakAction::Stop(reason) => stop_reason = Some(reason),
                        }
                    }
                    executed.push((tc, res));
                    if stop_reason.is_some() || diagnose {
                        return ToolBatch {
                            executed,
                            skipped: calls[idx..].iter().map(|tc| tc.call_id.clone()).collect(),
                            streak,
                            stop_reason,
                            diagnose,
                        };
                    }
                }
            }
            ToolBatch { executed, skipped: Vec::new(), streak, stop_reason: None, diagnose: false }
        });
        turn.phase = InFlightPhase::RunningTools(handle);
        self.active_turn = Some(turn);
    }

    pub(super) fn apply_effort_tool_call(&mut self, turn: &mut ActiveTurn, input: &Value) -> (String, bool) {
        match parse_effort_selector(input) {
            Ok(selector) => {
                self.include_discovered_model(&selector);
                let caps = self.switch_capabilities(&selector);
                match self.tier_router.apply_override(selector, &caps, self.estimated_window_tokens) {
                    Ok(outcome) => {
                        self.next_step_routing_mode = outcome.routing_mode;
                        if outcome.previous != outcome.active {
                            turn.events.push(outcome.event.clone());
                            self.tools.on_turn_context(turn.request.user_input.clone(), outcome.active.tier);
                        }
                        let msg = json!({
                            "ok": true,
                            "active_tier": outcome.active.tier,
                            "active_model": outcome.active.alias.as_deref().unwrap_or(&outcome.active.model_id),
                            "active_thinking": outcome.active.thinking,
                            "duration": outcome.duration,
                            "routing_mode": outcome.routing_mode,
                        })
                        .to_string();
                        turn.shadowed_target = None;
                        turn.override_outcomes.push(outcome);
                        (msg, false)
                    }
                    Err(rej) => {
                        turn.rejections.push(rej.clone());
                        (serde_json::to_string(&rej).unwrap_or_else(|_| rej.to_string()), true)
                    }
                }
            }
            Err(err_msg) => (err_msg, true),
        }
    }
}

async fn run_tool_call<T: ToolRunner>(
    runner: Arc<T>,
    run_id: &RunId,
    call_id: CallId,
    name: String,
    input: Value,
    token: CancellationToken,
    control: Arc<crate::TurnInputControl>,
) -> ToolExecResult {
    if let Some(error) = harness_types::invalid_tool_arguments(&input) {
        return ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error) };
    }
    runner.execute_in_turn_controlled(run_id, call_id, name, input, token, control).await
}

/// What a call did counts, however its batch or turn ended.
fn book_tool_effects(turn: &mut ActiveTurn, res: &mut ToolExecResult, hot_files: &mut Vec<HotFileEntry>) {
    turn.applied_file_changes += res.applied_file_changes;
    if let Some(status) = res.preflight_status {
        turn.preflight_status = Some(status);
    }
    for file in std::mem::take(&mut res.hot_files) {
        TowerEngine::merge_hot_file_entry(hot_files, file);
    }
}

/// Keep the output for the turn's outcome and return the block that answers the call.
fn record_tool_result(
    turn: &mut ActiveTurn,
    call: CollectedToolCall,
    res: ToolExecResult,
    slump_escalation: Option<SlumpEscalation>,
) -> Block {
    turn.tool_outputs.push(ToolOutputRecord {
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        output: res.output.clone(),
        is_error: res.is_error,
        slump_escalation,
    });
    Block::ToolResult {
        content: model_tool_text(&call.name, res.output),
        call_id: call.call_id,
        is_error: res.is_error,
        images: res.images,
        artifact_ref: None,
    }
}

pub(super) fn consult_prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn append_consult_excerpt(out: &mut String, message: &Message, budget: usize) {
    let mut remaining = budget;
    for block in &message.blocks {
        if remaining < 2 {
            break;
        }
        let text = match block {
            Block::Text { text }
            | Block::ToolResult { content: text, .. }
            | Block::SystemSquash { summary: text, .. } => text,
            _ => continue,
        };
        let excerpt = consult_prefix(text, remaining - 1);
        out.push_str(excerpt);
        out.push('\n');
        remaining -= excerpt.len() + 1;
    }
}

pub(super) const SAFETY_RETRY_CODE: &str = "SAFETY_BLOCK_RETRY";
pub(super) const SAFETY_RETRY_EXHAUSTED_CODE: &str = "SAFETY_BLOCK_RETRY_EXHAUSTED";
pub(super) const SAFETY_BLOCK_NOTICE_WINDOW: &str = "上一次请求被提供方安全策略拦截，已切换到新窗口，请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";
pub(super) const SAFETY_BLOCK_NOTICE_API: &str = "上一次请求被提供方安全策略拦截，被拦的那一步已丢弃。请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";

#[test]
fn partial_receipt_prunes_only_delivered_child() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store.write_with(|tx,_| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES('s','w','test','test','one','{}','{}','{}','running',1,1);
            INSERT INTO job_notification(id,session_id,kind,payload,created_at,delivered_at) VALUES ('a','s','job.subagent','{}',1,2),('b','s','job.subagent','{}',1,NULL);")?;
        Ok(())
    }).unwrap();
    let mut req = TurnRequest::new("A</task-notification>\nB</task-notification>\nhint");
    req.job_notification_ids = vec!["a".into(), "b".into()];
    req.job_notification_meta = Some(
        serde_json::json!({"kind":"job.subagent","jobs":[{"summary":"A"},{"summary":"B","applied_file_changes":2}]}),
    );
    prune_read_reports(&store, "s", &mut req).unwrap();
    assert_eq!(req.job_notification_ids, vec!["b"]);
    assert_eq!(req.user_input, "B</task-notification>\nhint");
    assert_eq!(req.job_notification_meta.unwrap()["applied_file_changes"], 2);
}

pub(super) fn prune_read_reports(store: &Store, sid: &str, request: &mut TurnRequest) -> Result<(), RuntimeError> {
    let ids = &mut request.job_notification_ids;
    let Some(meta) = request.job_notification_meta.as_mut().filter(|m| m["kind"] == "job.subagent" && ids.len() > 1)
    else {
        return Ok(());
    };
    let keep = store.read_with(|c| harness_store::job_notifications::pending_receipt_indices(c, sid, ids))?;
    if keep.len() == ids.len() {
        return Ok(());
    }
    if keep.is_empty() {
        return Err(RuntimeError::JobWakeDeferred);
    }
    // Field bodies are escaped; only the renderer emits the closing delimiter.
    let parts: Vec<_> = request.user_input.split_inclusive("</task-notification>\n").collect();
    let jobs = meta["jobs"]
        .as_array()
        .filter(|jobs| jobs.len() == ids.len() && parts.len() >= ids.len())
        .ok_or(RuntimeError::JobWakeDeferred)?;
    let mut prompt: String = keep.iter().map(|&i| parts[i]).collect();
    prompt.push_str(&parts[ids.len()..].concat());
    let kept: Vec<_> = keep.iter().map(|&i| jobs[i].clone()).collect();
    *ids = keep.iter().map(|&i| ids[i].clone()).collect();
    let mut next = kept[0].clone();
    next["kind"] = meta["kind"].clone();
    next["created_at"] = meta["created_at"].clone();
    next["id"] = serde_json::json!(ids[0]);
    next["summary"] =
        serde_json::json!(kept.iter().filter_map(|j| j["summary"].as_str()).collect::<Vec<_>>().join(" · "));
    next["applied_file_changes"] = serde_json::json!(kept
        .iter()
        .fold(0u64, |n, j| n.saturating_add(j["applied_file_changes"].as_u64().unwrap_or_default())));
    if kept.len() > 1 {
        next["jobs"] = Value::Array(kept);
    }
    *meta = next;
    request.user_content = vec![Block::Text { text: prompt.clone() }];
    request.user_input = prompt;
    Ok(())
}

pub(super) fn parse_effort_selector(input: &Value) -> Result<ModelSelector, String> {
    let obj = input.as_object().ok_or_else(|| "INVALID_ARGUMENT: effort input must be a JSON object".to_string())?;

    // 严格按 DESIGN.md 6.3 effort schema 校验键名，拒绝未知字段（含旧别名 explicit_model）。
    for key in obj.keys() {
        if !matches!(key.as_str(), "tier" | "model" | "thinking" | "duration" | "reason") {
            return Err(format!("INVALID_ARGUMENT: unknown field '{key}' in effort tool input"));
        }
    }

    if let Some(reason_val) = obj.get("reason") {
        if !reason_val.is_null() && !reason_val.is_string() {
            return Err("INVALID_ARGUMENT: effort field 'reason' must be a string".to_string());
        }
    }

    let tier = match obj.get("tier") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<Tier>(v.clone()).map_err(|e| format!("INVALID_ARGUMENT: invalid 'tier': {e}"))?,
        ),
        _ => None,
    };

    let explicit_model = match obj.get("model") {
        Some(v) if !v.is_null() => {
            let s = v.as_str().ok_or_else(|| "INVALID_ARGUMENT: effort field 'model' must be a string".to_string())?;
            Some(s.to_string())
        }
        _ => None,
    };

    let thinking = match obj.get("thinking") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<ThinkingLevel>(v.clone())
                .map_err(|e| format!("INVALID_ARGUMENT: invalid 'thinking': {e}"))?,
        ),
        _ => None,
    };

    let duration = match obj.get("duration") {
        Some(v) if !v.is_null() => serde_json::from_value::<OverrideDuration>(v.clone())
            .map_err(|e| format!("INVALID_ARGUMENT: invalid 'duration': {e}"))?,
        _ => OverrideDuration::Turn,
    };

    Ok(ModelSelector { tier, explicit_model, thinking, duration })
}

pub(super) fn handoff_reason_label(reason: HandoffReason) -> &'static str {
    match reason {
        HandoffReason::HintThreshold => "hint_threshold",
        HandoffReason::UrgeThreshold => "urge_threshold",
        HandoffReason::ForceThreshold => "force_threshold",
        HandoffReason::CacheExpired => "cache_expired",
        HandoffReason::AgyMicroWindow => "agy_micro_window",
    }
}
