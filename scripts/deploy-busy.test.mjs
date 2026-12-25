// Whether a deploy may stop the service now: the probe that reads the database, and the steps of deploy.ps1 that ask it.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { describe, test } from "node:test";
import { functionsOf, load, powerShellOutput, quote, scripts } from "./test/powershell.mjs";
import { tempFolder } from "./test/resources.mjs";

const empty = { parent_runs: 0, child_runs: 0, background_jobs: 0, pending_inputs: 0 };

function fixture(t, { schema = true } = {}) {
  const home = tempFolder("minar busy test-");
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
const runProbe = (home) =>
  spawnSync(process.execPath, [join(scripts, "deploy-busy.mjs"), home], { encoding: "utf8", timeout: 60_000 });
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

/** The steps of the script from one text up to another. */
function steps(begin, end) {
  const source = readFileSync(join(scripts, "deploy.ps1"), "utf8");
  const from = source.indexOf(begin);
  const to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, `deploy.ps1 has no steps from ${begin} to ${end}`);
  return source.slice(from, to);
}
const beforeBackup = steps("    if ($owner -and $Force)", "    # ---- pre-stop backup ----");
const stop = steps("    if ($BackupNeeded) { Wait-DeployIdle $owner 0 }", "    $Started = StartRelease");
const setup = `${functionsOf("deploy.ps1", ["Wait-DeployIdle", "InspectCurrent"])}
  $owner = $true; $managedOwner = $null; $Force = $false; $BackupNeeded = $true; $Stopped = $false; $IdleWaitSeconds = 60
  $script:asked = 0; $script:stops = 0
  function Log($Message) {}
  function StopOwned($Owner) { $script:stops++ }
  function Jobs($count) {
    $script:asked++
    $blockers = @([pscustomobject]@{session_id = 's1'; job_id = 'j1'; kind = 'exec'})
    [pscustomobject]@{parent_runs = 0; child_runs = 0; background_jobs = $count; pending_inputs = 0; blockers = $blockers}
  }
`;

describe("deploy.ps1 stops the service", { concurrency: true, skip: process.platform !== "win32" }, () => {
  test("when the work is done, and only after another look when the backup has been made", async () => {
    const out = await powerShellOutput(`${setup}
      function Read-DeployBusy($ms) { Jobs ([int]($script:asked -eq 0)) }
      ${beforeBackup}
      ${stop}
      "asked $script:asked, stopped $script:stops"`);
    assert.equal(out.trim(), "asked 3, stopped 1");
  });

  for (const [name, code, refusal] of [
    [
      "while work goes on that does not end in time",
      `$IdleWaitSeconds = 1; function Read-DeployBusy($ms) { Jobs 3 }; ${beforeBackup}`,
      /^Active work \(.*background jobs=3.*blocking jobs: session_id=s1 job_id=j1 kind=exec; \+2 more\); deployment postponed\r?$/m,
    ],
    [
      "when work has begun during the backup",
      `function Read-DeployBusy($ms) { Jobs ([int]($script:asked -gt 0)) }; ${beforeBackup}${stop}`,
      /^Active work/m,
    ],
    [
      "when the look after the backup fails",
      `function Read-DeployBusy($ms) { if ($script:asked) { throw 'unreadable' }; Jobs 0 }; ${beforeBackup}${stop}`,
      /^unreadable/m,
    ],
  ])
    test(`never ${name}`, async () => {
      const out = await powerShellOutput(`${setup}
        try { ${code}; 'went on' } catch { $_.Exception.Message }
        "stopped $script:stops $Stopped"`);
      assert.match(out, refusal);
      assert.match(out, /^stopped 0 False\r?$/m);
    });

  test("without a look at the work when it is forced, but never one that it does not know", async () => {
    const out = await powerShellOutput(`${setup}
      $Force = $true; $Port = 1
      function Read-DeployBusy($ms) { throw 'a forced deploy does not ask' }
      function Get-HarnessListenerIds($p) { @(101, 102) }
      try { InspectCurrent $null; 'took it over' } catch { $_.Exception.Message }
      "stopped $script:stops"
      ${beforeBackup}
      ${stop}
      "stopped $script:stops"`);
    assert.match(out, /multiple owners.*\r?\nstopped 0\r?\nstopped 1/);
  });

  test("after the answer of the real probe, and not without one", async (t) => {
    const { home, db } = fixture(t);
    db.exec("INSERT INTO job VALUES ('subagent','running')");
    const out = await powerShellOutput(`${load("instance-tools.ps1")}${functionsOf("deploy.ps1", ["Read-DeployBusy"])}
      $HarnessHome = ${quote(home)}
      "jobs $((Read-DeployBusy 60000).background_jobs)"
      $HarnessHome = ${quote(join(home, "missing"))}
      try { Read-DeployBusy 60000 } catch { $_.Exception.Message }`);
    assert.match(out, /^jobs 1\r?\nCannot read live activity.*deployment postponed\r?\n$/);
  });
});
