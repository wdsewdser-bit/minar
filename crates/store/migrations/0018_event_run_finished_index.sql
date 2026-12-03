-- Find one run's terminal event directly when deciding whether a session is still running.
CREATE INDEX IF NOT EXISTS event_run_finished ON event(stream_id, run_id) WHERE type = 'run.finished';
