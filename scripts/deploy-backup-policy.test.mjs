// On-demand, database-only deploy backup: migration detection, snapshot scope, and no-backup paths.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { functionsOf, powerShellOutput, quote, scripts, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const node = (script, ...args) =>
  spawnSync(process.execPath, [join(scripts, script), ...args], {
    encoding: "utf8",
    windowsHide: true,
    timeout: 60_000,
  });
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

test("pending-migration detection: pending, none, missing ledger, unreadable", (t) => {
  const root = tempDir("pending");
  const database = join(root, "database.sqlite");
  ledgerDb(t, database, [1, 2]);
  const pending = (path, dir) => {
    const run = node("deploy-pending-migrations.mjs", path, dir);
    assert.equal(run.status, 0, run.stdout + run.stderr);
    return JSON.parse(run.stdout).pending;
  };
  assert.deepEqual(pending(database, migrationsDir(join(root, "a"), [1, 2, 3])), [3]);
  assert.deepEqual(pending(database, migrationsDir(join(root, "b"), [1, 2])), []);
  assert.equal(node("deploy-pending-migrations.mjs", database, join(root, "nope")).status, 1);
  const bare = new DatabaseSync(join(root, "bare.sqlite"));
  bare.exec("CREATE TABLE t(x)");
  bare.close();
  assert.deepEqual(pending(join(root, "bare.sqlite"), migrationsDir(join(root, "c"), [1, 2])), [1, 2]);
});

test("--db-only snapshot copies committed WAL data and nothing else", (t) => {
  const root = tempDir("dbonly");
  const home = join(root, "home"),
    data = join(home, "data"),
    out = join(root, "snap");
  mkdirSync(join(data, "blobs"), { recursive: true });
  writeFileSync(join(data, "blobs", "big"), "blob");
  writeFileSync(join(home, "auth.key"), "k");
  writeFileSync(join(home, "config.json"), "{}");
  const db = ledgerDb(t, join(data, "database.sqlite"), [1]);
  db.exec("PRAGMA wal_autocheckpoint=0; CREATE TABLE notes(b TEXT); INSERT INTO notes VALUES ('committed')");
  const run = node("deploy-snapshot.mjs", home, out, "--db-only");
  assert.equal(run.status, 0, run.stderr);
  assert.ok(existsSync(join(out, "data", "database.sqlite")));
  for (const gone of [
    join(out, "data", "blobs"),
    join(out, "auth.key"),
    join(out, "config.json"),
    join(out, "data", "database.sqlite-wal"),
  ])
    assert.ok(!existsSync(gone), gone);
  const copy = new DatabaseSync(join(out, "data", "database.sqlite"), { readOnly: true });
  t.after(() => copy.close());
  assert.deepEqual(
    copy
      .prepare("SELECT b FROM notes")
      .all()
      .map((r) => r.b),
    ["committed"],
  );
});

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
