use super::*;

#[derive(Clone)]
pub(super) struct ResolvedTargetInfo {
    pub(super) checkpoint_id: Option<CheckpointId>,
    pub(super) through_seq: u64,
    pub(super) through_gseq: Option<u64>,
    pub(super) file_change_cut: u64,
    pub(super) workspace_id: WorkspaceId,
}

pub(super) fn write_external_blob_file(
    root_dir: &Path,
    b_ref: &BlobRef,
    bytes: &[u8],
) -> Result<(String, Option<PathBuf>), StoreError> {
    let relpath = format!("blobs/{}", b_ref.blake3);
    let blobs_dir = root_dir.join("blobs");
    fs::create_dir_all(&blobs_dir)?;
    let final_path = root_dir.join(&relpath);
    if final_path.exists() {
        return Ok((relpath, None));
    }
    let pid = std::process::id();
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = blobs_dir.join(format!(".tmp-{}-{pid}-{seq}", b_ref.blake3));
    let res = (|| -> Result<(), StoreError> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        match fs::rename(&tmp_path, &final_path) {
            Ok(()) => Ok(()),
            Err(_) if final_path.exists() => {
                let _ = fs::remove_file(&tmp_path);
                Ok(())
            }
            Err(e) => Err(StoreError::Io(e)),
        }
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok((relpath, Some(final_path)))
}

macro_rules! insert_blob_in_tx {
    ($tx:expr, $root_dir:expr, $bytes:expr, $media_type:expr, $now_ms:expr) => {{
        let bytes_ref: &[u8] = $bytes;
        let b_ref = BlobRef::from_bytes(bytes_ref, $media_type);
        if bytes_ref.len() <= INLINE_BLOB_THRESHOLD {
            $tx.execute(
                "INSERT OR IGNORE INTO blob (
                    hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'inline', ?5, NULL, ?6)",
                (
                    b_ref.blake3.as_str(),
                    b_ref.rev_short.as_str(),
                    b_ref.bytes as i64,
                    b_ref.media_type.as_str(),
                    bytes_ref,
                    $now_ms,
                ),
            )?;
        } else {
            let (relpath, _created) = write_external_blob_file($root_dir, &b_ref, bytes_ref)?;
            $tx.execute(
                "INSERT OR IGNORE INTO blob (
                    hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'file', NULL, ?5, ?6)",
                (
                    b_ref.blake3.as_str(),
                    b_ref.rev_short.as_str(),
                    b_ref.bytes as i64,
                    b_ref.media_type.as_str(),
                    relpath.as_str(),
                    $now_ms,
                ),
            )?;
        }
        Ok::<BlobRef, StoreError>(b_ref)
    }};
}

pub(super) fn build_context_spec_payload(
    state: &TowerStateSnapshot,
    reason: ContextActivationReason,
    active_messages: Vec<Message>,
    rewound_to_checkpoint_id: Option<CheckpointId>,
    through_seq: Option<u64>,
    file_change_cut: Option<u64>,
    tx_start_checkpoint_id: Option<CheckpointId>,
    last_cache_activity_ms: Option<i64>,
    last_canonical_input_usage: Option<HandoffInputUsage>,
) -> ContextSpecPayload {
    ContextSpecPayload {
        epoch_no: state.epoch_no,
        epoch_id: state.epoch_id.clone(),
        reason,
        sealed_layer3_text: state.sealed_layer3_text.clone(),
        core_ledger_summary: state.core_ledger_summary.clone(),
        pinned_items: state.pinned_items.clone(),
        notes: state.notes.clone(),
        hot_files: state.hot_files.clone(),
        chapter_cards: state.chapter_cards.clone(),
        recent_skeletal_history: state.recent_skeletal_history.clone(),
        active_messages,
        rewound_to_checkpoint_id,
        through_seq,
        file_change_cut,
        tx_start_checkpoint_id,
        last_prefix_blake3: state.last_prefix_blake3.clone(),
        last_canonical_blake3: state.last_canonical_blake3.clone(),
        last_cache_activity_ms,
        last_canonical_input_usage,
    }
}

macro_rules! append_persistent_event_in_tx {
    ($tx:expr, $stream_id:expr, $seq:expr, $event_id:expr, $at_ms:expr, $op_id:expr, $run_id:expr, $ev:expr) => {{
        let val = serde_json::to_value(&$ev)?;
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| StoreError::InvalidArgument("missing event type tag".to_string()))?
            .to_string();
        let data_val = val.get("data").cloned().unwrap_or(Value::Null);
        let payload_str = serde_json::to_string(&data_val)?;
        $tx.execute(
            "INSERT INTO event (
                event_id, stream_id, seq, type, event_version, at_ms,
                operation_id, run_id, payload_json
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8)",
            ($event_id, $stream_id, $seq as i64, ev_type.as_str(), $at_ms, $op_id, $run_id, payload_str.as_str()),
        )?;
        Ok::<u64, StoreError>($tx.last_insert_rowid() as u64)
    }};
}

pub(super) fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

pub(super) fn resolve_target_from_store(
    store: &Store,
    session_id: &SessionId,
    target: &RevertTarget,
) -> Result<ResolvedTargetInfo, RuntimeError> {
    let sid = session_id.0.clone();
    let target_cloned = target.clone();
    store
        .read_with(move |conn| {
            let snapshot = conn.unchecked_transaction()?;
            let conn = &*snapshot;
            let mut sess_stmt = conn.prepare(
                "SELECT s.workspace_id, st.last_seq
                 FROM session s
                 JOIN stream st ON st.id = s.id
                 WHERE s.id = ?1",
            )?;
            let mut sess_rows = sess_stmt.query((sid.as_str(),))?;
            let Some(sess_row) = sess_rows.next()? else {
                return Err(StoreError::NotFound { entity: "session", id: sid });
            };
            let workspace_id = WorkspaceId::new(sess_row.get::<_, String>(0)?);
            let last_seq = sess_row.get::<_, i64>(1)? as u64;
            drop(sess_rows);
            drop(sess_stmt);

            match target_cloned {
                RevertTarget::Checkpoint(cp_id) => {
                    let mut stmt = conn.prepare(
                        "SELECT through_seq, file_change_cut, through_gseq
                         FROM checkpoint
                         WHERE id = ?1 AND session_id = ?2",
                    )?;
                    let mut rows = stmt.query((cp_id.as_str(), sid.as_str()))?;
                    let Some(row) = rows.next()? else {
                        return Err(StoreError::NotFound { entity: "checkpoint", id: cp_id.0 });
                    };
                    Ok(ResolvedTargetInfo {
                        checkpoint_id: Some(cp_id),
                        through_seq: row.get::<_, i64>(0)? as u64,
                        file_change_cut: row.get::<_, i64>(1)? as u64,
                        through_gseq: Some(row.get::<_, i64>(2)? as u64),
                        workspace_id,
                    })
                }
                RevertTarget::Seq(target_seq) => {
                    if target_seq > last_seq {
                        return Err(StoreError::InvalidArgument(format!(
                            "target seq {target_seq} exceeds stream last_seq {last_seq}"
                        )));
                    }
                    let mut cp_stmt = conn.prepare(
                        "SELECT id, through_seq, file_change_cut, through_gseq
                         FROM checkpoint
                         WHERE session_id = ?1 AND through_seq = ?2
                         ORDER BY through_gseq DESC
                         LIMIT 1",
                    )?;
                    let mut cp_rows = cp_stmt.query((sid.as_str(), target_seq as i64))?;
                    if let Some(row) = cp_rows.next()? {
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: Some(CheckpointId(row.get::<_, String>(0)?)),
                            through_seq: row.get::<_, i64>(1)? as u64,
                            file_change_cut: row.get::<_, i64>(2)? as u64,
                            through_gseq: Some(row.get::<_, i64>(3)? as u64),
                            workspace_id,
                        });
                    }
                    drop(cp_rows);
                    drop(cp_stmt);

                    let cut_gseq = harness_store::part_compaction::gseq_at_seq(conn, sid.as_str(), target_seq)?;
                    Ok(ResolvedTargetInfo {
                        checkpoint_id: None,
                        through_seq: target_seq,
                        file_change_cut: cut_gseq,
                        through_gseq: Some(cut_gseq),
                        workspace_id,
                    })
                }
                RevertTarget::Turn(turn_no) => {
                    if turn_no == 0 {
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: None,
                            through_seq: 0,
                            file_change_cut: 0,
                            through_gseq: Some(0),
                            workspace_id,
                        });
                    }
                    let mut turn_stmt = conn.prepare(
                        "SELECT seq, gseq
                         FROM event
                         WHERE stream_id = ?1 AND type = 'run.finished'
                         ORDER BY seq ASC",
                    )?;
                    let mut rows = turn_stmt.query((sid.as_str(),))?;
                    let mut cuts: Vec<(u64, u64)> = Vec::new();
                    while let Some(r) = rows.next()? {
                        cuts.push((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64));
                    }
                    drop(rows);
                    drop(turn_stmt);

                    let idx = (turn_no as usize) - 1;
                    let Some(&(through_seq, cut_gseq)) = cuts.get(idx) else {
                        return Err(StoreError::NotFound { entity: "turn", id: turn_no.to_string() });
                    };

                    // 注意：目前没有生产调用方构造 Turn 目标（session.revert 只用 Seq/Checkpoint）。
                    // 这里取 through_seq >= 回合结束 的第一个检查点；若该回合结束后没建检查点，
                    // 会拿到后面回合的，文件切点随之偏后。接入前先确认检查点相对 run.finished 的位置并补测试。
                    // No production caller builds a Turn target yet. This picks the first checkpoint at or after
                    // the turn's end, which may belong to a later turn; verify and test before wiring it up.
                    let mut cp_stmt = conn.prepare(
                        "SELECT id, file_change_cut, through_gseq
                         FROM checkpoint
                         WHERE session_id = ?1 AND through_seq >= ?2
                         ORDER BY through_seq ASC, through_gseq ASC
                         LIMIT 1",
                    )?;
                    let mut cp_rows = cp_stmt.query((sid.as_str(), through_seq as i64))?;
                    if let Some(cp) = cp_rows.next()? {
                        let cp_id = CheckpointId(cp.get::<_, String>(0)?);
                        let cp_cut = cp.get::<_, i64>(1)? as u64;
                        let cp_gseq = cp.get::<_, i64>(2)? as u64;
                        return Ok(ResolvedTargetInfo {
                            checkpoint_id: Some(cp_id),
                            through_seq,
                            file_change_cut: cp_cut.max(cut_gseq),
                            through_gseq: Some(cp_gseq.max(cut_gseq)),
                            workspace_id,
                        });
                    }

                    Ok(ResolvedTargetInfo {
                        checkpoint_id: None,
                        through_seq,
                        file_change_cut: cut_gseq,
                        through_gseq: Some(cut_gseq),
                        workspace_id,
                    })
                }
            }
        })
        .map_err(RuntimeError::from)
}

// The prepared event identifies the writer. Ultra leads can own writable members
// whose writes never enter the root or lead stream. Follow durable session ancestry
// (not live jobs), stay in the workspace, and keep legacy global journal entries.
// Reuse the scope for both rewind candidates and forward-checkpoint protection.
// Materialize the workspace children so SQLite can index parents for the recursive join.
pub(super) const REWIND_FILE_SOURCES: &str = "
    WITH RECURSIVE workspace_children(id, parent_id) AS MATERIALIZED (
        SELECT id, parent_session_id FROM session WHERE workspace_id = ?1 AND parent_session_id IS NOT NULL
    ), rewind_session_tree(id) AS (
        SELECT id FROM session WHERE id = ?3 AND workspace_id = ?1
        UNION
        SELECT child.id FROM workspace_children child
        JOIN rewind_session_tree parent ON child.parent_id = parent.id
    ), rewind_file_sources(id) AS (
        SELECT id FROM rewind_session_tree
        UNION ALL SELECT 'global'
    )";

pub(super) fn query_file_changes_after_cut(
    store: &Store,
    workspace_id: &WorkspaceId,
    session_id: &SessionId,
    file_change_cut: u64,
) -> Result<Vec<FileChangeRecord>, RuntimeError> {
    let ws = workspace_id.0.clone();
    let sid = session_id.0.clone();
    store
        .read_with(move |conn| {
            let mut stmt = conn.prepare(&format!(
                "{REWIND_FILE_SOURCES}
                 SELECT fc.id, fc.workspace_id, fc.call_id, fc.source_checkpoint_id,
                        fc.path_display, fc.path_key, fc.operation,
                        fc.before_exists, fc.before_blob_hash, fc.before_blake3,
                        fc.after_exists, fc.after_blob_hash, fc.after_blake3,
                        fc.phase, fc.prepared_gseq, fc.completed_gseq
                 FROM file_change fc
                 JOIN event e ON e.gseq = fc.prepared_gseq
                 WHERE fc.workspace_id = ?1
                   AND fc.phase != 'restored'
                   AND fc.checkpoint_gseq > ?2
                   AND e.stream_id IN (SELECT id FROM rewind_file_sources)
                 ORDER BY fc.prepared_gseq ASC, fc.id ASC",
            ))?;
            let mut rows = stmt.query((ws.as_str(), file_change_cut as i64, sid.as_str()))?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(FileChangeRecord {
                    id: ChangeId::new(row.get::<_, String>(0)?),
                    workspace_id: WorkspaceId::new(row.get::<_, String>(1)?),
                    call_id: row.get::<_, Option<String>>(2)?.map(CallId::new),
                    source_checkpoint_id: row.get::<_, Option<String>>(3)?.map(CheckpointId::new),
                    path_display: row.get(4)?,
                    path_key: row.get(5)?,
                    operation: row.get(6)?,
                    before_exists: row.get::<_, i64>(7)? != 0,
                    before_blob_hash: row.get(8)?,
                    before_blake3: row.get(9)?,
                    after_exists: row.get::<_, i64>(10)? != 0,
                    after_blob_hash: row.get(11)?,
                    after_blake3: row.get(12)?,
                    phase: row.get(13)?,
                    prepared_gseq: row.get::<_, i64>(14)? as u64,
                    completed_gseq: row.get::<_, Option<i64>>(15)?.map(|v| v as u64),
                });
            }
            Ok(out)
        })
        .map_err(RuntimeError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::{CompletePreparedFileChangeRequest, RecordFileChangeRequest, StoreConfig};
    use harness_types::EventId;

    #[test]
    fn a_change_counts_when_it_was_finished_and_never_after_it_was_restored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        store
            .write_with(|tx, _| {
                tx.execute_batch(
                    "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
                     INSERT INTO stream(id,kind) VALUES('s','session');
                     INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,
                                         settings_json,state,created_at_ms,updated_at_ms)
                         VALUES('s','w','t','b','m','{}','{}','{}','idle',1,1);",
                )?;
                Ok(())
            })
            .unwrap();
        let (workspace, session) = (WorkspaceId::new("w"), SessionId::new("s"));
        let record = |id: &str, phase: &str, before: Option<&[u8]>, after: Option<&[u8]>| {
            store
                .record_file_change(RecordFileChangeRequest {
                    change_id: ChangeId::new(id),
                    workspace_id: workspace.clone(),
                    session_id: session.clone(),
                    call_id: None,
                    source_checkpoint_id: None,
                    path_display: format!("{id}.rs"),
                    path_key: format!("{id}.rs"),
                    operation: if before.is_some() { "delete" } else { "create" }.into(),
                    before_bytes: before.map(<[u8]>::to_vec),
                    after_bytes: after.map(<[u8]>::to_vec),
                    unified_diff: String::new(),
                    phase: phase.into(),
                    event_id: EventId::new(format!("ev-{id}")),
                    at_ms: 1,
                })
                .unwrap()
        };

        record("finished-before", "applied", None, Some(b"a"));
        let cut = record("crossing", "prepared", None, None);
        store
            .complete_prepared_file_change(CompletePreparedFileChangeRequest {
                change_id: ChangeId::new("crossing"),
                session_id: session.clone(),
                after_bytes: Some(b"b".to_vec()),
                unified_diff: String::new(),
                event_id: EventId::new("ev-crossing-done"),
                at_ms: 2,
            })
            .unwrap();
        record("started-after", "applied", None, Some(b"c"));
        record("restored-after", "restored", Some(b"c"), None);

        let after_cut = query_file_changes_after_cut(&store, &workspace, &session, cut).unwrap();
        assert_eq!(after_cut.iter().map(|c| c.id.0.as_str()).collect::<Vec<_>>(), ["crossing", "started-after"]);
    }
}
