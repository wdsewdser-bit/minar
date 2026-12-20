use super::*;

pub(super) fn decode_message_from_blob(
    store: &Store,
    message_id: &MessageId,
    role: Role,
    seq: u64,
    content_ref: &BlobRef,
    complete: bool,
) -> Result<Message, RuntimeError> {
    let Some(bytes) = store.get_blob(&content_ref.blake3)? else {
        return Ok(Message {
            id: message_id.clone(),
            seq,
            role,
            blocks: Vec::new(),
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete,
            native_items: Vec::new(),
        });
    };

    if content_ref.media_type == "application/json" {
        if let Ok(mut msg) = serde_json::from_slice::<Message>(&bytes) {
            msg.seq = seq;
            msg.id = message_id.clone();
            return Ok(msg);
        }
        if let Ok(blocks) = serde_json::from_slice::<Vec<Block>>(&bytes) {
            return Ok(Message {
                id: message_id.clone(),
                seq,
                role,
                blocks,
                extracted_notes: Vec::new(),
                skeletal_summary: String::new(),
                canonical_bytes_ref: None,
                source: Provenance::CoreSynthetic,
                is_pinned: false,
                complete,
                native_items: Vec::new(),
            });
        }
    }

    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(Message {
        id: message_id.clone(),
        seq,
        role,
        blocks: vec![Block::Text { text }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete,
        native_items: Vec::new(),
    })
}

// 提醒去重和待发提示只属于当前窗口，包括规格缺失的降级路径。
// Advice deduplication and pending prompts belong only to the current epoch, even without a spec.
pub(super) fn apply_epoch_into_tower_state(epoch_id: EpochId, tower_state: &mut TowerStateSnapshot) {
    if tower_state.epoch_id != epoch_id {
        tower_state.handoff_advice_level = 0;
        tower_state.handoff_advice_prompt = None;
    }
    tower_state.epoch_id = epoch_id;
}

pub(super) fn apply_spec_into_tower_state(spec: ContextSpecPayload, tower_state: &mut TowerStateSnapshot) -> Vec<Message> {
    apply_epoch_into_tower_state(spec.epoch_id, tower_state);
    tower_state.epoch_no = spec.epoch_no;
    tower_state.sealed_layer3_text = spec.sealed_layer3_text;
    tower_state.core_ledger_summary = spec.core_ledger_summary;
    tower_state.pinned_items = spec.pinned_items;
    tower_state.notes = spec.notes;
    tower_state.hot_files = spec.hot_files;
    tower_state.chapter_cards = spec.chapter_cards;
    tower_state.recent_skeletal_history = spec.recent_skeletal_history;
    if spec.last_prefix_blake3.is_some() {
        tower_state.last_prefix_blake3 = spec.last_prefix_blake3;
    }
    if spec.last_canonical_blake3.is_some() {
        tower_state.last_canonical_blake3 = spec.last_canonical_blake3;
    }
    spec.active_messages
}

/// 纯粹从 Store 的事件流与内容寻址 Blob 重建完整会话上下文状态（窗口消息、抽骨塔、Pin、章节卡、检查点与文件变更）。
/// Reconstruct complete session context state purely by replaying Store events & content-addressed blobs.
pub fn reconstruct_session_context_from_events(
    store: &Store,
    session_id: &SessionId,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    reconstruct_session_context_up_to(store, session_id, None, None)
}

/// 将会话事件流精确重放至指定切点 (max_seq / max_gseq)，用于启动恢复及 Context/Both 回退历史重建。
/// Replay session events strictly up to an optional cut point (max_seq / max_gseq).
pub fn reconstruct_session_context_up_to(
    store: &Store,
    session_id: &SessionId,
    max_seq: Option<u64>,
    max_gseq: Option<u64>,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    let bounds = harness_store::part_compaction::EventBounds {
        through_gseq: max_gseq,
        through_seq: if max_gseq.is_none() { max_seq } else { None },
        ..Default::default()
    };
    let (cp_meta_map, mut last_seq, events) = store.read_with(|conn| {
        let snapshot = conn.unchecked_transaction()?;
        let mut stmt = snapshot.prepare(
            "SELECT id, has_applied_writes, epoch_no FROM checkpoint WHERE session_id = ?1",
        )?;
        let mut rows = stmt.query([session_id.as_str()])?;
        let mut meta = BTreeMap::<String, (bool, u64)>::new();
        while let Some(row) = rows.next()? {
            meta.insert(
                row.get(0)?,
                (row.get::<_, i64>(1)? != 0, row.get::<_, i64>(2)?.max(0) as u64),
            );
        }
        let (last_seq, events) =
            harness_store::queries::list_context_events_up_to(&snapshot, session_id.as_str(), bounds)?;
        Ok((meta, last_seq, events))
    })?;

    // Seek backwards to locate the latest self-contained ContextSpecPayload baseline so we skip
    // reading & deserializing every superseded historical ContextSpecPayload/MessageFinalized blob.
    let mut baseline: Option<(usize, ContextSpecPayload, bool)> = None;
    for (idx, rec) in events.iter().enumerate().rev() {
        if rec.event_type == "checkpoint.sealed" {
            if let Ok(PersistentEvent::CheckpointSealed { context_hash, .. }) =
                serde_json::from_value::<PersistentEvent>(json!({
                    "type": rec.event_type,
                    "data": rec.payload_json,
                }))
            {
                if let Some(bytes) = store.get_blob(&context_hash)? {
                    if let Ok(spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) {
                        if !spec.active_messages.is_empty()
                            || !events[..idx].iter().any(|e| {
                                matches!(
                                    e.event_type.as_str(),
                                    "message.finalized" | "checkpoint.sealed" | "context.activated"
                                )
                            })
                        {
                            baseline = Some((idx, spec, false));
                            break;
                        }
                    }
                }
            }
        } else if rec.event_type == "context.activated" {
            if let Ok(PersistentEvent::ContextActivated {
                reason,
                context_spec_ref,
                ..
            }) = serde_json::from_value::<PersistentEvent>(json!({
                "type": rec.event_type,
                "data": rec.payload_json,
            })) {
                if matches!(
                    reason,
                    ContextActivationReason::SkeletalHandoff
                        | ContextActivationReason::Revert
                        | ContextActivationReason::RewindSquash
                ) {
                    if let Some(bytes) = store.get_blob(&context_spec_ref.blake3)? {
                        if let Ok(spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) {
                            baseline = Some((idx, spec, true));
                            break;
                        }
                    }
                }
            }
        }
    }

    let baseline_idx = baseline.as_ref().map(|(idx, _, _)| *idx);
    let mut baseline_spec = baseline.map(|(_, spec, resets_cache)| (spec, resets_cache));

    let mut completed_turns = 0u64;
    let mut tower_state = TowerStateSnapshot::default();
    let mut window_messages: Vec<Message> = Vec::new();
    let mut checkpoints: Vec<CheckpointEntry> = Vec::new();
    let mut active_checkpoint: Option<CheckpointEntry> = None;
    let mut tx_start_checkpoint: Option<CheckpointEntry> = None;
    let mut last_cache_activity_ms: Option<i64> = None;
    let mut last_canonical_input_usage: Option<HandoffInputUsage> = None;
    let mut pending_preflight_status: Option<PreflightCompileStatus> = None;
    let mut file_changes_map: BTreeMap<String, FileChangeReplayState> = BTreeMap::new();
    let mut current_features = HarnessFeatures::default();

    // If the baseline CheckpointSealed omitted optional carry-over fields (last_cache_activity_ms,
    // last_prefix_blake3, last_canonical_blake3), resolve ONLY those missing fields by walking
    // backwards until populated (zero extra reads on ordinary snapshots where they are present).
    if let (Some(b_idx), Some((ref b_spec, resets_cache))) = (baseline_idx, baseline_spec.as_ref()) {
        let mut need_cache_ts = !*resets_cache && b_spec.last_cache_activity_ms.is_none();
        let mut need_prefix = b_spec.last_prefix_blake3.is_none();
        let mut need_canonical = b_spec.last_canonical_blake3.is_none();
        if need_cache_ts || need_prefix || need_canonical {
            for rec in events[..b_idx].iter().rev() {
                if !need_cache_ts && !need_prefix && !need_canonical {
                    break;
                }
                if rec.event_type == "checkpoint.sealed" {
                    if let Ok(PersistentEvent::CheckpointSealed { context_hash, .. }) =
                        serde_json::from_value::<PersistentEvent>(json!({
                            "type": rec.event_type,
                            "data": rec.payload_json,
                        }))
                    {
                        if let Some(bytes) = store.get_blob(&context_hash)? {
                            if let Ok(prev_spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) {
                                if need_cache_ts && prev_spec.last_cache_activity_ms.is_some() {
                                    last_cache_activity_ms = prev_spec.last_cache_activity_ms;
                                    need_cache_ts = false;
                                }
                                if need_prefix && prev_spec.last_prefix_blake3.is_some() {
                                    tower_state.last_prefix_blake3 = prev_spec.last_prefix_blake3;
                                    need_prefix = false;
                                }
                                if need_canonical && prev_spec.last_canonical_blake3.is_some() {
                                    tower_state.last_canonical_blake3 = prev_spec.last_canonical_blake3;
                                    need_canonical = false;
                                }
                            }
                        }
                    }
                } else if rec.event_type == "context.activated" {
                    if let Ok(PersistentEvent::ContextActivated {
                        reason,
                        context_spec_ref,
                        ..
                    }) = serde_json::from_value::<PersistentEvent>(json!({
                        "type": rec.event_type,
                        "data": rec.payload_json,
                    })) {
                        if let Some(bytes) = store.get_blob(&context_spec_ref.blake3)? {
                            if let Ok(prev_spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) {
                                let resets = matches!(
                                    reason,
                                    ContextActivationReason::SkeletalHandoff
                                        | ContextActivationReason::Revert
                                        | ContextActivationReason::RewindSquash
                                );
                                if need_cache_ts && (resets || prev_spec.last_cache_activity_ms.is_some()) {
                                    last_cache_activity_ms = prev_spec.last_cache_activity_ms;
                                    need_cache_ts = false;
                                }
                                if need_prefix && prev_spec.last_prefix_blake3.is_some() {
                                    tower_state.last_prefix_blake3 = prev_spec.last_prefix_blake3;
                                    need_prefix = false;
                                }
                                if need_canonical && prev_spec.last_canonical_blake3.is_some() {
                                    tower_state.last_canonical_blake3 = prev_spec.last_canonical_blake3;
                                    need_canonical = false;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for (idx, rec) in events.into_iter().enumerate() {
        let before_baseline = baseline_idx.is_some_and(|b_idx| idx < b_idx);
        let at_baseline = baseline_idx == Some(idx);

        last_seq = last_seq.max(rec.seq);
        // 桥接的 run.started 可为精简载荷；先消费单次提示，不依赖完整枚举解码 / Bridge run.started can be minimal; consume advice before typed decoding.
        if rec.event_type == "run.started" {
            tower_state.handoff_advice_prompt = None;
        }
        // Skip blob-heavy/superseded content events prior to the latest baseline snapshot.
        if before_baseline
            && matches!(
                rec.event_type.as_str(),
                "message.finalized" | "note.recorded" | "pin.changed" | "chapter.sealed"
            )
        {
            continue;
        }
        let Ok(ev) = serde_json::from_value::<PersistentEvent>(json!({
            "type": rec.event_type,
            "data": rec.payload_json,
        })) else {
            continue;
        };

        match ev {
            PersistentEvent::SessionCreated { features, .. } => {
                current_features = features;
            }
            PersistentEvent::RunFinished { .. } => {
                completed_turns += 1;
            }
            PersistentEvent::SessionChanged {
                patch,
                revision_reason,
                ..
            } => {
                if revision_reason == "hot_file_upsert" {
                    if !before_baseline {
                        if let Some(hf_val) = patch.get("hot_file") {
                            if let Ok(hf) = serde_json::from_value::<HotFileEntry>(hf_val.clone()) {
                                // 事件载荷已是在线 Actor 合并后的唯一来源，重放不再二次合并 Pin。
                                TowerEngine::apply_hot_file_event(&mut tower_state.hot_files, hf);
                            }
                        }
                    }
                } else if revision_reason == "tx_start_marked" {
                    if let Some(cp_id_str) =
                        patch.get("tx_start_checkpoint_id").and_then(Value::as_str)
                    {
                        let target_cp = CheckpointId(cp_id_str.to_string());
                        if let Some(cp) = checkpoints
                            .iter_mut()
                            .find(|c| c.checkpoint_id == target_cp)
                        {
                            cp.is_tx_start = true;
                            tx_start_checkpoint = Some(cp.clone());
                        }
                    }
                }
            }
            PersistentEvent::PreflightChecked {
                tier1_syntax_passed,
                tier1_syntax_failed,
                tier2_compile_status,
                ..
            } => {
                pending_preflight_status = Some(if tier1_syntax_failed || (!tier1_syntax_passed && tier2_compile_status == PreflightCompileStatus::Passed) {
                    PreflightCompileStatus::Failed
                } else {
                    tier2_compile_status
                });
            }
            PersistentEvent::MessageFinalized {
                message_id,
                role,
                content_ref,
                complete,
                ..
            } => {
                let msg = decode_message_from_blob(
                    store,
                    &message_id,
                    role,
                    rec.seq,
                    &content_ref,
                    complete,
                )?;
                if let Some(existing) = window_messages.iter_mut().find(|m| m.id == msg.id) {
                    *existing = msg;
                } else {
                    window_messages.push(msg);
                }
            }
            PersistentEvent::NoteRecorded {
                note_id,
                kind,
                task_key,
                status,
                content,
                evidence_seq,
                is_pinned,
                ..
            } => {
                let entry = LedgerNoteEntry {
                    id: note_id.0,
                    kind,
                    task_key,
                    status,
                    content,
                    evidence_seq,
                    is_pinned,
                };
                if let Some(existing) = tower_state.notes.iter_mut().find(|n| n.id == entry.id) {
                    *existing = entry;
                } else {
                    tower_state.notes.push(entry);
                }
            }
            PersistentEvent::PinChanged {
                target_kind,
                target_id,
                pinned,
                ..
            } => {
                let mut engine =
                    TowerEngine::from_snapshot(ContextAssemblyConfig::default(), tower_state);
                engine.toggle_pin(
                    &current_features,
                    &mut window_messages,
                    target_kind,
                    &target_id,
                    pinned,
                );
                tower_state = engine.state().clone();
            }
            PersistentEvent::ContextHandoffAdvised { epoch_id, level, .. } => {
                if tower_state.epoch_id == epoch_id {
                    tower_state.handoff_advice_level =
                        tower_state.handoff_advice_level.max(if level == "urge" { 2 } else { 1 });
                }
            }
            PersistentEvent::ChapterSealed { card_ref, .. } => {
                if let Some(bytes) = store.get_blob(&card_ref.blake3)? {
                    if let Ok(card) = serde_json::from_slice::<ChapterCard>(&bytes) {
                        if !tower_state.chapter_cards.iter().any(|c| {
                            c.start_seq == card.start_seq && c.end_seq == card.end_seq
                        }) {
                            tower_state.chapter_cards.push(card);
                        }
                    }
                }
            }
            PersistentEvent::ContextActivated {
                epoch_id,
                reason,
                context_spec_ref,
                ..
            } => {
                if before_baseline {
                    apply_epoch_into_tower_state(epoch_id, &mut tower_state);
                    if matches!(
                        reason,
                        ContextActivationReason::RewindSquash
                            | ContextActivationReason::SkeletalHandoff
                            | ContextActivationReason::Revert
                    ) {
                        tx_start_checkpoint = None;
                        pending_preflight_status = None;
                    }
                } else {
                    let spec_opt = if at_baseline {
                        baseline_spec.take().map(|(s, _)| s)
                    } else if let Some(bytes) = store.get_blob(&context_spec_ref.blake3)? {
                        serde_json::from_slice::<ContextSpecPayload>(&bytes).ok()
                    } else {
                        None
                    };
                    if let Some(spec) = spec_opt {
                        if matches!(
                            reason,
                            ContextActivationReason::SkeletalHandoff
                                | ContextActivationReason::Revert
                                | ContextActivationReason::RewindSquash
                        ) {
                            // Squash 规格里的规范用量就是 None：必须照采，不能被旧值残留覆盖。
                            last_cache_activity_ms = spec.last_cache_activity_ms;
                            last_canonical_input_usage = spec.last_canonical_input_usage;
                        } else {
                            if let Some(ts) = spec.last_cache_activity_ms {
                                last_cache_activity_ms = Some(ts);
                            }
                            if let Some(u) = spec.last_canonical_input_usage {
                                last_canonical_input_usage = Some(u);
                            }
                        }
                        let msgs = apply_spec_into_tower_state(spec, &mut tower_state);
                        if matches!(
                            reason,
                            ContextActivationReason::RewindSquash
                                | ContextActivationReason::SkeletalHandoff
                                | ContextActivationReason::Revert
                        ) {
                            window_messages = msgs;
                            tx_start_checkpoint = None;
                            pending_preflight_status = None;
                        }
                    } else {
                        apply_epoch_into_tower_state(epoch_id, &mut tower_state);
                    }
                }
            }
            PersistentEvent::CheckpointSealed {
                checkpoint_id,
                through_seq,
                context_hash,
                backend_checkpoint_ref,
                file_change_cut,
                is_tx_start,
            } => {
                if !before_baseline {
                    let spec_opt = if at_baseline {
                        baseline_spec.take().map(|(s, _)| s)
                    } else if let Some(bytes) = store.get_blob(&context_hash)? {
                        serde_json::from_slice::<ContextSpecPayload>(&bytes).ok()
                    } else {
                        None
                    };
                    if let Some(spec) = spec_opt {
                        if let Some(ts) = spec.last_cache_activity_ms {
                            last_cache_activity_ms = Some(ts);
                        }
                        last_canonical_input_usage = spec.last_canonical_input_usage;
                        let spec_tx_start = spec.tx_start_checkpoint_id.clone();
                        let msgs = apply_spec_into_tower_state(spec, &mut tower_state);
                        if !msgs.is_empty() || window_messages.is_empty() {
                            window_messages = msgs;
                        }
                        if let Some(ref tx_id) = spec_tx_start {
                            if let Some(cp) = checkpoints
                                .iter_mut()
                                .find(|c| &c.checkpoint_id == tx_id)
                            {
                                cp.is_tx_start = true;
                                tx_start_checkpoint = Some(cp.clone());
                            }
                        }
                    }
                }
                let cut = file_change_cut.parse::<u64>().unwrap_or(0);
                let (has_applied_writes, db_epoch_no) = cp_meta_map
                    .get(&checkpoint_id.0)
                    .copied()
                    .unwrap_or((false, tower_state.epoch_no));
                let entry_epoch_no = if before_baseline {
                    db_epoch_no
                } else {
                    tower_state.epoch_no
                };
                let entry = CheckpointEntry {
                    checkpoint_id,
                    through_seq,
                    through_gseq: rec.gseq,
                    epoch_no: entry_epoch_no,
                    file_change_cut: cut,
                    is_tx_start,
                    context_hash,
                    backend_checkpoint_ref,
                    has_applied_writes,
                    preflight_status: pending_preflight_status.take(),
                };
                apply_checkpoint_sealed(
                    &mut checkpoints,
                    &mut active_checkpoint,
                    &mut tx_start_checkpoint,
                    entry,
                );
            }
            PersistentEvent::FileChange {
                change_id,
                workspace_id,
                path_key,
                phase,
                before_blake3,
                after_blake3,
                ..
            } => {
                file_changes_map.insert(
                    change_id.0.clone(),
                    FileChangeReplayState {
                        change_id,
                        workspace_id,
                        path_key,
                        phase,
                        before_blake3,
                        after_blake3,
                        last_seq: rec.seq,
                    },
                );
            }
            _ => {}
        }
    }

    // Context blobs stay immutable; normalize repaired IDs after replaying snapshots.
    let aliases: std::collections::BTreeMap<String, String> = store.read_with(|c| {
        let mut q = c.prepare("SELECT duplicate_id,canonical_id FROM message_alias WHERE session_id=?1")?;
        let rows = q.query_map([session_id.as_str()], |r| Ok((r.get(0)?,r.get(1)?)))?;
        Ok(rows.collect::<Result<_,_>>()?)
    })?;
    for messages in [&mut window_messages, &mut tower_state.recent_skeletal_history] {
        let mut seen = std::collections::BTreeSet::new();
        for message in messages.iter_mut() {
            if let Some(id) = aliases.get(message.id.as_str()) { message.id = MessageId::new(id); }
        }
        messages.retain(|message| seen.insert(message.id.clone()));
    }
    Ok(ReconstructedSessionContext {
        session_id: session_id.clone(),
        last_seq,
        completed_turns,
        tower_state,
        window_messages,
        checkpoints,
        active_checkpoint_id: active_checkpoint.map(|c| c.checkpoint_id),
        tx_start_checkpoint_id: tx_start_checkpoint.map(|c| c.checkpoint_id),
        last_cache_activity_ms,
        last_canonical_input_usage,
        file_changes: file_changes_map.into_values().collect(),
    })
}
