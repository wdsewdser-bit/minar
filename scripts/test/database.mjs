// A database with the tables of the product, for the tests of the scripts that read one.
import assert from "node:assert/strict";
import { copyFileSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { fileURLToPath } from "node:url";
import { tempFolder } from "./resources.mjs";

const migrations = fileURLToPath(new URL("../../crates/store/migrations/", import.meta.url));
let empty;

/** Makes the database `file` with all tables and no rows, and opens it. */
export function createDatabase(file) {
  empty ??= migrated();
  copyFileSync(empty, file);
  const db = new DatabaseSync(file);
  // A fixture need not survive a power loss.
  db.exec("PRAGMA synchronous = OFF");
  return db;
}

function migrated() {
  const file = join(tempFolder("minar-test-schema-"), "empty.sqlite");
  const db = new DatabaseSync(file);
  // As crates/store/src/migrate.rs does it: views go on naming a table while it is replaced (0032 for example).
  db.exec("PRAGMA synchronous = OFF; PRAGMA foreign_keys = OFF; PRAGMA legacy_alter_table = ON");
  for (const name of readdirSync(migrations).sort()) {
    if (name.endsWith(".sql")) db.exec(readFileSync(join(migrations, name), "utf8"));
  }
  assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
  db.close();
  return file;
}
