// The copies of the transcripts that a strip leaves behind: where they are, who can read them, and when they go.

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { HANG_MS, startNode } from "../../test/child.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { stripTailFile } from "../tail-strip/apply.mjs";
import { makeTempDir, makeTwoTurnTranscript, OK_SELFCHECK, writeJsonl } from "./strip-fixture.mjs";

const MAIN = fileURLToPath(new URL("../main.mjs", import.meta.url));

/** A session with one strip behind it. Each turn ends as its entry in `turns` says. */
async function strippedSession(t, turns) {
  const dir = makeTempDir(t);
  const file = path.join(dir, "native.jsonl");
  const endings = [{}, ...turns];
  const session = new ClaudeBridgeSession({
    cwd: dir,
    transcriptPath: file,
    backupDir: path.join(dir, "home", "backups"),
    enableThinkingTailStrip: true,
    selfCheckFn: OK_SELFCHECK,
    sdkQuery: () =>
      (async function* () {
        yield { type: "result", session_id: "native", is_error: false, result: "ok", ...endings.shift() };
      })(),
  });
  t.after(() => session.stop());
  await session.initialize();
  const turn = async () => (await session.sendTurn({ prompt: "next" })).completion;
  await turn();
  writeJsonl(file, makeTwoTurnTranscript());
  const { backupPath } = await session.stripTail();
  assert.ok(fs.existsSync(backupPath));
  return { turn, hasBackup: () => fs.existsSync(backupPath) };
}

test("the backup goes when a turn with the stripped transcript has ended well", async (t) => {
  const { turn, hasBackup } = await strippedSession(t, [{ is_error: true, result: "overloaded" }, {}]);
  assert.equal((await turn()).is_error, true);
  assert.equal(hasBackup(), true, "after a failed turn it may still be needed");
  await turn();
  assert.equal(hasBackup(), false);
});

test("a turn in another conversation proves nothing about the stripped transcript", async (t) => {
  const { turn, hasBackup } = await strippedSession(t, [{ session_id: "fresh" }, { session_id: "fresh" }]);
  await turn();
  await turn();
  assert.equal(hasBackup(), true);
});

test("a strip removes the backups that nobody needs any more", (t) => {
  const dir = makeTempDir(t);
  const backupDir = path.join(dir, "home", "backups");
  fs.mkdirSync(backupDir, { recursive: true });
  const file = path.join(dir, "native.jsonl");
  writeJsonl(file, makeTwoTurnTranscript());
  const add = (folder, name, days) => {
    fs.writeFileSync(path.join(folder, name), "{}\n");
    const time = new Date(Date.now() - days * 86_400_000);
    fs.utimesSync(path.join(folder, name), time, time);
    return name;
  };
  // Older versions of the bridge left them beside the transcript.
  add(dir, "native.jsonl.bak-2026-11-01T10-11-12-123Z-0a1b2c", 0);
  add(dir, "other.jsonl.bak-2026-11-01T10-11-12-123Z-0a1b2c", 8);
  add(backupDir, "other.jsonl.bak-2026-11-01T10-11-12-123Z-0a1b2c", 8);
  const kept = [
    add(dir, "recent.jsonl.bak-2026-11-01T10-11-12-123Z-0a1b2c", 6),
    add(dir, "native.jsonl.bak-before-my-edit", 30),
    add(dir, "other.jsonl", 30),
    "native.jsonl",
    "home",
  ];
  const keptBackup = add(backupDir, "recent.jsonl.bak-2026-11-01T10-11-12-123Z-0a1b2c", 6);

  const { backupPath } = stripTailFile(file, { backupDir });
  assert.deepEqual(fs.readdirSync(dir).sort(), kept.sort());
  assert.deepEqual(fs.readdirSync(backupDir).sort(), [keptBackup, path.basename(backupPath)].sort());
});

test("only the user can read the transcript and its backup", { skip: process.platform === "win32" }, (t) => {
  const mask = process.umask(0o022);
  t.after(() => process.umask(mask));
  const dir = makeTempDir(t);
  const file = path.join(dir, "native.jsonl");
  const mode = (name) => (fs.statSync(name).mode & 0o777).toString(8);
  const strip = (options) => stripTailFile(file, { backupDir: path.join(dir, "backups"), ...options });
  writeJsonl(file, makeTwoTurnTranscript());
  for (const permissions of [0o600, 0o664]) {
    writeJsonl(file, makeTwoTurnTranscript());
    fs.chmodSync(file, permissions);
    const { backupPath } = strip();
    assert.deepEqual([mode(file), mode(backupPath)], [permissions.toString(8), "600"]);
    writeJsonl(file, makeTwoTurnTranscript());
    const verifyHook = () => assert.fail("restore it");
    assert.throws(
      () => strip({ verifyHook }),
      (error) => error.details.restored,
    );
    assert.equal(mode(file), permissions.toString(8), "after a restore");
  }
  assert.equal(mode(path.join(dir, "backups")), "700");
});

test("the server keeps the backups in its home", { timeout: HANG_MS }, async (t) => {
  const dir = makeTempDir(t);
  const file = path.join(dir, "native.jsonl");
  const { HARNESS_CLAUDE_CHANNEL, ...inherited } = process.env;
  const strip = async (env) => {
    writeJsonl(file, makeTwoTurnTranscript());
    const bridge = startNode(t, [MAIN], { ...inherited, TEMP: dir, TMP: dir, TMPDIR: dir, ...env });
    const ask = async (id, op, params) => {
      bridge.send({ id, op, params });
      const { ok, result, error } = await bridge.waitFor((message) => message.id === id);
      assert.equal(ok, true, JSON.stringify(error));
      return result;
    };
    await ask(1, "initialize", { cwd: dir, enable_thinking_tail_strip: true });
    const { backupPath } = await ask(2, "strip_tail", { transcript_path: file });
    bridge.child.stdin.end();
    await bridge.exited;
    assert.deepEqual(fs.readdirSync(bridge.cwd), []);
    return backupPath;
  };
  const home = path.join(dir, "home");
  const inHome = await strip({ HARNESS_CLAUDE_CHANNEL: "sdk", HARNESS_HOME: home });
  assert.equal(path.dirname(inHome), path.join(home, "tmp", "claude-transcripts"));
  assert.ok(fs.existsSync(inHome));
  // Not started by the server, or with a home that only the server can find from its own directory.
  assert.equal(path.dirname(await strip({ HARNESS_HOME: home })), dir);
  assert.equal(path.dirname(await strip({ HARNESS_CLAUDE_CHANNEL: "sdk", HARNESS_HOME: "relative" })), dir);
});

test("only the three newest backups of a transcript stay", async (t) => {
  const dir = makeTempDir(t);
  const backupDir = path.join(dir, "baks");
  const file = path.join(dir, "rotate.jsonl");
  const written = [];
  for (let i = 0; i < 5; i++) {
    writeJsonl(file, makeTwoTurnTranscript());
    written.push(path.basename(stripTailFile(file, { backupDir }).backupPath));
    await new Promise((r) => setTimeout(r, 5)); // The name contains the time in milliseconds.
  }
  assert.deepEqual(fs.readdirSync(backupDir).sort(), written.slice(-3));
});
