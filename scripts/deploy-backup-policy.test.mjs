// On-demand, database-only deploy backup: migration detection, snapshot scope, and no-backup paths.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

const scripts = dirname(fileURLToPath(import.meta.url));
const q = (s) => "'" + s.replaceAll("'", "''") + "'";
const node = (script, ...args) =>
  spawnSync(process.execPath, [join(scripts, script), ...args], {
    encoding: "utf8",
    windowsHide: true,
    timeout: 15_000,
  });
const tmp = (name) => mkdtempSync(join(tmpdir(), name));
function ledgerDb(path, versions) {
  const db = new DatabaseSync(path);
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

test("pending-migration detection: pending, none, missing ledger, unreadable", () => {
  const root = tmp("pending-");
  try {
    const dbPath = join(root, "database.sqlite");
    const db = ledgerDb(dbPath, [1, 2]); // writer stays open, like a live server
    try {
      const dir = migrationsDir(root, [1, 2, 3]);
      let run = node("deploy-pending-migrations.mjs", dbPath, dir);
      assert.equal(run.status, 0, run.stdout + run.stderr);
      assert.deepEqual(JSON.parse(run.stdout).pending, [3]);
      run = node("deploy-pending-migrations.mjs", dbPath, migrationsDir(join(root, "b"), [1, 2]));
      assert.deepEqual(JSON.parse(run.stdout).pending, []);
      run = node("deploy-pending-migrations.mjs", dbPath, join(root, "nope"));
      assert.equal(run.status, 1);
    } finally {
      db.close();
    }
    const bare = new DatabaseSync(join(root, "bare.sqlite"));
    bare.exec("CREATE TABLE t(x)");
    bare.close();
    const run = node(
      "deploy-pending-migrations.mjs",
      join(root, "bare.sqlite"),
      migrationsDir(join(root, "c"), [1, 2]),
    );
    assert.deepEqual(JSON.parse(run.stdout).pending, [1, 2]);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("--db-only snapshot copies committed WAL data and nothing else", () => {
  const root = tmp("dbonly-");
  try {
    const home = join(root, "home"),
      data = join(home, "data"),
      out = join(root, "snap");
    mkdirSync(join(data, "blobs"), { recursive: true });
    writeFileSync(join(data, "blobs", "big"), "blob");
    writeFileSync(join(home, "auth.key"), "k");
    writeFileSync(join(home, "config.json"), "{}");
    const db = ledgerDb(join(data, "database.sqlite"), [1]);
    try {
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
      assert.deepEqual(
        copy
          .prepare("SELECT b FROM notes")
          .all()
          .map((r) => r.b),
        ["committed"],
      );
      copy.close();
    } finally {
      db.close();
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

function ps(body, fns) {
  const code = `$ErrorActionPreference='Stop'; Set-StrictMode -Version Latest
    $ast=[Management.Automation.Language.Parser]::ParseFile(${q(join(scripts, "deploy.ps1"))},[ref]$null,[ref]$null)
    foreach ($name in @(${fns.map(q).join(",")})) {
      $fn=$ast.Find({param($n) $n -is [Management.Automation.Language.FunctionDefinitionAst] -and $n.Name -eq $name},$true)
      Invoke-Expression $fn.Extent.Text.Replace('$PSScriptRoot', ${q(scripts)})
    }
    function Log($m){ Write-Host "LOG:$m" }
    ${body}`;
  const run = spawnSync(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", Buffer.from(code, "utf16le").toString("base64")],
    { encoding: "utf8", windowsHide: true, timeout: 30_000 },
  );
  return { status: run.status, out: run.stdout + run.stderr };
}

test("PlanPreStopBackup: backs up only for pending/unknown migrations; -SkipBackup wins", {
  skip: process.platform !== "win32",
}, () => {
  const root = tmp("plan-");
  try {
    const home = join(root, "home");
    mkdirSync(join(home, "data"), { recursive: true });
    const rel = join(root, "rel");
    const dir = join(rel, "crates", "store", "migrations");
    const mk = (v) => migrationsDir(join(root, "tmpm"), v);
    const place = (v) => {
      rmSync(join(rel, "crates"), { recursive: true, force: true });
      mkdirSync(dirname(dir), { recursive: true });
      mkdirSync(dir);
      for (const n of v) writeFileSync(join(dir, String(n).padStart(4, "0") + "_m.sql"), "SELECT 1;");
    };
    const setup = (skip) =>
      `$HarnessHome=${q(home)}; $SkipBackup=${skip}; $Desc=[pscustomobject]@{working_dir=${q(rel)}}; $MigrationsPending=$true`;
    const run = (skip, expect) => {
      const r = ps(setup(skip) + '; "RESULT:" + (PlanPreStopBackup $Desc) + ":" + $MigrationsPending', [
        "PlanPreStopBackup",
      ]);
      assert.equal(r.status, 0, r.out);
      assert.match(r.out, new RegExp("RESULT:" + expect), r.out);
      return r.out;
    };
    run("$false", "False:False"); // no database yet
    const db = ledgerDb(join(home, "data", "database.sqlite"), [1, 2]);
    try {
      place([1, 2]);
      assert.match(run("$false", "False:False"), /No new migrations/);
      place([1, 2, 3]);
      run("$false", "True:True");
      assert.match(run("$true", "False:True"), /WARNING: -SkipBackup/);
      rmSync(dir, { recursive: true, force: true });
      assert.match(run("$false", "True:True"), /cannot determine pending migrations/);
    } finally {
      db.close();
    }
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("AssertAutoRollbackSchema with no backup: schema unchanged passes, unknown refuses", {
  skip: process.platform !== "win32",
}, () => {
  const base =
    "$HarnessHome='C:\\nonexistent-home'; $Repo='C:\\nonexistent-repo'; $Previous=[pscustomobject]@{release='old'}";
  let r = ps(base + "; $MigrationsPending=$false; AssertAutoRollbackSchema ''; 'PASSED'", ["AssertAutoRollbackSchema"]);
  assert.equal(r.status, 0, r.out);
  assert.match(r.out, /PASSED/);
  r = ps(base + "; $MigrationsPending=$true; try { AssertAutoRollbackSchema '' } catch { $_.Exception.Message }", [
    "AssertAutoRollbackSchema",
  ]);
  assert.match(r.out, /Manual recovery required.*Backup: \(none taken\)/);
  r = ps("$HarnessHome='C:\\x'; $Snapshot=''; CompleteRecoveryPoint ''; 'OK'", ["CompleteRecoveryPoint"]);
  assert.match(r.out, /OK/);
});
