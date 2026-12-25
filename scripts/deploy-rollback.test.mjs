// Isolated SQLite files, the real deploy.ps1 recovery catch, mocked processes.
// No listener, deployment, executable copies, credentials, or production home.
import assert from "node:assert/strict";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { backup, DatabaseSync } from "node:sqlite";
import test from "node:test";
import { functionsOf, parse, powerShellOutput, quote, repo, runPowerShell, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

/** Defines functions of deploy.ps1. Its syntax tree stays in `$ast`, for the steps that are not functions. */
const withDeploy = (...functions) =>
  `$Repo = ${quote(repo)}\n${parse("deploy.ps1")}\n${functionsOf("deploy.ps1", functions)}`;

/** Mocks of the steps that start and record a release. Each one prints its name. */
const steps = (smoke) => `
  function Log($Message) {}
  function StartRelease($Desc,[switch]$AsManaged) { Write-Host "start:$($Desc.release)"; $Desc.release }
  function WaitReleaseHealth($Started,$Desc) { Write-Host "health:$Started"; $Started }
  function Smoke($Running,$Release) { Write-Host "smoke:$Running"; ${smoke} }
  function StopOwned($Owner) { Write-Host "stop:$Owner" }
  function InstallCli($Desc) { Write-Host "install:$($Desc.release)" }
  function SaveDeployment($Current,$Previous,$Running) { Write-Host "save:$($Current.release)" }
  function AssertAutoRollbackSchema($Snapshot) {}
  function CompleteRecoveryPoint($Snapshot) {}
  function PruneDeploymentCopies {}
  function WriteHistory($Result,$Reason) { Write-Host "history:$Result" }
  $Target=[pscustomobject]@{release='new'}; $Previous=[pscustomobject]@{release='old'}; $NextPrevious=$Previous
  $RecoveryPrevious=$null; $NewProcess=$null; $Backup=$null; $wasManaged=$false; $HarnessHome='home'
  $SwitchTimer=[Diagnostics.Stopwatch]::StartNew()
`;
const printed = (out) => out.trim().split(/\s+/);

test("a new release is installed and recorded only after its smoke test", windowsOnly, async () => {
  const start = (smoke) =>
    powerShellOutput(`
      ${withDeploy("StartTarget")}
      ${steps(smoke)}
      try { StartTarget 'owner' $false } catch { Write-Host "failed:$($_.Exception.Message)" }
      Write-Host "process:$NewProcess"
    `);
  assert.deepEqual(printed(await start("")), [
    "start:new",
    "health:new",
    "smoke:new",
    "install:new",
    "save:new",
    "process:new",
  ]);
  // The automatic rollback has to know the process that it stops.
  assert.deepEqual(printed(await start("throw 'smoke'")), [
    "start:new",
    "health:new",
    "smoke:new",
    "failed:smoke",
    "process:new",
  ]);
});

test("the previous release is installed and recorded only after its smoke test", windowsOnly, async () => {
  const restore = (smoke) =>
    powerShellOutput(`
      ${withDeploy("RestorePrevious")}
      ${steps(smoke)}
      $NewProcess='new'
      RestorePrevious 'reason'
    `);
  const started = ["stop:new", "start:old", "health:old", "smoke:old"];
  assert.deepEqual(printed(await restore("")), [...started, "install:old", "save:old", "history:auto-rollback-ok"]);
  assert.deepEqual(printed(await restore("throw 'smoke'")), [...started, "stop:old", "history:auto-rollback-failed"]);
});

for (const change of ["none", "new migration", "same version, changed checksum"]) {
  test("failed cold deploy after a user write: " + change, windowsOnly, async (t) => {
    const dir = tempDir("cold rollback");
    const home = join(dir, "home"),
      data = join(home, "data"),
      snapshot = join(dir, "backup");
    const before = join(snapshot, "pre-stop", "data", "database.sqlite");
    mkdirSync(data, { recursive: true });
    mkdirSync(dirname(before), { recursive: true });
    const db = new DatabaseSync(join(data, "database.sqlite"));
    t.after(() => db.close());
    db.exec(
      "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT); INSERT INTO schema_migration VALUES (1, 'original'); CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES('before');",
    );
    await backup(db, before);
    db.exec("INSERT INTO notes VALUES ('after snapshot');");
    if (change === "new migration") db.exec("INSERT INTO schema_migration VALUES (2,'new');");
    if (change.startsWith("same version")) db.exec("UPDATE schema_migration SET checksum='edited' WHERE version=1;");

    const { status, out } = await runPowerShell(`
      ${withDeploy("Log", "AssertAutoRollbackSchema", "RestorePrevious")}
      $HarnessHome=${quote(home)}; $Backup=${quote(snapshot)}; $Stopped=$true; $wasManaged=$false
      $DryRun=$false; $WebOnly=$false; $NewProcess='candidate'
      $Previous=[pscustomobject]@{release='old';commit=('a'*40)}; $RecoveryPrevious=$null
      function StopOwned($p){Write-Host "stop:$p"}
      function StartRelease($d,[switch]$AsManaged) { Write-Host "start:$($d.release)"; 'old' }
      function WaitReleaseHealth($p,$d){$p}
      function Smoke($p,$release){if ($release.commit -cne $Previous.commit) {throw 'missing recovery build check'}; Write-Host "smoke:$p"}
      function InstallCli($p){}; function SaveDeployment($a,$b,$c){}; function PruneDeploymentCopies(){}
      function WriteHistory($result,$reason){Write-Host "history:$result|$reason"}
      $handler=$ast.EndBlock.Statements[-1].CatchClauses[0].Extent.Text
      Invoke-Expression ("try {throw 'fixture smoke failed'} "+$handler)
    `);
    assert.equal(status, 1, out); // Deploy reports failure even when the previous release recovers.
    assert.match(out, /stop:candidate/);
    if (change === "none") {
      assert.match(out, /start:old/);
      assert.match(out, /smoke:old/);
      assert.match(out, /history:auto-rollback-ok/);
    } else {
      assert.doesNotMatch(out, /start:old|history:auto-rollback-ok/);
      assert.match(out, /history:auto-rollback-failed.*Manual recovery required.*migration ledger changed/);
      assert.ok(out.includes(snapshot), out);
    }
    // Read again from a different connection; never "restore" over user writes.
    const notes = (path) => {
      const reader = new DatabaseSync(path, { readOnly: true });
      try {
        return reader
          .prepare("SELECT body FROM notes ORDER BY rowid")
          .all()
          .map((x) => x.body);
      } finally {
        reader.close();
      }
    };
    assert.deepEqual(notes(join(data, "database.sqlite")), ["before", "after snapshot"]);
    assert.deepEqual(notes(before), ["before"]);
  });
}

test(
  "an explicit rollback target that rejects read-only preflight never reaches the cold stop",
  windowsOnly,
  async () => {
    const home = tempDir("rollback preflight");
    mkdirSync(join(home, "data"));
    writeFileSync(join(home, "data", "database.sqlite"), "fixture");
    writeFileSync(join(home, "config.json"), "{}");
    const out = await powerShellOutput(`
    ${withDeploy("PrepareRollback", "RecordedKeeper", "AssertRollbackCommit", "CheckRollbackTarget", "AssertReleaseBuild")}
    $HarnessHome=${quote(home)}; $StagedRollback=$false; $Hash='expected'
    $state=[pscustomobject]@{previous=[pscustomobject]@{commit='expected';working_dir='stage';release='stage';exe='prior'}}
    function CheckBridge($d){}; function HasKeeperProtocol($d){$true}
    function Native($exe,$argv){
      if ($exe -ne 'prior' -or ($argv -join '|') -ne ('keeper|preflight|stage|'+(Join-Path $HarnessHome 'data')+'|'+(Join-Path $HarnessHome 'config.json'))){throw 'wrong invocation'}
      Write-Host 'checked prior executable'; throw 'unsupported migration version'
    }
    try {PrepareRollback $null $null $state; Write-Host 'continued to cold deploy'} catch {Write-Host $_.Exception.Message}
  `);
    assert.match(out, /checked prior executable/);
    assert.match(out, /Rollback target refused read-only preflight/);
    assert.doesNotMatch(out, /continued to cold deploy/);
  },
);

test("retention preserves unresolved and last verified migration points across roll-forward", windowsOnly, async () => {
  const root = tempDir("recovery retention");
  const name = (n) => "backup-pre-2026120" + n + "T111111111-abcdef123456-2026120" + n + "T111111111-8787-12345678";
  const make = (path, v) => {
    mkdirSync(dirname(path), { recursive: true });
    const db = new DatabaseSync(path);
    try {
      db.exec(
        "CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT); INSERT INTO schema_migration VALUES (" +
          v +
          ", 'fixture');",
      );
    } finally {
      db.close();
    }
  };
  make(join(root, "data", "database.sqlite"), 32);
  for (const n of [1, 2, 3, 4, 5]) make(join(root, name(n), "pre-stop", "data", "database.sqlite"), n < 4 ? 31 : 32);
  await powerShellOutput(`
    ${withDeploy("Log", "PrepareRecoveryPoint", "CompleteRecoveryPoint", "Retention")}
    $HarnessHome=${quote(root)}; $BackupRoot=$HarnessHome; $ReleaseRoot=$HarnessHome; $Port=8787; $Keep=1
    $one=${quote(join(root, name(1)))}; $two=${quote(join(root, name(2)))}; $three=${quote(join(root, name(3)))}
    $four=${quote(join(root, name(4)))}; $five=${quote(join(root, name(5)))}
    PrepareRecoveryPoint $one
    foreach ($point in @($two, $three, $four)) { PrepareRecoveryPoint $point; CompleteRecoveryPoint $point }
    PrepareRecoveryPoint $five
    $actualHome=$HarnessHome; $HarnessHome=(Join-Path $actualHome 'missing')
    CompleteRecoveryPoint $five
    $HarnessHome=$actualHome
    if (!(Test-Path (Join-Path $five 'RECOVERY_REQUIRED'))) { throw 'unverifiable snapshot replaced a verified one' }
    Retention
    if (!(Test-Path (Join-Path $one 'RECOVERY_REQUIRED')) -or !(Test-Path (Join-Path $three 'PRE_MIGRATION')) -or !(Test-Path $five)) { throw 'lost protected recovery point' }
    if ((Test-Path $two) -or (Test-Path $four)) { throw 'superseded snapshots retained' }
  `);
});
