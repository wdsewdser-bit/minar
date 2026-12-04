-- A generated chapter ID is a label, not a key: epochs/ordinals can repeat.
-- Rebuild only this projection; the migration runner wraps DDL and backfill in one transaction.
CREATE TABLE chapter_card_0020 (
  id TEXT NOT NULL,
  session_id TEXT NOT NULL REFERENCES session(id) ON DELETE RESTRICT,
  start_seq INTEGER NOT NULL,
  end_seq INTEGER NOT NULL,
  title TEXT NOT NULL,
  user_quotes_json TEXT NOT NULL CHECK(json_valid(user_quotes_json)),
  outcome_summary TEXT NOT NULL,
  token_count INTEGER NOT NULL CHECK(token_count >= 0),
  source_event_id TEXT NOT NULL REFERENCES event(event_id),
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY(session_id,start_seq,end_seq)
);
INSERT INTO chapter_card_0020 SELECT * FROM chapter_card;
ALTER TABLE chapter_card RENAME TO chapter_card_0019;
ALTER TABLE chapter_card_0020 RENAME TO chapter_card;
DROP TABLE chapter_card_0019;
CREATE INDEX part_ref_chapter_event ON chapter_card(source_event_id);
CREATE INDEX part_ref_chapter_end ON chapter_card(session_id,end_seq);
-- The PK also covers the old chapter_card_session_seq index (session_id,start_seq).

-- Generated chapter cards fit the inline blob limit. Do not guess missing content.
-- Seek per session/type using the existing index; do not scan the event table.
WITH missing AS MATERIALIZED (
    SELECT e.event_id, e.stream_id, e.seq, e.at_ms, e.payload_json AS payload,
           CASE WHEN json_valid(CAST(b.inline_data AS TEXT))
                THEN CAST(b.inline_data AS TEXT) END AS card
    FROM session s
    CROSS JOIN event e INDEXED BY event_stream_type_seq
    CROSS JOIN blob b
    WHERE e.stream_id = s.id AND e.type = 'chapter.sealed' AND e.event_version = 1
      AND b.hash = json_extract(e.payload_json, '$.card_ref.blake3') AND b.storage = 'inline'
      AND NOT EXISTS (SELECT 1 FROM chapter_card c WHERE c.source_event_id = e.event_id)
)
INSERT INTO chapter_card (
    id, session_id, start_seq, end_seq, title, user_quotes_json,
    outcome_summary, token_count, source_event_id, created_at_ms
)
SELECT json_extract(card, '$.id'), stream_id, json_extract(card, '$.start_seq'),
       json_extract(card, '$.end_seq'), json_extract(card, '$.title'),
       json_extract(card, '$.user_quotes'), json_extract(card, '$.outcome_summary'),
       json_extract(card, '$.token_count'), event_id, at_ms
FROM missing
WHERE stream_id = json_extract(payload, '$.session_id')
  AND json_type(card, '$.id') = 'text'
  AND json_extract(card, '$.id') = json_extract(payload, '$.chapter_id')
  AND json_type(card, '$.start_seq') = 'integer'
  AND json_extract(card, '$.start_seq') = json_extract(payload, '$.start_seq')
  AND json_type(card, '$.end_seq') = 'integer'
  AND json_extract(card, '$.end_seq') = json_extract(payload, '$.end_seq')
  AND json_type(card, '$.title') = 'text'
  AND json_extract(card, '$.title') = json_extract(payload, '$.title')
  AND json_type(card, '$.user_quotes') = 'array'
  AND NOT EXISTS (SELECT 1 FROM json_each(card, '$.user_quotes') WHERE type <> 'text')
  AND json_type(card, '$.outcome_summary') = 'text'
  AND json_type(card, '$.token_count') = 'integer'
  AND json_extract(card, '$.token_count') >= 0
  AND json_extract(card, '$.token_count') = json_extract(payload, '$.token_count')
ORDER BY stream_id, seq
ON CONFLICT(session_id, start_seq, end_seq) DO NOTHING;
