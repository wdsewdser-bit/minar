use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    // API tools are paired by close_open_tool_calls before this point. A bridge owns
    // its transcript and prompts with the trailing user run, so keep its old boundary.
    pub(super) fn keep_interrupted_input(
        &mut self,
        turn: &mut ActiveTurn,
        status: RunStatus,
    ) -> Result<(), RuntimeError> {
        let api =
            self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id) == InputBoundary::Api;
        if !api {
            if status != RunStatus::Cancelled {
                return Ok(());
            }
            turn.messages.retain(|m| m.role == Role::User && matches!(m.source, Provenance::User { .. }));
            if turn.messages.is_empty() {
                return Ok(());
            }
        }
        if turn.deferred_job_receipts.is_some() {
            for message in &mut turn.messages {
                message
                    .blocks
                    .retain(|block| !matches!(block, Block::HarnessNote { source, .. } if source == "background_job"));
            }
        }
        let failed = status == RunStatus::Failed;
        let mut text = if api {
            // Earlier steps already have their own assistant messages. Only close
            // with the interrupted attempt's text, never its reasoning or tool calls.
            std::mem::take(&mut turn.interrupted_text)
        } else {
            self.backend.streamed_assistant_text(&turn.run_id).unwrap_or_else(|| turn.assistant_text.clone())
        };
        if text.is_empty() {
            text = if failed {
                "（上一回合失败，未完成。）"
            } else {
                "（上一回合已被取消，未完成。）"
            }
            .into();
        } else if api {
            if !turn.assistant_text.is_empty() {
                turn.assistant_text.push('\n');
            }
            turn.assistant_text.push_str(&text);
        }
        let mut closing = self.make_message_with_id(
            Role::Assistant,
            vec![Block::Text { text }],
            Provenance::CoreSynthetic,
            Some(MessageId::new(format!("msg_{}", turn.run_id.as_str()))),
        );
        closing.complete = false;
        turn.messages.push(closing);
        if self.store.is_none() {
            self.window_messages.append(&mut turn.messages);
            return Ok(());
        }
        let prefix = if failed { "ckpt-failed" } else { "ckpt-cancelled" };
        self.persist_turn_segment(turn, prefix, self.last_canonical_input_usage)
    }

    pub(super) async fn finish_turn(&mut self, mut turn: ActiveTurn, status: RunStatus, error: Option<String>) {
        if status != RunStatus::Succeeded {
            // 例如超出步数上限：助手的 tool_use 已入列但工具从未执行。
            self.close_open_tool_calls(&mut turn, Vec::new(), "turn ended before tool results");
        }
        if let Some(gate) = &self.behavior_gate {
            gate.lock().expect("behavior gate").finish_model_turn(self.session_id.as_str());
        }
        turn.input_control.hard_stop(); // Retire this native lease even if the next run changes providers.
        if std::mem::take(&mut self.job_wake_deferred) {
            self.job_wake.notify_one();
        }
        // A job notice that directly follows this run continues its work, so it keeps the tier or
        // model the user chose for this turn only.
        if let Some(selector) =
            turn.request.override_selector.as_ref().filter(|selector| selector.duration == OverrideDuration::Turn)
        {
            if let Some(next) = self.pending_turns.front_mut().filter(|next| {
                next.request.job_notification_meta.is_some()
                    && !next.steers()
                    && next.request.override_selector.is_none()
            }) {
                next.request.override_selector = Some(selector.clone());
            }
        }
        // 回合结束前的有效目标与后端能力（必须在 on_turn_finished 弹回 baseline 之前捕获！）
        // Capture the turn's effective executed target & provider capabilities BEFORE on_turn_finished reverts to baseline.
        self.pending_cache_request = None;
        let end_active = self.tier_router.active().clone();
        let effective_target = turn.last_executed_target.take().unwrap_or(end_active);
        let effective_caps = self.backend.capabilities_for(&effective_target.provider_id);

        // 铁律：无论成功、报错还是取消，回合结束必须归还临时借调档位！
        // Invariant: ALWAYS revert Turn/Once overrides at turn end (Succeeded, Failed, or Cancelled).
        let revert = self.tier_router.on_turn_finished();
        self.next_step_routing_mode = RoutingMode::InPlace;

        let reverted_to_baseline = revert.reverted || turn.reverted_in_turn;
        let reverted_tier_name = if revert.reverted {
            Some(format!("{:?}", revert.to.tier).to_lowercase())
        } else if turn.reverted_in_turn {
            turn.reverted_tier_name.take()
        } else {
            None
        };
        if let Some(ev) = revert.event {
            turn.events.push(ev);
        }

        let post_turn_target = self.tier_router.active().clone();
        let baseline_target = self.tier_router.baseline().clone();

        // Eligibility is not a rewrite: keep the cache baseline and any pending
        // validation until a squash actually changes the active window.
        let mut hot_cache_preserved = true;
        self.completed_turns += 1;

        let mut squash_outcome: Option<SquashOutcome> = None;
        let mut handoff_decision: Option<HandoffDecision> = None;

        let is_empty_response =
            status == RunStatus::Succeeded && turn.assistant_text.trim().is_empty() && turn.tool_outputs.is_empty();
        if self.features.enable_inline_notes && self.tower_engine.is_some() {
            if turn.assistant_text.contains("<note") {
                turn.assistant_text = harness_context::extract_notes(&turn.assistant_text, &self.features).cleaned_text;
            }
            if turn.final_assistant_text.contains("<note") {
                turn.final_assistant_text =
                    harness_context::extract_notes(&turn.final_assistant_text, &self.features).cleaned_text;
            }
        }
        let wrap = |request: &TurnRequest| {
            !request.job_notification_ids.is_empty()
                && request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "quota.wrap")
        };
        // A wrap can finish as a notification run, or close the original CLI
        // run at its next native boundary. Do not infer it from model prose,
        // a percentage warning, a weekly reminder, or an unrelated old wait.
        let boundary_wrap = matches!(turn.end_reason.as_deref(), Some("batch_boundary" | "user_steered"))
            .then(|| self.pending_turns.front())
            .flatten()
            .filter(|pending| wrap(&pending.request))
            .and_then(|pending| pending.request.job_notification_meta.as_ref());
        let own_wrap = turn.request.job_notification_meta.as_ref().filter(|_| wrap(&turn.request));
        let paused = (status == RunStatus::Succeeded
            || (status == RunStatus::Cancelled
                && boundary_wrap.is_some()
                && turn.end_reason.as_deref() == Some("user_steered")))
            && self.backend.quota_pause_confirmed(
                &self.session_id,
                &turn.run_id,
                &effective_target,
                boundary_wrap.or(own_wrap),
            );
        let finish_reason = if paused { Some(RUN_FINISHED_REASON_QUOTA_PAUSED) } else { turn.end_reason.as_deref() };
        let finish_reason = finish_reason.map(str::to_owned).unwrap_or_else(|| match status {
            RunStatus::Succeeded if is_empty_response => RUN_FINISHED_REASON_EMPTY_RESPONSE.to_string(),
            RunStatus::Succeeded if turn.truncation.is_some() => RUN_FINISHED_REASON_TRUNCATED.to_string(),
            RunStatus::Succeeded => RUN_FINISHED_REASON_SUCCEEDED.to_string(),
            RunStatus::Cancelled => error.clone().unwrap_or_else(|| RUN_FINISHED_REASON_CANCELLED.to_string()),
            RunStatus::Failed | RunStatus::Uncertain => {
                error.clone().unwrap_or_else(|| RUN_FINISHED_REASON_FAILED.to_string())
            }
        });

        let pending_input_ids = self.pending_turns.iter().map(|q| q.input_id.clone()).collect();
        let mut terminal = PersistentEvent::RunFinished {
            run_id: turn.run_id.clone(),
            status,
            reason: finish_reason,
            pending_input_ids,
            reverted_to_baseline_tier: reverted_tier_name,
            usage: None,
            truncation: if status == RunStatus::Succeeded { turn.truncation.clone() } else { None },
        };
        if error.as_deref().is_some_and(|reason| reason.starts_with(RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX)) {
            // The model confirmed the block: later non-user turns of this session must not auto-retry.
            self.safety_retry_count = MAX_SAFETY_RETRIES;
        }
        let reported_blocker = status == RunStatus::Failed
            && error.as_deref().is_some_and(|reason| {
                reason.starts_with(RUN_FINISHED_REASON_BLOCKER_PREFIX)
                    || reason.starts_with(RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX)
            });
        let notification_turn = !turn.request.job_notification_ids.is_empty();
        let lead_member_wake = self.is_lead_member_wake(&turn.request);
        let pause_job_wakes = notification_turn
            && (status == RunStatus::Uncertain
                || (status == RunStatus::Failed && turn.provider_failed && !turn.quota_recovery_scheduled)
                || (lead_member_wake && status != RunStatus::Succeeded));
        // A member wake uses the atomic notification checkpoint below even on
        // failure. It persists completed tool actions without the unprocessed notice.
        if self.in_turn_rollover_limit.is_some() && !lead_member_wake && status != RunStatus::Succeeded {
            if let Err(error) = self.persist_delegation_segment(&mut turn) {
                turn.warnings.push(EphemeralNotification::ServerWarning {
                    code: "TURN_PERSIST_SKIPPED".into(),
                    message: error.to_string(),
                });
            }
        }
        if notification_turn && (self.store.is_none() || self.tower_engine.is_none()) {
            self.state = SessionActorState::Closed;
            if let Some(reply) = turn.reply.take() {
                let _ = reply.send(Err(RuntimeError::Store(
                    "notification checkpoint requires a store and context tower".into(),
                )));
            }
            return;
        }
        if (status == RunStatus::Succeeded
            || notification_turn
            || turn.closed_for_steer
            || (reported_blocker && self.in_turn_rollover_limit.is_none()))
            && self.tower_engine.is_some()
        {
            let mut turn_messages = std::mem::take(&mut turn.messages);
            if pause_job_wakes || (notification_turn && turn.quota_recovery_scheduled) {
                // Keep the timeline card, but do not carry its failed prompt in model history.
                turn_messages
                    .retain(|message| !message.native_items.iter().any(|item| item.kind == "job_notification"));
            }
            // 最终助手消息与流式活块共享 ID / Final assistant and live block share an ID.
            if let Some(message) = turn_messages.iter_mut().rev().find(|m| m.role == Role::Assistant) {
                message.id = MessageId::new(format!("msg_{}", turn.run_id.as_str()));
            }
            let stored_seqs = match self.store.clone() {
                Some(store) if self.may_hold_notes(&turn_messages) => {
                    let sid = self.session_id.to_string();
                    tokio::task::spawn_blocking(move || stored_message_seqs(&store, &sid)).await.unwrap_or_default()
                }
                _ => BTreeSet::new(),
            };
            let mut extracted_notes =
                self.extract_turn_notes_with_stored(&mut turn_messages, &mut turn.rejections, stored_seqs);

            let (turn_exploration_tokens, turn_thinking_tokens) = if self.features.enable_rewind_squash {
                let exp = compute_exploration_tokens(&turn_messages);
                let think = turn
                    .last_usage
                    .as_ref()
                    .and_then(|u| u.reasoning_tokens)
                    .unwrap_or_else(|| estimate_tokens(&turn.reasoning_text));
                self.cumulative_tx_exploration_tokens = self.cumulative_tx_exploration_tokens.saturating_add(exp);
                self.cumulative_tx_thinking_tokens = self.cumulative_tx_thinking_tokens.saturating_add(think);
                (exp, think)
            } else {
                (0, 0)
            };

            // 桥接的回合用量是多次请求的累加（失败时只剩本地估算），窗口占用以单请求快照为准。
            // Bridge turn usage sums every request; the single-request snapshot is the real window occupancy.
            let sample = turn.context_sample.load(std::sync::atomic::Ordering::Relaxed);
            let sample = if sample == 0 && status != RunStatus::Succeeded { turn.last_reported_sample } else { sample };
            let canonical =
                turn.last_usage.as_ref().map(compute_handoff_input_usage).filter(|usage| usage.total_input_tokens > 0);
            if let Some(tokens) = (sample > 0).then_some(sample).or(canonical.map(|u| u.total_input_tokens)) {
                if status == RunStatus::Succeeded || self.can_keep_interrupted_sample(tokens) {
                    if sample > 0 {
                        self.apply_context_sample(sample);
                    } else {
                        self.last_canonical_input_usage = canonical;
                        self.estimated_window_tokens = tokens;
                        self.window_usage_source = WindowUsageSource::ReportedCanonical;
                    }
                }
            } else if status == RunStatus::Succeeded || self.last_canonical_input_usage.is_none() {
                self.last_canonical_input_usage = None;
                self.estimated_window_tokens = turn
                    .estimated_prepared_input_tokens()
                    .unwrap_or_else(|| estimate_local_window_tokens(self.tower_engine.as_ref(), &turn_messages));
                self.window_usage_source = WindowUsageSource::LocalEstimated;
            }

            let cp_id = CheckpointId(next_uid("ckpt-turn"));
            let (is_current_cp_tx_start, mark_prior_tx_start_id) = if self.features.enable_rewind_squash {
                // 探查累计跨阈值时绑定“探查开始前”最近的封口检查点作为 tx-start。
                if self.tx_start_checkpoint.is_none()
                    && self.exploration_basis_checkpoint.is_none()
                    && (turn_exploration_tokens > 0 || turn_thinking_tokens > 0)
                {
                    // A cancellation still seals the window, but without a backend anchor
                    // it cannot replace the last eligible transaction boundary.
                    // API sessions have no anchors and must keep the cancelled input before the boundary.
                    let anchored = self.active_checkpoint.as_ref().is_some_and(|active| {
                        self.checkpoints
                            .iter()
                            .any(|cp| cp.epoch_no == active.epoch_no && cp.backend_checkpoint_ref.is_some())
                    });
                    let eligible = |cp: &CheckpointEntry| {
                        !anchored
                            || !cp.checkpoint_id.as_str().starts_with("ckpt-cancelled-")
                            || cp.backend_checkpoint_ref.is_some()
                    };
                    self.exploration_basis_checkpoint = self.active_checkpoint.as_ref().and_then(|active| {
                        if eligible(active) {
                            return Some(active.clone());
                        }
                        self.checkpoints
                            .iter()
                            .rev()
                            .find(|cp| {
                                cp.epoch_no == active.epoch_no && cp.through_seq < active.through_seq && eligible(cp)
                            })
                            .cloned()
                    });
                }
                let tx_start_target = self
                    .exploration_basis_checkpoint
                    .as_ref()
                    .map(|c| c.checkpoint_id.clone())
                    .unwrap_or_else(|| cp_id.clone());
                let marked_tx_start_id = should_mark_tx_start(
                    self.cumulative_tx_exploration_tokens,
                    self.cumulative_tx_thinking_tokens,
                    self.tx_start_checkpoint.as_ref().map(|c| &c.checkpoint_id),
                    Some(&tx_start_target),
                );
                let is_curr = marked_tx_start_id.as_ref() == Some(&cp_id);
                let prior = marked_tx_start_id.as_ref().filter(|id| *id != &cp_id).cloned();
                (is_curr, prior)
            } else {
                (false, None)
            };

            let context_hash =
                turn.last_assembled.as_ref().map(|a| a.prefix_blob.blake3.clone()).unwrap_or_else(|| {
                    self.tower_engine.as_ref().map(|e| e.snapshot_blob().blake3).unwrap_or_default()
                });

            if let Some(store) = self.store.clone() {
                let tower_snapshot =
                    self.tower_engine.as_ref().map(|e| e.state().clone()).expect("tower_engine checked above");
                let mut commit_req = StoreTurnCommitRequest {
                    session_id: self.session_id.clone(),
                    run_id: turn.run_id.clone(),
                    messages: turn_messages.clone(),
                    prior_window_messages: self.window_messages.clone(),
                    extracted_notes: extracted_notes.clone(),
                    checkpoint_id: cp_id.clone(),
                    is_tx_start: is_current_cp_tx_start,
                    has_applied_writes: turn.applied_file_changes > 0,
                    preflight_status: turn.preflight_status,
                    mark_tx_start_checkpoint_id: mark_prior_tx_start_id.clone(),
                    last_cache_activity_ms: self.last_cache_activity_ms,
                    last_canonical_input_usage: self.last_canonical_input_usage,
                    tower_state: tower_snapshot,
                    context_hash: context_hash.clone(),
                    at_ms: now_unix_ms_actor(),
                };
                let notification = notification_turn.then(|| NotificationTurnCommit {
                    ids: std::mem::take(&mut turn.request.job_notification_ids),
                    started: turn
                        .events
                        .iter()
                        .find(|event| matches!(event, PersistentEvent::RunStarted { .. }))
                        .expect("active turn always has a start event")
                        .clone(),
                    finished: terminal.clone(),
                    pause_wakes: pause_job_wakes,
                    quota_recovery_scheduled: turn.quota_recovery_scheduled,
                });
                let deferred_receipts = turn.deferred_job_receipts.take();
                let persist_res = tokio::task::spawn_blocking(move || {
                    let res = persist_turn_commit_with_notifications(
                        &store,
                        &mut commit_req,
                        notification,
                        deferred_receipts,
                    );
                    (commit_req, res)
                })
                .await
                .unwrap_or_else(|e| {
                    panic!("turn commit blocking task panicked: {e}");
                });
                let (commit_req, commit_result) = persist_res;
                match commit_result {
                    Ok(outcome) => {
                        if outcome.job_wakes_resumed {
                            self.job_wake.notify_one();
                        }
                        turn_messages = commit_req.messages;
                        extracted_notes = commit_req.extracted_notes;
                        if let Some(max_msg_seq) = turn_messages.iter().map(|m| m.seq).max() {
                            self.next_msg_seq = self.next_msg_seq.max(max_msg_seq + 1);
                        }
                        self.next_msg_seq = self.next_msg_seq.max(outcome.final_seq + 1);
                        for (_, ev) in outcome.persisted_events {
                            turn.events.push(ev);
                        }
                        self.last_file_change_cut = outcome.checkpoint.file_change_cut;
                        if let Some(ref prior_id) = mark_prior_tx_start_id {
                            if let Some(cp) = self.checkpoints.iter_mut().find(|c| &c.checkpoint_id == prior_id) {
                                cp.is_tx_start = true;
                                self.tx_start_checkpoint = Some(cp.clone());
                            }
                            self.exploration_basis_checkpoint = None;
                        }
                        apply_checkpoint_sealed(
                            &mut self.checkpoints,
                            &mut self.active_checkpoint,
                            &mut self.tx_start_checkpoint,
                            outcome.checkpoint,
                        );
                        if is_current_cp_tx_start {
                            self.exploration_basis_checkpoint = None;
                        }
                    }
                    Err(err) => {
                        eprintln!("store turn commit failed for {}/{}: {err}", self.session_id, turn.run_id);
                        if notification_turn {
                            // No queued user turn may seal ahead of an uncommitted wake.
                            // The durable notice remains pending for recovery.
                            self.state = SessionActorState::Closed;
                            if let Some(reply) = turn.reply.take() {
                                let _ = reply.send(Err(err));
                            }
                            return;
                        }
                        turn.warnings.push(EphemeralNotification::ServerWarning {
                            code: "TURN_PERSIST_SKIPPED".to_string(),
                            message: format!("store turn commit skipped: {err}"),
                        });
                    }
                }
            } else {
                let through_seq = turn_messages
                    .iter()
                    .map(|m| m.seq)
                    .max()
                    .unwrap_or_else(|| self.window_messages.iter().map(|m| m.seq).max().unwrap_or(0));
                if let Some(ref prior_id) = mark_prior_tx_start_id {
                    if let Some(cp) = self.checkpoints.iter_mut().find(|c| &c.checkpoint_id == prior_id) {
                        cp.is_tx_start = true;
                        self.tx_start_checkpoint = Some(cp.clone());
                    }
                    self.exploration_basis_checkpoint = None;
                }
                let entry = CheckpointEntry {
                    checkpoint_id: cp_id.clone(),
                    through_seq,
                    through_gseq: self.last_file_change_cut,
                    epoch_no: self.current_epoch_no(),
                    file_change_cut: self.last_file_change_cut,
                    is_tx_start: is_current_cp_tx_start,
                    context_hash: context_hash.clone(),
                    backend_checkpoint_ref: None,
                    has_applied_writes: turn.applied_file_changes > 0,
                    preflight_status: turn.preflight_status,
                };
                apply_checkpoint_sealed(
                    &mut self.checkpoints,
                    &mut self.active_checkpoint,
                    &mut self.tx_start_checkpoint,
                    entry,
                );
                if is_current_cp_tx_start {
                    self.exploration_basis_checkpoint = None;
                }
            }

            if let Some(engine) = self.tower_engine.as_mut() {
                for note in extracted_notes {
                    engine.upsert_note(note);
                }
            }
            self.window_messages.extend(turn_messages);
        }

        // 只读探查保护与空闲边界 Squash 裁决：在 tx_start_checkpoint 落定之后、使用本回合真实执行目标的
        // provider 能力进行评估（绝不使用已被 on_turn_finished 弹回的 baseline 能力）。
        let squash_decision = if status == RunStatus::Succeeded && turn.end_reason.is_none() {
            let idle_squash_enabled = self.features.enable_rewind_squash
                && (turn.explicit_squash_requested
                    || !self.features.enable_skeletal_handoff
                    || !self.tower_engine.as_ref().is_some_and(|t| t.config().auto_handoff_on_force));
            if !idle_squash_enabled {
                SquashDecision::Skip {
                    reason: SquashSkipReason::FeatureDisabled,
                    keep_hot_cache: true,
                    rejection: None,
                }
            } else {
                evaluate_idle_squash_policy(&IdleSquashContext {
                    features: self.features.clone(),
                    capabilities: effective_caps.clone(),
                    has_tx_start_checkpoint: if self.tower_engine.is_some() {
                        self.tx_start_checkpoint.is_some()
                    } else {
                        turn.request.has_tx_start_checkpoint
                    },
                    applied_file_changes: turn.applied_file_changes,
                    explicit_squash_requested: turn.explicit_squash_requested,
                    preflight_status: turn.preflight_status,
                })
            }
        } else {
            SquashDecision::Skip { reason: SquashSkipReason::TurnNotSucceeded, keep_hot_cache: true, rejection: None }
        };

        if let SquashDecision::Skip { rejection: Some(ref rej), .. } = squash_decision {
            turn.rejections.push(rej.clone());
        }

        let squash_triggered = squash_decision.should_squash();

        if status == RunStatus::Succeeded && self.tower_engine.is_some() {
            if squash_triggered {
                // 原生回退到不了的边界不能挤压：使用本回合真实执行的 effective_target 与 effective_caps。
                let provider = effective_target.provider_id.clone();
                let caps = effective_caps.clone();
                let needs_anchor =
                    caps.rewind_available && caps.squash_strategy == harness_types::SquashStrategy::ResumeSessionAt;
                let tx_cp = self.automatic_squash_basis(needs_anchor).cloned();
                let tx_anchor = tx_cp.as_ref().and_then(|cp| self.checkpoint_anchor(cp));
                let validation = if needs_anchor && tx_cp.is_some() {
                    tx_anchor
                        .as_deref()
                        .ok_or_else(|| {
                            RuntimeError::InvalidArgument(
                                "UNSAFE_REWIND_ANCHOR: no deliverable native checkpoint".into(),
                            )
                        })
                        .and_then(|anchor| self.backend.validate_rewind_target(&self.session_id, &provider, anchor))
                } else {
                    Ok(())
                };
                if let Err(error) = validation {
                    // A newly committed native window cannot rewind to the
                    // old UUID. The first automatic squash has no safe cut
                    // until a new native turn is sealed; this is expected.
                    if turn.explicit_squash_requested
                        || tx_anchor.is_some()
                        || !tx_cp.as_ref().is_some_and(|cp| cp.checkpoint_id.as_str().starts_with("ckpt-handoff-"))
                    {
                        turn.events.push(PersistentEvent::ProviderWarning {
                            code: "REWIND_SQUASH_SKIPPED".into(),
                            message: format!("自动挤压未执行 / Automatic squash skipped: {error}"),
                        });
                    }
                    self.tx_start_checkpoint = None;
                    self.exploration_basis_checkpoint = None;
                    self.cumulative_tx_exploration_tokens = 0;
                    self.cumulative_tx_thinking_tokens = 0;
                    squash_outcome = Some(SquashOutcome::NoActiveTransaction);
                } else if let Some(tx_cp) = tx_cp {
                    let through_seq = self
                        .active_checkpoint
                        .as_ref()
                        .map(|c| c.through_seq)
                        .unwrap_or_else(|| self.window_messages.iter().map(|m| m.seq).max().unwrap_or(0));
                    let squash_input = RewindSquashInput {
                        features: self.features.clone(),
                        capabilities: effective_caps.clone(),
                        tx_start_checkpoint_id: Some(tx_cp.checkpoint_id.clone()),
                        tx_start_through_seq: tx_cp.through_seq,
                        tx_start_native_ref: tx_anchor,
                        from_seq: tx_cp.through_seq.saturating_add(1),
                        through_seq,
                        has_applied_file_writes: turn.applied_file_changes > 0,
                        explicit_squash_requested: turn.explicit_squash_requested,
                        preflight_status: to_preflight_gate_status(turn.preflight_status),
                        rationales: if turn.assistant_text.trim().is_empty() {
                            Vec::new()
                        } else {
                            vec![turn.assistant_text.clone()]
                        },
                        file_diffs: Vec::new(),
                        window_messages: self.window_messages.clone(),
                    };

                    let executed_outcome = if let Some(store) = self.store.clone() {
                        let tower_snapshot =
                            self.tower_engine.as_ref().map(|e| e.state().clone()).expect("tower_engine checked above");
                        let squash_req = StoreRewindSquashRequest {
                            session_id: self.session_id.clone(),
                            squash_input,
                            tower_state: tower_snapshot,
                            file_change_cut: self.last_file_change_cut,
                            rebuild_layer3: false,
                            features: self.features.clone(),
                        };
                        let squash_res =
                            tokio::task::spawn_blocking(move || execute_store_rewind_squash(&store, &squash_req))
                                .await
                                .unwrap_or_else(|e| {
                                    Err(RuntimeError::Store(format!("rewind squash task failed: {e}")))
                                });
                        match squash_res {
                            Ok(store_out) => {
                                for (_, ev) in store_out.persisted_events {
                                    turn.events.push(ev);
                                }
                                if let Some(entry) = store_out.sealed_checkpoint {
                                    apply_checkpoint_sealed(
                                        &mut self.checkpoints,
                                        &mut self.active_checkpoint,
                                        &mut self.tx_start_checkpoint,
                                        entry,
                                    );
                                }
                                store_out.outcome
                            }
                            Err(err) => {
                                turn.warnings.push(EphemeralNotification::ServerWarning {
                                    code: "SQUASH_PERSIST_ERROR".to_string(),
                                    message: err.to_string(),
                                });
                                SquashOutcome::NoActiveTransaction
                            }
                        }
                    } else {
                        assemble_rewind_squash(&squash_input)
                    };

                    match &executed_outcome {
                        SquashOutcome::Executed { rewound_messages, .. } => {
                            self.window_messages = rewound_messages.clone();
                            if let Some(engine) = self.tower_engine.as_mut() {
                                engine.invalidate_epoch_prefix();
                            }
                            self.tier_router.notify_all_context_compacted();
                            hot_cache_preserved = false;
                            self.tx_start_checkpoint = None;
                            self.exploration_basis_checkpoint = None;
                            self.cumulative_tx_exploration_tokens = 0;
                            self.cumulative_tx_thinking_tokens = 0;
                            self.last_cache_activity_ms = None;
                            self.invalidate_cache("context_changed");
                            self.last_assembled = None;
                            // 与手动 Squash 一致：上下文已变，旧规范用量失效，回落到本地估算。
                            self.last_canonical_input_usage = None;
                            self.estimated_window_tokens =
                                estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
                            self.window_usage_source = WindowUsageSource::LocalEstimated;
                        }
                        SquashOutcome::DegradeToHandoffOnly { warning } => {
                            turn.warnings.push(EphemeralNotification::ServerWarning {
                                code: "REWIND_SQUASH_DEGRADED".to_string(),
                                message: warning.clone(),
                            });
                        }
                        SquashOutcome::Rejected(rej) => {
                            turn.rejections.push(rej.clone());
                        }
                        SquashOutcome::SkippedDisabled | SquashOutcome::NoActiveTransaction => {}
                    }
                    squash_outcome = Some(executed_outcome);
                } else {
                    squash_outcome = Some(SquashOutcome::NoActiveTransaction);
                }
            } else if let SquashDecision::Skip { rejection: Some(ref rej), .. } = squash_decision {
                squash_outcome = Some(SquashOutcome::Rejected(rej.clone()));
            }

            let target = &effective_target;
            let window = self.backend.context_window_for(&target.provider_id, &target.model_id);
            let native_bytes = self.backend.session_data_bytes(&self.session_id);
            let serialized_bytes =
                if window.is_some() { estimate_serialized_window_bytes(&self.window_messages) } else { 0 };
            if let Some(engine) = self.tower_engine.as_mut() {
                engine.update_routed_context(window, native_bytes.max(serialized_bytes));
            }

            if let Some(engine) = self
                .tower_engine
                .as_ref()
                .filter(|_| self.in_turn_rollover_limit.is_none() && turn.end_reason.is_none())
            {
                let (usage_tokens, _usage_source) = self.effective_window_input_tokens();
                let idle_secs =
                    self.last_cache_activity_ms.map(|last| ((self.clock.now_ms() - last).max(0) / 1000) as u64);
                let caps = self.backend.capabilities_for(&effective_target.provider_id);
                let decision = engine.evaluate_handoff(usage_tokens, &self.features, &caps, idle_secs);
                let decision = if self.model_managed_window(&effective_target.provider_id) {
                    engine.soften_for_model_managed(decision, &self.features, &caps, idle_secs)
                } else {
                    decision
                };
                let force_reason = match decision.action {
                    HandoffAction::ForceHandoff { reason } => Some(reason),
                    HandoffAction::MicroWindowRebuild => Some(HandoffReason::AgyMicroWindow),
                    _ => None,
                };
                handoff_decision = if decision.action == HandoffAction::None {
                    turn.pre_request_handoff_decision.take().or(Some(decision))
                } else {
                    Some(decision)
                };

                if let Some(reason) = force_reason {
                    if engine.config().auto_handoff_on_force
                        && !self.handoff_blocked_by_background(&effective_target.provider_id)
                    {
                        let store_opt = self.store.clone();
                        let engine_mut = self.tower_engine.as_mut().expect("tower_engine");
                        let res = if let Some(store) = store_opt {
                            let mut working_engine = engine_mut.clone();
                            let sid = self.session_id.clone();
                            let features = self.features.clone();
                            let window_messages = self.window_messages.clone();
                            let file_change_cut = self.last_file_change_cut;
                            let handoff_res = tokio::task::spawn_blocking(move || {
                                let res = execute_store_skeletal_handoff(
                                    &store,
                                    &sid,
                                    &mut working_engine,
                                    &features,
                                    &window_messages,
                                    reason,
                                    file_change_cut,
                                );
                                (working_engine, res)
                            })
                            .await;
                            match handoff_res {
                                Ok((updated_engine, Ok(out))) => {
                                    *engine_mut = updated_engine;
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
                                Ok((_, Err(err))) => {
                                    turn.warnings.push(EphemeralNotification::ServerWarning {
                                        code: "HANDOFF_PERSIST_ERROR".to_string(),
                                        message: err.to_string(),
                                    });
                                    None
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

                        if let Some(handoff) = res {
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
                            hot_cache_preserved = false;
                        }
                    }
                }
            }
        }

        // 失败或取消后仍保留订阅后端的实测占用，供换窗判断和取消检查点使用。
        // Keep any measured input size for subsequent handoffs and the cancellation checkpoint.
        let sample = turn.context_sample.load(std::sync::atomic::Ordering::Relaxed);
        let sample = if sample == 0 { turn.last_reported_sample } else { sample };
        if status != RunStatus::Succeeded && !notification_turn && sample > 0 {
            if self.can_keep_interrupted_sample(sample) {
                self.apply_context_sample(sample);
            }
            self.last_cache_activity_ms = Some(self.clock.now_ms());
        }
        // A rejected Persistent step has no valid provider continuation. Seal
        // the local user input and completed exchanges, not a partially streamed
        // reply. Notification turns already have an atomic checkpoint above.
        let ordinary_turn = !notification_turn
            && !turn.closed_for_steer
            && self.in_turn_rollover_limit.is_none()
            && self.tower_engine.is_some();
        if ordinary_turn
            && status == RunStatus::Failed
            && turn.quota_recovery_scheduled
            && effective_target.thinking == ThinkingLevel::Persistent
        {
            if let Err(error) = self.persist_turn_segment(&mut turn, "ckpt-persistent-quota", None) {
                turn.warnings.push(EphemeralNotification::ServerWarning {
                    code: "TURN_PERSIST_SKIPPED".into(),
                    message: error.to_string(),
                });
            }
        } else if ordinary_turn && !reported_blocker && matches!(status, RunStatus::Cancelled | RunStatus::Failed) {
            if let Err(error) = self.keep_interrupted_input(&mut turn, status) {
                turn.warnings.push(EphemeralNotification::ServerWarning {
                    code: "TURN_PERSIST_SKIPPED".into(),
                    message: error.to_string(),
                });
            }
        }

        self.hot_cache_preserved = hot_cache_preserved;

        let mut turn_usage = None;
        if let Some(store) = self.store.clone().filter(|_| !notification_turn) {
            let sid = self.session_id.to_string();
            let rid = turn.run_id.to_string();
            let payload = serde_json::json!({"status": status});
            let finished_at = now_unix_ms_actor();
            let metering_res = tokio::task::spawn_blocking(move || {
                store.write_with(move |tx, _| {
                    harness_store::metering::project_event_in_tx(
                        tx,
                        &sid,
                        "run.finished",
                        Some(&rid),
                        &payload,
                        finished_at,
                    )?;
                    harness_store::metering::summarize_run_usage_in_tx(tx, &rid)
                })
            })
            .await;
            match metering_res {
                Ok(Ok(summary)) => turn_usage = summary,
                Ok(Err(e)) => {
                    eprintln!("metering run finish failed for {}: {e}", turn.run_id.as_str());
                }
                Err(e) => {
                    eprintln!("metering run finish task failed for {}: {e}", turn.run_id.as_str());
                }
            }
        }
        if !notification_turn {
            if let PersistentEvent::RunFinished { usage, .. } = &mut terminal {
                *usage = turn_usage;
            }
            turn.events.push(terminal);
        }

        self.state = SessionActorState::Idle;
        self.cache_keeper.background(self.tools.has_background_work());
        if let Some((req, _)) = &self.cache_request {
            self.cache_keeper.set_quota_wake(self.backend.cache_keepalive_quota_wake(req));
        }
        // Only persist the cache baseline when the active window was NOT rewritten by Squash/Handoff.
        if status == RunStatus::Succeeded && hot_cache_preserved {
            self.save_cache(true);
        }
        self.publish_cache_status(false);

        let epoch_no = self.current_epoch_no();
        let prefix_blake3 = turn.last_assembled.as_ref().map(|a| a.prefix_blob.blake3.clone());
        let canonical_blake3 = turn.last_assembled.as_ref().map(|a| a.canonical_blob.blake3.clone());

        if let Some(reply) = turn.reply.take() {
            let _ = reply.send(Ok(TurnOutcome {
                run_id: turn.run_id,
                status,
                assistant_text: turn.assistant_text,
                final_assistant_text: turn.final_assistant_text,
                steps_executed: turn.steps_executed,
                effective_target,
                post_turn_target,
                baseline_target,
                reverted_to_baseline,
                squash_decision,
                hot_cache_preserved,
                squash_triggered,
                applied_file_changes: turn.applied_file_changes,
                override_outcomes: turn.override_outcomes,
                slump_escalations: turn.slump_escalations,
                cache_downgrades: turn.cache_downgrades,
                warnings: turn.warnings,
                rejections: turn.rejections,
                tool_outputs: turn.tool_outputs,
                events: turn.events,
                error,
                epoch_no,
                prefix_blake3,
                canonical_blake3,
                squash_outcome,
                handoff_decision,
            }));
        }

        Box::pin(self.start_next_queued_turn()).await;
    }

    /// 为最后一条助手消息中尚无结果的 tool_use 补上取消结果（连同 `results` 一并作为一条 Tool 消息），
    /// 否则持久化的历史会带着孤立调用，下一次请求被提供方拒绝。
    /// Pair every unanswered tool_use of the last assistant message before the turn is persisted.
    pub(super) fn close_open_tool_calls(&mut self, turn: &mut ActiveTurn, mut results: Vec<Block>, reason: &str) {
        let Some(pos) = turn.messages.iter().rposition(|m| m.role == Role::Assistant) else {
            return;
        };
        let answered: Vec<CallId> = turn.messages[pos + 1..]
            .iter()
            .flat_map(|m| m.blocks.iter())
            .chain(results.iter())
            .filter_map(|block| match block {
                Block::ToolResult { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        let open: Vec<CallId> = turn.messages[pos]
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse { call_id, .. } if !answered.contains(call_id) => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        results.extend(open.into_iter().map(|call_id| Block::ToolResult {
            call_id,
            content: format!("CANCELLED: {reason}"),
            is_error: true,
            images: Vec::new(),
            artifact_ref: None,
        }));
        if results.is_empty() {
            return;
        }
        let message = self.make_message(Role::Tool, results, Provenance::CoreSynthetic);
        turn.messages.push(message);
    }
}

/// A failed request whose error text is the provider's safety-classifier block
/// (Claude Code CLI bridge: "API Error: ... safeguards flagged this message (https://www.anthropic.com/legal/aup)").
pub(super) fn is_safety_block_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("safeguards flagged") || m.contains("anthropic.com/legal/aup")
}

/// A provider stop that means the safety classifier blocked the reply
/// (Anthropic stop_reason "refusal"; OpenAI finish_reason / incomplete_details.reason "content_filter").
pub(super) fn is_safety_block(finish_reason: &str, native: Option<&str>) -> bool {
    [finish_reason, native.unwrap_or("")]
        .iter()
        .any(|raw| matches!(raw.to_ascii_lowercase().as_str(), "refusal" | "content_filter"))
}

/// Maps a provider stop/finish reason that means "output limit hit" to a stable label.
pub(super) fn truncation_reason(finish_reason: &str, native: Option<&str>) -> Option<String> {
    for raw in [finish_reason, native.unwrap_or("")] {
        match raw.to_ascii_lowercase().as_str() {
            "length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded" => {
                return Some(raw.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    None
}

pub(super) fn compute_exploration_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| {
            m.blocks
                .iter()
                .map(|b| match b {
                    Block::ToolResult { content, .. } => estimate_tokens(content),
                    Block::ToolUse { input, .. } => estimate_tokens(&input.to_string()),
                    _ => 0,
                })
                .sum::<u64>()
        })
        .sum()
}

pub(super) struct CountingWriter(u64);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Sequence numbers of the session's stored messages. When they cannot be read the set is empty,
/// and a note that points at one of them is stored as unverified.
pub(super) fn stored_message_seqs(store: &Store, session: &str) -> BTreeSet<u64> {
    store.read_with(|c| harness_store::part_compaction::session_seqs(c, session, u64::MAX)).unwrap_or_else(|err| {
        eprintln!(
            "session {session}: could not read the stored sequence numbers, note evidence stays unverified: {err}"
        );
        BTreeSet::new()
    })
}

/// Approximate JSON length of `value`, without formatting numbers or escapes.
fn rough_json_len(value: &Value) -> u64 {
    match value {
        Value::Null | Value::Bool(_) => 5,
        Value::Number(_) => 8,
        Value::String(text) => 2 + text.len() as u64,
        Value::Array(items) => 2 + items.iter().map(|item| 1 + rough_json_len(item)).sum::<u64>(),
        Value::Object(fields) => {
            2 + fields.iter().map(|(key, field)| 4 + key.len() as u64 + rough_json_len(field)).sum::<u64>()
        }
    }
}

/// Fast zero-allocation window JSON byte estimator; only runs a zero-alloc streaming JSON count
/// when the rough size approaches the 20 MiB byte cap (>= 3 MiB), eliminating per-step `to_vec`.
pub(super) fn estimate_serialized_window_bytes(messages: &[Message]) -> u64 {
    const EXACT_COUNT_THRESHOLD: u64 = 3 * 1024 * 1024;
    let mut rough: u64 = 2;
    for msg in messages {
        rough = rough
            .saturating_add(256)
            .saturating_add(msg.id.0.len() as u64)
            .saturating_add(msg.skeletal_summary.len() as u64);
        for block in &msg.blocks {
            rough = rough.saturating_add(match block {
                Block::Text { text } => 32 + text.len() as u64,
                Block::Reasoning { text, signature } => {
                    48 + text.len() as u64 + signature.as_deref().map_or(0, |s| s.len() as u64)
                }
                Block::ToolUse { call_id, name, input, rationale, .. } => {
                    128 + call_id.0.len() as u64
                        + name.len() as u64
                        + rough_json_len(input)
                        + rationale.as_deref().map_or(0, |r| r.len() as u64)
                }
                Block::ToolResult { call_id, content, images, .. } => {
                    64 + call_id.0.len() as u64 + content.len() as u64 + (images.len() as u64) * 192
                }
                Block::Image { alt_text, .. } => 160 + alt_text.as_deref().map_or(0, |a| a.len() as u64),
                Block::PrefetchedContext { slices } => slices
                    .iter()
                    .map(|s| 64 + s.path.len() as u64 + s.verbatim_lines.len() as u64 + s.reason.len() as u64)
                    .sum(),
                Block::SystemSquash { summary, .. } => 48 + summary.len() as u64,
                Block::HarnessNote { source, text } => 48 + source.len() as u64 + text.len() as u64,
            });
        }
        for item in &msg.native_items {
            rough = rough.saturating_add(
                64 + item.backend.len() as u64 + item.kind.len() as u64 + rough_json_len(&item.payload),
            );
        }
        for note in &msg.extracted_notes {
            rough = rough.saturating_add(64 + note.content.len() as u64);
        }
    }
    if rough < EXACT_COUNT_THRESHOLD {
        return rough;
    }
    let mut counter = CountingWriter(0);
    serde_json::to_writer(&mut counter, messages).map(|()| counter.0).unwrap_or(u64::MAX)
}

pub(super) fn estimate_local_window_tokens(engine: Option<&TowerEngine>, window_messages: &[Message]) -> u64 {
    // A restart may not know the final provider prefix, but known message
    // blocks must have the same weights as assembly (including image refs).
    let msg_tokens: u64 = window_messages.iter().map(harness_context::estimate_message_tokens).sum();
    let layer3_tokens = engine.and_then(|e| e.state().sealed_layer3_text.as_deref()).map(estimate_tokens).unwrap_or(0);
    msg_tokens.saturating_add(layer3_tokens)
}

pub(crate) fn now_unix_ms_actor() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub(super) fn to_preflight_gate_status(status: Option<PreflightCompileStatus>) -> PreflightGateStatus {
    match status {
        None => PreflightGateStatus::NotRun,
        Some(PreflightCompileStatus::Passed) => PreflightGateStatus::Passed,
        Some(PreflightCompileStatus::Failed) => {
            PreflightGateStatus::Failed { diagnostics: vec!["preflight compile/typecheck failed".to_string()] }
        }
        Some(PreflightCompileStatus::Skipped) => PreflightGateStatus::SkippedTimeout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_types::NativeItem;

    fn assistant_message(blocks: Vec<Block>, native_items: Vec<NativeItem>) -> Message {
        Message {
            id: MessageId::new("m1"),
            seq: 1,
            role: Role::Assistant,
            blocks,
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete: true,
            native_items,
        }
    }

    #[test]
    fn window_size_includes_tool_inputs_and_native_payloads() {
        // Above the size from which the window is counted exactly.
        let large = json!({"text": "x".repeat(4 * 1024 * 1024)});
        let call =
            Block::ToolUse { call_id: CallId::new("c1"), name: "write".into(), input: large.clone(), rationale: None };
        let native = NativeItem { backend: "claude-bridge".into(), kind: "message".into(), payload: large };
        for window in [vec![assistant_message(vec![call], vec![])], vec![assistant_message(vec![], vec![native])]] {
            let exact = serde_json::to_vec(&window).unwrap().len() as u64;
            assert_eq!(estimate_serialized_window_bytes(&window), exact);
        }
    }
}
