// usage: node minar_rpc.mjs <port> <method> '<params-json>' ; token from $HARNESS_HOME/cli-token ; prints result JSON
import crypto from "node:crypto";
import fs from "node:fs";
import { createRequire } from "node:module";

const WebSocket = createRequire("/opt/minar/rpc/")("ws");
const [port, method, paramsJson] = process.argv.slice(2);
const token = JSON.parse(fs.readFileSync((process.env.HARNESS_HOME || "/tmp/hh") + "/cli-token", "utf8")).token;
const ws = new WebSocket("ws://127.0.0.1:" + port + "/rpc", ["harness.rpc.v1"], {
  headers: { Authorization: "Bearer " + token },
});
const rid = () => crypto.randomBytes(16).toString("hex");
let n = 0;
const pending = new Map();
ws.on("message", (m) => {
  const v = JSON.parse(m.toString());
  if (v.id && pending.has(v.id)) {
    pending.get(v.id)(v);
    pending.delete(v.id);
  }
});
const call = (meth, params) =>
  new Promise((res, rej) => {
    const id = String(++n);
    pending.set(id, (v) => (v.error ? rej(new Error(JSON.stringify(v.error))) : res(v.result)));
    ws.send(JSON.stringify({ jsonrpc: "2.0", id, method: meth, params }));
    setTimeout(() => rej(new Error("rpc timeout")), 30000);
  });
const timer = setTimeout(() => {
  console.error("connect timeout");
  process.exit(2);
}, 20000);
ws.on("error", (e) => {
  console.error("ws error", e.message || "");
  process.exit(2);
});
ws.on("open", async () => {
  try {
    await call("initialize", {
      client: { name: "minar-bench", version: "1" },
      protocol: { major: 1, min_minor: 0, max_minor: 0 },
      features: [],
      client_instance_id: rid(),
    });
    const params = JSON.parse(paramsJson || "{}");
    if (process.env.RPC_MUTATE === "1") params.command = { id: rid(), created_at_ms: Date.now() };
    console.log(JSON.stringify(await call(method, params)));
    clearTimeout(timer);
    process.exit(0);
  } catch (e) {
    console.error(String(e.message || e));
    process.exit(1);
  }
});
