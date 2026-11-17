-- Session-owned uploads. Claimed rows survive rewind; session deletion is the retention boundary.
CREATE TABLE attachment (
 id TEXT PRIMARY KEY,
 session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
 blob_hash TEXT NOT NULL REFERENCES blob(hash),
 name TEXT NOT NULL,
 media_type TEXT NOT NULL,
 bytes INTEGER NOT NULL,
 created_at_ms INTEGER NOT NULL,
 claimed INTEGER NOT NULL DEFAULT 0 CHECK(claimed IN (0,1))
);
CREATE INDEX attachment_session ON attachment(session_id);
