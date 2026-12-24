// Node 24+. Read the deployed instance's live SQLite store, including committed WAL.

import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";

const [home] = process.argv.slice(2);
if (!home) throw new Error("Expected harness home");

const db = new DatabaseSync(join(home, "data", "database.sqlite"), { readOnly: true, timeout: 250 });
try {
  // One statement gives every count the same SQLite snapshot. Match startup
  // recovery's admission rules rather than treating all historic inputs as pending.
  const counts = db
    .prepare(`
    SELECT
      (SELECT count(*) FROM run r JOIN session s ON s.id=r.session_id
       WHERE s.parent_session_id IS NULL AND r.state IN ('starting','running','gated','stopping')) AS parent_runs,
      (SELECT count(*) FROM run r JOIN session s ON s.id=r.session_id
       WHERE s.parent_session_id IS NOT NULL AND r.state IN ('starting','running','gated','stopping')) AS child_runs,
      (SELECT count(*) FROM job j WHERE j.state='running') AS background_jobs,
      (SELECT count(*) FROM session s CROSS JOIN event e
       WHERE e.stream_id=s.id AND e.type='input.enqueued' AND s.state<>'deleted' AND json_extract(e.payload_json,'$.admission_version')=1
         AND NOT EXISTS (SELECT 1 FROM event d WHERE d.stream_id=e.stream_id AND d.seq>e.seq
           AND d.type IN ('input.dispatching','input.delivered','input.uncertain','input.cancelled','run.started')
           AND CASE WHEN d.type='run.started'
             THEN EXISTS (SELECT 1 FROM json_each(d.payload_json,'$.input_ids') j
               WHERE j.value=json_extract(e.payload_json,'$.input_id'))
             ELSE json_extract(d.payload_json,'$.input_id')=json_extract(e.payload_json,'$.input_id')
           END)
      ) AS pending_inputs
  `)
    .get();
  // Name who blocks: a diagnostic only, so a schema without these columns must not fail the probe.
  let blockers = [];
  try {
    blockers = db
      .prepare(`SELECT j.session_id, j.id, j.kind FROM job j WHERE j.state='running' ORDER BY j.id LIMIT 5`)
      .all()
      .map((r) => ({ session_id: r.session_id, job_id: r.id, kind: r.kind }));
  } catch {
    /* diagnostic only */
  }
  console.log(JSON.stringify({ ...counts, blockers }));
} finally {
  db.close();
}
