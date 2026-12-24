// Inspect only the isolated snapshot, not the live writer. Do not run migrations.

import { statSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

const file = process.argv[2];
const db = new DatabaseSync(file, { readOnly: true });
try {
  const hasLedger = db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='schema_migration'").get();
  const version = hasLedger
    ? db.prepare("SELECT coalesce(max(version),0) AS version FROM schema_migration").get().version
    : 0;
  console.log(JSON.stringify({ version, bytes: statSync(file).size, pendingRebuild: version < 32 }));
} finally {
  db.close();
}
