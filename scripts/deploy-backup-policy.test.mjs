// On-demand, database-only deploy backup: migration detection, snapshot scope, and no-backup paths.
import assert from "node:assert/strict";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { functionsOf, powerShellOutput, quote, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

/** A database whose writer stays open until the test ends, like the one of a live server. */
function ledgerDb(t, path, versions) {
  const db = new DatabaseSync(path);
  t.after(() => db.close());
  db.exec("PRAGMA journal_mode=WAL; CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT)");
  for (const v of versions) db.exec(`INSERT INTO schema_migration VALUES (${v}, 'x')`);
  return db;
}
function migrationsDir(root, versions) {
  const dir = join(root, "migrations");
  mkdirSync(dir, { recursive: true });
  for (const v of versions) writeFileSync(join(dir, String(v).padStart(4, "0") + "_m.sql"), "SELECT 1;");
  return dir;
}

const log = 'function Log($message) { Write-Host "LOG:$message" }\n';

test("PlanPreStopBackup: backs up only for pending/unknown migrations; -SkipBackup wins", windowsOnly, async (t) => {
  const root = tempDir("plan");
  const home = join(root, "home");
  mkdirSync(join(home, "data"), { recursive: true });
  const release = join(root, "rel");
  const plan = async (skip, expect) => {
    const out = await powerShellOutput(`
      ${functionsOf("deploy.ps1", ["PlanPreStopBackup"])}
      ${log}
      $HarnessHome = ${quote(home)}; $SkipBackup = ${skip}; $MigrationsPending = $true
      'RESULT:' + (PlanPreStopBackup ([pscustomobject]@{working_dir = ${quote(release)}})) + ':' + $MigrationsPending
    `);
    assert.match(out, new RegExp("RESULT:" + expect), out);
    return out;
  };
  await plan("$false", "False:False"); // No database yet.
  ledgerDb(t, join(home, "data", "database.sqlite"), [1, 2]);
  migrationsDir(join(release, "crates", "store"), [1, 2]);
  assert.match(await plan("$false", "False:False"), /No new migrations/);
  migrationsDir(join(release, "crates", "store"), [3]);
  await plan("$false", "True:True");
  assert.match(await plan("$true", "False:True"), /WARNING: -SkipBackup/);
  rmSync(release, { recursive: true });
  assert.match(await plan("$false", "True:True"), /cannot determine pending migrations/);
});

test("AssertAutoRollbackSchema with no backup: schema unchanged passes, unknown refuses", windowsOnly, async () => {
  const check = (pending) =>
    powerShellOutput(`
      ${functionsOf("deploy.ps1", ["AssertAutoRollbackSchema"])}
      ${log}
      $HarnessHome = 'C:\\nonexistent-home'; $Repo = 'C:\\nonexistent-repo'; $Previous = [pscustomobject]@{release = 'old'}
      $MigrationsPending = ${pending}
      try { AssertAutoRollbackSchema ''; 'PASSED' } catch { $_.Exception.Message }
    `);
  assert.match(await check("$false"), /PASSED/);
  assert.match(await check("$true"), /Manual recovery required.*Backup: \(none taken\)/);
});

test("without a backup there is no recovery point to complete", windowsOnly, async () => {
  const out = await powerShellOutput(`
    ${functionsOf("deploy.ps1", ["CompleteRecoveryPoint"])}
    $HarnessHome = 'C:\\x'; $Snapshot = ''; CompleteRecoveryPoint ''; 'OK'
  `);
  assert.match(out, /OK/);
});
