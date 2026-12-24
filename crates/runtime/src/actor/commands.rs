//! Commands of the session handle.

use super::*;

pub(super) type TurnReply = oneshot::Receiver<Result<TurnOutcome, RuntimeError>>;
pub(super) type PendingInputFence = Box<dyn FnOnce(&MessageId) -> Result<bool, RuntimeError> + Send>;

pub(super) struct DeferredInput {
    pub(super) policy: InputPolicy,
    pub(super) route: Option<ResolvedModelTarget>,
    pub(super) origin_run: Option<RunId>,
    pub(super) device_id: DeviceId,
    pub(super) disposition: oneshot::Sender<InputDisposition>,
    pub(super) prepared: oneshot::Receiver<TurnRequest>,
}

pub(super) enum ActorCommand {
    Hot(Box<HotCommand>),
    SubmitTurn {
        request: TurnRequest,
        deferred: Option<DeferredInput>,
        reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    },
    SetEffort {
        selector: ModelSelector,
        reply: oneshot::Sender<Result<OverrideOutcome, RuntimeError>>,
    },
    UpdateBaseline {
        selector: ModelSelector,
        reply: oneshot::Sender<Result<OverrideOutcome, RuntimeError>>,
    },
    UpdateFeatures {
        features: HarnessFeatures,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    WithdrawQueuedInput {
        input_id: InputId,
        commit: PendingInputFence,
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    CancelActiveTurn {
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    CancelRun {
        expected_run_id: RunId,
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    RefreshTierBindings {
        tier_bindings: Vec<harness_types::TierBindingInfo>,
        enabled_pool: Vec<harness_types::ModelPoolItem>,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Revert {
        request: ActorRevertRequest,
        reply: oneshot::Sender<Result<RevertOutcome, RuntimeError>>,
    },
    CompactRewindCutoff {
        request: ActorCompactRequest,
        expected_seq: u64,
        reply: oneshot::Sender<Result<Option<u64>, RuntimeError>>,
    },
    Compact {
        request: ActorCompactRequest,
        expected_seq: Option<u64>,
        reply: oneshot::Sender<Result<CompactOutcome, RuntimeError>>,
    },
    TogglePin {
        target_kind: PinTargetKind,
        target_id: String,
        pinned: bool,
        reply: oneshot::Sender<Result<PinToggleOutcome, RuntimeError>>,
    },
    BridgeHandoff {
        run_id: String,
        preview_epoch: Option<String>,
        migration: Option<crate::rewind::NativeHandoffCommit>,
        reply: oneshot::Sender<Result<Value, RuntimeError>>,
    },
    RecordNote {
        note: LedgerNoteEntry,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ContextSnapshot {
        reply: oneshot::Sender<Result<ContextStateSnapshot, RuntimeError>>,
    },
    Snapshot {
        reply: oneshot::Sender<Result<SessionActorSnapshot, RuntimeError>>,
    },
    /// A native run is at a tool-batch boundary: forget queued notices it has already read.
    DropReadReports {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ReadyForJobWake {
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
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
                            let store = Arc::clone(&self.store);
                            let (sid, run_id, now) = (self.session_id.clone(), turn.run_id.clone(), clock::now_ms());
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
                    let store = Arc::clone(&self.store);
                    let sid = self.session_id.clone();
                    let note_for_store = note.clone();
                    match tokio::task::spawn_blocking(move || execute_store_record_note(&store, &sid, &note_for_store))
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
                    Err(RuntimeError::InvalidArgument("context_config is required for record_note".to_string()))
                };
                let _ = reply.send(res);
                None
            }
            ActorCommand::ContextSnapshot { reply } => {
                let _ = reply.send(Ok(self.build_context_snapshot()));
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

    /// Adds the job results that waited for the next user message to it, as many as fit, and returns their receipts.
    pub(super) fn attach_deferred_job_results(&self, message: &mut Message) -> (MessageId, Vec<String>) {
        let mut receipts = Vec::new();
        let mut remaining = DEFERRED_JOB_BATCH_BYTES;
        match self.store.deferred_job_notifications(self.session_id.as_str(), DEFERRED_JOB_BATCH_ROWS, clock::now_ms())
        {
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
                    message.blocks.push(Block::HarnessNote { source: "background_job".into(), text });
                    receipts.push(row.id);
                }
            }
            Err(error) => eprintln!("could not offer deferred job results for {}: {error}", self.session_id),
        }
        (message.id.clone(), receipts)
    }
}
