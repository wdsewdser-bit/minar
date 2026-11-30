-- Each source is probed by equality during a turn sweep. Keep the probes off
-- unindexed history scans; nullable pointer indexes only store actual pointers.
CREATE INDEX part_ref_artifact ON artifact(source_event_id);
CREATE INDEX part_ref_checkpoint_gseq ON checkpoint(through_gseq);
CREATE INDEX part_ref_checkpoint_file_cut ON checkpoint(file_change_cut);
CREATE INDEX part_ref_inbox_seq ON inbox(session_id,enqueued_seq);
CREATE INDEX part_ref_note_event ON ledger_note(source_event_id);
CREATE INDEX part_ref_note_seq ON ledger_note(session_id,evidence_seq) WHERE evidence_seq IS NOT NULL;
CREATE INDEX part_ref_chapter_event ON chapter_card(source_event_id);
CREATE INDEX part_ref_chapter_end ON chapter_card(session_id,end_seq);
CREATE INDEX part_ref_workset_seq ON file_workset(session_id,last_touched_seq);
CREATE INDEX part_ref_file_prepared ON file_change(prepared_gseq);
CREATE INDEX part_ref_file_completed ON file_change(completed_gseq) WHERE completed_gseq IS NOT NULL;
CREATE INDEX part_ref_file_attributed ON file_change(attributed_gseq) WHERE attributed_gseq IS NOT NULL;
CREATE INDEX part_ref_config ON config_entry(source_event_id) WHERE source_event_id IS NOT NULL;
CREATE INDEX part_ref_command ON command_dedupe(accepted_gseq);
CREATE INDEX part_ref_context_ack ON meta(CAST(value_json AS INTEGER)) WHERE key GLOB 'context_ack:*';
