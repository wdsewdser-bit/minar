-- Performance indexes for foreign-key cascades, session cleanup, global event scans,
-- and session-scoped evidence handle lookups.
CREATE INDEX IF NOT EXISTS idx_session_parent_session_id ON session(parent_session_id);
CREATE INDEX IF NOT EXISTS idx_run_session_id ON run(session_id);
CREATE INDEX IF NOT EXISTS idx_file_change_call_id ON file_change(call_id);
CREATE INDEX IF NOT EXISTS idx_file_change_source_checkpoint_id ON file_change(source_checkpoint_id);
CREATE INDEX IF NOT EXISTS idx_job_parent_run_id ON job(parent_run_id);
CREATE INDEX IF NOT EXISTS idx_job_call_id ON job(call_id);
CREATE INDEX IF NOT EXISTS idx_permission_call_id ON permission(call_id);
CREATE INDEX IF NOT EXISTS idx_event_type_gseq ON event(type, gseq);
-- Keep event_finalized_msg ahead of event_stream_type_seq in SQLite's pIndex tie-break
-- order after adding idx_event_type_gseq on event.
DROP INDEX IF EXISTS event_finalized_msg;
CREATE INDEX IF NOT EXISTS event_finalized_msg
    ON event(stream_id, json_extract(payload_json, '$.message_id'), gseq)
    WHERE type = 'message.finalized';
CREATE INDEX IF NOT EXISTS idx_evidence_handle_session_source ON evidence_handle(session_id, source_tool, handle);
CREATE INDEX IF NOT EXISTS idx_evidence_handle_session_blob ON evidence_handle(session_id, blob_hash);
