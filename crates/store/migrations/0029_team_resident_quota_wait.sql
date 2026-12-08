-- An inbox notice on an idle resident does not pause it. A quota wait lasts
-- until the host consumes it (including reset grace), not SQLite's wall clock.
DROP VIEW team_residents;
CREATE VIEW team_residents AS
SELECT c.child,
  CASE WHEN lead.job_id IS NOT NULL AND lead.state<>'cancelled' AND lead.card_state<>'accepted'
       THEN CASE WHEN EXISTS(SELECT 1 FROM quota_wait w
                    WHERE w.session_id=c.child AND (w.rejected=1 OR j.state<>'running'))
                 THEN 'quota_paused'
                 WHEN j.state='running' THEN 'running' ELSE 'standby' END
       ELSE 'released' END AS phase
FROM team_card c JOIN job j ON j.id=c.job_id
LEFT JOIN team_cards lead ON lead.job_id=c.resident_owner_job
WHERE c.kind='resident';
