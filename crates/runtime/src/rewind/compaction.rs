use super::*;

/// 在 Store 单写事务中执行事务级 Rewind-Squash（组装 -> 标记已折叠消息 -> 写入 SystemSquash 与检查点）。
/// Execute transaction-level Rewind-Squash and persist events atomically via single write tx.
pub fn execute_store_rewind_squash(
    store: &Store,
    req: &StoreRewindSquashRequest,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    execute_store_rewind_squash_inner(store, req, None)
}

pub(crate) fn execute_store_rewind_squash_with_job_withdrawal(
    store: &Store,
    req: &StoreRewindSquashRequest,
    cutoff: u64,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    execute_store_rewind_squash_inner(store, req, Some(cutoff))
}

// Count only hunk bodies: the two file headers are not edits.
fn squash_line_counts(diff: &str) -> (u32, u32) {
    let mut counts = (0, 0);
    for line in diff.lines().skip_while(|line| !line.starts_with("@@ ")) {
        if line.starts_with('+') {
            counts.0 += 1;
        }
        if line.starts_with('-') {
            counts.1 += 1;
        }
    }
    counts
}

#[test]
fn squash_counts_changed_lines_only() {
    let diff = harness_tools::files::build_unified_diff("a", "a\n--- old\nz\n", "a\n+++ new\nx\nz\n");
    assert_eq!(squash_line_counts(&diff), (2, 1));
}

fn execute_store_rewind_squash_inner(
    store: &Store,
    req: &StoreRewindSquashRequest,
    withdraw_after: Option<u64>,
) -> Result<StoreRewindSquashOutcome, RuntimeError> {
    let mut input = req.squash_input.clone();
    if input.file_diffs.is_empty() {
        let (workspace,cut): (String,u64) = store.read_with(|c| Ok(c.query_row("SELECT workspace_id,COALESCE((SELECT file_change_cut FROM checkpoint WHERE id=?2 AND session_id=?1),0) FROM session WHERE id=?1",(req.session_id.as_str(),input.tx_start_checkpoint_id.as_ref().map(|c|c.as_str())),|r|Ok((r.get(0)?,r.get(1)?)))?))?;
        for change in query_file_changes_after_cut(store, &WorkspaceId::new(workspace), &req.session_id, cut)?
            .into_iter()
            .filter(|c| c.phase == "applied")
        {
            let before =
                change.before_blob_hash.as_ref().map(|h| store.get_blob(h)).transpose()?.flatten().unwrap_or_default();
            let after =
                change.after_blob_hash.as_ref().map(|h| store.get_blob(h)).transpose()?.flatten().unwrap_or_default();
            let before = String::from_utf8_lossy(&before);
            let after = String::from_utf8_lossy(&after);
            let diff = harness_tools::files::build_unified_diff(&change.path_display, &before, &after);
            let (lines_added, lines_removed) = squash_line_counts(&diff);
            input.file_diffs.push(harness_context::SquashedFileDiff {
                path: change.path_display,
                operation: change.operation,
                pre_rev_short: change.before_blake3.unwrap_or_else(|| "absent".into()).chars().take(12).collect(),
                post_rev_short: change.after_blake3.unwrap_or_else(|| "absent".into()).chars().take(12).collect(),
                lines_added,
                lines_removed,
                unified_diff_excerpt: diff.chars().take(2 * harness_context::SQUASH_EXCERPT_SIDE_CHARS).collect(),
            });
        }
    }
    let mut outcome = assemble_rewind_squash(&input);
    let SquashOutcome::Executed { ref summary, ref mut rewound_messages, ref system_squash_block, .. } = outcome else {
        return Ok(StoreRewindSquashOutcome {
            outcome,
            sealed_checkpoint_id: None,
            sealed_checkpoint: None,
            new_tower_state: None,
            persisted_events: Vec::new(),
        });
    };

    let now_ms = now_unix_ms();
    let squashed_through_seq = match system_squash_block {
        Block::SystemSquash { squashed_through_seq, .. } => *squashed_through_seq,
        _ => req.squash_input.through_seq,
    };

    // Assign a collision-free unique MessageId to the synthetic SystemSquash message before persisting.
    let squash_msg_idx = rewound_messages.iter().position(|m| {
        m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { summary: candidate, .. } if candidate == summary))
    });
    if let Some(idx) = squash_msg_idx {
        rewound_messages[idx].id = MessageId(next_uid("msg-squash"));
    }

    let mut working_state = req.tower_state.clone();
    let prev_epoch_id = working_state.epoch_id.clone();
    let mut epoch_advanced = false;
    if req.rebuild_layer3 {
        working_state.epoch_no += 1;
        working_state.epoch_id = EpochId(format!("epoch-{}", working_state.epoch_no));
        let mut working_engine = TowerEngine::from_snapshot(ContextAssemblyConfig::default(), working_state);
        working_engine.rebuild_sealed_layer3(&req.features, rewound_messages);
        working_state = working_engine.state().clone();
        epoch_advanced = true;
    }

    let kept_ids: BTreeSet<String> = rewound_messages.iter().map(|m| m.id.0.clone()).collect();
    let dropped_window_msgs: Vec<(String, u64)> = req
        .squash_input
        .window_messages
        .iter()
        .filter(|m| !m.is_pinned && !kept_ids.contains(&m.id.0))
        .map(|m| (m.id.0.clone(), m.seq))
        .collect();
    let effective_from_seq = dropped_window_msgs
        .iter()
        .map(|(_, seq)| *seq)
        .min()
        .map_or(req.squash_input.from_seq, |min_s| min_s.min(req.squash_input.from_seq));
    let effective_through_seq = squashed_through_seq.min(req.squash_input.through_seq);
    let dropped_window_ids: Vec<String> = dropped_window_msgs.into_iter().map(|(id, _)| id).collect();

    let sid = req.session_id.clone();
    let through_seq = req.squash_input.through_seq;
    let file_change_cut = req.file_change_cut;
    let epoch_no = working_state.epoch_no;
    let epoch_id = working_state.epoch_id.clone();
    let basis_cp = req.squash_input.tx_start_checkpoint_id.clone();
    let basis_cp_for_spec = basis_cp.clone();
    let working_state_for_spec = working_state.clone();
    let mut rewound_for_tx = rewound_messages.clone();
    let summary_clone = summary.clone();
    let tokens_before: u64 = req
        .squash_input
        .window_messages
        .iter()
        .map(|m| (serde_json::to_string(m).unwrap_or_default().len() as u64).div_ceil(4))
        .sum();
    let tokens_after: u64 =
        rewound_messages.iter().map(|m| (serde_json::to_string(m).unwrap_or_default().len() as u64).div_ceil(4)).sum();
    let tokens_saved = tokens_before.saturating_sub(tokens_after);

    let cp_id = CheckpointId(next_uid("ckpt-squash"));
    let cp_id_ret = cp_id.clone();

    let (persisted_events, sealed_checkpoint, updated_rewound) = store.write_with(move |tx, tx_root_dir| {
        let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
        let mut s_rows = s_stmt.query((sid.as_str(),))?;
        let Some(s_row) = s_rows.next()? else {
            return Err(StoreError::NotFound {
                entity: "stream",
                id: sid.0,
            });
        };
        let mut next_seq = s_row.get::<_, i64>(0)? as u64;
        drop(s_rows);
        drop(s_stmt);

        let mut events_out = Vec::new();

        // 标记被折叠的区间消息为 is_squashed = 1（包含实际被丢弃的窗口消息与有效折叠区间内的非 Pin 消息）。
        let mut to_squash: BTreeSet<String> = dropped_window_ids.into_iter().collect();
        if effective_from_seq <= effective_through_seq {
            let mut m_stmt = tx.prepare(
                "SELECT id FROM message WHERE session_id = ?1 AND finalized_seq >= ?2 AND finalized_seq <= ?3 AND is_pinned = 0",
            )?;
            let mut m_rows = m_stmt.query((
                sid.as_str(),
                effective_from_seq as i64,
                effective_through_seq as i64,
            ))?;
            while let Some(r) = m_rows.next()? {
                let id: String = r.get(0)?;
                if !kept_ids.contains(&id) {
                    to_squash.insert(id);
                }
            }
            drop(m_rows);
            drop(m_stmt);
        }
        for mid in to_squash {
            tx.execute(
                "UPDATE message SET is_squashed = 1 WHERE id = ?1",
                (mid.as_str(),),
            )?;
        }

        if let Some(cutoff) = withdraw_after {
            harness_store::job_notifications::rewind_deferred_job_notifications(tx, sid.as_str(), cutoff, now_ms)?;
        }

        if let Some(idx) = squash_msg_idx {
            next_seq += 1;
            rewound_for_tx[idx].seq = next_seq;
            let smsg = &rewound_for_tx[idx];
            let sbytes = serde_json::to_vec(smsg)?;
            let body_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                &sbytes,
                "application/json",
                now_ms
            )?;
            let ev_id = next_uid("ev-msg-squash");
            let ev = PersistentEvent::MessageFinalized {
                message_id: smsg.id.clone(),
                role: smsg.role,
                content_ref: body_ref.clone(),
                extracted_notes: Vec::new(),
                finish: "rewind_squash".to_string(),
                complete: true,
            };
            let _ = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                None::<&str>,
                ev
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO message (
                    id, session_id, run_id, role, finalized_seq, body_hash,
                    skeletal_summary, is_pinned, complete, source_event_id
                 ) VALUES (?1, ?2, NULL, 'system_squash', ?3, ?4, ?5, 0, 1, ?6)",
                (
                    smsg.id.as_str(),
                    sid.as_str(),
                    next_seq as i64,
                    body_ref.blake3.as_str(),
                    summary_clone.as_str(),
                    ev_id.as_str(),
                ),
            )?;
            events_out.push((next_seq, ev));
        }

        let spec = build_context_spec_payload(
            &working_state_for_spec,
            ContextActivationReason::RewindSquash,
            rewound_for_tx.clone(),
            basis_cp_for_spec,
            Some(through_seq),
            Some(file_change_cut),
            None,
            None,
            None,
        );
        let spec_bytes = serde_json::to_vec(&spec)?;
        let spec_ref = insert_blob_in_tx!(
            tx,
            tx_root_dir,
            &spec_bytes,
            "application/json",
            now_ms
        )?;

        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-squash");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id,
            reason: ContextActivationReason::RewindSquash,
            context_spec_ref: spec_ref.clone(),
            previous_epoch_id: Some(prev_epoch_id),
            tokens_freed: Some(tokens_saved),
            trigger: None,
        };
        let _ = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ctx_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            ctx_ev
        )?;
        events_out.push((next_seq, ctx_ev));

        next_seq += 1;
        let cp_ev_id = next_uid("ev-ckpt-squash");
        let cp_ev = PersistentEvent::CheckpointSealed {
            checkpoint_id: cp_id.clone(),
            through_seq: next_seq,
            context_hash: spec_ref.blake3.clone(),
            backend_checkpoint_ref: None,
            file_change_cut: file_change_cut.to_string(),
            is_tx_start: false,
        };
        let cp_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            cp_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            cp_ev
        )?;
        events_out.push((next_seq, cp_ev));

        tx.execute(
            "INSERT INTO checkpoint (
                id, session_id, through_seq, through_gseq, epoch_no,
                basis_checkpoint_id, context_spec_hash, context_hash,
                file_change_cut, is_tx_start, has_applied_writes, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10)",
            (
                cp_id.as_str(),
                sid.as_str(),
                next_seq as i64,
                cp_gseq as i64,
                epoch_no as i64,
                basis_cp.as_ref().map(|c| c.0.as_str()),
                spec_ref.blake3.as_str(),
                spec_ref.blake3.as_str(),
                file_change_cut as i64,
                now_ms,
            ),
        )?;

        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq as i64, sid.as_str()),
        )?;
        if epoch_advanced {
            tx.execute(
                "UPDATE session
                 SET epoch_no = ?1, active_checkpoint_id = ?2, tx_start_checkpoint_id = NULL, updated_at_ms = ?3
                 WHERE id = ?4",
                (epoch_no as i64, cp_id.as_str(), now_ms, sid.as_str()),
            )?;
        } else {
            tx.execute(
                "UPDATE session
                 SET active_checkpoint_id = ?1, tx_start_checkpoint_id = NULL, updated_at_ms = ?2
                 WHERE id = ?3",
                (cp_id.as_str(), now_ms, sid.as_str()),
            )?;
        }

        let cp_entry = CheckpointEntry {
            checkpoint_id: cp_id,
            through_seq: next_seq,
            through_gseq: cp_gseq,
            epoch_no,
            file_change_cut,
            is_tx_start: false,
            context_hash: spec_ref.blake3,
            backend_checkpoint_ref: None,
            has_applied_writes: false,
            preflight_status: None,
        };

        Ok((events_out, cp_entry, rewound_for_tx))
    })?;

    *rewound_messages = updated_rewound;
    Ok(StoreRewindSquashOutcome {
        outcome,
        sealed_checkpoint_id: Some(cp_id_ret),
        sealed_checkpoint: Some(sealed_checkpoint),
        new_tower_state: Some(working_state),
        persisted_events,
    })
}

/// 在 Store 单写事务中执行 15k 抽骨换窗（可选封口 ChapterCard + ContextActivated + CheckpointSealed）。
/// Execute 15k skeletal handoff and persist chapter/context/checkpoint events via single write tx.
pub fn execute_store_skeletal_handoff(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    execute_store_skeletal_handoff_with_trigger(
        store,
        session_id,
        tower_engine,
        features,
        window_messages,
        reason,
        file_change_cut,
        None,
    )
}

/// Same as `execute_store_skeletal_handoff`, recording the trigger on `context.activated`.
pub fn execute_store_skeletal_handoff_with_trigger(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
    trigger: Option<harness_types::HandoffTrigger>,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    execute_store_handoff_inner(
        store,
        session_id,
        tower_engine,
        features,
        window_messages,
        reason,
        file_change_cut,
        None,
        false,
        trigger,
    )
}

pub(crate) fn execute_store_api_delegation_handoff(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    execute_store_handoff_inner(
        store,
        session_id,
        tower_engine,
        features,
        window_messages,
        reason,
        file_change_cut,
        None,
        true,
        None,
    )
}

/// Numeric-only telemetry for the initial user payload submitted to the new SDK window.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct BridgeFirstRequestMetrics {
    pub text_utf8_bytes: u64,
    pub image_count: u64,
    /// 0: requested, 1: forced, 2: automatic wake, 3: resume.
    pub switch_mode: u8,
    // Section sizes include their framing; absent resume history is zero.
    pub intro_bytes: u64,
    pub request_bytes: u64,
    pub tower_bytes: u64,
    pub ledger_bytes: u64,
    pub anchors_bytes: u64,
    pub actions_bytes: u64,
    pub resume_history_bytes: u64,
}

/// Native handoff commits the new reference, activation ACK and epoch as one durable decision.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct NativeHandoffCommit {
    pub backend_kind: String,
    pub run_id: String,
    pub old_ref: String,
    pub new_ref: String,
    pub token: String,
    pub input_tokens: u64,
    pub forced: bool,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub first_sdk_request: Option<BridgeFirstRequestMetrics>,
}

pub fn execute_store_bridge_handoff(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    file_change_cut: u64,
    migration: NativeHandoffCommit,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    let reason = if migration.forced { HandoffReason::ForceThreshold } else { HandoffReason::UrgeThreshold };
    execute_store_handoff_inner(
        store,
        session_id,
        tower_engine,
        features,
        window_messages,
        reason,
        file_change_cut,
        Some(migration),
        false,
        None,
    )
}

fn execute_store_handoff_inner(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &[Message],
    reason: HandoffReason,
    file_change_cut: u64,
    migration: Option<NativeHandoffCommit>,
    api_delegation: bool,
    trigger: Option<harness_types::HandoffTrigger>,
) -> Result<StoreHandoffOutcome, RuntimeError> {
    // 写时复制：在副本上执行抽骨计算，仅当 Store 事务提交成功后才替换在线状态。
    let prev_epoch_id = tower_engine.state().epoch_id.clone();
    let mut working_engine = tower_engine.clone();
    let handoff = if api_delegation {
        working_engine.execute_api_delegation_handoff(features, window_messages, reason)
    } else {
        working_engine.execute_handoff(features, window_messages, reason)
    };
    let now_ms = now_unix_ms();

    let state = working_engine.state().clone();
    let spec = build_context_spec_payload(
        &state,
        ContextActivationReason::SkeletalHandoff,
        handoff.retained_messages.clone(),
        None,
        None,
        Some(file_change_cut),
        None,
        None,
        None,
    );
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let sid = session_id.clone();
    let cp_id = CheckpointId(next_uid("ckpt-handoff"));
    let cp_id_ret = cp_id.clone();
    let new_card = handoff.new_chapter_card.clone();
    let new_epoch_no = handoff.new_epoch_no;
    let new_epoch_id = handoff.new_epoch_id.clone();
    let tokens_freed = handoff.tokens_freed;

    let (persisted_events, sealed_checkpoint) = store.write_with(move |tx, tx_root_dir| {
        let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
        let mut s_rows = s_stmt.query((sid.as_str(),))?;
        let Some(s_row) = s_rows.next()? else {
            return Err(StoreError::NotFound {
                entity: "stream",
                id: sid.0,
            });
        };
        let mut next_seq = s_row.get::<_, i64>(0)? as u64;
        drop(s_rows);
        drop(s_stmt);

        let mut events_out = Vec::new();

        if let Some(card) = new_card {
            next_seq += 1;
            let cbytes = serde_json::to_vec(&card)?;
            let card_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                &cbytes,
                "application/json",
                now_ms
            )?;
            let ev_id = next_uid("ev-chapter");
            let quotes_json = serde_json::to_string(&card.user_quotes)?;
            let ev = PersistentEvent::ChapterSealed {
                chapter_id: ChapterId(card.id.clone()),
                session_id: sid.clone(),
                start_seq: card.start_seq,
                end_seq: card.end_seq,
                title: card.title.clone(),
                token_count: card.token_count,
                card_ref,
            };
            let _ = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                None::<&str>,
                ev
            )?;
            tx.execute(
                "INSERT INTO chapter_card (
                    id, session_id, start_seq, end_seq, title,
                    user_quotes_json, outcome_summary, token_count,
                    source_event_id, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(session_id, start_seq, end_seq) DO NOTHING",
                (
                    card.id.as_str(),
                    sid.as_str(),
                    card.start_seq as i64,
                    card.end_seq as i64,
                    card.title.as_str(),
                    quotes_json.as_str(),
                    card.outcome_summary.as_str(),
                    card.token_count as i64,
                    ev_id.as_str(),
                    now_ms,
                ),
            )?;
            events_out.push((next_seq, ev));
        }

        let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
            &spec_bytes,
            "application/json",
            now_ms
        )?;

        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-handoff");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id: new_epoch_id.clone(),
            reason: ContextActivationReason::SkeletalHandoff,
            context_spec_ref: spec_ref.clone(),
            previous_epoch_id: Some(prev_epoch_id),
            tokens_freed: Some(tokens_freed),
            trigger: trigger.clone(),
        };
        let activation_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ctx_ev_id.as_str(),
            now_ms,
            None::<&str>,
            migration.as_ref().map(|m| m.run_id.as_str()),
            ctx_ev
        )?;
        events_out.push((next_seq, ctx_ev));

        if let Some(m) = migration {
            // The run ID survives the native switch; the last tool-closed assistant UUID does not.
            // A fresh candidate anchor arrives after this commit, or the run must seal without one.
            tx.execute("DELETE FROM meta WHERE key=?1", [format!("backend_anchor:{}:{}", sid.as_str(), m.run_id)])?;
            let resume_key = format!("provider_resume:{}:{}", m.backend_kind, sid.as_str());
            let ack_key = format!("context_ack:{}:{}", m.backend_kind, sid.as_str());
            let resume = serde_json::json!({"native_ref": m.new_ref, "system_prompt": m.system_prompt}).to_string();
            for (key, value) in [(resume_key, resume), (ack_key, activation_gseq.to_string())] {
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (key, value))?;
            }
            next_seq += 1;
            let mut payload = serde_json::json!({
                "epoch_id": new_epoch_id, "request_id": m.token, "old_native_session": m.old_ref,
                "new_native_session": m.new_ref, "input_tokens": m.input_tokens,
                "reason": if m.forced { "force" } else { "requested" },
            });
            // Do not create another event or let optional serialization fail activation.
            if let Some(metrics) = m.first_sdk_request.and_then(|v| serde_json::to_value(v).ok()) {
                payload["first_sdk_request"] = metrics;
            }
            tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES (?1,?2,?3,'context.bridge_handoff',1,?4,?5,?6)",
                (next_uid("ev-bridge-handoff"),sid.as_str(),next_seq as i64,now_ms,m.run_id,payload.to_string()))?;
        }

        next_seq += 1;
        let cp_ev_id = next_uid("ev-ckpt-handoff");
        let cp_ev = PersistentEvent::CheckpointSealed {
            checkpoint_id: cp_id.clone(),
            through_seq: next_seq,
            context_hash: spec_ref.blake3.clone(),
            backend_checkpoint_ref: None,
            file_change_cut: file_change_cut.to_string(),
            is_tx_start: false,
        };
        let cp_gseq = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            cp_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            cp_ev
        )?;
        events_out.push((next_seq, cp_ev));

        tx.execute(
            "INSERT INTO checkpoint (
                id, session_id, through_seq, through_gseq, epoch_no,
                basis_checkpoint_id, context_spec_hash, context_hash,
                file_change_cut, is_tx_start, has_applied_writes, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, 0, 0, ?9)",
            (
                cp_id.as_str(),
                sid.as_str(),
                next_seq as i64,
                cp_gseq as i64,
                new_epoch_no as i64,
                spec_ref.blake3.as_str(),
                spec_ref.blake3.as_str(),
                file_change_cut as i64,
                now_ms,
            ),
        )?;

        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq as i64, sid.as_str()),
        )?;
        tx.execute(
            "UPDATE session
             SET epoch_no = ?1, active_checkpoint_id = ?2, tx_start_checkpoint_id = NULL, updated_at_ms = ?3
             WHERE id = ?4",
            (new_epoch_no as i64, cp_id.as_str(), now_ms, sid.as_str()),
        )?;

        let cp_entry = CheckpointEntry {
            checkpoint_id: cp_id,
            through_seq: next_seq,
            through_gseq: cp_gseq,
            epoch_no: new_epoch_no,
            file_change_cut,
            is_tx_start: false,
            context_hash: spec_ref.blake3,
            backend_checkpoint_ref: None,
            has_applied_writes: false,
            preflight_status: None,
        };

        Ok((events_out, cp_entry))
    })?;

    // 事务已持久化成功后，再原子替换在线 TowerEngine 状态。
    *tower_engine = working_engine;

    Ok(StoreHandoffOutcome { handoff, sealed_checkpoint_id: cp_id_ret, sealed_checkpoint, persisted_events })
}
