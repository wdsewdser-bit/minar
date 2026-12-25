import assert from "node:assert/strict";
import { test } from "node:test";
import { randomUuid } from "../../src/lib/uuid.ts";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { applyPreset, buildTierSetParams, detectPreset, updateTierBinding } from "../../src/state/features.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import { connectedClient } from "../helpers/connectedClient.ts";
import { fakeSockets } from "../helpers/fakeSocket.ts";

test("a repeated click sends one command with one command id", async () => {
  const { Socket, sockets } = fakeSockets();
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: Socket,
  });

  const cp = client.connect();
  const ws = sockets[0];
  ws.open();
  const initReq = JSON.parse(ws.sent[0]);
  ws.receive({
    jsonrpc: "2.0",
    id: initReq.id,
    result: {
      server_instance_id: "srv-1",
      protocol: { major: 1, minor: 0 },
      device: { id: "dev-1", scopes: ["send"] },
      limits: { max_frame_bytes: 1048576 },
      capabilities: { methods: ["event.subscribe"] },
      log_epoch: "epoch-1",
    },
  });
  await cp;

  // Click twice rapidly on the same mutation
  const p1 = client.mutate("turn.send", {
    session_id: "sess-1",
    content: [{ type: "text", text: "hi" }],
    delivery: "queue",
  });
  const p2 = client.mutate("turn.send", {
    session_id: "sess-1",
    content: [{ type: "text", text: "hi" }],
    delivery: "queue",
  });

  assert.equal(p1, p2);
  // Only 1 initialize + 1 turn.send should have been sent
  assert.equal(ws.sent.length, 2);
  const mutReq = JSON.parse(ws.sent[1]);
  assert.equal(mutReq.method, "turn.send");
  assert.ok(mutReq.params.command.id);

  ws.receive({
    jsonrpc: "2.0",
    id: mutReq.id,
    result: { input_id: "in-1", seq: "2", status: "queued", effective_at: "next_turn" },
  });
  const [r1, r2] = await Promise.all([p1, p2]);
  assert.deepEqual(r1, r2);
  client.disconnect();
});

test("a tier is bound again, and the classic preset switches every feature off", () => {
  let state = reduceState(createInitialState(), {
    type: "tiers.updated",
    tiers: [
      {
        tier: "med",
        primary: { provider_id: "fixture", model_id: "initial", default_thinking: "medium" },
        fallback: null,
      },
    ],
  });

  // Rebind med primary to claude/sonnet with high thinking
  const rebound = updateTierBinding(state.tiers, "med", "primary", {
    provider_id: "claude",
    model_id: "sonnet",
    default_thinking: "high",
  });
  state = reduceState(state, { type: "tiers.updated", tiers: rebound });
  const med = state.tiers.find((t) => t.tier === "med")!;
  assert.equal(med.primary.provider_id, "claude");
  assert.equal(med.primary.model_id, "sonnet");
  assert.equal(med.primary.default_thinking, "high");

  const rpcParams = buildTierSetParams("machine", med);
  assert.equal(rpcParams.tier, "med");
  assert.equal(buildTierSetParams("project", med, "workspace-1").id, "workspace-1");
  assert.equal(buildTierSetParams("machine", med, "workspace-1").id, undefined);
  assert.throws(() => buildTierSetParams("project", med), /its working directory is not known/);
  assert.deepEqual(rpcParams.primary, {
    provider_id: "claude",
    model_id: "sonnet",
    default_thinking: "high",
  });

  // One-click switch to vanilla_classic
  const vanilla = applyPreset("vanilla_classic");
  assert.equal(detectPreset(vanilla), "vanilla_classic");
  assert.equal(vanilla.enable_prefetch, false);
  assert.equal(vanilla.enable_rationale, false);
  assert.equal(vanilla.enable_rewind_squash, false);
  assert.equal(vanilla.enable_thinking_tail_strip, false);
  assert.equal(vanilla.enable_silent_preflight, false);
  assert.equal(vanilla.enable_skeletal_handoff, false);
  assert.equal(vanilla.enable_inline_notes, false);
  assert.equal(vanilla.enable_anti_slump, false);
  assert.equal(vanilla.anti_slump_mode, "subagent");
  assert.equal(vanilla.enable_bash_compress, false);
  assert.equal(vanilla.tool_surface_mode, "classic_tools");

  state = reduceState(state, {
    type: "features.updated",
    features: vanilla,
    activePreset: "vanilla_classic",
  });
  assert.equal(state.activePreset, "vanilla_classic");
  assert.equal(state.features.tool_surface_mode, "classic_tools");
});

test("several answers to one approval send one command", async () => {
  const { client, ws } = await connectedClient();
  const dedupeKey = "permission.reply:perm-42";

  const pOnce = client.mutate("permission.reply", { permission_id: "perm-42", decision: "once" }, { dedupeKey });
  const pAlways = client.mutate("permission.reply", { permission_id: "perm-42", decision: "always" }, { dedupeKey });
  const pReject = client.mutate("permission.reply", { permission_id: "perm-42", decision: "reject" }, { dedupeKey });

  assert.equal(pOnce, pAlways);
  assert.equal(pOnce, pReject);
  // Only initialize + 1 permission.reply
  assert.equal(ws.sent.length, 2);

  const req = JSON.parse(ws.sent[1]);
  ws.receive({
    jsonrpc: "2.0",
    id: req.id,
    result: { status: "applied", decision: "once", seq: "5" },
  });
  await Promise.all([pOnce, pAlways, pReject]);
  client.disconnect();
});

test("commands work on plain HTTP, without crypto.randomUUID", async () => {
  const cryptoObj = globalThis.crypto as any;
  const hadOwn = Object.hasOwn(cryptoObj, "randomUUID");
  const previous = cryptoObj.randomUUID;
  Object.defineProperty(cryptoObj, "randomUUID", { value: undefined, configurable: true, writable: true });
  try {
    assert.equal(typeof cryptoObj.randomUUID, "undefined");
    const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
    assert.match(randomUuid(), uuidRe);
    assert.notEqual(randomUuid(), randomUuid());

    const { client, ws } = await connectedClient({ log_epoch: "e1" });
    const initReq = JSON.parse(ws.sent[0]);
    assert.match(initReq.params.client_instance_id, uuidRe);

    const sendPromise = client.mutate("turn.send", {
      session_id: "s-1",
      content: [{ type: "text", text: "hi" }],
      delivery: "queue",
    });
    const sendReq = JSON.parse(ws.sent[ws.sent.length - 1]);
    assert.match(sendReq.params.command.id, uuidRe);
    ws.receive({ jsonrpc: "2.0", id: sendReq.id, result: { accepted: true } });
    assert.deepEqual(await sendPromise, { accepted: true });

    const approvePromise = client.mutate("permission.reply", { permission_id: "perm-1", decision: "once" });
    const approveReq = JSON.parse(ws.sent[ws.sent.length - 1]);
    assert.match(approveReq.params.command.id, uuidRe);
    assert.notEqual(approveReq.params.command.id, sendReq.params.command.id);
    ws.receive({ jsonrpc: "2.0", id: approveReq.id, result: { ok: true } });
    assert.deepEqual(await approvePromise, { ok: true });
    client.disconnect();
  } finally {
    if (hadOwn) Object.defineProperty(cryptoObj, "randomUUID", { value: previous, configurable: true, writable: true });
    else delete cryptoObj.randomUUID;
  }
});

test("a lost connection rejects the running commands, and a retry starts a new one", async () => {
  const { Socket, sockets } = fakeSockets();
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: Socket,
  });
  const open = client.connect();
  const ws = sockets.at(-1)!;
  ws.open();
  const init = JSON.parse(ws.sent[0]);
  ws.receive({
    jsonrpc: "2.0",
    id: init.id,
    result: { protocol: { major: 1, minor: 0 }, device: { id: "d", scopes: ["read", "send"] }, log_epoch: "e" },
  });
  await open;
  const old = client.mutate("turn.send", { session_id: "s", content: [], delivery: "queue" });
  const rejected = assert.rejects(old, /disconnect|closed/);
  client.disconnect();
  await rejected;
  const reconnect = client.connect();
  const next = sockets.at(-1)!;
  next.open();
  const initialize = JSON.parse(next.sent[0]);
  next.receive({
    jsonrpc: "2.0",
    id: initialize.id,
    result: { protocol: { major: 1, minor: 0 }, device: { id: "d", scopes: ["read", "send"] }, log_epoch: "e" },
  });
  await reconnect;
  const retry = client.mutate("turn.send", { session_id: "s", content: [], delivery: "queue" });
  assert.notEqual(retry, old);
  const request = JSON.parse(next.sent.at(-1)!);
  next.receive({ jsonrpc: "2.0", id: request.id, result: { status: "queued" } });
  await retry;
  client.disconnect();
});
