// Decide whether a target release would run migrations the live database has not applied.
// Usage: node deploy-pending-migrations.mjs <live database.sqlite> <release migrations dir>
// Reads the ledger (schema_migration) read-only; never migrates. Output: one JSON line.
// Exit 0: answer is reliable ({pending:[versions]}). Exit 1: cannot tell; the caller must back up.
// A changed checksum for an applied version is not a schema change (the server refuses to start), so it is ignored.
import { existsSync, readdirSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

const [database, directory] = process.argv.slice(2);
try {
  if (!database || !directory) throw new Error("expected database path and migrations directory");
  if (!existsSync(directory)) throw new Error("migrations directory not found: " + directory);
  const wanted = readdirSync(directory)
    .map((name) => /^(\d+)_.*\.sql$/i.exec(name))
    .filter(Boolean)
    .map((m) => Number(m[1]));
  if (wanted.length === 0) throw new Error("no migration files found in " + directory);
  let applied = new Set(),
    hasLedger = false;
  const db = new DatabaseSync(database, { readOnly: true, timeout: 5000 });
  try {
    hasLedger = !!db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='schema_migration'").get();
    if (hasLedger)
      applied = new Set(
        db
          .prepare("SELECT version FROM schema_migration")
          .all()
          .map((r) => Number(r.version)),
      );
  } finally {
    db.close();
  }
  const pending = wanted.filter((v) => !applied.has(v)).sort((a, b) => a - b);
  console.log(JSON.stringify({ pending, applied: applied.size, available: wanted.length, ledger: hasLedger }));
} catch (error) {
  console.log(JSON.stringify({ error: error.message }));
  process.exitCode = 1;
}
