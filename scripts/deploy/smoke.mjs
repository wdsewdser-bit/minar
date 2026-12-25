// Checks a running instance: its health, a sign-in with the administrator key, and calls that only read.
// Usage: node smoke.mjs <port> <auth.key> [commit] [--light | --skip-claude-ready]
//   --light               only health and sign-in
//   --skip-claude-ready   do not wait for the self-check of the Claude bridge
// Loopback only. Creates no device, asks no model and prints no secret.

import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { readFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { parseArgs } from "node:util";
import { isMain } from "../../bridge/is-main.mjs";

async function checkHealth(port, expectedCommit) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) throw new Error("Invalid port");
  const response = await fetch(`http://127.0.0.1:${port}/healthz`, { redirect: "error" });
  if (response.status !== 200) throw new Error(`HTTP ${response.status}`);
  const health = await response.json();
  if (health.ok !== true || health.protocol_major !== 1) throw new Error("Unexpected health response");
  if (expectedCommit && health.backend_commit !== expectedCommit)
    throw new Error(`Backend build does not match requested release ${expectedCommit}: ${health.backend_commit}`);
}

/** Opens an RPC connection for one request at a time. Notifications are ignored. */
async function connect(port, keyFile) {
  const token = readFileSync(keyFile, "utf8").trim();
  if (!/^[a-f0-9]{64}$/.test(token)) throw new Error("Invalid local credential");
  const socket = new WebSocket(`ws://127.0.0.1:${port}/rpc`, {
    protocols: ["harness.rpc.v1"],
    headers: { Authorization: `Bearer ${token}` },
  });
  let pending;
  let nextId = 0;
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
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    for (const event of ["error", "close"])
      socket.addEventListener(event, (info) => {
        reject(new Error("WebSocket handshake failed"));
        pending?.reject(new Error(`WebSocket ${event}${info.code ? ` (${info.code})` : ""}`));
      });
  });
  return {
    call: (method, params = {}) =>
      new Promise((resolve, reject) => {
        const id = String(++nextId);
        pending = { id, resolve, reject };
        socket.send(JSON.stringify({ jsonrpc: "2.0", id, method, params }));
      }),
    close: () => socket.close(),
  };
}

/** Waits up to 40 s for the self-check that the server runs at its start. */
export async function waitForClaude(call, wait = delay) {
  for (let poll = 0; poll < 80; ++poll) {
    const catalog = await call("provider.list");
    const providers = catalog?.items?.filter((p) => p.kind?.startsWith("claude"));
    if (!providers?.length) throw new Error("No Claude bridge configured");
    if (providers.some((p) => p.available === true && p.claude_self_check === true)) return;
    if (providers.every((p) => p.claude_self_check === false)) throw new Error("Claude startup self-check failed");
    if (providers.every((p) => !Object.hasOwn(p, "claude_self_check")))
      throw new Error("Release does not report Claude startup self-check");
    await wait(500);
  }
  throw new Error("Claude bridge not ready within 40s");
}

/** Methods that have to answer, and what their answer has to contain. */
const reads = {
  "session.list": [{ limit: 1 }, (r) => Array.isArray(r?.items), "Missing session list"],
  "decision.get": [
    {},
    (r) => typeof r?.configured === "boolean" && typeof r?.timeout_ms === "number",
    "Missing decision configuration",
  ],
  "cache.keepalive.get": [{}, (r) => typeof r?.config?.enabled === "boolean", "Missing cache-keepalive configuration"],
};

async function main() {
  const { values, positionals } = parseArgs({
    allowPositionals: true,
    options: { light: { type: "boolean" }, "skip-claude-ready": { type: "boolean" } },
  });
  const [port, keyFile, expectedCommit] = positionals;
  const waitClaude = !values.light && !values["skip-claude-ready"];
  const deadline = setTimeout(
    () => {
      console.error("Headless smoke timed out");
      process.exit(1);
    },
    values.light ? 10_000 : waitClaude ? 70_000 : 30_000,
  );
  let stage = "healthz";
  let connection;
  try {
    await checkHealth(Number(port), expectedCommit);
    stage = "RPC initialize";
    connection = await connect(port, keyFile);
    const init = await connection.call("initialize", {
      client: { name: "headless-smoke", version: "1" },
      protocol: { major: 1, min_minor: 0, max_minor: 0 },
      client_instance_id: randomUUID(),
    });
    assert.equal(init?.protocol?.major, 1, "Invalid initialize result");
    const calls = values.light ? [] : Object.entries(reads);
    for (const [method, [params, valid, problem]] of calls) {
      stage = method;
      if (!valid(await connection.call(method, params))) throw new Error(problem);
    }
    if (waitClaude) {
      stage = "Claude bridge readiness";
      await waitForClaude(connection.call);
      console.log("Claude catalog and startup self-check passed");
    }
    console.log("Smoke passed: " + ["healthz", "initialize", ...calls.map(([method]) => method)].join(", "));
  } catch (error) {
    console.error(`Smoke failed at ${stage}: ${error.message}`);
    process.exitCode = 1;
  } finally {
    connection?.close();
    clearTimeout(deadline);
    setTimeout(() => process.exit(), 3000).unref(); // the server may not answer the close
  }
}

if (isMain(import.meta.url)) await main();
