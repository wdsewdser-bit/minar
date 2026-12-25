import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { functionsOf, load, powerShellOutput, quote, scripts, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const probe = join(scripts, "deploy-busy.mjs");
const empty = { parent_runs: 0, child_runs: 0, background_jobs: 0, pending_inputs: 0 };

function fixture(t, { schema = true } = {}) {
  const home = tempDir("busy test");
  mkdirSync(join(home, "data"));
  const path = join(home, "data", "database.sqlite");
  const db = new DatabaseSync(path);
  t.after(() => db.close());
  if (schema)
    db.exec(`
    PRAGMA journal_mode=WAL;
    CREATE TABLE session(id TEXT PRIMARY KEY, parent_session_id TEXT, state TEXT);
    CREATE TABLE run(session_id TEXT, state TEXT);
    CREATE TABLE job(kind TEXT, state TEXT);
    CREATE TABLE event(stream_id TEXT, seq INTEGER, type TEXT, payload_json TEXT);
    CREATE INDEX event_stream_type_seq ON event(stream_id, type, seq);
    INSERT INTO session VALUES ('parent',NULL,'idle'),('child','parent','idle'),('deleted',NULL,'deleted');
  `);
  return { home, path, db };
}
const runProbe = (home) => spawnSync(process.execPath, [probe, home], { encoding: "utf8", timeout: 60_000 });
function counts(home) {
  const p = runProbe(home);
  assert.ifError(p.error);
  assert.equal(p.status, 0, p.stderr);
  const { blockers, ...rest } = JSON.parse(p.stdout);
  assert.ok(Array.isArray(blockers));
  return rest;
}

test("probe counts active parent/child runs and running jobs from the live WAL", (t) => {
  const { home, db, path } = fixture(t);
  assert.deepEqual(counts(home), empty);
  db.exec(`
    INSERT INTO run VALUES ('parent','starting'),('parent','gated'),('parent','succeeded'),
      ('child','running'),('child','stopping'),('child','cancelled');
    INSERT INTO job VALUES ('subagent','running'),('subagent','failed'),('subagent','uncertain'),('exec','failed');
  `);
  assert.ok(existsSync(path + "-wal"));
  assert.deepEqual(counts(home), { ...empty, parent_runs: 2, child_runs: 2, background_jobs: 1 });
});

for (const kind of ["exec", "run_code"]) {
  test(`a running ${kind} job alone makes the instance busy`, (t) => {
    const { home, db } = fixture(t);
    db.prepare("INSERT INTO job VALUES (?, 'running')").run(kind);
    assert.deepEqual(counts(home), { ...empty, background_jobs: 1 });
  });
}

test("probe counts only accepted user input without a subsequent dispatch, start or terminal event", (t) => {
  const { home, db } = fixture(t);
  const insert = db.prepare("INSERT INTO event VALUES (?, ?, ?, ?)");
  const add = (sid, seq, type, data) => insert.run(sid, seq, type, JSON.stringify(data));
  const enqueue = (id, sid = "parent", extra = { admission_version: 1 }) =>
    add(sid, 10, "input.enqueued", { input_id: id, ...extra });
  enqueue("pending");
  enqueue("same-id-other-stream");
  add("child", 11, "input.dispatching", { input_id: "same-id-other-stream" });
  enqueue("only-earlier-event");
  add("parent", 9, "input.dispatching", { input_id: "only-earlier-event" });
  enqueue("legacy", "parent", {});
  enqueue("deleted-input", "deleted");
  for (const type of ["input.dispatching", "input.delivered", "input.uncertain", "input.cancelled", "run.started"]) {
    enqueue(type);
    add("parent", 11, type, type === "run.started" ? { input_ids: [type] } : { input_id: type });
  }
  assert.deepEqual(counts(home), { ...empty, pending_inputs: 3 });
});

test("probe fails on missing DB or missing tables, without creating a database", (t) => {
  const { home } = fixture(t, { schema: false });
  const missing = join(home, "different-instance");
  for (const target of [missing, home]) {
    const p = runProbe(target);
    assert.ifError(p.error);
    assert.notEqual(p.status, 0);
    assert.equal(p.stdout, "");
  }
  assert.equal(existsSync(missing), false);
});

const setup = `
  ${functionsOf("deploy.ps1", ["Wait-DeployIdle", "InspectCurrent", "RecordedKeeper", "StopWhenIdle"])}
  $Force=$false; $Backup=$null; $Stopped=$false; $IdleWaitSeconds=2; $Target='new'; $script:reads=0; $script:kills=0
  function Log($Message) {}
  function PlanPreStopBackup($Desc) { $true }
  function BackupDatabase { 'backup' }
  function PrepareRecoveryPoint($Snapshot) {}
  function StopOwned($Owner) { $script:kills++ }
  function Counts($n) { [pscustomobject]@{ parent_runs=0; child_runs=0; background_jobs=$n; pending_inputs=0 } }
`;

test("deploy waits for work to finish, then checks again before calling StopOwned", windowsOnly, async () => {
  await powerShellOutput(`
    ${setup}
    function Read-DeployBusy($TimeoutMs) { $script:reads++; Counts ([int]($script:reads -eq 1)) }
    StopWhenIdle 'owner' $null $null
    if ($script:reads -ne 3 -or $script:kills -ne 1) { throw 'Expected two probes before backup and a recheck before stop' }
    if ($Backup -ne 'backup' -or !$Stopped) { throw 'A later failure must find the backup and start the rollback' }
  `);
});

test("deploy does not stop on timeout, activity during backup, or probe error", windowsOnly, async () => {
  for (const [behavior, message, backup] of [
    ["$IdleWaitSeconds=1; function Read-DeployBusy($ms) { Counts 1 }", "Active work", "$null"],
    [
      "function Read-DeployBusy($ms) { $script:reads++; Counts ([int]($script:reads -gt 1)) }",
      "Active work",
      "'backup'",
    ],
    [
      "function Read-DeployBusy($ms) { $script:reads++; if ($script:reads -gt 1) { throw 'Probe unreadable' }; Counts 0 }",
      "Probe unreadable",
      "'backup'",
    ],
  ]) {
    await powerShellOutput(`
      ${setup}
      ${behavior}
      try {
        StopWhenIdle 'owner' $null $null
        throw 'Expected failure'
      } catch {
        if ($_.Exception.Message -notlike '*${message}*') { throw }
      }
      if ($script:kills -ne 0 -or $Stopped) { throw 'A refusal must not stop or enter rollback' }
      if ($Backup -ne ${backup}) { throw "Unexpected backup: $Backup" }
    `);
  }
});

test("deploy does not stop a brain that was replaced during the backup", windowsOnly, async () => {
  await powerShellOutput(`
    ${setup}
    function Read-DeployBusy($ms) { Counts 0 }
    function Brain($ticks) { [pscustomobject]@{ id=7; brain_id=8; brain_ticks=$ticks; descriptor=[pscustomobject]@{ commit='old' } } }
    function InspectCurrent($State) { Brain 2 }
    try { StopWhenIdle (Brain 1) 'keeper' $null; throw 'Expected failure' }
    catch { if ($_.Exception.Message -notlike '*changed during backup*') { throw } }
    if ($script:kills -ne 0 -or $Stopped) { throw 'A refusal must not stop or enter rollback' }
    StopWhenIdle (Brain 2) 'keeper' $null
    if ($script:kills -ne 1) { throw 'The same brain must be stopped' }
  `);
});

test("Force bypasses both busy reads but does not bypass instance verification", windowsOnly, async () => {
  await powerShellOutput(`
    ${setup}
    $Force=$true; $Port=18899
    function Read-DeployBusy($ms) { throw 'Forced deploy must not probe' }
    function Get-HarnessListenerIds($p) { @(101,102) }
    try { InspectCurrent $null; throw 'Expected owner verification failure' }
    catch { if ($_.Exception.Message -notlike '*multiple owners*') { throw } }
    if ($script:kills -ne 0) { throw 'Unknown listener stopped' }
    StopWhenIdle 'owner' $null $null
    if ($script:kills -ne 1) { throw 'Verified listener must still be stopped normally' }
  `);
});

test("PowerShell reads the real probe with a spaced home path and rejects an unreadable DB", windowsOnly, async (t) => {
  const { home, db } = fixture(t);
  db.exec("INSERT INTO job VALUES ('subagent','running')");
  await powerShellOutput(`
    ${load("deploy/lib/common.ps1")}
    ${functionsOf("deploy.ps1", ["Read-DeployBusy"])}
    $HarnessHome=${quote(home)}
    $counts=Read-DeployBusy 30000
    if ($counts.background_jobs -ne 1) { throw 'Real probe did not report the running job' }
    $HarnessHome=Join-Path $HarnessHome 'does-not-exist'
    try { Read-DeployBusy 30000; throw 'Expected probe refusal' }
    catch { if ($_.Exception.Message -notlike '*deployment postponed*') { throw } }
  `);
});

test("probe names the sessions and jobs that block, at most five", (t) => {
  const { home, db } = fixture(t);
  db.exec(`DROP TABLE job; CREATE TABLE job(id TEXT, session_id TEXT, kind TEXT, state TEXT);`);
  for (let i = 0; i < 7; i++) db.prepare("INSERT INTO job VALUES (?, 'parent', 'run_code', 'running')").run("job" + i);
  db.exec("INSERT INTO job VALUES ('done','parent','exec','succeeded')");
  const p = runProbe(home);
  assert.equal(p.status, 0, p.stderr);
  const out = JSON.parse(p.stdout);
  assert.equal(out.background_jobs, 7);
  assert.deepEqual(
    out.blockers.map((b) => b.job_id),
    ["job0", "job1", "job2", "job3", "job4"],
  );
  assert.deepEqual(out.blockers[0], { session_id: "parent", job_id: "job0", kind: "run_code" });
});

test("a postponed deployment names the jobs that block it", windowsOnly, async () => {
  const out = await powerShellOutput(`
    ${functionsOf("deploy.ps1", ["Wait-DeployIdle"])}
    $Force = $false
    function Read-DeployBusy {
      '{"parent_runs":0,"child_runs":0,"background_jobs":3,"pending_inputs":0,
        "blockers":[{"session_id":"parent","job_id":"job0","kind":"run_code"}]}' | ConvertFrom-Json
    }
    try { Wait-DeployIdle 'owner' 0; throw 'not postponed' } catch { Write-Output $_.Exception.Message }
  `);
  assert.match(out, /background jobs=3/);
  assert.match(out, /blocking jobs: session_id=parent job_id=job0 kind=run_code; \+2 more/);
  assert.match(out, /deployment postponed/);
});
