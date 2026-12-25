// Reads the database of an instance for the deployment scripts. Never changes it and never runs a migration.
//
//   node db.mjs busy <home>                                work in progress, as JSON
//   node db.mjs check <database>                           schema version and size, as JSON
//   node db.mjs pending <database> <migrations directory>  versions that are not applied yet, as JSON
//   node db.mjs compare <snapshot> <database>              exit code 0: same migrations, 2: other ones, 1: cannot tell
//   node db.mjs snapshot <home> <new directory> [--db-only]  a consistent copy of an instance that may be running

import { copyFileSync, cpSync, existsSync, lstatSync, mkdirSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";
import { backup, DatabaseSync } from "node:sqlite";

/** Opens a database read-only, including what is still in its WAL. */
function read(path, use, timeout = 5000) {
  const db = new DatabaseSync(path, { readOnly: true, timeout });
  try {
    return use(db);
  } finally {
    db.close();
  }
}

/** The versions of the applied migrations in ascending order, or null when the database has no list of them. */
function appliedVersions(db) {
  if (!db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='schema_migration'").get()) return null;
  const rows = db.prepare("SELECT version FROM schema_migration ORDER BY version").all();
  return rows.map((row) => Number(row.version));
}

function busy(home) {
  if (!home) throw new Error("expected the home directory");
  const result = read(
    join(home, "data", "database.sqlite"),
    (db) => {
      // One statement gives every count the same SQLite snapshot. Match startup
      // recovery's admission rules rather than treating all historic inputs as pending.
      const counts = db
        .prepare(`
        SELECT
          (SELECT count(*) FROM run r JOIN session s ON s.id=r.session_id
           WHERE s.parent_session_id IS NULL AND r.state IN ('starting','running','gated','stopping')) AS parent_runs,
          (SELECT count(*) FROM run r JOIN session s ON s.id=r.session_id
           WHERE s.parent_session_id IS NOT NULL AND r.state IN ('starting','running','gated','stopping')) AS child_runs,
          (SELECT count(*) FROM job j WHERE j.state='running') AS background_jobs,
          (SELECT count(*) FROM session s CROSS JOIN event e
           WHERE e.stream_id=s.id AND e.type='input.enqueued' AND s.state<>'deleted' AND json_extract(e.payload_json,'$.admission_version')=1
             AND NOT EXISTS (SELECT 1 FROM event d WHERE d.stream_id=e.stream_id AND d.seq>e.seq
               AND d.type IN ('input.dispatching','input.delivered','input.uncertain','input.cancelled','run.started')
               AND CASE WHEN d.type='run.started'
                 THEN EXISTS (SELECT 1 FROM json_each(d.payload_json,'$.input_ids') j
                   WHERE j.value=json_extract(e.payload_json,'$.input_id'))
                 ELSE json_extract(d.payload_json,'$.input_id')=json_extract(e.payload_json,'$.input_id')
               END)
          ) AS pending_inputs
      `)
        .get();
      return { ...counts, blockers: blockers(db) };
    },
    250,
  );
  console.log(JSON.stringify(result));
}

/** The first running jobs. They only make the message better, so a database without these columns is no error. */
function blockers(db) {
  try {
    return db.prepare("SELECT session_id, id AS job_id, kind FROM job WHERE state='running' ORDER BY id LIMIT 5").all();
  } catch {
    return [];
  }
}

function check(database) {
  const version = read(database, appliedVersions)?.at(-1) ?? 0;
  console.log(JSON.stringify({ version, bytes: statSync(database).size }));
}

/** An applied version with another checksum is not pending: the server refuses to start with it. */
function pending(database, directory) {
  if (!database || !directory) throw new Error("expected database path and migrations directory");
  if (!existsSync(directory)) throw new Error("migrations directory not found: " + directory);
  const wanted = readdirSync(directory)
    .map((name) => /^(\d+)_.*\.sql$/i.exec(name))
    .filter(Boolean)
    .map((match) => Number(match[1]));
  if (wanted.length === 0) throw new Error("no migration files found in " + directory);
  const versions = read(database, appliedVersions);
  const applied = new Set(versions);
  const missing = wanted.filter((version) => !applied.has(version)).sort((a, b) => a - b);
  console.log(
    JSON.stringify({ pending: missing, applied: applied.size, available: wanted.length, ledger: versions !== null }),
  );
}

function compare(before, live) {
  if (!before || !live) throw new Error("expected snapshot and current database paths");
  const [old, current] = [before, live].map((path) =>
    existsSync(path)
      ? read(path, (db) => db.prepare("SELECT version, checksum FROM schema_migration ORDER BY version").all())
      : null,
  );
  if (JSON.stringify(old) === JSON.stringify(current)) return;
  const name = (rows) => (rows === null ? "no database" : "version " + (rows.at(-1)?.version ?? 0));
  console.log(`migration ledger changed (pre-stop: ${name(old)}, current: ${name(current)})`);
  // Only two successfully read ledgers can supersede a verified recovery point.
  process.exitCode = old !== null && current !== null ? 2 : 1;
}

/** --db-only leaves out attachments, config.json and auth.key. */
async function snapshot(home, destination, ...flags) {
  if (!home || !destination) throw new Error("expected the home directory and a new directory");
  const source = join(home, "data");
  const data = join(destination, "data");
  const database = "database.sqlite";
  mkdirSync(destination, { recursive: true });
  if (existsSync(source)) mkdirSync(data);
  if (existsSync(join(source, database))) await copyDatabase(join(source, database), join(data, database));
  if (flags.includes("--db-only")) return;
  // Copy content after the DB so newly referenced blobs have already been written.
  // Files other than database.sqlite are a live copy, not a single atomic snapshot.
  const excluded = new Set([database, database + "-wal", database + "-shm", database + "-journal"]);
  for (const name of existsSync(source) ? readdirSync(source) : [])
    if (!excluded.has(name.toLowerCase()))
      cpSync(join(source, name), join(data, name), {
        recursive: true,
        filter: (path) => !lstatSync(path).isSymbolicLink(),
      });
  for (const name of ["config.json", "auth.key"])
    if (existsSync(join(home, name))) copyFileSync(join(home, name), join(destination, name));
}

/** SQLite's online backup includes committed WAL pages. The copy is checked before anything depends on it. */
async function copyDatabase(from, to) {
  const db = new DatabaseSync(from, { readOnly: true, timeout: 5000 });
  try {
    await backup(db, to);
  } finally {
    db.close();
  }
  const copy = new DatabaseSync(to);
  try {
    copy.exec("PRAGMA journal_mode=DELETE"); // no -wal and -shm files next to the copy
    const result = copy.prepare("PRAGMA quick_check").get().quick_check;
    if (result !== "ok") throw new Error("snapshot failed quick_check: " + result);
  } finally {
    copy.close();
  }
}

const commands = { busy, check, pending, compare, snapshot };
const [name, ...args] = process.argv.slice(2);
try {
  if (!Object.hasOwn(commands, name ?? "")) throw new Error("expected one of: " + Object.keys(commands).join(", "));
  await commands[name](...args);
} catch (error) {
  // The deployment records the output of these two as the reason.
  if (name === "pending") console.log(JSON.stringify({ error: error.message }));
  else if (name === "compare") console.log(error.message);
  else console.error(error);
  process.exitCode = 1;
}
