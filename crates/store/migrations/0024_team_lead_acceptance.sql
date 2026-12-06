-- The member card can stay accepted when its session gets another background attempt.
-- A lead waits for the latest actual direct member work, not that historical accepted job.
CREATE VIEW team_member_jobs AS
SELECT m.child, owner.session_id AS owner, j.id AS job_id, j.state
FROM team_card m JOIN job owner ON owner.id=m.job_id
JOIN job j ON j.id=(
    SELECT latest.id FROM job latest
    WHERE latest.session_id=owner.session_id AND latest.kind='subagent'
      AND json_extract(latest.spec_json,'$.child_id')=m.child
      AND NOT COALESCE(json_extract(latest.spec_json,'$.rollback_cancel'),0)
    ORDER BY latest.created_at_ms DESC, latest.rowid DESC LIMIT 1
)
WHERE m.kind IN ('one_shot','resident');

CREATE VIEW team_member_pending AS
SELECT m.owner
FROM team_member_jobs m
LEFT JOIN job_notification n ON n.id='notif-subagent-'||m.job_id
    AND n.session_id=m.owner AND n.kind='job.subagent'
WHERE m.state='running' OR (n.id IS NOT NULL AND n.delivered_at IS NULL
    AND NOT COALESCE(json_extract(n.payload,'$.withdrawn'),0));

DROP VIEW team_cards;
CREATE VIEW team_cards AS
SELECT c.*, j.session_id AS owner, c.board_run AS team, j.state, j.rowid AS admitted,
       json_extract(s.settings_json,'$.subagent_name') AS label,
       CASE WHEN j.state='running' THEN 'running'
            WHEN j.state<>'succeeded' THEN 'needs_work'
            WHEN c.kind='lead' AND EXISTS(SELECT 1 FROM team_member_pending m WHERE m.owner=c.child)
              THEN 'needs_work'
            WHEN json_extract(c.acceptance,'$.kind')='named_test' THEN
              CASE WHEN c.check_exit=0 THEN 'accepted' ELSE 'needs_work' END
            WHEN c.accepted_read IS NOT NULL THEN 'accepted'
            ELSE 'ready_to_verify' END AS card_state
FROM team_card c JOIN job j ON j.id=c.job_id JOIN session s ON s.id=c.child;
