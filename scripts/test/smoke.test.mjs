// deploy/smoke.mjs against a small server that speaks the RPC protocol.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";
import { createServer } from "node:http";
import path from "node:path";
import test from "node:test";
import { promisify } from "node:util";
import { listen } from "../../bridge/test/listen.mjs";
import { waitForClaude } from "../deploy/smoke.mjs";
import { functionsOf, quote, runPowerShell, scripts, windowsOnly } from "./powershell.mjs";
import { tempDir } from "./temp-dir.mjs";

const token = "f".repeat(64);
const answers = {
  initialize: { protocol: { major: 1, minor: 0 } },
  "session.list": { items: [] },
  "decision.get": { configured: false, timeout_ms: 1 },
  "cache.keepalive.get": { config: { enabled: false } },
  "provider.list": { items: [{ kind: "claude", available: true, claude_self_check: true }] },
};

/** Reads the text of a short masked frame, as clients send it. */
function requestIn(frame) {
  const long = (frame[1] & 0x7f) === 126;
  const mask = frame.subarray(long ? 4 : 2, long ? 8 : 6);
  const payload = frame.subarray(long ? 8 : 6);
  return Buffer.from(payload.map((byte, i) => byte ^ mask[i % 4])).toString();
}

/** Starts an instance. Returns the arguments that name it, and a list that gets every request it receives. */
async function instance(t, results = answers) {
  const seen = [];
  const server = createServer((req, res) => {
    seen.push(req.url);
    res.end(JSON.stringify({ ok: true, protocol_major: 1, backend_commit: "build-1" }));
  });
  server.on("upgrade", (req, socket) => {
    assert.equal(req.url, "/rpc");
    assert.equal(req.headers.authorization, `Bearer ${token}`);
    const accept = createHash("sha1").update(req.headers["sec-websocket-key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n" +
        `Sec-WebSocket-Accept: ${accept.digest("base64")}\r\nSec-WebSocket-Protocol: harness.rpc.v1\r\n\r\n`,
    );
    socket.on("error", () => {});
    socket.on("data", (frame) => {
      if ((frame[0] & 0x0f) === 0x08) return socket.end(Buffer.from([0x88, 0x00]));
      const { id, method } = JSON.parse(requestIn(frame));
      seen.push(method);
      const result = results[method];
      const reply = Buffer.from(JSON.stringify(result ? { id, result } : { id, error: { code: -32601 } }));
      socket.write(Buffer.concat([Buffer.from([0x81, reply.length]), reply]));
    });
  });
  const port = new URL(await listen(server)).port;
  t.after(() => server.close());
  const home = tempDir("smoke");
  writeFileSync(path.join(home, "auth.key"), token);
  return { port, home, seen, args: [port, path.join(home, "auth.key")] };
}
async function smoke(...args) {
  const run = promisify(execFile)(process.execPath, [path.join(scripts, "deploy/smoke.mjs"), ...args], {
    windowsHide: true,
  });
  const { code = 0, stdout, stderr } = await run.catch((error) => error);
  return { code, out: stdout + stderr };
}

test("each mode makes the calls that it promises", async (t) => {
  const reads = ["session.list", "decision.get", "cache.keepalive.get"];
  for (const [options, expected] of [
    [[], [...reads, "provider.list"]],
    [["--skip-claude-ready"], reads],
    [["--light"], []],
  ]) {
    const { seen, args } = await instance(t);
    const { code, out } = await smoke(...args, "build-1", ...options);
    assert.equal(code, 0, out);
    assert.match(out, /Smoke passed: healthz, initialize/);
    assert.deepEqual(seen, ["/healthz", "initialize", ...expected]);
  }
});

test("a healthy server with another build is refused before anything else is asked", async (t) => {
  const { seen, args } = await instance(t);
  for (const options of [[], ["--light"]]) {
    seen.length = 0;
    const { code, out } = await smoke(...args, "build-2", ...options);
    assert.equal(code, 1, out);
    assert.match(out, /Smoke failed at healthz: Backend build does not match requested release build-2: build-1/);
    assert.deepEqual(seen, ["/healthz"]);
  }
});

test("the check names the call that fails", async (t) => {
  for (const [result, message] of [
    [undefined, /Smoke failed at decision\.get: JSON-RPC error -32601/],
    [{ configured: "yes" }, /Smoke failed at decision\.get: Missing decision configuration/],
  ]) {
    const { args } = await instance(t, { ...answers, "decision.get": result });
    const { code, out } = await smoke(...args);
    assert.equal(code, 1, out);
    assert.match(out, message);
  }
});

test("the light check from PowerShell reports a wrong build as an error", windowsOnly, async (t) => {
  const { port, home, seen } = await instance(t);
  const check = (build) =>
    runPowerShell(`
      ${functionsOf("deploy.ps1", ["Invoke-HarnessSmoke"])}
      Invoke-HarnessSmoke ${port} ${quote(home)} ${build} -Light
    `);
  const ok = await check("build-1");
  assert.equal(ok.status, 0, ok.out);
  assert.deepEqual(seen, ["/healthz", "initialize"]);
  const wrong = await check("build-2");
  assert.equal(wrong.status, 1, wrong.out);
  assert.match(wrong.out, /Headless smoke failed/);
});

test("strict Claude smoke waits for bridge self-check even after catalog success", async () => {
  const events = [];
  const rows = [
    { available: false, claude_self_check: null },
    { available: true, claude_self_check: null },
    { available: true, claude_self_check: true },
  ];
  await waitForClaude(
    async (method) => {
      events.push(method);
      return {
        items: [
          { kind: "chatgpt", available: true },
          { kind: "claude-bridge", ...rows.shift() },
        ],
      };
    },
    async (ms) => events.push(ms),
  );
  assert.deepEqual(events, ["provider.list", 500, "provider.list", 500, "provider.list"]);
});
test("strict Claude smoke rejects missing, older, degraded, and indefinitely pending providers", async () => {
  const probe = (items) =>
    waitForClaude(
      async () => ({ items }),
      async () => {},
    );
  await assert.rejects(probe([]), /No Claude/);
  await assert.rejects(probe([{ kind: "claude-bridge", available: true }]), /does not report/);
  await assert.rejects(probe([{ kind: "claude", available: true, claude_self_check: false }]), /failed/);
  await assert.rejects(probe([{ kind: "claude", available: true, claude_self_check: null }]), /40s/);
  await assert.rejects(probe([{ kind: "claude", available: false, claude_self_check: true }]), /40s/);
});
