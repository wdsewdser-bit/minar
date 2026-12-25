import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { scripts } from "./test/powershell.mjs";
import { tempFolder } from "./test/resources.mjs";

for (const { copies, flags, files } of [
  {
    copies: "the database, the attachments and the settings",
    flags: [],
    files: { "auth.key": "a key", "config.json": "{}", "data/blobs/one": "an attachment" },
  },
  { copies: "nothing but the database", flags: ["--db-only"], files: {} },
])
  test(`a backup${flags.map((flag) => ` ${flag}`).join("")} of a running service copies ${copies}, with every committed write`, (t) => {
    const [home, backup] = [tempFolder("minar snapshot-"), join(tempFolder("minar snapshot-"), "backup")];
    mkdirSync(join(home, "data", "blobs"), { recursive: true });
    writeFileSync(join(home, "auth.key"), "a key");
    writeFileSync(join(home, "config.json"), "{}");
    writeFileSync(join(home, "data", "blobs", "one"), "an attachment");
    const db = new DatabaseSync(join(home, "data", "database.sqlite"));
    t.after(() => db.close());
    db.exec("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE notes(body TEXT)");
    db.exec("INSERT INTO notes VALUES ('committed'); BEGIN IMMEDIATE; INSERT INTO notes VALUES ('not committed')");
    assert.ok(existsSync(join(home, "data", "database.sqlite-wal")));

    execFileSync(process.execPath, [join(scripts, "deploy-snapshot.mjs"), home, backup, ...flags], {
      windowsHide: true,
    });
    const found = readdirSync(backup, { recursive: true, withFileTypes: true }).filter((entry) => entry.isFile());
    const names = found.map((entry) =>
      join(entry.parentPath, entry.name)
        .slice(backup.length + 1)
        .replaceAll("\\", "/"),
    );
    assert.deepEqual(names.sort(), [...Object.keys(files), "data/database.sqlite"].sort());
    for (const [file, content] of Object.entries(files))
      assert.equal(readFileSync(join(backup, file), "utf8"), content);
    const copy = new DatabaseSync(join(backup, "data", "database.sqlite"), { readOnly: true });
    t.after(() => copy.close());
    assert.equal(copy.prepare("PRAGMA quick_check").get().quick_check, "ok");
    assert.deepEqual(
      copy
        .prepare("SELECT body FROM notes")
        .all()
        .map((row) => row.body),
      ["committed"],
    );
  });
