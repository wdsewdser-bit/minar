// 令牌临时文件：只清理属主进程已退出的，其余一律不动 / Token temp files: only those whose owner is gone may be removed.

import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const MAIN = fileURLToPath(new URL("../main.mjs", import.meta.url));
// A pid that really existed and has exited.
const deadPid = () => spawnSync(process.execPath, ["-e", ""], { windowsHide: true }).pid;

function tempRoot(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "claude-token-sweep-test-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 70 }));
  const old = new Date(Date.now() - 3_600_000);
  const file = (name, { fresh = false } = {}) => {
    fs.writeFileSync(path.join(root, name), '{"token":"synthetic"}');
    if (!fresh) fs.utimesSync(path.join(root, name), old, old);
    return name;
  };
  const dir = (name) => {
    fs.mkdirSync(path.join(root, name));
    fs.writeFileSync(path.join(root, name, "mcp.json"), '{"token":"synthetic"}');
    fs.utimesSync(path.join(root, name), old, old);
    return name;
  };
  return { root, file, dir, old };
}

test("the sweep removes token files of exited owners and nothing else", async (t) => {
  const { sweepTokenFiles } = await import("../temp-files.mjs");
  const { root, file, dir, old } = tempRoot(t);
  const dead = deadPid();
  const gone = [file(`harness-claude-mcp-${dead}-ses_a.json`), dir(`harness-claude-pty-${dead}-AbC123`)];
  const kept = [
    file(`harness-claude-mcp-${process.pid}-ses_b.json`),
    dir(`harness-claude-pty-${process.ppid}-AbC123`), // owner alive
    file(`harness-claude-mcp-${dead}-ses_c.json`, { fresh: true }), // a CLI may still be starting from it
    file(`harness-claude-mcp-${dead}-notes.txt`),
    file("harness-claude-mcp-nopid.json"),
    file(`other-${dead}-x.json`),
    dir("harness-claude-pty-AbC123"),
    dir(`harness-claude-mcp-${dead}-dir.json`),
    file(`harness-claude-pty-${dead}-file00`),
  ];
  // A link with a matching name must keep both itself and its target.
  const target = dir("real-directory");
  const link = `harness-claude-pty-${dead}-LiNk00`;
  fs.symlinkSync(path.join(root, target), path.join(root, link), "junction");
  fs.lutimesSync(path.join(root, link), old, old);

  assert.deepEqual((await sweepTokenFiles(root)).sort(), gone.sort());
  assert.deepEqual(fs.readdirSync(root).sort(), [...kept, target, link].sort());
  assert.ok(fs.existsSync(path.join(root, target, "mcp.json")));
  assert.deepEqual(await sweepTokenFiles(path.join(root, "missing")), []);
});

test("the bridge sweeps on start only when the Harness launched it", { timeout: 20_000 }, async (t) => {
  const { root, file } = tempRoot(t);
  const leftover = path.join(root, file(`harness-claude-mcp-${deadPid()}-ses_a.json`));
  const start = async (channel) => {
    const env = { ...process.env, TEMP: root, TMP: root, TMPDIR: root };
    delete env.HARNESS_CLAUDE_CHANNEL;
    if (channel) env.HARNESS_CLAUDE_CHANNEL = channel;
    const child = spawn(process.execPath, [MAIN], { env, stdio: ["pipe", "ignore", "pipe"], windowsHide: true });
    let stderr = "";
    child.stderr.on("data", (d) => {
      stderr += d;
    });
    const closed = new Promise((resolve) => child.once("close", resolve));
    for (let i = 0; channel && i < 100 && !stderr.includes("stale token"); i++)
      await new Promise((r) => setTimeout(r, 50));
    child.stdin.end();
    assert.equal(await closed, 0, stderr);
    return stderr;
  };
  assert.doesNotMatch(await start(null), /stale token/);
  assert.ok(fs.existsSync(leftover), "a checkout or test run leaves the temp directory alone");
  assert.match(await start("sdk"), /removed 1 stale token file/);
  assert.ok(!fs.existsSync(leftover));
});
