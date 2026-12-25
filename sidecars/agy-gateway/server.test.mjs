import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { HANG_MS } from "../../bridge/test/child.mjs";
import { freeLoopbackPort } from "./protocol.mjs";
import { writeNodeExecutable } from "./test/node-executable.mjs";

const FORWARDER = `
import http from "node:http";
const [host, port] = process.argv[process.argv.indexOf("-listen") + 1].split(":");
http.createServer((_req, res) => res.end()).listen(Number(port), host);
// A gateway that crashes leaves its forwarder behind: do not outlive the test for long.
setTimeout(() => process.exit(), 20_000);
`;
const AGY = `
console.error("the test agy sends no request");
process.exitCode = 3;
`;
const GENERATE = "/v1beta/models/gemini-4-hydrogen:generateContent";

/** Starts the real gateway with stand-ins for agy and the Go forwarder, in a directory of its own. */
async function startGateway(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "agy-gw-server-"));
  fs.mkdirSync(path.join(dir, "tls"));
  for (const file of ["leaf.key", "leaf.crt"]) fs.writeFileSync(path.join(dir, "tls", file), "unused");
  const ports = [];
  for (let i = 0; i < 3; i++) ports.push(await freeLoopbackPort(0, ports));
  const [port, proxyPort, forwardPort] = ports;
  const gateway = spawn(process.execPath, [path.join(import.meta.dirname, "server.mjs"), "--harness-managed"], {
    env: {
      ...process.env,
      AGY_GW_STATE: dir,
      AGY_GW_ACCOUNTS_ROOT: path.join(dir, "accounts"),
      AGY_GW_PORT: String(port),
      AGY_GW_PROXY_PORT: String(proxyPort),
      AGY_GW_FORWARD_PORT: String(forwardPort),
      AGY_GW_UPSTREAM_PORT: String(forwardPort),
      AGY_GW_BIN: writeNodeExecutable(dir, "agy", AGY),
      AGY_GW_FORWARD_EXE: writeNodeExecutable(dir, "forwarder", FORWARDER),
    },
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true,
  });
  let output = "";
  for (const stream of [gateway.stdout, gateway.stderr])
    stream.setEncoding("utf8").on("data", (text) => {
      output += text;
    });
  const exited = once(gateway, "exit");
  t.after(async () => {
    gateway.stdin.on("error", () => {}).end(); // It then stops the forwarder as well.
    const limit = setTimeout(() => gateway.kill("SIGKILL"), HANG_MS);
    await exited;
    clearTimeout(limit);
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
  });
  while (!output.includes('"startup"')) {
    assert.equal(gateway.exitCode, null, output);
    await Promise.race([once(gateway.stdout, "data", { signal: AbortSignal.timeout(HANG_MS) }), exited]);
  }
  const request = (method, url, headers = {}, body = undefined) =>
    new Promise((resolve, reject) => {
      const req = http.request({ host: "127.0.0.1", port, method, path: url, headers, agent: false }, (res) => {
        let text = "";
        res
          .setEncoding("utf8")
          .on("data", (chunk) => {
            text += chunk;
          })
          .on("end", () => resolve({ status: res.statusCode, body: JSON.parse(text) }));
      });
      req.on("error", (error) => reject(new Error(`${error.message}\n${output}`)));
      req.end(body);
    });
  return { gateway, port, request, output: () => output };
}

test("a malformed request is answered with 400 and does not stop the gateway", async (t) => {
  const { gateway, request } = await startGateway(t);
  const answer = await request("GET", "//");
  assert.equal(answer.status, 400);
  assert.equal(answer.body.error.details[0].reason, "INVALID_REQUEST");
  assert.deepEqual(await request("GET", "/health"), { status: 200, body: { ok: true, pid: gateway.pid } });
});

test("only local programs reach agy, not web pages", async (t) => {
  const { port, request, output } = await startGateway(t);
  const body = JSON.stringify({ contents: [{ role: "user", parts: [{ text: "hi" }] }] });
  for (const headers of [
    // What a page can send without asking first (no CORS preflight).
    { origin: "https://page.example", "content-type": "text/plain" },
    { origin: "null", "content-type": "text/plain" },
    // A page whose own domain now resolves to 127.0.0.1.
    { host: "page.example" },
    { host: `page.example:${port}` },
    { host: `127.0.0.1.page.example:${port}` },
  ]) {
    const answer = await request("POST", GENERATE, headers, body);
    assert.equal(answer.status, 403, JSON.stringify(headers));
    assert.equal(answer.body.error.details[0].reason, "FORBIDDEN_CLIENT");
  }
  assert.doesNotMatch(output(), /agy_spawn/);

  for (const headers of [{}, { host: `localhost:${port}` }, { host: "127.0.0.1" }]) {
    const answer = await request("POST", GENERATE, headers, body);
    assert.equal(answer.status, 502, JSON.stringify(headers));
    assert.equal(answer.body.error.details[0].reason, "AGY_NO_REQUEST");
    assert.match(answer.body.error.message, /the test agy sends no request/);
  }
  assert.equal((await request("POST", "/v1beta/models/gemini-4-hydrogen:countTokens", {}, body)).status, 404);
});
