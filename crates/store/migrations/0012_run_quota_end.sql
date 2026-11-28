-- Asynchronous subscription observations never advance the session revision.
CREATE TABLE run_quota_end (
    session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    run_id TEXT NOT NULL,
    sampled_at_ms INTEGER NOT NULL,
    data_json TEXT NOT NULL,
    PRIMARY KEY (session_id, run_id)
);
CREATE INDEX run_quota_end_recent ON run_quota_end(session_id, sampled_at_ms);
