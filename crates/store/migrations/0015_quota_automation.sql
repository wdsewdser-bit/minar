-- Last notified period, and the still-pending recovery for each session/account.
CREATE TABLE quota_notice (
    session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    account TEXT NOT NULL,
    window TEXT NOT NULL,
    reset_at_ms INTEGER NOT NULL,
    PRIMARY KEY (session_id, account, window)
);

CREATE TABLE quota_wait (
    session_id TEXT NOT NULL REFERENCES session(id) ON DELETE CASCADE,
    account TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    reset_at_ms INTEGER NOT NULL,
    rejected INTEGER NOT NULL CHECK (rejected IN (0, 1)),
    PRIMARY KEY (session_id, account)
);
CREATE INDEX quota_wait_by_reset ON quota_wait(reset_at_ms);
CREATE INDEX quota_recent_user_input ON event(stream_id,at_ms)
    WHERE type='input.enqueued' AND COALESCE(json_extract(payload_json,'$.role'),'user')='user';
