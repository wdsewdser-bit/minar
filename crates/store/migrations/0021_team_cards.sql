-- One fresh background child is one flat card and one SDK delivery recipient.
-- Board id, direct owner, display name, and job state already exist on job/session.
CREATE TABLE team_card (
  child TEXT PRIMARY KEY NOT NULL REFERENCES session(id) ON DELETE CASCADE,
  job_id TEXT NOT NULL UNIQUE REFERENCES job(id) ON DELETE CASCADE,
  task TEXT NOT NULL,
  needs_producer TEXT,
  needs_key TEXT,
  through_seq INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE team_fact (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  producer TEXT NOT NULL REFERENCES team_card(child) ON DELETE CASCADE,
  contract_key TEXT,
  body TEXT NOT NULL,
  evidence_seq INTEGER,
  owner_fallback INTEGER NOT NULL
);
CREATE INDEX team_fact_producer ON team_fact(producer, contract_key, seq);

CREATE VIEW team_cards AS
SELECT c.*, j.session_id AS owner, json_extract(j.spec_json,'$.origin_run_id') AS team,
       j.state, j.rowid AS admitted,
       json_extract(s.settings_json,'$.subagent_name') AS label
FROM team_card c JOIN job j ON j.id=c.job_id JOIN session s ON s.id=c.child;
