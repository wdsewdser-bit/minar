import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import test from "node:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("./deploy-snapshot.mjs", import.meta.url));
test("online backup includes committed WAL data, not uncommitted writes or live sidecars", () => {
  const root = mkdtempSync(join(tmpdir(), "harness-snapshot-test-"));
  const home = join(root, "home"),
    data = join(home, "data"),
    destination = join(root, "snapshot");
  mkdirSync(join(data, "blobs"), { recursive: true });
  writeFileSync(join(data, "blobs", "fixture"), "blob");
  writeFileSync(join(home, "auth.key"), "fake-key");
  writeFileSync(join(home, "config.json"), "{}");
  const db = new DatabaseSync(join(data, "database.sqlite"));
  try {
    db.exec(
      "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE fixture(val TEXT); INSERT INTO fixture VALUES ('committed'); BEGIN IMMEDIATE; INSERT INTO fixture VALUES ('not committed');",
    );
    assert.ok(existsSync(join(data, "database.sqlite-wal")));
    const run = spawnSync(process.execPath, [script, home, destination], {
      windowsHide: true,
      timeout: 10_000,
      encoding: "utf8",
    });
    assert.ifError(run.error);
    assert.equal(run.status, 0, run.stderr);
    const snapshotData = join(destination, "data");
    for (const sidecar of ["-wal", "-shm", "-journal"])
      assert.ok(!existsSync(join(snapshotData, "database.sqlite" + sidecar)));
    const restored = new DatabaseSync(join(snapshotData, "database.sqlite"), { readOnly: true });
    try {
      assert.equal(restored.prepare("PRAGMA quick_check").get().quick_check, "ok");
      assert.deepEqual(
        restored
          .prepare("SELECT val FROM fixture")
          .all()
          .map((row) => row.val),
        ["committed"],
      );
    } finally {
      restored.close();
    }
    assert.equal(readFileSync(join(snapshotData, "blobs", "fixture"), "utf8"), "blob");
    assert.equal(readFileSync(join(destination, "auth.key"), "utf8"), "fake-key");
    assert.equal(readFileSync(join(destination, "config.json"), "utf8"), "{}");
  } finally {
    db.close();
  }
});
