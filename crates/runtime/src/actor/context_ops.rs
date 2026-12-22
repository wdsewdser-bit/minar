use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) fn is_claude_window(&self, provider: &ProviderId) -> bool {
        matches!(self.backend.tier_cache_provider_kind(provider).as_str(), "claude" | "claude-bridge")
    }

    pub(super) fn handoff_blocked_by_background(&self, provider: &ProviderId) -> bool {
        self.is_claude_window(provider) && self.tools.blocks_window_handoff()
    }

    /// 最近一次 Claude 回合是否启用了回合内换窗 / Whether the latest Claude run had in-turn handoff.
    pub(super) fn model_managed_window(&self, provider: &ProviderId) -> bool {
        self.is_claude_window(provider) && self.features.enable_claude_in_turn_handoff && self.store.as_ref().is_some_and(|store| {
            store.read_with(|c| Ok(c.query_row(
                "SELECT COALESCE((SELECT json_extract(payload_json,'$.enabled')=1 FROM event WHERE stream_id=?1 AND type='context.bridge_handoff_mode' ORDER BY seq DESC LIMIT 1),0)",
                [self.session_id.as_str()], |r| r.get::<_,bool>(0))?)).unwrap_or(false)
        })
    }

    pub(super) fn bridge_handoff(&mut self, run_id: &str, preview_epoch: Option<&str>, migration: Option<crate::rewind::NativeHandoffCommit>) -> Result<Value, RuntimeError> {
        let unavailable = |s: &str| RuntimeError::InvalidArgument(s.into());
        let turn = self.active_turn.as_mut().filter(|t| t.run_id.as_str() == run_id && !t.cancel.is_cancelled())
            .ok_or_else(|| unavailable("The run is not active"))?;
        if !self.features.enable_claude_in_turn_handoff || !self.features.enable_skeletal_handoff {
            return Err(unavailable("Claude in-turn handoff is disabled"));
        }
        let engine = self.tower_engine.as_mut().ok_or_else(|| unavailable("Context tower is unavailable"))?;
        if let Some(migration) = migration {
            if preview_epoch != Some(engine.state().epoch_id.as_str()) {
                return Err(unavailable("Context changed while opening the candidate window"));
            }
            let store = self.store.as_ref().ok_or_else(|| unavailable("Context store is unavailable"))?;
            // The host may have applied writes during this still-active run. Its handoff
            // checkpoint must include those writes, not use the previous run's file cut.
            let file_change_cut = store.read_with(|c| Ok(c.query_row(
                "SELECT MAX(?2, COALESCE(MAX(COALESCE(fc.completed_gseq,fc.prepared_gseq)),0))
                 FROM file_change fc JOIN event e ON e.gseq=fc.prepared_gseq
                 WHERE e.stream_id=?1 AND fc.phase='applied'",
                (self.session_id.as_str(), self.last_file_change_cut), |row| row.get(0))?))?;
            let out = crate::rewind::execute_store_bridge_handoff(store, &self.session_id, engine,
                &self.features, &self.window_messages, file_change_cut, migration)?;
            turn.events.extend(out.persisted_events.into_iter().map(|(_, ev)| ev));
            self.last_file_change_cut = out.sealed_checkpoint.file_change_cut;
            apply_checkpoint_sealed(&mut self.checkpoints, &mut self.active_checkpoint, &mut self.tx_start_checkpoint, out.sealed_checkpoint);
            if std::mem::take(&mut self.safety_switch_pending) { self.safety_window_switched = true; }
            self.window_messages = out.handoff.retained_messages;
            self.tx_start_checkpoint = None;
            self.exploration_basis_checkpoint = None;
            self.cumulative_tx_exploration_tokens = 0;
            self.cumulative_tx_thinking_tokens = 0;
            self.last_cache_activity_ms = None;
            self.last_canonical_input_usage = None;
            self.estimated_window_tokens = 0;
            self.window_usage_source = WindowUsageSource::LocalEstimated;
            self.hot_cache_preserved = false;
            self.backend.cache_keepalive_invalidate(&self.session_id);
            self.cache_keeper.pause("context_changed");
            self.tier_router.notify_all_context_compacted();
            turn.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
            turn.last_assembled = None;
            turn.prepared_input_estimate = None;
            self.last_assembled = None;
            return Ok(serde_json::json!({"epoch_id": out.handoff.new_epoch_id}));
        }
        let mut preview = engine.clone();
        let handoff = preview.execute_handoff(&self.features, &self.window_messages, HandoffReason::UrgeThreshold);
        Ok(serde_json::json!({"epoch_id": engine.state().epoch_id, "tower": handoff.tower.rendered_text,
            "user_request": turn.request.user_input, "has_steer": !turn.request.user_steer_notes.is_empty()}))
    }

    pub(super) fn is_lead_member_wake(&self, request: &TurnRequest) -> bool {
        self.in_turn_rollover_limit.is_some() && !request.job_notification_ids.is_empty()
            && request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "job.subagent")
    }

    pub(super) fn include_discovered_model(&mut self, selector: &ModelSelector) {
        if let Some(requested) = selector.explicit_model.as_deref() {
            let backend = &self.backend;
            self.tier_router.include_discovered_model(requested, || {
                backend.discovered_models_for_explicit_lookup()
            });
        }
    }

    /// 内容不同的账本条数；重复记同一句不算进展 / Distinct ledger entries; repeating a note is not progress.
    pub(super) fn distinct_note_count(&self) -> u64 {
        if self.in_turn_rollover_limit.is_none() { return 0; }
        self.store.as_ref().and_then(|store| store.read_with(|c| Ok(c.query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT task_key,status,evidence_seq,content FROM ledger_note WHERE session_id=?1)",
            [self.session_id.as_str()], |row| row.get::<_, u64>(0))?)).ok()).unwrap_or(0)
    }

    /// 回合检查点的原生锚点由宿主写进封口事件，内存条目可能没有 / The host records anchors in the sealed event; live entries may lack them.
    pub(super) fn checkpoint_anchor(&self, cp: &CheckpointEntry) -> Option<String> {
        match self.store.as_ref() {
            Some(store) => crate::rewind::sealed_checkpoint_native_ref(
                store, self.session_id.as_str(), cp.checkpoint_id.as_str(),
            ).map(|(anchor, _)| anchor),
            None => cp.backend_checkpoint_ref.clone(),
        }
    }

    /// A handoff starts a native transcript; it is not itself an assistant message we can rewind to.
    /// For automatic squash only, keep the prefix through the first anchored completed turn in
    /// that window. Never substitute a cut from another epoch or the turn we are about to squash.
    pub(super) fn automatic_squash_basis(&self, needs_native_anchor: bool) -> Option<&CheckpointEntry> {
        let boundary = self.tx_start_checkpoint.as_ref()?;
        if needs_native_anchor && boundary.checkpoint_id.as_str().starts_with("ckpt-handoff-") {
            if let Some(tip) = self.active_checkpoint.as_ref().filter(|cp| cp.epoch_no == boundary.epoch_no) {
                if let Some(first) = self.checkpoints.iter().find(|cp| {
                    cp.epoch_no == boundary.epoch_no && cp.through_seq > boundary.through_seq
                        && cp.through_seq < tip.through_seq && cp.checkpoint_id.as_str().starts_with("ckpt-turn-")
                        && self.checkpoint_anchor(cp).as_deref().is_some_and(|s| !s.trim().is_empty())
                }) {
                    return Some(first);
                }
            }
        }
        Some(boundary)
    }

    pub(super) fn current_epoch_no(&self) -> u64 {
        self.tower_engine
            .as_ref()
            .map(|e| e.state().epoch_no)
            .unwrap_or(1)
    }

    pub(super) fn current_epoch_id(&self) -> EpochId {
        self.tower_engine
            .as_ref()
            .map(|e| e.state().epoch_id.clone())
            .unwrap_or_else(|| EpochId("epoch-1".to_string()))
    }

    pub(super) fn build_context_snapshot(&self) -> ContextStateSnapshot {
        let tower_state = self
            .tower_engine
            .as_ref()
            .map(|e| e.state().clone())
            .unwrap_or_else(|| TowerStateSnapshot {
                legacy_prompt_prefix: None,
                handoff_advice_level: 0,
                handoff_advice_prompt: None,
                epoch_no: 1,
                epoch_id: EpochId("epoch-1".to_string()),
                sealed_layer3_text: None,
                core_ledger_summary: String::new(),
                pinned_items: Vec::new(),
                notes: Vec::new(),
                hot_files: Vec::new(),
                chapter_cards: Vec::new(),
                recent_skeletal_history: Vec::new(),
                last_prefix_blake3: None,
                last_canonical_blake3: None,
            });
        let (effective_window_tokens, window_usage_source) = self.effective_window_input_tokens();
        ContextStateSnapshot {
            epoch_no: tower_state.epoch_no,
            epoch_id: tower_state.epoch_id.clone(),
            workspace_id: self.workspace_id.clone(),
            tower_state,
            window_messages: self.window_messages.clone(),
            checkpoints: self.checkpoints.clone(),
            active_checkpoint_id: self
                .active_checkpoint
                .as_ref()
                .map(|c| c.checkpoint_id.clone()),
            tx_start_checkpoint_id: self
                .tx_start_checkpoint
                .as_ref()
                .map(|c| c.checkpoint_id.clone()),
            last_canonical_input_usage: self.last_canonical_input_usage,
            window_usage_source,
            effective_window_tokens,
        }
    }

    pub(super) fn can_keep_interrupted_sample(&self, tokens: u64) -> bool {
        tokens > 0 && self.last_canonical_input_usage.is_none_or(|usage| tokens >= usage.total_input_tokens)
    }

    pub(super) fn apply_context_sample(&mut self, tokens: u64) {
        self.last_canonical_input_usage = Some(harness_context::HandoffInputUsage {
            total_input_tokens: tokens,
            cache_write_known: false,
            known_cache_write_tokens: None,
        });
        self.estimated_window_tokens = tokens;
        self.window_usage_source = WindowUsageSource::ReportedCanonical;
    }

    pub(super) fn effective_window_input_tokens(&self) -> (u64, WindowUsageSource) {
        if let Some(ref usage) = self.last_canonical_input_usage {
            (usage.total_input_tokens, WindowUsageSource::ReportedCanonical)
        } else if self.estimated_window_tokens > 0 {
            (self.estimated_window_tokens, WindowUsageSource::LocalEstimated)
        } else {
            (
                estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages),
                WindowUsageSource::LocalEstimated,
            )
        }
    }

    pub(super) async fn handle_revert_command(
        &mut self,
        request: ActorRevertRequest,
    ) -> Result<RevertOutcome, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }

        if let Some(store) = self.store.clone() {
            let ctx_cfg = self
                .tower_engine
                .as_ref()
                .map(|e| e.config().clone())
                .unwrap_or_else(|| ContextAssemblyConfig::new(""));
            let revert_req = RevertRequest {
                session_id: self.session_id.clone(),
                target: request.target,
                mode: request.mode,
                workspace_root: self.workspace_root.clone(),
                context_revert_mode: request.context_revert_mode,
                expected_seq: request.expected_seq,
                operation_id: request.operation_id,
            };
            let features = self.features.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                execute_store_revert(&store, &revert_req, &ctx_cfg, &features)
            })
            .await
            .map_err(|e| RuntimeError::Store(format!("revert task failed: {e}")))??;

            if !outcome.persisted_events.is_empty() {
                if outcome.rejection.is_none() {
                    self.last_file_change_cut = outcome
                        .new_checkpoint
                        .as_ref()
                        .map_or(outcome.target_file_change_cut, |cp| cp.file_change_cut);
                }
                if outcome.mode != RevertMode::FilesOnly && outcome.tower_state.is_some() {
                    self.window_messages = outcome.active_messages.clone();
                    if let Some(max_msg_seq) = self.window_messages.iter().map(|m| m.seq).max() {
                        self.next_msg_seq = self.next_msg_seq.max(max_msg_seq + 1);
                    }
                    if let Some(new_cp) = outcome.new_checkpoint.clone() {
                        apply_checkpoint_sealed(
                            &mut self.checkpoints,
                            &mut self.active_checkpoint,
                            &mut self.tx_start_checkpoint,
                            new_cp,
                        );
                    }
                    self.tx_start_checkpoint = None;
                    self.exploration_basis_checkpoint = None;
                    self.cumulative_tx_exploration_tokens = 0;
                    self.cumulative_tx_thinking_tokens = 0;
                    self.last_cache_activity_ms = None;
                             self.invalidate_cache("context_changed");
                    self.last_canonical_input_usage = None;
                    if let (Some(engine), Some(ts)) =
                        (self.tower_engine.as_mut(), outcome.tower_state.clone())
                    {
                        engine.replace_state(ts);
                    }
                    self.estimated_window_tokens =
                        estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
                    self.window_usage_source = WindowUsageSource::LocalEstimated;
                    self.last_assembled = None;
                    self.tier_router.notify_all_context_compacted();
                    self.hot_cache_preserved = false;
                }
            }
            return Ok(outcome);
        }

        // In-memory ContextOnly fallback when Store is not attached
        if request.mode != RevertMode::ContextOnly {
            return Err(RuntimeError::InvalidArgument(
                "store and workspace_root are required for FilesOnly/Both revert".to_string(),
            ));
        }

        let target_seq = match &request.target {
            RevertTarget::Seq(seq) => *seq,
            RevertTarget::Checkpoint(cp_id) => self
                .checkpoints
                .iter()
                .find(|c| &c.checkpoint_id == cp_id)
                .map(|c| c.through_seq)
                .ok_or_else(|| {
                    RuntimeError::NotFound(format!("checkpoint: {}", cp_id.0))
                })?,
            RevertTarget::Turn(turn_idx) => {
                let mut seen_turns = 0u64;
                let mut resolved = 0u64;
                for m in &self.window_messages {
                    if m.role == Role::User {
                        seen_turns += 1;
                    }
                    if seen_turns <= *turn_idx {
                        resolved = m.seq;
                    } else {
                        break;
                    }
                }
                if seen_turns == 0 || *turn_idx > seen_turns {
                    return Err(RuntimeError::NotFound(format!("turn: {turn_idx}")));
                }
                resolved
            }
        };

        let mut kept = Vec::new();
        let mut truncated_ids = Vec::new();
        for msg in &self.window_messages {
            if msg.seq <= target_seq || msg.is_pinned {
                kept.push(msg.clone());
            } else {
                truncated_ids.push(msg.id.clone());
            }
        }
        let squash_message = match request.context_revert_mode {
            ContextRevertMode::Truncate => None,
            ContextRevertMode::FoldToSquash { summary } => {
                if truncated_ids.is_empty() {
                    None
                } else {
                    let sum_text = summary.unwrap_or_else(|| {
                        format!(
                            "Reverted {} messages after seq {target_seq}",
                            truncated_ids.len()
                        )
                    });
                    let mut m = self.make_message(
                        Role::System,
                        vec![Block::SystemSquash {
                            summary: sum_text,
                            squashed_through_seq: target_seq,
                        }],
                        Provenance::CoreSynthetic,
                    );
                    m.seq = target_seq;
                    kept.push(m.clone());
                    Some(m)
                }
            }
        };
        self.window_messages = kept.clone();
        self.checkpoints.retain(|c| c.through_seq <= target_seq);
        self.active_checkpoint = self.checkpoints.last().cloned();
        if let Some(ref tx_cp) = self.tx_start_checkpoint {
            if tx_cp.through_seq > target_seq {
                self.tx_start_checkpoint = None;
            }
        }
        let mut next_epoch_no = 1;
        let mut next_epoch_id = EpochId("epoch-1".to_string());
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.state_mut().epoch_no += 1;
            next_epoch_no = engine.state().epoch_no;
            next_epoch_id = EpochId(format!("epoch-{next_epoch_no}"));
            engine.state_mut().epoch_id = next_epoch_id.clone();
            engine.rebuild_sealed_layer3(&self.features, &self.window_messages);
        }
        self.exploration_basis_checkpoint = None;
        self.cumulative_tx_exploration_tokens = 0;
        self.cumulative_tx_thinking_tokens = 0;
        self.last_cache_activity_ms = None;
        self.invalidate_cache("context_changed");
        self.last_canonical_input_usage = None;
        self.estimated_window_tokens =
            estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
        self.window_usage_source = WindowUsageSource::LocalEstimated;
        self.last_assembled = None;
        self.tier_router.notify_all_context_compacted();
        self.hot_cache_preserved = false;
        self.publish_cache_status(false);

        Ok(RevertOutcome {
            session_id: self.session_id.clone(),
            mode: request.mode,
            resolved_checkpoint_id: self.active_checkpoint.as_ref().map(|c| c.checkpoint_id.clone()),
            target_through_seq: target_seq,
            target_file_change_cut: self.last_file_change_cut,
            epoch_no: next_epoch_no,
            epoch_id: next_epoch_id,
            truncated_message_ids: truncated_ids,
            squash_message,
            active_messages: kept,
            file_report: None,
            rejection: None,
            new_checkpoint: None,
            tower_state: None,
            persisted_events: Vec::new(),
            operation_id: request
                .operation_id
                .unwrap_or_else(|| OperationId(format!("op-revert-{target_seq}"))),
        })
    }

    pub(super) fn check_expected_seq(&self, expected: Option<u64>) -> Result<(), RuntimeError> {
        if let (Some(expected_seq), Some(store)) = (expected, self.store.as_ref()) {
            let actual_seq = store.read_with(|c| Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1", [self.session_id.as_str()], |r| r.get::<_, u64>(0))?))?;
            if actual_seq != expected_seq { return Err(RuntimeError::RevisionConflict { expected_seq, actual_seq }); }
        }
        Ok(())
    }

    pub(super) fn compact_rewind_cutoff(&self, request: &ActorCompactRequest) -> Result<Option<u64>, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        if self.tower_engine.is_none() {
            return Err(RuntimeError::InvalidArgument(
                "context_config is required for compact".to_string(),
            ));
        }
        let input = self.compact_squash_input(request)?;
        Ok(matches!(assemble_rewind_squash(&input), SquashOutcome::Executed { .. })
            .then_some(input.tx_start_through_seq))
    }

    pub(super) fn compact_squash_input(&self, request: &ActorCompactRequest) -> Result<RewindSquashInput, RuntimeError> {
        let basis_cp = crate::rewind::resolve_squash_checkpoint(
            &self.checkpoints, self.tx_start_checkpoint.as_ref().map(|cp| &cp.checkpoint_id),
            request.target_checkpoint_id.as_ref(),
        )?;
        let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
        let basis_anchor = basis_cp.as_ref().and_then(|cp| self.checkpoint_anchor(cp));
        if caps.rewind_available && caps.squash_strategy == harness_types::SquashStrategy::ResumeSessionAt {
            let anchor = basis_anchor.as_deref()
                .ok_or_else(|| RuntimeError::InvalidArgument("UNSAFE_REWIND_ANCHOR: no deliverable native checkpoint".into()))?;
            self.backend.validate_rewind_target(&self.session_id, &self.tier_router.active().provider_id, anchor)?;
        }
        let through_seq = self
            .window_messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0);
        let (cp_id, tx_through, tx_ref) = match &basis_cp {
            Some(cp) => (
                Some(cp.checkpoint_id.clone()),
                cp.through_seq,
                basis_anchor,
            ),
            None => (None, 0, None),
        };
        // 忽略回退点及其之前的被撤销分支检查点，避免撤销分支残留状态污染写入/预检判定。
        let active_branch_cps = match self
            .checkpoints
            .iter()
            .rposition(|c| c.checkpoint_id.0.starts_with("ckpt-revert"))
        {
            Some(idx) => &self.checkpoints[idx + 1..],
            None => &self.checkpoints[..],
        };
        let mem_has_writes = active_branch_cps
            .iter()
            .any(|c| c.through_seq > tx_through && c.has_applied_writes);
        let mem_pf = active_branch_cps
            .iter()
            .rev()
            .filter(|c| c.through_seq > tx_through)
            .find_map(|c| c.preflight_status);
        let mem_pf_gate = match mem_pf {
            Some(PreflightCompileStatus::Failed) => PreflightGateStatus::Failed {
                diagnostics: Vec::new(),
            },
            Some(PreflightCompileStatus::Skipped) => PreflightGateStatus::SkippedTimeout,
            Some(PreflightCompileStatus::Passed) => PreflightGateStatus::Passed,
            None => PreflightGateStatus::NotRun,
        };
        let (has_writes, preflight_status) = if let Some(store) = self.store.as_ref() {
            // 有 Store 时“是否有写入”只信任数据库当前仍处于 applied 的真实 file_change，
            // 不与历史 checkpoint.has_applied_writes 做 OR（防止 Both 撤销后再探查被误判为有写）。
            let audit = query_tx_writes_and_preflight(
                store,
                &self.session_id,
                basis_cp.as_ref(),
            )?;
            let pf = if matches!(audit.preflight_status, PreflightGateStatus::Failed { .. })
                || matches!(mem_pf_gate, PreflightGateStatus::Failed { .. })
            {
                PreflightGateStatus::Failed {
                    diagnostics: Vec::new(),
                }
            } else if matches!(audit.preflight_status, PreflightGateStatus::SkippedTimeout)
                || (matches!(audit.preflight_status, PreflightGateStatus::NotRun)
                    && matches!(mem_pf_gate, PreflightGateStatus::SkippedTimeout))
            {
                PreflightGateStatus::SkippedTimeout
            } else if matches!(audit.preflight_status, PreflightGateStatus::Passed)
                || matches!(mem_pf_gate, PreflightGateStatus::Passed)
            {
                PreflightGateStatus::Passed
            } else {
                PreflightGateStatus::NotRun
            };
            (audit.has_applied_file_writes, pf)
        } else {
            (mem_has_writes, mem_pf_gate)
        };

        let squash_input = RewindSquashInput {
            features: self.features.clone(),
            capabilities: caps,
            tx_start_checkpoint_id: cp_id,
            tx_start_through_seq: tx_through,
            tx_start_native_ref: tx_ref,
            from_seq: tx_through.saturating_add(1),
            through_seq,
            has_applied_file_writes: has_writes,
            explicit_squash_requested: request.explicit_squash_requested,
            preflight_status,
            rationales: Vec::new(),
            file_diffs: Vec::new(),
            window_messages: self.window_messages.clone(),
        };
        Ok(squash_input)
    }

    pub(super) fn handle_compact_command(
        &mut self,
        request: ActorCompactRequest,
    ) -> Result<CompactOutcome, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        if self.tower_engine.is_none() {
            return Err(RuntimeError::InvalidArgument(
                "context_config is required for compact".to_string(),
            ));
        }

        let mut squash_outcome = None;
        let mut handoff_result = None;
        let mut persisted_events = Vec::new();

        match request.mode {
            CompactMode::RewindSquash => {
                let squash_input = self.compact_squash_input(&request)?;
                let tx_through = squash_input.tx_start_through_seq;
                let out = if let Some(store) = self.store.clone() {
                    let snapshot = self
                        .tower_engine
                        .as_ref()
                        .expect("checked")
                        .state()
                        .clone();
                    let s_out = crate::rewind::execute_store_rewind_squash_with_job_withdrawal(
                        &store,
                        &StoreRewindSquashRequest {
                            session_id: self.session_id.clone(),
                            squash_input,
                            tower_state: snapshot,
                            file_change_cut: self.last_file_change_cut,
                            rebuild_layer3: false,
                            features: self.features.clone(),
                        },
                        tx_through,
                    )?;
                    persisted_events.extend(s_out.persisted_events);
                    if let Some(entry) = s_out.sealed_checkpoint {
                        apply_checkpoint_sealed(
                            &mut self.checkpoints,
                            &mut self.active_checkpoint,
                            &mut self.tx_start_checkpoint,
                            entry,
                        );
                    }
                    if let (Some(engine), Some(new_state)) =
                        (self.tower_engine.as_mut(), s_out.new_tower_state)
                    {
                        engine.replace_state(new_state);
                    }
                    s_out.outcome
                } else {
                    assemble_rewind_squash(&squash_input)
                };

                if let SquashOutcome::Executed {
                    ref rewound_messages,
                    ..
                } = out
                {
                    self.window_messages = rewound_messages.clone();
                    if let Some(engine) = self.tower_engine.as_mut() {
                        engine.invalidate_epoch_prefix();
                    }
                    self.tx_start_checkpoint = None;
                    self.exploration_basis_checkpoint = None;
                    self.cumulative_tx_exploration_tokens = 0;
                    self.cumulative_tx_thinking_tokens = 0;
                    self.last_cache_activity_ms = None;
                    self.invalidate_cache("context_changed");
                    self.last_assembled = None;
                    // Squash 后上下文已变，旧的规范用量不再准确（快照中写的是 None）：
                    // 在线也清空并回落到本地估算，保证在线快照与重启重放完全一致。
                    self.last_canonical_input_usage = None;
                    self.estimated_window_tokens =
                        estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
                    self.window_usage_source = WindowUsageSource::LocalEstimated;
                    self.tier_router.notify_all_context_compacted();
                    self.hot_cache_preserved = false;
                    self.publish_cache_status(false);
                }
                squash_outcome = Some(out);
            }
            CompactMode::SkeletalHandoff => {
                let api_delegation = self.in_turn_rollover_limit.is_some()
                    && !self.is_claude_window(&self.tier_router.active().provider_id);
                let handoff = if let Some(store) = self.store.clone() {
                    let engine = self.tower_engine.as_mut().expect("checked");
                    let execute = if api_delegation {
                        crate::rewind::execute_store_api_delegation_handoff
                    } else {
                        execute_store_skeletal_handoff
                    };
                    let out = execute(
                        &store,
                        &self.session_id,
                        engine,
                        &self.features,
                        &self.window_messages,
                        HandoffReason::UrgeThreshold,
                        self.last_file_change_cut,
                    )?;
                    persisted_events.extend(out.persisted_events);
                    apply_checkpoint_sealed(
                        &mut self.checkpoints,
                        &mut self.active_checkpoint,
                        &mut self.tx_start_checkpoint,
                        out.sealed_checkpoint,
                    );
                    out.handoff
                } else {
                    let engine = self.tower_engine.as_mut().expect("checked");
                    let execute = if api_delegation {
                        TowerEngine::execute_api_delegation_handoff
                    } else {
                        TowerEngine::execute_handoff
                    };
                    execute(
                        engine,
                        &self.features,
                        &self.window_messages,
                        HandoffReason::UrgeThreshold,
                    )
                };
                self.window_messages = handoff.retained_messages.clone();
                self.tx_start_checkpoint = None;
                self.exploration_basis_checkpoint = None;
                self.cumulative_tx_exploration_tokens = 0;
                self.cumulative_tx_thinking_tokens = 0;
                self.last_cache_activity_ms = None;
                             self.invalidate_cache("context_changed");
                self.last_canonical_input_usage = None;
                self.estimated_window_tokens = 0;
                self.window_usage_source = WindowUsageSource::LocalEstimated;
                self.last_assembled = None;
                self.tier_router.notify_all_context_compacted();
                self.hot_cache_preserved = false;
                handoff_result = Some(handoff);
            }
        }

        Ok(CompactOutcome {
            mode: request.mode,
            epoch_no: self.current_epoch_no(),
            epoch_id: self.current_epoch_id(),
            squash_outcome,
            handoff_result,
            persisted_events,
        })
    }

    pub(super) fn handle_toggle_pin_command(
        &mut self,
        target_kind: PinTargetKind,
        target_id: &str,
        pinned: bool,
    ) -> Result<PinToggleOutcome, RuntimeError> {
        let Some(engine) = self.tower_engine.as_mut() else {
            return Err(RuntimeError::InvalidArgument(
                "context_config is required for toggle_pin".to_string(),
            ));
        };
        if let Some(store) = self.store.clone() {
            execute_store_pin_toggle(
                &store,
                &self.session_id,
                engine,
                &self.features,
                &mut self.window_messages,
                target_kind,
                target_id,
                pinned,
            )
        } else {
            let changed = engine.toggle_pin(
                &self.features,
                &mut self.window_messages,
                target_kind,
                target_id,
                pinned,
            );
            Ok(PinToggleOutcome {
                session_id: self.session_id.clone(),
                target_kind,
                target_id: target_id.to_string(),
                pinned,
                changed,
                seq: 0,
                persisted_events: Vec::new(),
            })
        }
    }

    pub(super) async fn handle_restore_from_events_command(&mut self) -> Result<ContextStateSnapshot, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        let Some(store) = self.store.clone() else {
            return Err(RuntimeError::InvalidArgument(
                "store is required for restore_from_store_events".to_string(),
            ));
        };
        let sid = self.session_id.clone();
        let reconstructed = tokio::task::spawn_blocking(move || {
            reconstruct_session_context_from_events(&store, &sid)
        })
        .await
        .map_err(|e| RuntimeError::Store(format!("restore task failed: {e}")))??;
        if self.cache_probe.is_some() { self.invalidate_cache("context_changed"); }
        let max_msg_seq = reconstructed
            .window_messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0)
            + 1;
        self.next_msg_seq = self.next_msg_seq.max(max_msg_seq);
        self.completed_turns = reconstructed.completed_turns;
        self.last_cache_activity_ms = reconstructed.last_cache_activity_ms;
        self.exploration_basis_checkpoint = None;
        self.window_messages = reconstructed.window_messages;
        self.checkpoints = reconstructed.checkpoints;
        self.active_checkpoint = reconstructed
            .active_checkpoint_id
            .as_ref()
            .and_then(|id| {
                self.checkpoints
                    .iter()
                    .find(|c| &c.checkpoint_id == id)
                    .cloned()
            });
        self.tx_start_checkpoint = reconstructed
            .tx_start_checkpoint_id
            .as_ref()
            .and_then(|id| {
                self.checkpoints
                    .iter()
                    .find(|c| &c.checkpoint_id == id)
                    .cloned()
            });
        self.last_file_change_cut = self
            .active_checkpoint
            .as_ref()
            .map(|c| c.file_change_cut)
            .or_else(|| self.checkpoints.last().map(|c| c.file_change_cut))
            .unwrap_or(0);
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.replace_state(reconstructed.tower_state);
        }
        if let Some(u) = reconstructed.last_canonical_input_usage.filter(|u| u.total_input_tokens > 0) {
            self.last_canonical_input_usage = Some(u);
            self.estimated_window_tokens = u.total_input_tokens;
            self.window_usage_source = WindowUsageSource::ReportedCanonical;
        } else {
            self.last_canonical_input_usage = None;
            self.estimated_window_tokens =
                estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
            self.window_usage_source = WindowUsageSource::LocalEstimated;
        }
        self.last_assembled = None;
        Ok(self.build_context_snapshot())
    }

    pub(super) fn make_message(&mut self, role: Role, blocks: Vec<Block>, source: Provenance) -> Message {
        self.make_message_with_id(role, blocks, source, None)
    }

    pub(super) fn make_message_with_id(&mut self, role: Role, blocks: Vec<Block>, source: Provenance, accepted_id: Option<MessageId>) -> Message {
        let seq = self.next_msg_seq;
        self.next_msg_seq += 1;
        Message {
            id: accepted_id.unwrap_or_else(|| MessageId(next_uid("msg"))),
            seq,
            role,
            blocks,
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source,
            is_pinned: false,
            complete: true,
            native_items: Vec::new(),
        }
    }
}
