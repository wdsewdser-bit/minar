// Whether a deploy has to save the database before it stops the service.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { promisify } from "node:util";
import { functionsOf, powerShellOutput, quote, scripts } from "./test/powershell.mjs";
import { tempFolder } from "./test/resources.mjs";

/** A database that has seen these migrations. A writer stays open, as in a running service. */
function database(t, file, versions) {
  const db = new DatabaseSync(file);
  t.after(() => db.close());
  db.exec("PRAGMA journal_mode=WAL; CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT)");
  for (const version of versions) db.exec(`INSERT INTO schema_migration VALUES (${version}, 'x')`);
}

/** A release with these migrations. Returns its folder. */
function release(...versions) {
  const root = tempFolder("minar backup-");
  const folder = join(root, "crates", "store", "migrations");
  mkdirSync(folder, { recursive: true });
  for (const version of versions) writeFileSync(join(folder, `000${version}_name.sql`), "SELECT 1;");
  return root;
}

test("the pending migrations are those of the release that the database has not seen; without an answer it fails", async (t) => {
  const root = tempFolder("minar backup-");
  const [live, bare] = [join(root, "live.sqlite"), join(root, "bare.sqlite")];
  database(t, live, [1, 2]);
  new DatabaseSync(bare).close();
  const migrations = (...versions) => join(release(...versions), "crates", "store", "migrations");
  await Promise.all(
    [
      [live, migrations(1, 2, 3, 4), 0, { pending: [3, 4], applied: 2, available: 4, ledger: true }],
      [live, migrations(1, 2), 0, { pending: [], applied: 2, available: 2, ledger: true }],
      [bare, migrations(1), 0, { pending: [1], applied: 0, available: 1, ledger: false }],
      [live, join(root, "none"), 1, /migrations directory not found/],
      [live, migrations(), 1, /no migration files found/],
      [join(root, "none.sqlite"), migrations(1), 1, /unable to open database/],
    ].map(async ([file, folder, code, expected]) => {
      const run = promisify(execFile)(process.execPath, [join(scripts, "deploy-pending-migrations.mjs"), file, folder]);
      const result = await run.catch((error) => error);
      const answer = JSON.parse(result.stdout);
      assert.equal(result.code ?? 0, code, result.stdout);
      if (code) assert.match(answer.error, expected);
      else assert.deepEqual(answer, expected);
    }),
  );
});

test("a deploy saves the database when it may run migrations, unless the user says no", {
  skip: process.platform !== "win32",
}, async (t) => {
  const [home, unused] = [tempFolder("minar backup-"), tempFolder("minar backup-")];
  mkdirSync(join(home, "data"));
  database(t, join(home, "data", "database.sqlite"), [1, 2]);
  const cases = [
    [unused, release(1), "$false", "False False", /No live database\.sqlite yet/],
    [home, release(1, 2), "$false", "False False", /No new migrations to run/],
    [home, release(1, 2, 3), "$false", "True True", /1 migration\(s\) not yet applied to the live database: 3/],
    [home, release(1, 2, 3), "$true", "False True", /WARNING: -SkipBackup given although a backup is needed/],
    [home, release(1, 2), "$true", "False False", /Pre-stop database backup skipped/],
    [home, unused, "$false", "True True", /WARNING: cannot determine pending migrations/],
  ];
  const out = await powerShellOutput(`${functionsOf("deploy.ps1", ["PlanPreStopBackup"])}
    function Log($Message) { Write-Host $Message }
    ${cases
      .map(
        ([folder, target, skipped]) => `
    $HarnessHome = ${quote(folder)}; $SkipBackup = ${skipped}; $MigrationsPending = $null
    $needed = PlanPreStopBackup ([pscustomobject]@{working_dir = ${quote(target)}})
    Write-Host "=> $needed $MigrationsPending"`,
      )
      .join("\n")}`);
  const results = out.split(/=> (\w+ \w+)\r?\n/);
  cases.forEach(([, , , expected, says], index) => {
    assert.match(results[2 * index], says);
    assert.equal(results[2 * index + 1], expected, results[2 * index]);
  });
});
