-- Bind to the lead's current attempt. A retry of an unfinished lead carries its residents forward.
ALTER TABLE team_card ADD COLUMN resident_owner_job TEXT;
CREATE VIEW team_residents AS
SELECT c.child,
  CASE WHEN lead.job_id IS NOT NULL AND lead.state NOT IN ('succeeded','cancelled')
       THEN CASE WHEN EXISTS(SELECT 1 FROM quota_wait w
                    WHERE w.session_id=c.child AND w.rejected=1 AND w.reset_at_ms>unixepoch()*1000)
                 OR (j.state<>'running' AND EXISTS(SELECT 1 FROM quota_notice n
                    WHERE n.session_id=c.child AND n.window='five_hour' AND n.reset_at_ms>unixepoch()*1000))
                 THEN 'quota_paused'
                 WHEN j.state='running' THEN 'running' ELSE 'standby' END
       ELSE 'released' END AS phase
FROM team_card c JOIN job j ON j.id=c.job_id
LEFT JOIN team_cards lead ON lead.job_id=c.resident_owner_job
WHERE c.kind='resident';
