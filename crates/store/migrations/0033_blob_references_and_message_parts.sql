-- Reverse lookups for is_blob_referenced and SQLite's FK checks on blob deletion.
-- event_blob(blob_hash) is already indexed by 0001.
CREATE INDEX ref_attachment_blob_hash ON attachment(blob_hash) WHERE blob_hash IS NOT NULL;
CREATE INDEX ref_artifact_body_hash ON artifact(body_hash) WHERE body_hash IS NOT NULL;
CREATE INDEX ref_message_body_hash ON message(body_hash) WHERE body_hash IS NOT NULL;
CREATE INDEX ref_message_canonical_bytes_hash ON message(canonical_bytes_hash) WHERE canonical_bytes_hash IS NOT NULL;
CREATE INDEX ref_checkpoint_context_spec_hash ON checkpoint(context_spec_hash) WHERE context_spec_hash IS NOT NULL;
CREATE INDEX ref_checkpoint_blob_blob_hash ON checkpoint_blob(blob_hash) WHERE blob_hash IS NOT NULL;
CREATE INDEX ref_backend_checkpoint_binding_hash ON backend_checkpoint(binding_hash) WHERE binding_hash IS NOT NULL;
CREATE INDEX ref_inbox_content_hash ON inbox(content_hash) WHERE content_hash IS NOT NULL;
CREATE INDEX ref_tool_call_args_hash ON tool_call(args_hash) WHERE args_hash IS NOT NULL;
CREATE INDEX ref_tool_call_result_hash ON tool_call(result_hash) WHERE result_hash IS NOT NULL;
CREATE INDEX ref_file_change_before_blob_hash ON file_change(before_blob_hash) WHERE before_blob_hash IS NOT NULL;
CREATE INDEX ref_file_change_after_blob_hash ON file_change(after_blob_hash) WHERE after_blob_hash IS NOT NULL;
CREATE INDEX ref_projection_checkpoint_state_hash ON projection_checkpoint(state_hash) WHERE state_hash IS NOT NULL;
CREATE INDEX ref_evidence_handle_blob_hash ON evidence_handle(blob_hash) WHERE blob_hash IS NOT NULL;
CREATE INDEX ref_file_workset_current_blob_hash ON file_workset(current_blob_hash) WHERE current_blob_hash IS NOT NULL;

-- One pass over event, parsing only these two kinds. Include seq for ordered playback.
CREATE INDEX event_project_message ON event(stream_id, type, json_extract(payload_json,'$.message_id'), seq)
    WHERE type='message.part' OR type='input.enqueued';
