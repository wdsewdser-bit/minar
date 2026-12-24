import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("./acceptance.ps1", import.meta.url));
const profile = () => mkdtempSync(join(tmpdir(), "harness-acceptance-test-"));
function run(home, ...args) {
  const child = spawn(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", script, ...args],
    {
      env: { ...process.env, USERPROFILE: home },
      windowsHide: true,
      timeout: 15000,
    },
  );
  return new Promise((resolve, reject) => {
    let output = "";
    for (const stream of [child.stdout, child.stderr])
      stream.setEncoding("utf8").on("data", (s) => {
        output += s;
      });
    child.on("error", reject);
    child.on("close", (code) => resolve({ code, output }));
  });
}

test("reserved ports are rejected before directories or resets", async () => {
  const home = profile();
  for (const port of ["8787", "8788"]) {
    const result = await run(home, "Start", "-Port", port, "-Reset");
    assert.equal(result.code, 1, result.output);
    assert.match(result.output, /invalid or reserved/);
  }
  assert.equal(existsSync(join(home, ".harness-accept")), false);
});

test("refuses an occupied port and preserves its process and existing acceptance data", async (t) => {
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
  assert.equal(result.code, 1, result.output);
  assert.match(result.output, /is occupied; nothing was stopped/);
  assert.equal(server.listening, true);
  assert.equal(readFileSync(fixture, "utf8"), "retained");
});

test("cannot reset an unmarked directory", async () => {
  const home = profile(),
    root = join(home, ".harness-accept");
  mkdirSync(root);
  const fixture = join(root, "user-data");
  writeFileSync(fixture, "retained");
  const result = await run(home, "Start", "-Reset");
  assert.equal(result.code, 1, result.output);
  assert.match(result.output, /Refusing to use unmarked directory/);
  assert.equal(readFileSync(fixture, "utf8"), "retained");
});
