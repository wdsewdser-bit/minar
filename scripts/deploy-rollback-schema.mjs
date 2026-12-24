// Inspect only the recorded migrations, including committed WAL pages. A pre-stop
// online snapshot is a compatibility reference, never a source for overwriting data.
import { existsSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

function ledger(path) {
  if (!existsSync(path)) return null;
  const db = new DatabaseSync(path, { readOnly: true, timeout: 5000 });
  try {
    return db.prepare("SELECT version, checksum FROM schema_migration ORDER BY version").all();
  } finally {
    db.close();
  }
}

const [before, live] = process.argv.slice(2);
try {
  if (!before || !live) throw new Error("expected snapshot and current database paths");
  const oldRows = ledger(before),
    currentRows = ledger(live);
  if (JSON.stringify(oldRows) !== JSON.stringify(currentRows)) {
    const version = (rows) => (rows === null ? "no database" : "version " + (rows.at(-1)?.version ?? 0));
    console.log(`migration ledger changed (pre-stop: ${version(oldRows)}, current: ${version(currentRows)})`);
    // Only two successfully read ledgers can supersede a verified recovery point.
    process.exitCode = oldRows !== null && currentRows !== null ? 2 : 1;
  }
} catch (error) {
  // stdout becomes the recorded deployment-history reason on a non-zero exit.
  console.log(error.message);
  process.exitCode = 1;
}
