-- A root can receive a system quota notice before its first card. Keep it
-- in the same ordered inbox without inventing a producer or a team board.
DROP VIEW team_inbox;
CREATE TABLE team_fact_with_system_notice (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    producer TEXT REFERENCES team_card(child) ON DELETE CASCADE,
    contract_key TEXT,
    body TEXT NOT NULL,
    evidence_seq INTEGER,
    owner_fallback INTEGER NOT NULL,
    kind TEXT NOT NULL DEFAULT 'fact',
    actor TEXT,
    recipient TEXT,
    question INTEGER REFERENCES team_fact_with_system_notice(seq) ON DELETE CASCADE,
    CHECK (producer IS NOT NULL OR (kind='quota_notice' AND recipient IS NOT NULL))
);
INSERT INTO team_fact_with_system_notice SELECT * FROM team_fact;
-- An acknowledged notice may already have been deleted with its card.
-- A new notice must not reuse a sequence below an existing reader cursor.
UPDATE sqlite_sequence SET seq=max(seq,COALESCE((SELECT seq FROM sqlite_sequence WHERE name='team_fact'),0))
WHERE name='team_fact_with_system_notice';
DROP TABLE team_fact;
ALTER TABLE team_fact_with_system_notice RENAME TO team_fact;
CREATE INDEX team_fact_producer ON team_fact(producer, contract_key, seq);
CREATE UNIQUE INDEX team_one_decision ON team_fact(question) WHERE question IS NOT NULL;
CREATE INDEX team_directed_update ON team_fact(recipient,seq) WHERE recipient IS NOT NULL;
CREATE VIEW team_inbox AS
SELECT f.seq,c.child AS recipient FROM team_card c
 JOIN team_fact f ON f.kind='fact' AND NOT f.owner_fallback
  AND f.producer=c.needs_producer AND f.contract_key=c.needs_key
UNION ALL SELECT seq,recipient FROM team_fact WHERE recipient IS NOT NULL;
