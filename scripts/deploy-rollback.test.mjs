// Isolated SQLite files, the real deploy.ps1 recovery catch, mocked processes.
// No listener, deployment, executable copies, credentials, or production home.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { backup, DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

const scripts = dirname(fileURLToPath(import.meta.url));
const pwsh = process.env.PWSH || (process.platform === "win32" ? "powershell.exe" : "pwsh");
const q = (s) => "'" + s.replaceAll("'", "''") + "'";
function shell(body, functions) {
  const code = `$ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
    $Repo=${q(dirname(scripts))}; $errors=$null
    $ast=[Management.Automation.Language.Parser]::ParseFile(${q(join(scripts, "deploy.ps1"))},[ref]$null,[ref]$errors)
    if ($errors.Count) { throw $errors[0] }
    foreach ($name in @(${functions.map(q).join(",")})) {
      $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true)
      Invoke-Expression $fn.Extent.Text
    }
    ${body}`;
  const run = spawnSync(
    pwsh,
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { encoding: "utf8", windowsHide: true, timeout: 30_000 },
  );
  assert.ifError(run.error);
  return { status: run.status, out: run.stdout + run.stderr };
}

for (const change of ["none", "new migration", "same version, changed checksum"]) {
  test("failed cold deploy after a user write: " + change, async () => {
    const dir = mkdtempSync(join(tmpdir(), "minar cold rollback "));
    const home = join(dir, "home"),
      data = join(home, "data"),
      snapshot = join(dir, "backup");
    const before = join(snapshot, "pre-stop", "data", "database.sqlite");
    mkdirSync(data, { recursive: true });
    mkdirSync(dirname(before), { recursive: true });
    const db = new DatabaseSync(join(data, "database.sqlite"));
    try {
      db.exec(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT); INSERT INTO schema_migration VALUES (1, 'original'); CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES('before');",
      );
      await backup(db, before);
      db.exec("INSERT INTO notes VALUES ('after snapshot');");
      if (change === "new migration") db.exec("INSERT INTO schema_migration VALUES (2,'new');");
      if (change.startsWith("same version")) db.exec("UPDATE schema_migration SET checksum='edited' WHERE version=1;");

      const { status, out } = shell(
        `
        $HarnessHome=${q(home)}; $Backup=${q(snapshot)}; $Stopped=$true; $wasManaged=$false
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
      `,
        ["Log", "AssertAutoRollbackSchema"],
      );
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
    } finally {
      db.close();
      rmSync(dir, { recursive: true, force: true });
    }
  });
}

test("an explicit rollback target that rejects read-only preflight never reaches the cold stop", () => {
  const home = mkdtempSync(join(tmpdir(), "minar rollback preflight "));
  try {
    mkdirSync(join(home, "data"));
    writeFileSync(join(home, "data", "database.sqlite"), "fixture");
    writeFileSync(join(home, "config.json"), "{}");
    const { status, out } = shell(
      `
      $HarnessHome=${q(home)}; $Rollback=$true; $managedOwner=$null; $Hash='expected'
      $state=[pscustomobject]@{previous=[pscustomobject]@{commit='expected';working_dir='stage';release='stage';exe='prior'}}
      function CheckBridge($d){}; function HasKeeperProtocol($d){$true}
      function Native($exe,$argv){
        if ($exe -ne 'prior' -or ($argv -join '|') -ne ('keeper|preflight|stage|'+(Join-Path $HarnessHome 'data')+'|'+(Join-Path $HarnessHome 'config.json'))){throw 'wrong invocation'}
        Write-Host 'checked prior executable'; throw 'unsupported migration version'
      }
      $branch=$ast.EndBlock.Statements[-1].Body.Statements | Where-Object { $_ -is [Management.Automation.Language.IfStatementAst] -and $_.Clauses[0].Item1.Extent.Text -eq '$Rollback' }
      try {Invoke-Expression $branch.Extent.Text; Write-Host 'continued to cold deploy'} catch {Write-Host $_.Exception.Message}
    `,
      ["CheckRollbackTarget", "AssertReleaseBuild"],
    );
    assert.equal(status, 0, out);
    assert.match(out, /checked prior executable/);
    assert.match(out, /Rollback target refused read-only preflight/);
    assert.doesNotMatch(out, /continued to cold deploy/);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("cold deadline and retention preserve unresolved and last verified migration points across roll-forward", () => {
  const root = mkdtempSync(join(tmpdir(), "minar recovery retention "));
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
  try {
    make(join(root, "data", "database.sqlite"), 32);
    for (const n of [1, 2, 3, 4, 5]) make(join(root, name(n), "pre-stop", "data", "database.sqlite"), n < 4 ? 31 : 32);
    const result = shell(
      `
      $HarnessHome=${q(root)}; $ReleaseRoot=$HarnessHome; $Port=8787; $Keep=1
      $one=${q(join(root, name(1)))}; $two=${q(join(root, name(2)))}; $three=${q(join(root, name(3)))}
      $four=${q(join(root, name(4)))}; $five=${q(join(root, name(5)))}
      if ((PrepareRecoveryPoint $one 90 $false) -ne 600) { throw 'migration window not extended' }
      if ((PrepareRecoveryPoint $two 110 $true) -ne 110) { throw 'overrode explicit timeout' }
      CompleteRecoveryPoint $two
      $null=PrepareRecoveryPoint $three 90 $false; CompleteRecoveryPoint $three
      if ((PrepareRecoveryPoint $four 90 $false) -ne 90) { throw 'unexpected extension' }
      CompleteRecoveryPoint $four
      $null=PrepareRecoveryPoint $five 90 $false
      $actualHome=$HarnessHome; $HarnessHome=(Join-Path $actualHome 'missing')
      CompleteRecoveryPoint $five
      $HarnessHome=$actualHome
      if (!(Test-Path (Join-Path $five 'RECOVERY_REQUIRED'))) { throw 'unverifiable snapshot replaced a verified one' }
      Retention
      if (!(Test-Path (Join-Path $one 'RECOVERY_REQUIRED')) -or !(Test-Path (Join-Path $three 'PRE_MIGRATION')) -or !(Test-Path $five)) { throw 'lost protected recovery point' }
      if ((Test-Path $two) -or (Test-Path $four)) { throw 'superseded snapshots retained' }
    `,
      ["Log", "PrepareRecoveryPoint", "CompleteRecoveryPoint", "Retention"],
    );
    assert.equal(result.status, 0, result.out);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});
