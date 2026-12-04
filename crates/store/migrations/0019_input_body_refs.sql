-- Seek by (stream_id, type) rather than scanning/parsing the entire event log.
-- Only link blobs still recorded in the DB; an already-missing blob must not prevent upgrades.
WITH inputs AS NOT MATERIALIZED (
    SELECT e.event_id, CASE WHEN json_valid(e.payload_json) THEN e.payload_json END AS payload
    FROM session s CROSS JOIN event e INDEXED BY event_stream_type_seq
    WHERE e.stream_id = s.id AND e.type = 'input.enqueued'
), refs(event_id, blob_hash, purpose) AS (
    SELECT event_id, COALESCE(json_extract(payload, '$.model_content_ref.blake3'),
                              json_extract(payload, '$.content_ref.blake3')), 'input_model_content' FROM inputs
    UNION ALL
    SELECT event_id, json_extract(payload, '$.display_content_ref.blake3'), 'input_display_content' FROM inputs
)
INSERT OR IGNORE INTO event_blob(event_id, blob_hash, purpose)
SELECT refs.event_id, b.hash, refs.purpose FROM refs JOIN blob b ON b.hash = refs.blob_hash;
