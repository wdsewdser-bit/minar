// Node 24+. SQLite's online backup includes committed WAL pages without copying live sidecars.

import { copyFileSync, cpSync, existsSync, lstatSync, mkdirSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { backup, DatabaseSync } from "node:sqlite";

const [home, destination, ...flags] = process.argv.slice(2);
// --db-only: snapshot database.sqlite only (no attachments/blobs, config.json or auth.key).
const dbOnly = flags.includes("--db-only");
const source = join(home, "data");
const data = join(destination, "data");
const database = "database.sqlite";
mkdirSync(destination, { recursive: true });
if (existsSync(source)) {
  mkdirSync(data);
  const dbPath = join(source, database);
  if (existsSync(dbPath)) {
    const db = new DatabaseSync(dbPath, { readOnly: true, timeout: 5000 });
    try {
      await backup(db, join(data, database));
    } finally {
      db.close();
    }
    // Verify the finished copy before anything depends on it.
    // Leave the copy in rollback-journal mode so no -wal/-shm sidecars remain next to it.
    const copy = new DatabaseSync(join(data, database));
    try {
      copy.exec("PRAGMA journal_mode=DELETE");
      const check = copy.prepare("PRAGMA quick_check").get().quick_check;
      if (check !== "ok") throw new Error("snapshot failed quick_check: " + check);
    } finally {
      copy.close();
    }
  }
  // Copy content after the DB so newly referenced blobs have already been written.
  // Files other than database.sqlite are a live copy, not a single atomic snapshot.
  if (!dbOnly) {
    const excluded = new Set([database, database + "-wal", database + "-shm", database + "-journal"]);
    for (const name of readdirSync(source)) {
      if (excluded.has(name.toLowerCase())) continue;
      cpSync(join(source, name), join(data, name), {
        recursive: true,
        filter: (path) => !lstatSync(path).isSymbolicLink(),
      });
    }
  }
}
for (const name of dbOnly ? [] : ["config.json", "auth.key"]) {
  const from = join(home, name);
  if (existsSync(from)) copyFileSync(from, join(destination, name));
}
