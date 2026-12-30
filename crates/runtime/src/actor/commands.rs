//! Commands of the session handle, and which method carries out each of them.

use super::*;

/// Where the answer to a command goes.
pub(super) type Reply<R> = oneshot::Sender<Result<R, RuntimeError>>;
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
        reply: Reply<TurnOutcome>,
    },
    SetEffort {
        selector: ModelSelector,
        reply: Reply<OverrideOutcome>,
    },
    UpdateBaseline {
        selector: ModelSelector,
        reply: Reply<OverrideOutcome>,
    },
    UpdateFeatures {
        features: HarnessFeatures,
        reply: Reply<()>,
    },
    WithdrawQueuedInput {
        input_id: InputId,
        commit: PendingInputFence,
        reply: Reply<bool>,
    },
    CancelActiveTurn {
        reply: Reply<bool>,
    },
    CancelRun {
        expected_run_id: RunId,
        reply: Reply<bool>,
    },
    RefreshTierBindings {
        tier_bindings: Vec<harness_types::TierBindingInfo>,
        enabled_pool: Vec<harness_types::ModelPoolItem>,
        reply: Reply<()>,
    },
    Revert {
        request: ActorRevertRequest,
        reply: Reply<RevertOutcome>,
    },
    CompactRewindCutoff {
        request: ActorCompactRequest,
        expected_seq: u64,
        reply: Reply<Option<u64>>,
    },
    Compact {
        request: ActorCompactRequest,
        expected_seq: Option<u64>,
        reply: Reply<CompactOutcome>,
    },
    TogglePin {
        target_kind: PinTargetKind,
        target_id: String,
        pinned: bool,
        reply: Reply<PinToggleOutcome>,
    },
    BridgeHandoff {
        run_id: String,
        preview_epoch: Option<String>,
        migration: Option<crate::rewind::NativeHandoffCommit>,
        reply: Reply<Value>,
    },
    RecordNote {
        note: LedgerNoteEntry,
        reply: Reply<u64>,
    },
    DeleteNote {
        note_id: String,
        reply: Reply<(bool, u64)>,
    },
    ContextSnapshot {
        reply: Reply<ContextStateSnapshot>,
    },
    Snapshot {
        reply: Reply<SessionActorSnapshot>,
    },
    /// A native run is at a tool-batch boundary: forget queued notices that it already has.
    DropKnownNotices {
        reply: Reply<()>,
    },
    CarriedNotices {
        reply: Reply<Vec<String>>,
    },
    ReadyForJobWake {
        reply: Reply<bool>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

fn answer<R>(reply: Reply<R>, result: Result<R, RuntimeError>) {
    // The caller may have stopped waiting.
    let _ = reply.send(result);
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// `Some` ends the actor. The channel in it, if any, learns when that is done.
    pub(super) async fn handle_command(&mut self, cmd: ActorCommand) -> Option<Option<oneshot::Sender<()>>> {
        match cmd {
            ActorCommand::Hot(command) => return self.handle_hot(*command).await,
            ActorCommand::Shutdown { reply } => return Some(Some(reply)),
            ActorCommand::SubmitTurn { request, deferred, reply } => self.submit_turn(request, deferred, reply).await,
            ActorCommand::WithdrawQueuedInput { input_id, commit, reply } => {
                answer(reply, self.withdraw_queued_input(&input_id, commit));
            }
            ActorCommand::SetEffort { selector, reply } => answer(reply, self.set_effort(selector)),
            ActorCommand::UpdateBaseline { selector, reply } => answer(reply, self.update_baseline(selector)),
            ActorCommand::RefreshTierBindings { tier_bindings, enabled_pool, reply } => {
                let result = self.retarget(|router| router.refresh_bindings(tier_bindings, enabled_pool));
                answer(reply, result.map_err(RuntimeError::RouterInit));
            }
            ActorCommand::UpdateFeatures { features, reply } => {
                self.update_features(features);
                answer(reply, Ok(()));
            }
            ActorCommand::CancelActiveTurn { reply } => answer(reply, Ok(self.cancel_active_turn())),
            ActorCommand::CancelRun { expected_run_id, reply } => {
                answer(reply, Ok(self.cancel_run(&expected_run_id).await));
            }
            ActorCommand::Revert { request, reply } => answer(reply, self.handle_revert_command(request).await),
            ActorCommand::CompactRewindCutoff { request, expected_seq, reply } => {
                let checked = self.check_expected_seq(Some(expected_seq));
                answer(reply, checked.and_then(|()| self.compact_rewind_cutoff(&request)));
            }
            ActorCommand::Compact { request, expected_seq, reply } => {
                let checked = self.check_expected_seq(expected_seq);
                answer(reply, checked.and_then(|()| self.handle_compact_command(request)));
            }
            ActorCommand::TogglePin { target_kind, target_id, pinned, reply } => {
                answer(reply, self.handle_toggle_pin_command(target_kind, &target_id, pinned));
            }
            ActorCommand::BridgeHandoff { run_id, preview_epoch, migration, reply } => {
                answer(reply, self.bridge_handoff(&run_id, preview_epoch.as_deref(), migration));
            }
            ActorCommand::RecordNote { note, reply } => answer(reply, self.record_note(note).await),
            ActorCommand::DeleteNote { note_id, reply } => answer(reply, self.delete_note(note_id).await),
            ActorCommand::ContextSnapshot { reply } => answer(reply, Ok(self.build_context_snapshot())),
            ActorCommand::Snapshot { reply } => answer(reply, Ok(self.snapshot())),
            ActorCommand::DropKnownNotices { reply } => {
                if let Some(turn) = self.active_turn.take() {
                    self.drop_known_notices(&turn);
                    self.active_turn = Some(turn);
                }
                answer(reply, Ok(()));
            }
            ActorCommand::CarriedNotices { reply } => {
                let carried = self.active_turn.as_ref().map(|turn| turn.carried_notices().to_vec());
                answer(reply, Ok(carried.unwrap_or_default()));
            }
            ActorCommand::ReadyForJobWake { reply } => {
                let ready = self.is_idle();
                if !ready {
                    self.job_wake.notify_one();
                }
                answer(reply, Ok(ready));
            }
        }
        None
    }

    /// Whether a turn could start right now. A cache probe takes the place of a turn.
    pub(super) fn is_idle(&self) -> bool {
        self.active_turn.is_none() && self.preparing.is_none() && self.cache_probe.is_none()
    }

    fn update_features(&mut self, features: HarnessFeatures) {
        use harness_types::features::AntiSlumpMode;
        if !features.enable_anti_slump {
            self.slump_guard.reset();
        }
        if !features.enable_anti_slump || features.anti_slump_mode == AntiSlumpMode::Subagent {
            self.set_pending_slump(false);
        }
        if !features.soft_gate {
            if self.behavior_gate.take().is_some() {
                self.tools.attach_behavior_gate(None, None);
            }
        } else if self.behavior_gate.is_none() {
            let gate = Arc::new(std::sync::Mutex::new(crate::behavior_gate::BehaviorGate::new()));
            self.tools.attach_behavior_gate(Some(Arc::clone(&gate)), Some(Arc::clone(&self.clock)));
            self.behavior_gate = Some(gate);
        }
        let prefix_changed = self.features != features
            && crate::tower::hash_features_for_prefix(&self.features)
                != crate::tower::hash_features_for_prefix(&features);
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.set_feature_handoff_thresholds(features.handoff_soft_remind_percent, features.handoff_force_percent);
            if prefix_changed {
                engine.invalidate_epoch_prefix();
            }
        }
        if prefix_changed {
            self.last_assembled = None;
        }
        self.features = features;
    }

    fn cancel_active_turn(&mut self) -> bool {
        let Some(turn) = self.active_turn.as_mut() else { return false };
        self.state = SessionActorState::Cancelling;
        turn.input_control.hard_stop();
        turn.end_reason = None;
        turn.cancel.cancel();
        true
    }

    async fn cancel_run(&mut self, run_id: &RunId) -> bool {
        if self.active_turn.as_ref().is_none_or(|turn| turn.run_id != *run_id) {
            return false;
        }
        // Write the fence before releasing the stopped run or admitting queued work.
        if self.in_turn_rollover_limit.is_none() {
            self.fence_job_wakes(run_id).await;
        }
        self.cancel_active_turn()
    }

    /// Results of jobs of the stopped run must not wake the session again.
    async fn fence_job_wakes(&mut self, run_id: &RunId) {
        let store = Arc::clone(&self.store);
        let (sid, run_id, now) = (self.session_id.clone(), run_id.clone(), clock::now_ms());
        let fenced = tokio::task::spawn_blocking(move || {
            store.write_with(move |tx, _| {
                harness_store::job_notifications::fence_stopped_job_wakes_in_tx(tx, sid.as_str(), run_id.as_str(), now)
            })
        })
        .await;
        // Stopping the running work still takes priority over an inbox write failure.
        match fenced {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("could not fence receipts for stopped session {}: {error}", self.session_id);
            }
            Err(error) => {
                eprintln!("could not fence receipts task for stopped session {}: {error}", self.session_id);
            }
        }
    }

    fn snapshot(&self) -> SessionActorSnapshot {
        SessionActorSnapshot {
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
            epoch_no: self.current_epoch_no(),
            window_message_count: self.window_messages.len(),
            prefix_blake3: self.last_assembled.as_ref().map(|a| a.prefix_blob.blake3.clone()),
        }
    }
}
