import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

const probe = fileURLToPath(new URL("./deploy-busy.mjs", import.meta.url));
const deploy = readFileSync(new URL("./deploy.ps1", import.meta.url), "utf8");
const empty = { parent_runs: 0, child_runs: 0, background_jobs: 0, pending_inputs: 0 };

function fixture(t, { schema = true } = {}) {
  const home = mkdtempSync(join(tmpdir(), "minar busy test-"));
  mkdirSync(join(home, "data"));
  const path = join(home, "data", "database.sqlite");
  const db = new DatabaseSync(path);
  t.after(() => {
    db.close();
    rmSync(home, { recursive: true, force: true });
  });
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
const runProbe = (home) => spawnSync(process.execPath, [probe, home], { encoding: "utf8", timeout: 5000 });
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

const sh = process.platform === "win32" ? "powershell.exe" : "pwsh";
const hasShell = spawnSync(sh, ["-NoProfile", "-Command", "exit 0"]).status === 0;
function slice(begin, end) {
  const a = deploy.indexOf(begin),
    b = deploy.indexOf(end, a);
  assert.ok(a >= 0 && b > a, `expected deploy steps: ${begin} .. ${end}`);
  return deploy.slice(a, b);
}
const read = slice("function Read-DeployBusy(", "function Wait-DeployIdle(");
const wait = slice("function Wait-DeployIdle(", "function StopOwned(");
const preBackup = slice("    if ($owner -and $Force)", "    # ---- pre-stop backup ----");
const stop = slice("    if ($BackupNeeded) { Wait-DeployIdle $owner 0 }", "    $Started = StartRelease");
const ownerCheck = slice("function InspectCurrent(", "function FormatByteSize(");
function powershell(body) {
  const p = spawnSync(
    sh,
    [
      "-NoProfile",
      "-NonInteractive",
      "-EncodedCommand",
      Buffer.from(
        "$ErrorActionPreference='Stop'; Set-StrictMode -Version Latest\ntry {\n" +
          body +
          "\n} catch { [Console]::Error.WriteLine($_.ToString()); [Console]::Error.WriteLine($_.ScriptStackTrace); exit 1 }\nexit 0",
        "utf16le",
      ).toString("base64"),
    ],
    { encoding: "utf8", timeout: 15000, windowsHide: true },
  );
  assert.ifError(p.error);
  assert.equal(p.status, 0, p.stdout + p.stderr);
}
const setup =
  `
  $owner=$true; $managedOwner=$null; $Force=$false; $BackupNeeded=$true; $Stopped=$false; $IdleWaitSeconds=2; $script:reads=0; $script:kills=0
  function Log($Message) {}
  function StopOwned($Owner) { $script:kills++ }
  function Counts($n) { [pscustomobject]@{ parent_runs=0; child_runs=0; background_jobs=$n; pending_inputs=0 } }
` + wait;

test("deploy waits for work to finish, then checks again before calling StopOwned", { skip: !hasShell }, () => {
  powershell(
    setup +
      `
    function Read-DeployBusy($TimeoutMs) { $script:reads++; Counts ([int]($script:reads -eq 1)) }
    ${preBackup}
    ${stop}
    if ($script:reads -ne 3 -or $script:kills -ne 1) { throw 'Expected two probes before backup and a recheck before stop' }
  `,
  );
});

test("deploy does not stop on timeout, activity during backup, or probe error", { skip: !hasShell }, () => {
  for (const [checks, behavior, message] of [
    [preBackup, "$IdleWaitSeconds=1; function Read-DeployBusy($ms) { Counts 1 }", "Active work"],
    [
      preBackup + stop,
      "function Read-DeployBusy($ms) { $script:reads++; Counts ([int]($script:reads -gt 1)) }",
      "Active work",
    ],
    [
      preBackup + stop,
      "function Read-DeployBusy($ms) { $script:reads++; if ($script:reads -gt 1) { throw 'Probe unreadable' }; Counts 0 }",
      "Probe unreadable",
    ],
  ]) {
    powershell(
      setup +
        behavior +
        `
      try {
        ${checks}
        throw 'Expected failure'
      } catch {
        if ($_.Exception.Message -notlike '*${message}*') { throw }
      }
      if ($script:kills -ne 0 -or $Stopped) { throw 'A refusal must not stop or enter rollback' }
    `,
    );
  }
});

test("Force bypasses both busy reads but does not bypass instance verification", { skip: !hasShell }, () => {
  powershell(
    setup +
      ownerCheck +
      `
    $Force=$true; $Port=18899
    function Read-DeployBusy($ms) { throw 'Forced deploy must not probe' }
    function Get-HarnessListenerIds($p) { @(101,102) }
    try { InspectCurrent $null; throw 'Expected owner verification failure' }
    catch { if ($_.Exception.Message -notlike '*multiple owners*') { throw } }
    if ($script:kills -ne 0) { throw 'Unknown listener stopped' }
    ${preBackup}
    ${stop}
    if ($script:kills -ne 1) { throw 'Verified listener must still be stopped normally' }
  `,
  );
});

test("PowerShell reads the real probe with a spaced home path and rejects an unreadable DB", {
  skip: !hasShell,
}, (t) => {
  const { home, db } = fixture(t);
  db.exec("INSERT INTO job VALUES ('subagent','running')");
  const quote = (s) => "'" + s.replaceAll("'", "''") + "'";
  const quoting = readFileSync(new URL("./instance-tools.ps1", import.meta.url), "utf8").split(
    "function Test-HarnessPortInUse(",
  )[0];
  // EncodedCommand has no PSScriptRoot. Substitute only the directory variable.
  const body = read.replace("$PSScriptRoot", quote(fileURLToPath(new URL("./", import.meta.url))));
  powershell(
    quoting +
      body +
      `
    $HarnessHome=${quote(home)}
    $counts=Read-DeployBusy 3000
    if ($counts.background_jobs -ne 1) { throw 'Real probe did not report the running job' }
    $HarnessHome=Join-Path $HarnessHome 'does-not-exist'
    try { Read-DeployBusy 3000; throw 'Expected probe refusal' }
    catch { if ($_.Exception.Message -notlike '*deployment postponed*') { throw } }
  `,
  );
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
  assert.match(deploy, /blocking jobs: /);
});
