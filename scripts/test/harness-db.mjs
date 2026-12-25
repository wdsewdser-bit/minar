import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

const migrations = new URL("../../crates/store/migrations/", import.meta.url);

/** Creates a database with the tables of a server: all migrations, applied the way of crates/store/src/migrate.rs. */
export function createHarnessDb(file) {
  const db = new DatabaseSync(file);
  // A test need not survive a power loss, and the migrations wait for the disk at every statement.
  db.exec("PRAGMA synchronous=OFF");
  // Some migrations replace a table: neither its rows nor the views that name it may follow the old one.
  db.exec("PRAGMA foreign_keys=OFF; PRAGMA legacy_alter_table=ON");
  const files = readdirSync(migrations).filter((name) => name.endsWith(".sql"));
  assert.ok(files.length >= 10, "the migrations were not found");
  for (const name of files.sort()) db.exec(readFileSync(new URL(name, migrations), "utf8"));
  db.exec("PRAGMA legacy_alter_table=OFF; PRAGMA foreign_keys=ON");
  assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
  return db;
}
