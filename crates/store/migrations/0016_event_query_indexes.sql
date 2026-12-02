-- Accelerate per-stream type/seq scans (context.usage, subagents) and finalized message checks in live/cut.
CREATE INDEX IF NOT EXISTS event_stream_type_seq ON event(stream_id, type, seq);
CREATE INDEX IF NOT EXISTS event_finalized_msg ON event(stream_id, json_extract(payload_json, '$.message_id'), gseq)
    WHERE type = 'message.finalized';
