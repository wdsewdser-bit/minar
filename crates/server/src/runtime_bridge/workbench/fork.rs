//! session.fork: a new session that starts from a point of another one.

use super::*;
use harness_types::events::ContextActivationReason;

impl RuntimeService {
    /// `session.fork` — fork a new top-level session from any checkpoint or message seq,
    /// copying context spec, active messages, ledger notes, and file workset cleanly so
    /// the new branch shares the exact KV-cache prefix with the parent up to the fork cut.
    pub async fn session_fork(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "session.fork", &params)?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let source_sid = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| valid_id(s) && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let from_checkpoint_id =
            params.get("from_checkpoint_id").and_then(Value::as_str).filter(|s| valid_id(s)).map(str::to_owned);
        let from_seq_param = match params.get("from_seq") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(n.as_u64().ok_or_else(Error::invalid)?),
            Some(Value::String(s)) => Some(decimal(s)?),
            _ => return Err(Error::invalid()),
        };
        let requested_title = params
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 200)
            .map(str::to_owned);

        let _gate = self.lock_session_gate_undrained(&source_sid).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }

        // Load source session metadata and validate fork point.
        let src_q = source_sid.clone();
        let cp_q = from_checkpoint_id.clone();
        let (
            workspace_id,
            ws_display,
            orig_title,
            baseline_tier,
            active_tier,
            backend_id,
            model_id,
            current_thinking,
            override_duration,
            features_json,
            policy_json,
            settings_json,
            source_last_seq,
            checkpoint_seq,
            notes,
            workset,
        ) = self.store.read_with(move |c| {
            let row = c
                .query_row(
                    "SELECT s.workspace_id, w.path_display, s.title, s.baseline_tier, s.active_tier,
                            s.backend_id, s.model_id, s.current_thinking, s.override_duration,
                            s.features_json, s.policy_json, s.settings_json, st.last_seq
                     FROM session s
                     JOIN workspace w ON w.id = s.workspace_id
                     JOIN stream st ON st.id = s.id
                     WHERE s.id = ?1 AND s.state <> 'deleted'",
                    [&src_q],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                            r.get::<_, String>(9)?,
                            r.get::<_, String>(10)?,
                            r.get::<_, String>(11)?,
                            r.get::<_, u64>(12)?,
                        ))
                    },
                )
                .map_err(|_| harness_store::StoreError::NotFound {
                    entity: "session",
                    id: src_q.clone(),
                })?;

            let cp_seq: Option<u64> = if let Some(ref cp_id) = cp_q {
                let s: u64 = c
                    .query_row(
                        "SELECT through_seq FROM checkpoint WHERE session_id=?1 AND id=?2",
                        (&src_q, cp_id),
                        |r| r.get(0),
                    )
                    .map_err(|_| harness_store::StoreError::NotFound {
                        entity: "checkpoint",
                        id: cp_id.clone(),
                    })?;
                Some(s)
            } else {
                None
            };

            // Bridge ledger rows are append-only revisions: carry the latest one per task at the cut.
            let cut = cp_seq.or(from_seq_param).unwrap_or(row.12);
            let mut nq = c.prepare(
                "SELECT n.id, n.kind, n.task_key, n.status, n.content, n.evidence_seq, n.is_pinned, n.created_at_ms, n.updated_at_ms
                 FROM ledger_note n JOIN event e ON e.event_id = n.source_event_id
                 WHERE n.session_id = ?1 AND (n.id NOT LIKE 'bridge-ledger-%' OR (e.seq <= ?2 AND NOT EXISTS (
                     SELECT 1 FROM ledger_note later JOIN event f ON f.event_id = later.source_event_id
                     WHERE later.session_id = n.session_id AND later.task_key = n.task_key
                       AND later.id LIKE 'bridge-ledger-%' AND f.seq > e.seq AND f.seq <= ?2)))",
            )?;
            let notes: Vec<(String, String, Option<String>, Option<String>, String, Option<i64>, i64, i64, i64)> = nq
                .query_map((&src_q, cut), |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let mut wq = c.prepare(
                "SELECT workspace_id, path_key, path_display, current_blob_hash, rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms
                 FROM file_workset WHERE session_id = ?1",
            )?;
            let workset: Vec<(String, String, String, String, String, i64, i64, i64, i64)> = wq
                .query_map([&src_q], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            Ok((
                row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
                row.11, row.12, cp_seq, notes, workset,
            ))
        })?;

        let target_seq = match (checkpoint_seq, from_seq_param) {
            (Some(s), _) => s,
            (None, Some(s)) => {
                if s > source_last_seq {
                    return Err(Error::invalid());
                }
                s
            }
            (None, None) => source_last_seq,
        };

        // Reconstruct exact context state up to target_seq (preserves KV-cache prefix & tower).
        let reconstructed = harness_runtime::rewind::reconstruct_session_context_up_to(
            &self.store,
            &SessionId::new(&source_sid),
            Some(target_seq),
            None,
        )
        .map_err(runtime_rpc_error)?;

        let new_sid = format!("ses_{}", auth::random_secret()?);
        let new_title = requested_title.unwrap_or_else(|| format!("{orig_title} (Fork)"));
        let now = auth::now_ms();

        let mut settings_val: Value = serde_json::from_str(&settings_json).unwrap_or_else(|_| json!({}));
        if let Some(obj) = settings_val.as_object_mut() {
            obj.insert(
                "forked_from".to_owned(),
                json!({
                    "session_id": source_sid,
                    "seq": target_seq.to_string(),
                    "checkpoint_id": from_checkpoint_id,
                }),
            );
            // The branch belongs to the user: nothing that an automation set for its run applies to it.
            for key in ["origin", "automation_id", "completion_markers", "child_override", "makefun_child"] {
                obj.remove(key);
            }
        }
        let settings_str = serde_json::to_string(&settings_val)?;
        let features_val: Value = serde_json::from_str(&features_json).unwrap_or_else(|_| json!({}));
        let policy_val: Value = serde_json::from_str(&policy_json).unwrap_or_else(|_| json!({}));
        let policy_id = policy_val.get("policy_id").and_then(Value::as_str).unwrap_or("default").to_owned();

        // Serialize active messages & context spec blobs outside the write transaction.
        let mut msg_blobs: Vec<(Message, harness_types::BlobRef)> = Vec::new();
        for msg in &reconstructed.window_messages {
            let bytes = serde_json::to_vec(msg)?;
            let blob_ref = self.store.put_blob(&bytes, "application/json")?;
            msg_blobs.push((msg.clone(), blob_ref));
        }

        let state = &reconstructed.tower_state;
        let spec = harness_runtime::ContextSpecPayload {
            epoch_no: state.epoch_no,
            epoch_id: state.epoch_id.clone(),
            reason: ContextActivationReason::Initial,
            sealed_layer3_text: state.sealed_layer3_text.clone(),
            core_ledger_summary: state.core_ledger_summary.clone(),
            pinned_items: state.pinned_items.clone(),
            notes: state.notes.clone(),
            hot_files: state.hot_files.clone(),
            chapter_cards: state.chapter_cards.clone(),
            recent_skeletal_history: state.recent_skeletal_history.clone(),
            active_messages: reconstructed.window_messages.clone(),
            rewound_to_checkpoint_id: None,
            through_seq: Some(target_seq),
            file_change_cut: None,
            tx_start_checkpoint_id: None,
            last_prefix_blake3: state.last_prefix_blake3.clone(),
            last_canonical_blake3: state.last_canonical_blake3.clone(),
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
        };
        let spec_ref = self.store.put_blob(&serde_json::to_vec(&spec)?, "application/json")?;

        let created_payload = serde_json::to_string(&json!({
            "session_id": new_sid,
            "workspace_id": workspace_id,
            "workspace_path": ws_display,
            "title": new_title,
            "baseline_tier": baseline_tier,
            "active_tier": active_tier,
            "backend": backend_id,
            "model": model_id,
            "thinking": current_thinking,
            "features": features_val,
            "policy_id": policy_id,
            "forked_from_session_id": source_sid,
            "forked_from_seq": target_seq.to_string(),
        }))?;
        let created_evt_id = format!("evt_{}", auth::random_secret()?);
        let ctx_evt_id = format!("evt_{}", auth::random_secret()?);
        let listed_evt_id = format!("evt_{}", auth::random_secret()?);
        let epoch_id = reconstructed.tower_state.epoch_id.clone();

        let new_sid_tx = new_sid.clone();
        let src_sid_tx = source_sid.clone();
        let ws_id_tx = workspace_id.clone();
        let title_tx = new_title.clone();
        let cmd_clone = cmd.clone();

        let out = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    tx.execute("INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 0)", [&new_sid_tx])?;
                    tx.execute(
                        "INSERT INTO session (
                            id, workspace_id, parent_session_id, title,
                            baseline_tier, active_tier, backend_id, model_id,
                            current_thinking, override_duration, consecutive_low_failures, epoch_no,
                            features_json, policy_json, settings_json, state,
                            created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, ?13, 'idle', ?14, ?14)",
                        (
                            &new_sid_tx,
                            &ws_id_tx,
                            &title_tx,
                            &baseline_tier,
                            &active_tier,
                            &backend_id,
                            &model_id,
                            &current_thinking,
                            &override_duration,
                            reconstructed.tower_state.epoch_no as i64,
                            &features_json,
                            &policy_json,
                            &settings_str,
                            now,
                        ),
                    )?;

                    // Seq 1: session.created
                    let mut seq: i64 = 1;
                    tx.execute(
                        "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                         VALUES (?1, ?2, ?3, 'session.created', 1, ?4, ?5)",
                        (&created_evt_id, &new_sid_tx, seq, now, &created_payload),
                    )?;

                    // Emit finalized messages in order so UI timeline renders the inherited conversation.
                    let fork_tag = &new_sid_tx[..new_sid_tx.len().min(12)];
                    for (idx, (msg, blob_ref)) in msg_blobs.iter().enumerate() {
                        seq += 1;
                        let ev_id = format!("evt_fork_msg_{}_{}", idx, new_sid_tx);
                        let forked_msg_id = format!("fork_{}_{}_{}", fork_tag, idx, msg.id.as_str());
                        let role_str = match msg.role {
                            Role::User => "user",
                            Role::Assistant => "assistant",
                            Role::Tool => "tool",
                            Role::System => "system_squash",
                        };
                        // Replay decodes the full event; a missing field drops the message from the model window.
                        let payload = json!({
                            "message_id": forked_msg_id,
                            "role": msg.role,
                            "content_ref": blob_ref,
                            "extracted_notes": [],
                            "finish": if msg.complete { "stop" } else { "partial" },
                            "complete": msg.complete,
                            "is_pinned": msg.is_pinned,
                        });
                        let payload_str = serde_json::to_string(&payload)?;
                        tx.execute(
                            "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                             VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, ?5)",
                            (&ev_id, &new_sid_tx, seq, now, &payload_str),
                        )?;
                        // The branch owns images and tool artifacts too, so they outlive the parent session.
                        for block in &msg.blocks {
                            let (images, blob): (&[harness_types::ToolImage], _) = match block {
                                Block::Image { blob, .. } => (&[], Some(blob)),
                                Block::ToolResult { images, artifact_ref, .. } => (images, artifact_ref.as_ref()),
                                _ => continue,
                            };
                            for blob in images.iter().map(|image| &image.blob).chain(blob) {
                                harness_store::link_event_blob_in_tx(tx, &ev_id, &blob.blake3, "output")?;
                            }
                        }
                        tx.execute(
                            "INSERT INTO message (
                                id, session_id, role, finalized_seq, body_hash, skeletal_summary,
                                is_squashed, is_pinned, complete, source_event_id
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8, ?9)",
                            (
                                &forked_msg_id,
                                &new_sid_tx,
                                role_str,
                                seq,
                                blob_ref.blake3.as_str(),
                                msg.skeletal_summary.as_str(),
                                i64::from(msg.is_pinned),
                                i64::from(msg.complete),
                                &ev_id,
                            ),
                        )?;
                    }

                    // Final seq: context.activated with copied ContextSpecPayload.
                    seq += 1;
                    let ctx_payload = json!({
                        "epoch_id": epoch_id.as_str(),
                        "reason": "initial",
                        "context_spec_ref": spec_ref,
                        "previous_epoch_id": Value::Null,
                    });
                    let ctx_payload_str = serde_json::to_string(&ctx_payload)?;
                    tx.execute(
                        "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                         VALUES (?1, ?2, ?3, 'context.activated', 1, ?4, ?5)",
                        (&ctx_evt_id, &new_sid_tx, seq, now, &ctx_payload_str),
                    )?;
                    harness_store::link_event_blobs_in_tx(tx, &ctx_evt_id, &ctx_payload)?;

                    // Copy ledger notes (keeping original note content/metadata, bound to fork's context event).
                    for (idx, (nid, kind, task_key, status, content, ev_seq, is_pinned, cr, up)) in
                        notes.into_iter().enumerate()
                    {
                        if ev_seq.is_some_and(|s| s > target_seq as i64) {
                            continue;
                        }
                        // Every ledger reader recognises bridge entries by this prefix.
                        let prefix = if nid.starts_with("bridge-ledger-") { "bridge-ledger-" } else { "" };
                        let forked_note_id = format!("{prefix}fork_{fork_tag}_{idx}_{nid}");
                        tx.execute(
                            "INSERT OR IGNORE INTO ledger_note (
                                id, session_id, kind, task_key, status, content,
                                evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                            (
                                forked_note_id,
                                &new_sid_tx,
                                kind,
                                task_key,
                                status,
                                content,
                                ev_seq,
                                is_pinned,
                                &ctx_evt_id,
                                cr,
                                up,
                            ),
                        )?;
                    }

                    // Copy file workset entries up to target_seq.
                    for (ws, pkey, pdisp, hash, rev_s, touched_seq, is_hot, is_pinned, up) in workset {
                        if touched_seq > target_seq as i64 {
                            continue;
                        }
                        tx.execute(
                            "INSERT OR IGNORE INTO file_workset (
                                workspace_id, session_id, path_key, path_display, current_blob_hash,
                                rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                            (ws, &new_sid_tx, pkey, pdisp, hash, rev_s, touched_seq, is_hot, is_pinned, up),
                        )?;
                    }

                    tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", (seq, &new_sid_tx))?;

                    // Mirror session.listed to global stream so connected clients see the new branch.
                    tx.execute("UPDATE stream SET last_seq = last_seq + 1 WHERE id = 'global'", [])?;
                    let global_seq: i64 =
                        tx.query_row("SELECT last_seq FROM stream WHERE id = 'global'", [], |r| r.get(0))?;
                    let listed_payload = json!({
                        "session_id": new_sid_tx,
                        "title": title_tx,
                    })
                    .to_string();
                    tx.execute(
                        "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                         VALUES (?1, 'global', ?2, 'session.listed', 1, ?3, ?4)",
                        (&listed_evt_id, global_seq, now, &listed_payload),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;

                    let acceptance = json!({
                        "session_id": new_sid_tx,
                        "parent_session_id": src_sid_tx,
                        "forked_from_seq": target_seq.to_string(),
                        "title": title_tx,
                        "workspace_id": ws_id_tx,
                        "seq": seq.to_string(),
                    });
                    let acceptance_str = serde_json::to_string(&acceptance)?;
                    insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
