import assert from "node:assert/strict";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import test from "node:test";
import { runScript, windowsOnly } from "./test/powershell.mjs";
import { tempDir } from "./test/temp-dir.mjs";

const profile = () => tempDir("acceptance");
const run = (home, ...args) => runScript("acceptance.ps1", args, { env: { ...process.env, USERPROFILE: home } });

test("reserved ports are rejected before directories or resets", windowsOnly, async () => {
  const home = profile();
  for (const port of ["8787", "8788"]) {
    const result = await run(home, "Start", "-Port", port, "-Reset");
    assert.equal(result.status, 1, result.out);
    assert.match(result.out, /invalid or reserved/);
  }
  assert.equal(existsSync(join(home, ".harness-accept")), false);
});

test("refuses an occupied port and preserves its process and existing acceptance data", windowsOnly, async (t) => {
  const server = createServer((socket) => socket.end("still running"));
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  t.after(() => server.close());
  const home = profile(),
    root = join(home, ".harness-accept");
  mkdirSync(join(root, "instance"), { recursive: true });
  writeFileSync(join(root, "acceptance-layout-v1"), "Harness acceptance layout v1");
  const fixture = join(root, "instance", "keep-me");
  writeFileSync(fixture, "retained");
  const { port } = server.address();
  const result = await run(home, "Start", "-Port", String(port), "-Reset");
  assert.equal(result.status, 1, result.out);
  assert.match(result.out, /is occupied; nothing was stopped/);
  assert.equal(server.listening, true);
  assert.equal(readFileSync(fixture, "utf8"), "retained");
});

test("cannot reset an unmarked directory", windowsOnly, async () => {
  const home = profile(),
    root = join(home, ".harness-accept");
  mkdirSync(root);
  const fixture = join(root, "user-data");
  writeFileSync(fixture, "retained");
  const result = await run(home, "Start", "-Reset");
  assert.equal(result.status, 1, result.out);
  assert.match(result.out, /Refusing to use unmarked directory/);
  assert.equal(readFileSync(fixture, "utf8"), "retained");
});
