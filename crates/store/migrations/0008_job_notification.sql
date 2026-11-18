CREATE TABLE IF NOT EXISTS job_notification (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  payload TEXT NOT NULL CHECK(json_valid(payload)),
  created_at INTEGER NOT NULL,
  delivered_at INTEGER
);
CREATE INDEX IF NOT EXISTS job_notification_pending
  ON job_notification(session_id, created_at)
  WHERE delivered_at IS NULL;
