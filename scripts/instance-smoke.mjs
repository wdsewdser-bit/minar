// Node 24+, loopback only. Read the existing native administrator credential without creating a device or printing secrets.

import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";

import { waitForClaude } from "./deploy-readiness.mjs";

const args = process.argv.slice(2);
const requireClaudeReady = args.at(-1) !== "--skip-claude-ready";
if (!requireClaudeReady || args.at(-1) === "--require-claude-ready") args.pop();
const [portText, keyFile, expectedCommit] = args;
const deadline = setTimeout(
  () => {
    console.error("Headless smoke timed out");
    process.exit(1);
  },
  requireClaudeReady ? 70_000 : 30_000,
);
let socket;
let stage = "healthz";
try {
  const port = Number(portText);
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error("Invalid port");
  const health = await fetch(`http://127.0.0.1:${port}/healthz`, { redirect: "error" });
  if (health.status !== 200) throw new Error(`HTTP ${health.status}`);
  const body = await health.json();
  if (body.ok !== true || body.protocol_major !== 1) throw new Error("Unexpected health response");
  if (expectedCommit && body.backend_commit !== expectedCommit) {
    throw new Error("Backend build does not match requested release " + expectedCommit);
  }

  stage = "RPC initialize";
  const token = readFileSync(keyFile, "utf8").trim();
  if (!/^[a-f0-9]{64}$/.test(token)) throw new Error("Invalid local credential");
  socket = new WebSocket(`ws://127.0.0.1:${port}/rpc`, {
    protocols: ["harness.rpc.v1"],
    headers: { Authorization: `Bearer ${token}` },
  });
  // Keep a single connection and request sequence; unsolicited notifications are ignored.
  let pending;
  socket.addEventListener("message", (event) => {
    if (!pending) return;
    let message;
    try {
      message = JSON.parse(event.data);
    } catch {
      pending.reject(new Error("Invalid RPC response"));
      return;
    }
    if (message.id !== pending.id) return;
    if (message.error) pending.reject(new Error(`JSON-RPC error ${Number(message.error.code)}`));
    else pending.resolve(message.result);
    pending = undefined;
  });
  for (const event of ["error", "close"]) {
    socket.addEventListener(event, (info) =>
      pending?.reject(new Error(`WebSocket ${event}${info.code ? ` (${info.code})` : ""}`)),
    );
  }
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    for (const event of ["error", "close"])
      socket.addEventListener(event, () => reject(new Error("WebSocket handshake failed")), { once: true });
  });
  let nextId = 0;
  const call = (method, params = {}) =>
    new Promise((resolve, reject) => {
      const id = String(++nextId);
      pending = { id, resolve, reject };
      socket.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
    });
  const init = await call("initialize", {
    client: { name: "headless-smoke", version: "1" },
    protocol: { major: 1, min_minor: 0, max_minor: 0 },
    client_instance_id: randomUUID(),
  });
  assert.equal(init?.protocol?.major, 1, "Invalid initialize result");
  stage = "session.list";
  const sessions = await call(stage, { limit: 1 });
  if (!Array.isArray(sessions?.items)) throw new Error("Missing session list");
  stage = "decision.get";
  const config = await call(stage);
  if (typeof config?.configured !== "boolean" || typeof config?.timeout_ms !== "number")
    throw new Error("Missing decision configuration");
  stage = "cache.keepalive.get";
  const cache = await call(stage);
  if (typeof cache?.config?.enabled !== "boolean") throw new Error("Missing cache-keepalive configuration");
  if (requireClaudeReady) {
    stage = "Claude bridge readiness";
    await waitForClaude(call);
    console.log("Claude catalog and startup self-check passed");
  }
  console.log("Smoke passed: healthz, session.list, decision.get, cache.keepalive.get");
} catch (error) {
  console.error(`Smoke failed at ${stage}: ${error.message}`);
  process.exit(1);
} finally {
  socket?.close();
  clearTimeout(deadline);
}
