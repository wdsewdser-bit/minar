// deploy/db.mjs on temporary databases whose writer is open, like the one of a live server.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { scripts } from "./powershell.mjs";
import { tempDir } from "./temp-dir.mjs";

function run(...args) {
  const p = spawnSync(process.execPath, [join(scripts, "deploy/db.mjs"), ...args], {
    encoding: "utf8",
    windowsHide: true,
    timeout: 60_000,
  });
  assert.ifError(p.error);
  return p;
}
function answer(...args) {
  const p = run(...args);
  assert.equal(p.status, 0, p.stdout + p.stderr);
  return JSON.parse(p.stdout);
}

/** Creates a database and leaves its writer open until the test ends. */
function database(t, path, sql = "") {
  mkdirSync(dirname(path), { recursive: true });
  const db = new DatabaseSync(path);
  t.after(() => db.close());
  db.exec("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;" + sql);
  return db;
}
const ledger = (...rows) =>
  "CREATE TABLE schema_migration(version INTEGER PRIMARY KEY, checksum TEXT);" +
  rows.map(([version, checksum]) => `INSERT INTO schema_migration VALUES (${version}, '${checksum}');`).join("");

const idle = { parent_runs: 0, child_runs: 0, background_jobs: 0, pending_inputs: 0 };

function busyHome(t, { schema = true } = {}) {
  const home = tempDir("busy test");
  const path = join(home, "data", "database.sqlite");
  const db = database(
    t,
    path,
    schema
      ? `
    CREATE TABLE session(id TEXT PRIMARY KEY, parent_session_id TEXT, state TEXT);
    CREATE TABLE run(session_id TEXT, state TEXT);
    CREATE TABLE job(kind TEXT, state TEXT);
    CREATE TABLE event(stream_id TEXT, seq INTEGER, type TEXT, payload_json TEXT);
    CREATE INDEX event_stream_type_seq ON event(stream_id, type, seq);
    INSERT INTO session VALUES ('parent',NULL,'idle'),('child','parent','idle'),('deleted',NULL,'deleted');
  `
      : "",
  );
  return { home, path, db };
}
function counts(home) {
  const { blockers, ...rest } = answer("busy", home);
  assert.ok(Array.isArray(blockers));
  return rest;
}

test("busy counts active parent/child runs and running jobs from the live WAL", (t) => {
  const { home, db, path } = busyHome(t);
  assert.deepEqual(counts(home), idle);
  db.exec(`
    INSERT INTO run VALUES ('parent','starting'),('parent','gated'),('parent','succeeded'),
      ('child','running'),('child','stopping'),('child','cancelled');
    INSERT INTO job VALUES ('subagent','running'),('subagent','failed'),('subagent','uncertain'),('exec','failed');
  `);
  assert.ok(existsSync(path + "-wal"));
  assert.deepEqual(counts(home), { ...idle, parent_runs: 2, child_runs: 2, background_jobs: 1 });
});

for (const kind of ["exec", "run_code"]) {
  test(`a running ${kind} job alone makes the instance busy`, (t) => {
    const { home, db } = busyHome(t);
    db.prepare("INSERT INTO job VALUES (?, 'running')").run(kind);
    assert.deepEqual(counts(home), { ...idle, background_jobs: 1 });
  });
}

test("busy counts only accepted user input without a subsequent dispatch, start or terminal event", (t) => {
  const { home, db } = busyHome(t);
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
  assert.deepEqual(counts(home), { ...idle, pending_inputs: 3 });
});

test("busy fails on missing DB or missing tables, without creating a database", (t) => {
  const { home } = busyHome(t, { schema: false });
  const missing = join(home, "different-instance");
  for (const target of [missing, home]) {
    const p = run("busy", target);
    assert.notEqual(p.status, 0);
    assert.equal(p.stdout, "");
  }
  assert.equal(existsSync(missing), false);
});

test("busy names the sessions and jobs that block, at most five", (t) => {
  const { home, db } = busyHome(t);
  db.exec(`DROP TABLE job; CREATE TABLE job(id TEXT, session_id TEXT, kind TEXT, state TEXT);`);
  for (let i = 0; i < 7; i++) db.prepare("INSERT INTO job VALUES (?, 'parent', 'run_code', 'running')").run("job" + i);
  db.exec("INSERT INTO job VALUES ('done','parent','exec','succeeded')");
  const out = answer("busy", home);
  assert.equal(out.background_jobs, 7);
  assert.deepEqual(
    out.blockers.map((b) => b.job_id),
    ["job0", "job1", "job2", "job3", "job4"],
  );
  assert.deepEqual(out.blockers[0], { session_id: "parent", job_id: "job0", kind: "run_code" });
});

test("check reads the schema version and the size", (t) => {
  const root = tempDir("check");
  const file = join(root, "database.sqlite");
  database(t, file, ledger([1, "a"], [35, "b"])).exec("PRAGMA wal_checkpoint(TRUNCATE)");
  assert.deepEqual(answer("check", file), { version: 35, bytes: readFileSync(file).length });
  database(t, join(root, "bare.sqlite"), "CREATE TABLE t(x);");
  assert.equal(answer("check", join(root, "bare.sqlite")).version, 0);
  assert.equal(run("check", join(root, "missing.sqlite")).status, 1);
});

test("pending names the versions of the release that the database does not have", (t) => {
  const root = tempDir("pending");
  const release = (...versions) => {
    const directory = join(root, "migrations-" + versions.join("-"));
    mkdirSync(directory);
    for (const v of versions) writeFileSync(join(directory, String(v).padStart(4, "0") + "_m.sql"), "SELECT 1;");
    return directory;
  };
  const file = join(root, "database.sqlite");
  database(t, file, ledger([1, "x"], [2, "x"]));
  assert.deepEqual(answer("pending", file, release(1, 2, 3)), { pending: [3], applied: 2, available: 3, ledger: true });
  assert.deepEqual(answer("pending", file, release(1, 2)).pending, []);
  database(t, join(root, "bare.sqlite"), "CREATE TABLE t(x);");
  assert.deepEqual(answer("pending", join(root, "bare.sqlite"), release(1)), {
    pending: [1],
    applied: 0,
    available: 1,
    ledger: false,
  });
  const unknown = run("pending", file, join(root, "nope"));
  assert.equal(unknown.status, 1);
  assert.match(JSON.parse(unknown.stdout).error, /migrations directory not found/);
});

test("compare tells equal, changed and unreadable lists of migrations apart", (t) => {
  const root = tempDir("compare");
  const create = (name, sql) => {
    database(t, join(root, name), sql);
    return join(root, name);
  };
  const before = create("before.sqlite", ledger([1, "a"]));
  const compare = (other) => {
    const p = run("compare", before, other);
    return [p.status, p.stdout.trim()];
  };
  assert.deepEqual(compare(create("same.sqlite", ledger([1, "a"]))), [0, ""]);
  assert.deepEqual(compare(create("newer.sqlite", ledger([1, "a"], [2, "b"]))), [
    2,
    "migration ledger changed (pre-stop: version 1, current: version 2)",
  ]);
  assert.equal(compare(create("edited.sqlite", ledger([1, "changed"])))[0], 2);
  assert.deepEqual(compare(join(root, "missing.sqlite")), [
    1,
    "migration ledger changed (pre-stop: version 1, current: no database)",
  ]);
  const bare = compare(create("bare.sqlite", "CREATE TABLE t(x);"));
  assert.equal(bare[0], 1);
  assert.match(bare[1], /no such table/);
});

for (const [flags, copied] of [
  [[], ["data/blobs/fixture", "auth.key", "config.json"]],
  [["--db-only"], []],
])
  test(`snapshot ${flags.join(" ")} copies what is committed, not the WAL files`, (t) => {
    const root = tempDir("snapshot");
    const home = join(root, "home");
    const destination = join(root, "copy");
    mkdirSync(join(home, "data", "blobs"), { recursive: true });
    const files = { "data/blobs/fixture": "blob", "auth.key": "fake-key", "config.json": "{}" };
    for (const [name, text] of Object.entries(files)) writeFileSync(join(home, name), text);
    const live = join(home, "data", "database.sqlite");
    database(
      t,
      live,
      `CREATE TABLE fixture(val TEXT); INSERT INTO fixture VALUES ('committed');
       BEGIN IMMEDIATE; INSERT INTO fixture VALUES ('not committed');`,
    );
    assert.ok(existsSync(live + "-wal"));
    const p = run("snapshot", home, destination, ...flags);
    assert.equal(p.status, 0, p.stderr);
    const copy = join(destination, "data", "database.sqlite");
    for (const sidecar of ["-wal", "-shm", "-journal"]) assert.ok(!existsSync(copy + sidecar), sidecar);
    const restored = new DatabaseSync(copy, { readOnly: true });
    t.after(() => restored.close());
    assert.equal(restored.prepare("PRAGMA quick_check").get().quick_check, "ok");
    assert.deepEqual(
      { ...restored.prepare("SELECT group_concat(val) AS val FROM fixture").get() },
      { val: "committed" },
    );
    for (const [name, text] of Object.entries(files))
      if (copied.includes(name)) assert.equal(readFileSync(join(destination, name), "utf8"), text);
      else assert.ok(!existsSync(join(destination, name)), name);
    assert.equal(existsSync(join(destination, "data", "blobs")), copied.length > 0);
  });

test("an unknown command is an error", () => {
  const p = run("migrate");
  assert.equal(p.status, 1);
  assert.match(p.stderr, /expected one of: busy, check, pending, compare, snapshot/);
});
