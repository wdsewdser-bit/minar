-- Keep directory activity independent of event insertion order, including packed parts.
CREATE INDEX IF NOT EXISTS event_stream_activity_at
    ON event(stream_id, COALESCE(part_max_at_ms, at_ms) DESC);
