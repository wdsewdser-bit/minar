-- A card survives an explicit resume; the new job can be in a different parent turn.
DROP VIEW team_cards;
ALTER TABLE team_card ADD COLUMN board_run TEXT;
UPDATE team_card SET board_run=(SELECT json_extract(spec_json,'$.origin_run_id') FROM job WHERE id=job_id);
ALTER TABLE team_card ADD COLUMN acceptance TEXT;
ALTER TABLE team_card ADD COLUMN accepted_read INTEGER;
-- The current attempt generation changes on a check start or source write. A superseded exit never turns it green.
ALTER TABLE team_card ADD COLUMN check_number INTEGER NOT NULL DEFAULT 0;
ALTER TABLE team_card ADD COLUMN check_exit INTEGER;

CREATE TABLE team_artifact (
    job_id TEXT NOT NULL REFERENCES job(id) ON DELETE CASCADE,
    read_seq INTEGER NOT NULL,
    PRIMARY KEY(job_id,read_seq)
);
CREATE TABLE team_reminder (
    child TEXT NOT NULL REFERENCES team_card(child) ON DELETE CASCADE,
    gap TEXT NOT NULL,
    PRIMARY KEY(child,gap)
);

-- Questions and decisions share the existing ordered reader. producer is the card
-- they concern, not necessarily their author: a direct owner can ask or decide.
ALTER TABLE team_fact ADD COLUMN kind TEXT NOT NULL DEFAULT 'fact';
ALTER TABLE team_fact ADD COLUMN actor TEXT;
ALTER TABLE team_fact ADD COLUMN recipient TEXT;
ALTER TABLE team_fact ADD COLUMN question INTEGER REFERENCES team_fact(seq) ON DELETE CASCADE;
CREATE UNIQUE INDEX team_one_decision ON team_fact(question) WHERE question IS NOT NULL;
CREATE INDEX team_directed_update ON team_fact(recipient,seq) WHERE recipient IS NOT NULL;
-- Roots have no team_card row. One cursor per root across its boards.
CREATE TABLE team_owner_cursor (
    owner TEXT PRIMARY KEY REFERENCES session(id) ON DELETE CASCADE,
    through_seq INTEGER NOT NULL
);

CREATE VIEW team_cards AS
SELECT c.*, j.session_id AS owner, c.board_run AS team, j.state, j.rowid AS admitted,
       json_extract(s.settings_json,'$.subagent_name') AS label,
       CASE WHEN j.state='running' THEN 'running'
            WHEN j.state<>'succeeded' THEN 'needs_work'
            WHEN json_extract(c.acceptance,'$.kind')='named_test' THEN
              CASE WHEN c.check_exit=0 THEN 'accepted' ELSE 'needs_work' END
            WHEN c.accepted_read IS NOT NULL THEN 'accepted'
            ELSE 'ready_to_verify' END AS card_state
FROM team_card c JOIN job j ON j.id=c.job_id JOIN session s ON s.id=c.child;

CREATE VIEW team_inbox AS
SELECT f.seq,c.child AS recipient FROM team_card c
 JOIN team_fact f ON f.kind='fact' AND NOT f.owner_fallback
  AND f.producer=c.needs_producer AND f.contract_key=c.needs_key
UNION ALL SELECT seq,recipient FROM team_fact WHERE recipient IS NOT NULL;
