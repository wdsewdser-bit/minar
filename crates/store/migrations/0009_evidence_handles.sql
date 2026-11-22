-- P1a: session-scoped opaque evidence handles and read-back metering
CREATE TABLE evidence_handle (
  handle TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  blob_hash TEXT NOT NULL,
  captured_bytes INTEGER NOT NULL,
  stdout_truncated INTEGER NOT NULL DEFAULT 0,
  stderr_truncated INTEGER NOT NULL DEFAULT 0,
  stdout_lossy INTEGER NOT NULL DEFAULT 0,
  stderr_lossy INTEGER NOT NULL DEFAULT 0,
  streams_merged_not_interleaved INTEGER NOT NULL DEFAULT 0,
  source_tool TEXT NOT NULL DEFAULT 'bash',
  read_bytes INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL
);
CREATE INDEX evidence_handle_session_idx ON evidence_handle(session_id, created_at_ms);

CREATE TABLE evidence_read_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  handle TEXT NOT NULL,
  caller TEXT NOT NULL,
  anchor TEXT NOT NULL,
  slice_start INTEGER NOT NULL,
  slice_end INTEGER NOT NULL,
  bytes_read INTEGER NOT NULL,
  created_at_ms INTEGER NOT NULL
);
CREATE INDEX evidence_read_log_session_idx ON evidence_read_log(session_id, created_at_ms);
