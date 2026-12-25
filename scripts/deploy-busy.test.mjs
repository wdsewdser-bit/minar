import assert from "node:assert/strict";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { functionsOf, load, powerShellOutput, quote, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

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
  const home = tempDir("busy home");
  mkdirSync(join(home, "data"));
  const db = new DatabaseSync(join(home, "data", "database.sqlite"));
  t.after(() => db.close());
  db.exec(`
    PRAGMA journal_mode=WAL;
    CREATE TABLE session(id TEXT PRIMARY KEY, parent_session_id TEXT, state TEXT);
    CREATE TABLE run(session_id TEXT, state TEXT);
    CREATE TABLE job(kind TEXT, state TEXT);
    CREATE TABLE event(stream_id TEXT, seq INTEGER, type TEXT, payload_json TEXT);
    INSERT INTO job VALUES ('subagent','running');
  `);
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
