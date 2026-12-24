use super::*;

/// 在 Store 单写事务中执行事务级 Rewind-Squash（组装 -> 标记已折叠消息 -> 写入 SystemSquash 与检查点）。
/// Execute transaction-level Rewind-Squash and persist events atomically via single write tx.
pub(crate) fn execute_store_rewind_squash(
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
            persisted_events: Vec::new(),
        });
    };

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

    let through_seq = req.squash_input.through_seq;
    let file_change_cut = req.file_change_cut;
    let tower_state = req.tower_state.clone();
    let basis = req.squash_input.tx_start_checkpoint_id.clone();
    let tokens_saved = window_tokens(&req.squash_input.window_messages).saturating_sub(window_tokens(rewound_messages));
    let mut rewound = rewound_messages.clone();

    let change = change_session(store, &req.session_id, clock::now_ms(), move |session| {
        mark_folded_messages(session, dropped_window_ids, &kept_ids, effective_from_seq, effective_through_seq)?;
        if let Some(cutoff) = withdraw_after {
            harness_store::job_notifications::rewind_deferred_job_notifications(
                session.tx,
                session.session_id.as_str(),
                cutoff,
                session.at_ms,
            )?;
        }
        if let Some(idx) = squash_msg_idx {
            session.store_squash(&mut rewound[idx], "rewind_squash")?;
        }

        let spec = build_context_spec_payload(
            &tower_state,
            ContextActivationReason::RewindSquash,
            rewound.clone(),
            basis.clone(),
            Some(through_seq),
            Some(file_change_cut),
            None,
            None,
            None,
        );
        let context_spec_ref = session.put_json(&serde_json::to_vec(&spec)?)?;
        let context_hash = context_spec_ref.blake3.clone();
        session.append(PersistentEvent::ContextActivated {
            epoch_id: tower_state.epoch_id.clone(),
            reason: ContextActivationReason::RewindSquash,
            context_spec_ref,
            previous_epoch_id: Some(tower_state.epoch_id),
            tokens_freed: Some(tokens_saved),
            trigger: None,
        })?;

        let id = CheckpointId(next_uid("ckpt-squash"));
        let entry = CheckpointEntry::unsealed(id, tower_state.epoch_no, context_hash, file_change_cut);
        let sealed = session.seal_checkpoint(entry, basis.as_ref())?;
        session.activate_checkpoint(&sealed.checkpoint_id)?;
        Ok((sealed, rewound))
    });
    let ((sealed_checkpoint, updated_rewound), persisted_events) = change?;

    *rewound_messages = updated_rewound;
    Ok(StoreRewindSquashOutcome {
        outcome,
        sealed_checkpoint_id: Some(sealed_checkpoint.checkpoint_id.clone()),
        sealed_checkpoint: Some(sealed_checkpoint),
        persisted_events,
    })
}

/// Marks what a squash folded away: the messages dropped from the window, and every unpinned message of the
/// folded range that is not kept.
fn mark_folded_messages(
    session: &SessionTx<'_, '_>,
    dropped: Vec<String>,
    kept: &BTreeSet<String>,
    from_seq: u64,
    through_seq: u64,
) -> Result<(), StoreError> {
    let mut folded: BTreeSet<String> = dropped.into_iter().collect();
    let mut in_range = session.tx.prepare(
        "SELECT id FROM message WHERE session_id = ?1 AND finalized_seq BETWEEN ?2 AND ?3 AND is_pinned = 0",
    )?;
    for id in in_range.query_map((session.session_id.as_str(), from_seq, through_seq), |row| row.get::<_, String>(0))? {
        let id = id?;
        if !kept.contains(&id) {
            folded.insert(id);
        }
    }
    let mut mark = session.tx.prepare("UPDATE message SET is_squashed = 1 WHERE id = ?1")?;
    for id in folded {
        mark.execute([id])?;
    }
    Ok(())
}

fn window_tokens(messages: &[Message]) -> u64 {
    messages.iter().map(|m| (serde_json::to_string(m).unwrap_or_default().len() as u64).div_ceil(4)).sum()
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

    let spec = build_context_spec_payload(
        working_engine.state(),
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
    let new_card = handoff.new_chapter_card.clone();
    let new_epoch_no = handoff.new_epoch_no;
    let new_epoch_id = handoff.new_epoch_id.clone();
    let tokens_freed = handoff.tokens_freed;

    let change = change_session(store, session_id, clock::now_ms(), move |session| {
        if let Some(card) = new_card {
            store_chapter(session, card)?;
        }
        let context_spec_ref = session.put_json(&spec_bytes)?;
        let context_hash = context_spec_ref.blake3.clone();

        // The run that switched its native session owns the activation and the record of the switch.
        session.run_id = migration.as_ref().map(|m| RunId(m.run_id.clone()));
        let activation = session.append(PersistentEvent::ContextActivated {
            epoch_id: new_epoch_id.clone(),
            reason: ContextActivationReason::SkeletalHandoff,
            context_spec_ref,
            previous_epoch_id: Some(prev_epoch_id),
            tokens_freed: Some(tokens_freed),
            trigger,
        })?;
        if let Some(migration) = migration {
            store_native_switch(session, migration, &new_epoch_id, activation.gseq)?;
        }
        session.run_id = None;

        let id = CheckpointId(next_uid("ckpt-handoff"));
        let entry = CheckpointEntry::unsealed(id, new_epoch_no, context_hash, file_change_cut);
        let sealed = session.seal_checkpoint(entry, None)?;
        session.set_epoch(new_epoch_no)?;
        session.activate_checkpoint(&sealed.checkpoint_id)?;
        Ok(sealed)
    });
    let (sealed_checkpoint, persisted_events) = change?;

    // 事务已持久化成功后，再原子替换在线 TowerEngine 状态。
    *tower_engine = working_engine;

    let sealed_checkpoint_id = sealed_checkpoint.checkpoint_id.clone();
    Ok(StoreHandoffOutcome { handoff, sealed_checkpoint_id, sealed_checkpoint, persisted_events })
}

fn store_chapter(session: &mut SessionTx<'_, '_>, card: ChapterCard) -> Result<(), StoreError> {
    let card_ref = session.put_json(&serde_json::to_vec(&card)?)?;
    let event_id = next_uid("ev");
    session.append_as(
        &event_id,
        PersistentEvent::ChapterSealed {
            chapter_id: ChapterId(card.id.clone()),
            session_id: session.session_id.clone(),
            start_seq: card.start_seq,
            end_seq: card.end_seq,
            title: card.title.clone(),
            token_count: card.token_count,
            card_ref,
        },
    )?;
    session.tx.execute(
        "INSERT INTO chapter_card(id, session_id, start_seq, end_seq, title, user_quotes_json, outcome_summary,
                                  token_count, source_event_id, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(session_id, start_seq, end_seq) DO NOTHING",
        (
            card.id.as_str(),
            session.session_id.as_str(),
            card.start_seq,
            card.end_seq,
            card.title.as_str(),
            serde_json::to_string(&card.user_quotes)?,
            card.outcome_summary.as_str(),
            card.token_count,
            event_id,
            session.at_ms,
        ),
    )?;
    Ok(())
}

/// Stores what a native session switch decided: the new native session, the context it has acknowledged and the
/// record of the switch.
fn store_native_switch(
    session: &mut SessionTx<'_, '_>,
    switch: NativeHandoffCommit,
    epoch_id: &EpochId,
    activation_gseq: u64,
) -> Result<(), StoreError> {
    let (tx, sid, kind) = (session.tx, session.session_id.as_str(), &switch.backend_kind);
    // The run ID survives the native switch; the last tool-closed assistant UUID does not.
    // A fresh candidate anchor arrives after this commit, or the run must seal without one.
    meta::delete(tx, &format!("backend_anchor:{sid}:{}", switch.run_id))?;
    let resume = json!({"native_ref": switch.new_ref, "system_prompt": switch.system_prompt});
    meta::set(tx, &format!("provider_resume:{kind}:{sid}"), &resume)?;
    meta::set(tx, &format!("context_ack:{kind}:{sid}"), &activation_gseq)?;

    let mut payload = json!({
        "epoch_id": epoch_id, "request_id": switch.token, "old_native_session": switch.old_ref,
        "new_native_session": switch.new_ref, "input_tokens": switch.input_tokens,
        "reason": if switch.forced { "force" } else { "requested" },
    });
    // Do not create another event or let optional serialization fail activation.
    if let Some(metrics) = switch.first_sdk_request.and_then(|metrics| serde_json::to_value(metrics).ok()) {
        payload["first_sdk_request"] = metrics;
    }
    session.append_unreported("context.bridge_handoff", &payload)?;
    Ok(())
}
