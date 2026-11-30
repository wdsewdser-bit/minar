-- Watermark is captured once, before any writes by a compaction-aware server.
INSERT INTO meta(key,value_json) VALUES ('part_compaction_start',
  CAST(COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0) AS TEXT));
ALTER TABLE event ADD COLUMN part_boundaries BLOB;
ALTER TABLE event ADD COLUMN part_max_at_ms INTEGER;
CREATE TABLE part_compaction_pending (
  stream_id TEXT NOT NULL REFERENCES stream(id) ON DELETE CASCADE,
  run_id TEXT NOT NULL,
  PRIMARY KEY(stream_id,run_id)
) WITHOUT ROWID;
