// The lock of a strip: one strip at a time, and a lock that a dead process left does not stay for ever.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { stripTailFile } from "../tail-strip/apply.mjs";
import { StripConcurrentWriteError } from "../tail-strip/errors.mjs";
import { makeTempDir, makeTwoTurnTranscript, writeJsonl } from "./strip-fixture.mjs";

test("tail_strip_concurrent_lockfile_blocks_parallel_strip", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "locked.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const lockFile = path.join(dir, ".locked.jsonl.strip.lock");
  fs.writeFileSync(lockFile, JSON.stringify({ pid: process.pid, ts: Date.now() }), "utf8");

  assert.throws(
    () => stripTailFile(file),
    (err) => err instanceof StripConcurrentWriteError && err.code === "CONCURRENT_TRANSCRIPT_MODIFICATION",
  );
  fs.unlinkSync(lockFile);
});

test("tail_strip_reclaims_only_a_confirmed_dead_holder_under_an_exclusive_guard", (t) => {
  const dir = makeTempDir(t);
  const child = spawnSync(process.execPath, ["-e", ""]);
  assert.equal(child.status, 0);
  const file = path.join(dir, "stale.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const lockFile = path.join(dir, ".stale.jsonl.strip.lock");
  const guard = `${lockFile}.reclaim`;
  const stale = JSON.stringify({ pid: child.pid, ts: Date.now() });
  fs.writeFileSync(lockFile, stale);
  fs.mkdirSync(guard);
  assert.throws(() => stripTailFile(file), StripConcurrentWriteError);
  assert.equal(fs.readFileSync(lockFile, "utf8"), stale);
  assert.ok(fs.existsSync(guard));
  fs.rmdirSync(guard);

  // A stale observation must not authorize deleting a replacement claim.
  const current = JSON.stringify({ pid: process.pid, ts: Date.now(), id: "current" });
  fs.writeFileSync(lockFile, current);
  let reads = 0;
  const staleView = {
    ...fs,
    readFileSync(p, ...args) {
      if (p === lockFile && ++reads === 1) return stale;
      return fs.readFileSync(p, ...args);
    },
  };
  assert.throws(() => stripTailFile(file, { fsOps: staleView }), StripConcurrentWriteError);
  assert.equal(fs.readFileSync(lockFile, "utf8"), current);
  assert.equal(fs.existsSync(guard), false);

  fs.writeFileSync(lockFile, stale);
  let inspected = false;
  const fsOps = {
    ...fs,
    readFileSync(p, ...args) {
      if (p === lockFile) {
        assert.ok(fs.existsSync(guard));
        inspected = true;
      }
      return fs.readFileSync(p, ...args);
    },
  };
  assert.equal(stripTailFile(file, { fsOps }).changed, true);
  assert.ok(inspected);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);
});

test("tail_strip_age_never_authorizes_removing_a_live_or_partial_lock", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "old.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const before = fs.readFileSync(file, "utf8");
  const lockFile = path.join(dir, ".old.jsonl.strip.lock");
  const old = new Date(Date.now() - 10 * 60 * 1000);
  for (const raw of [JSON.stringify({ pid: process.pid, ts: old.getTime() }), "", '{"pid":', "{}"]) {
    fs.writeFileSync(lockFile, raw);
    fs.utimesSync(lockFile, old, old);
    assert.throws(() => stripTailFile(file), StripConcurrentWriteError);
    assert.equal(fs.readFileSync(lockFile, "utf8"), raw);
    assert.equal(fs.readFileSync(file, "utf8"), before);
    assert.equal(fs.existsSync(`${lockFile}.reclaim`), false);
  }
});

test("tail_strip_abandons_only_its_own_lock_on_metadata_write_failure", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "metadata.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const fsOps = {
    ...fs,
    writeFileSync() {
      throw new Error("simulated metadata error");
    },
  };
  assert.throws(() => stripTailFile(file, { fsOps }), StripConcurrentWriteError);
  assert.equal(fs.existsSync(path.join(dir, ".metadata.jsonl.strip.lock")), false);
  assert.equal(stripTailFile(file).changed, true);
});

test("tail_strip_reclaims_stale_zero_byte_lock_and_abandoned_reclaim_guard", (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "stale-empty.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const lockFile = path.join(dir, ".stale-empty.jsonl.strip.lock");
  const guard = `${lockFile}.reclaim`;

  // 1) Stale 0-byte .strip.lock older than staleLockMs (e.g., 45m) is safely reclaimed.
  const ancient = new Date(Date.now() - 45 * 60 * 1000);
  fs.writeFileSync(lockFile, "");
  fs.utimesSync(lockFile, ancient, ancient);
  assert.equal(stripTailFile(file).changed, true);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);

  // 2) Abandoned .reclaim dir with a dead owner.json is reclaimed immediately even for a dead lock.
  writeJsonl(file, makeTwoTurnTranscript());
  const child = spawnSync(process.execPath, ["-e", ""]);
  assert.equal(child.status, 0);
  fs.writeFileSync(lockFile, JSON.stringify({ pid: child.pid, ts: Date.now() }));
  fs.mkdirSync(guard);
  fs.writeFileSync(path.join(guard, "owner.json"), JSON.stringify({ pid: child.pid, ts: Date.now() }));
  assert.equal(stripTailFile(file).changed, true);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);

  // 3) Ownerless .reclaim dir older than staleLockMs is reclaimed too.
  writeJsonl(file, makeTwoTurnTranscript());
  fs.writeFileSync(lockFile, JSON.stringify({ pid: child.pid, ts: Date.now() }));
  fs.mkdirSync(guard);
  fs.utimesSync(guard, ancient, ancient);
  assert.equal(stripTailFile(file).changed, true);
  assert.equal(fs.existsSync(lockFile), false);
  assert.equal(fs.existsSync(guard), false);
});
