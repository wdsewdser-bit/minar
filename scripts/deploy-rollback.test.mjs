// What deploy.ps1 does about the database when a cold deploy fails and when it goes back to a release: real SQLite
// files and real functions of the script. No process is started or stopped, and nothing is installed.
import assert from "node:assert/strict";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { backup, DatabaseSync } from "node:sqlite";
import { describe, test } from "node:test";
import { functionsOf, quote, repo, runPowerShell } from "./test/powershell.mjs";
import { tempFolder } from "./test/resources.mjs";

/** Runs code that can call these functions of deploy.ps1. `$ast` is the whole script. */
const deploy = (names, code) =>
  runPowerShell(`${functionsOf("deploy.ps1", ["Log", ...names])}\n$Repo = ${quote(repo)}\n${code}`);

/** A database whose newest migration is `version`. */
function database(file, version) {
  mkdirSync(dirname(file), { recursive: true });
  const db = new DatabaseSync(file);
  db.exec("CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT)");
  db.exec(`INSERT INTO schema_migration VALUES (${version}, 'original')`);
  return db;
}

function notes(file) {
  const db = new DatabaseSync(file, { readOnly: true });
  const rows = db.prepare("SELECT body FROM notes ORDER BY rowid").all();
  db.close();
  return rows.map((row) => row.body);
}

describe("deploy.ps1 and the database", { concurrency: true, skip: process.platform !== "win32" }, () => {
  for (const [change, sql, startsAgain] of [
    ["with the same migrations", "", true],
    ["after a new migration", "INSERT INTO schema_migration VALUES (2, 'new')", false],
    ["after a migration with another checksum", "UPDATE schema_migration SET checksum = 'edited'", false],
  ])
    test(`a failed cold deploy ${startsAgain ? "starts the old release again" : "leaves the old release stopped"} ${change}`, async (t) => {
      const root = tempFolder("minar cold rollback-");
      const [home, snapshot] = [join(root, "home"), join(root, "backup")];
      const [live, before] = [
        join(home, "data", "database.sqlite"),
        join(snapshot, "pre-stop", "data", "database.sqlite"),
      ];
      const db = database(live, 1);
      t.after(() => db.close());
      db.exec("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE notes(body TEXT)");
      db.exec("INSERT INTO notes VALUES ('before')");
      mkdirSync(dirname(before), { recursive: true });
      await backup(db, before);
      db.exec(`INSERT INTO notes VALUES ('after the backup'); ${sql}`);

      const { status, out } = await deploy(
        ["AssertAutoRollbackSchema"],
        `
        $HarnessHome = ${quote(home)}; $Backup = ${quote(snapshot)}; $Stopped = $true; $wasManaged = $false
        $DryRun = $false; $WebOnly = $false; $NewProcess = 'candidate'
        $Previous = [pscustomobject]@{release = 'old'; commit = 'a' * 40}; $RecoveryPrevious = $null
        function StopOwned($p) { Write-Host "stop:$p" }
        function StartRelease($d, [switch]$AsManaged) { Write-Host "start:$($d.release)"; 'old' }
        function WaitReleaseHealth($p, $d) { $p }
        function Smoke($p, $release) { Write-Host "smoke:$p of $($release.commit)" }
        function InstallCli($p) {}; function SaveDeployment($a, $b, $c) {}; function PruneDeploymentCopies() {}
        function WriteHistory($result, $reason) { Write-Host "history:$result|$reason" }
        $handler = $ast.EndBlock.Statements[-1].CatchClauses[0].Extent.Text
        Invoke-Expression "try { throw 'the smoke check failed' } $handler"`,
      );
      assert.equal(status, 1, `the deploy has failed, whatever became of the old release:\n${out}`);
      assert.match(out, /stop:candidate/);
      if (startsAgain) {
        assert.match(out, /start:old\r?\n[\s\S]*smoke:old of a{40}\r?\n[\s\S]*history:auto-rollback-ok/);
      } else {
        assert.doesNotMatch(out, /start:old|auto-rollback-ok/);
        assert.match(out, /history:auto-rollback-failed.*Manual recovery required.*migration ledger changed/);
        assert.ok(out.includes(snapshot), out);
      }
      // What was written after the backup is never replaced by the backup.
      assert.deepEqual([notes(live), notes(before)], [["before", "after the backup"], ["before"]]);
    });

  test("without a backup the schema counts as unchanged only when no migration was pending", async () => {
    const { status, out } = await deploy(
      ["AssertAutoRollbackSchema", "CompleteRecoveryPoint"],
      `
      $HarnessHome = 'C:\\no such home'; $Previous = [pscustomobject]@{release = 'old'}
      $MigrationsPending = $false; AssertAutoRollbackSchema ''; Write-Host 'UNCHANGED'
      $MigrationsPending = $true; try { AssertAutoRollbackSchema '' } catch { Write-Host $_.Exception.Message }
      CompleteRecoveryPoint ''; Write-Host 'NOTHING TO KEEP'`,
    );
    assert.equal(status, 0, out);
    assert.match(out, /UNCHANGED\r?\nManual recovery required.*Backup: \(none taken\)\r?\nNOTHING TO KEEP/);
  });

  test("a release that refuses the database in a read-only check is no target of a rollback: nothing is stopped", async () => {
    const home = tempFolder("minar rollback preflight-");
    mkdirSync(join(home, "data"));
    writeFileSync(join(home, "data", "database.sqlite"), "");
    writeFileSync(join(home, "config.json"), "{}");
    const { status, out } = await deploy(
      ["CheckRollbackTarget", "AssertReleaseBuild"],
      `
      $HarnessHome = ${quote(home)}; $Rollback = $true; $managedOwner = $null; $Hash = 'expected'
      $state = [pscustomobject]@{previous = [pscustomobject]@{commit = 'expected'; working_dir = 'stage'; release = 'stage'; exe = 'prior'}}
      function CheckBridge($d) {}; function HasKeeperProtocol($d) { $true }
      function Native($exe, $argv) { Write-Host "$exe $($argv -join '|')"; throw 'unsupported migration version' }
      $branch = $ast.EndBlock.Statements[-1].Body.Statements | Where-Object {
        $_ -is [Management.Automation.Language.IfStatementAst] -and $_.Clauses[0].Item1.Extent.Text -eq '$Rollback'
      }
      try { Invoke-Expression $branch.Extent.Text; Write-Host 'went on to the cold deploy' } catch { Write-Host $_.Exception.Message }`,
    );
    assert.equal(status, 0, out);
    assert.ok(out.includes(`prior keeper|preflight|stage|${join(home, "data")}|${join(home, "config.json")}`), out);
    assert.match(out, /Rollback target refused read-only preflight.*unsupported migration version/);
    assert.doesNotMatch(out, /went on/);
  });

  test("backups that a recovery may need outlive the retention, and an old schema gets time to migrate", async () => {
    const home = tempFolder("minar recovery-");
    database(join(home, "data", "database.sqlite"), 32).close();
    // The schema at each backup. Migration 32 rewrites the whole database.
    const folders = [31, 31, 31, 32, 32].map((version, index) => {
      const day = `2026120${index + 1}T111111111`;
      const folder = join(home, `backup-pre-${day}-abcdef123456-${day}-8787-12345678`);
      database(join(folder, "pre-stop", "data", "database.sqlite"), version).close();
      return folder;
    });
    const { status, out } = await deploy(
      ["PrepareRecoveryPoint", "CompleteRecoveryPoint", "Retention"],
      `
      $HarnessHome = ${quote(home)}; $ReleaseRoot = $HarnessHome; $Port = 8787; $Keep = 1
      $failed, $migrated, $migratedAgain, $same, $unverified = ${folders.map(quote).join(", ")}
      $seconds = @(PrepareRecoveryPoint $failed 90 $false)
      $seconds += PrepareRecoveryPoint $migrated 110 $true; CompleteRecoveryPoint $migrated
      $seconds += PrepareRecoveryPoint $migratedAgain 90 $false; CompleteRecoveryPoint $migratedAgain
      $seconds += PrepareRecoveryPoint $same 90 $false; CompleteRecoveryPoint $same
      $seconds += PrepareRecoveryPoint $unverified 90 $false
      $HarnessHome = 'C:\\no such home'; CompleteRecoveryPoint $unverified; $HarnessHome = $ReleaseRoot
      Retention
      Write-Host "SECONDS $seconds"`,
    );
    assert.equal(status, 0, out);
    assert.match(out, /SECONDS 600 110 600 90 90/, "a limit that the user has set stays");
    const kept = folders.map((folder) =>
      ["RECOVERY_REQUIRED", "PRE_MIGRATION"]
        .filter((mark) => existsSync(join(folder, mark)))
        .concat(existsSync(folder) ? "kept" : []),
    );
    assert.deepEqual(
      kept,
      [["RECOVERY_REQUIRED", "kept"], [], ["PRE_MIGRATION", "kept"], [], ["RECOVERY_REQUIRED", "kept"]],
      out,
    );
  });
});
