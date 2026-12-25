use super::*;

#[derive(Clone)]
pub(super) struct ResolvedTargetInfo {
    pub(super) checkpoint_id: Option<CheckpointId>,
    pub(super) through_seq: u64,
    pub(super) through_gseq: Option<u64>,
    pub(super) file_change_cut: u64,
    pub(super) workspace_id: WorkspaceId,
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

impl ReconstructedSessionContext {
    /// The first context of a session that branches off after event `through_seq`. It keeps the epoch: its prompt
    /// starts with the same bytes, which the provider may still have in its cache.
    pub fn branch_spec(&self, through_seq: u64) -> ContextSpecPayload {
        let messages = self.window_messages.clone();
        let reason = ContextActivationReason::Initial;
        build_context_spec_payload(&self.tower_state, reason, messages, None, Some(through_seq), None, None, None, None)
    }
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
