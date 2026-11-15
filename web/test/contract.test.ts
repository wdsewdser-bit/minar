import assert from "node:assert/strict";
import test from "node:test";
import {
  BaselineAssembler,
  HarnessRpcClient,
  RPC_SUBPROTOCOL,
  RpcError,
} from "../src/rpcCore.ts";
import {
  applyPreset,
  buildTierSetParams,
  detectPreset,
  updateTierBinding,
} from "../src/settingsCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import type { DurableEvent, InitializeResult } from "../src/types.ts";

class MockWebSocket {
  static instances: MockWebSocket[] = [];
  readyState = 0; // CONNECTING
  sent: string[] = [];
  url: string;
  protocols: string | string[] | undefined;
  private listeners = new Map<string, Array<(ev: any) => void>>();

  constructor(url: string, protocols?: string | string[]) {
    this.url = url;
    this.protocols = protocols;
    MockWebSocket.instances.push(this);
  }

  addEventListener(type: string, fn: (ev: any) => void) {
    const list = this.listeners.get(type) ?? [];
    list.push(fn);
    this.listeners.set(type, list);
  }

  send(data: string) {
    this.sent.push(data);
  }

  close(code = 1000, reason = "") {
    this.readyState = 3;
    this.emit("close", { code, reason });
  }

  open() {
    this.readyState = 1;
    this.emit("open", {});
  }

  receiveJson(obj: unknown) {
    this.emit("message", { data: JSON.stringify(obj) });
  }

  private emit(type: string, ev: any) {
    for (const fn of this.listeners.get(type) ?? []) {
      fn(ev);
    }
  }
}

function makeEvent(gseq: string, seq: string, type: string, data: Record<string, unknown>): DurableEvent {
  return {
    event_id: `evt-${gseq}`,
    stream_id: "sess-1",
    seq,
    gseq,
    type,
    event_version: 1,
    at_ms: 1794614400000,
    data,
  };
}

test("1. reducer deduplicates events, sorts by BigInt gseq, and transitions live block to finalized", () => {
  let state = createInitialState();

  // Out-of-order events, including > 2^53 gseq
  const e2 = makeEvent("9007199254740995", "2", "message.started", {
    message_id: "msg-1",
    role: "assistant",
  });
  const e1 = makeEvent("9007199254740993", "1", "session.created", {
    title: "Test Session",
    baseline_tier: "med",
    active_tier: "med",
  });

  state = reduceState(state, { type: "event.received", event: e2 });
  state = reduceState(state, { type: "event.received", event: e1 });
  // Duplicate e2 should be ignored
  state = reduceState(state, { type: "event.received", event: e2 });

  const sess = state.sessions["sess-1"];
  assert.equal(sess.events.length, 2);
  assert.equal(sess.events[0].gseq, "9007199254740993");
  assert.equal(sess.events[1].gseq, "9007199254740995");
  assert.ok(sess.liveBlocks["msg-1"]);

  // Stream delta updates live block
  state = reduceState(state, {
    type: "stream.delta",
    delta: { session_id: "sess-1", message_id: "msg-1", rev: "1", delta: "Hello " },
  });
  state = reduceState(state, {
    type: "stream.delta",
    delta: { session_id: "sess-1", message_id: "msg-1", rev: "2", delta: "World" },
  });
  assert.equal(state.sessions["sess-1"].liveBlocks["msg-1"].text, "Hello World");

  // message.finalized removes live block and appends finalized message
  const e3 = makeEvent("9007199254740996", "3", "message.finalized", {
    message_id: "msg-1",
    role: "assistant",
    content_ref: "blake3-abc",
  });
  state = reduceState(state, { type: "event.received", event: e3 });

  const after = state.sessions["sess-1"];
  assert.equal(after.liveBlocks["msg-1"], undefined);
  assert.equal(after.messages.length, 1);
  assert.equal(after.messages[0].finalized, true);
  assert.equal(after.messages[0].text, "Hello World");
});

test("2. chunked baseline merges in chunk_index order only after complete=true AND synced(H), and discards partial on disconnect", () => {
  const assembler = new BaselineAssembler();

  // Push chunk 1 (final) before chunk 0
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "10",
    chunk_index: "1",
    complete: true,
    timeline: [makeEvent("10", "2", "session.changed", { patch: { title: "Updated" } })],
    live_blocks: [{ session_id: "sess-1", message_id: "m-live", rev: "4", text: "streaming..." }],
  });
  assert.equal(assembler.isReady(), false);

  // Synced arrives before chunk 0
  assembler.markSynced("sub-1", "10");
  assert.equal(assembler.isReady(), false);

  // Chunk 0 arrives -> now complete!
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "10",
    chunk_index: "0",
    complete: false,
    timeline: [makeEvent("5", "1", "session.created", { title: "Init", baseline_tier: "low", active_tier: "low" })],
    live_blocks: [],
  });
  assert.equal(assembler.isReady(), true);

  const merged = assembler.commit();
  assert.equal(merged.cutGseq, "10");
  assert.equal(merged.timeline.length, 2);
  assert.equal(merged.timeline[0].gseq, "5");
  assert.equal(merged.timeline[1].gseq, "10");
  assert.equal(merged.liveBlocks.length, 1);
  assert.equal(merged.liveBlocks[0].message_id, "m-live");

  // Partial baseline is discarded on disconnect
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "11",
    chunk_index: "0",
    complete: false,
    timeline: [],
    live_blocks: [],
  });
  assert.equal(assembler.hasPartial(), true);
  assembler.discard();
  assert.equal(assembler.hasPartial(), false);
});

test("3. reconnect uses resume with cursor and recovers live blocks via stream.snapshot", async () => {
  MockWebSocket.instances = [];
  const notifications: any[] = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
    reconnectDelayMs: 50000,
    onNotification: (n) => notifications.push(n),
  });

  // Connect #1
  const connectP = client.connect();
  const ws1 = MockWebSocket.instances[0];
  assert.deepEqual(ws1.protocols, [RPC_SUBPROTOCOL]);
  ws1.open();
  const initReq1 = JSON.parse(ws1.sent[0]);
  assert.equal(initReq1.method, "initialize");

  const initRes: InitializeResult = {
    server_instance_id: "srv-1",
    protocol: { major: 1, minor: 0 },
    device: { id: "dev-1", scopes: ["read", "send", "approve", "manage", "exec"] },
    limits: { max_frame_bytes: 1048576 },
    capabilities: { methods: ["event.subscribe", "session.events"], ephemeral_blocks_v1: true },
    log_epoch: "epoch-1",
  };
  ws1.receiveJson({ jsonrpc: "2.0", id: initReq1.id, result: initRes });
  await connectP;

  // Baseline subscribe
  const subP = client.subscribe(["sess-1"], true);
  const subReq1 = JSON.parse(ws1.sent[1]);
  assert.equal(subReq1.params.mode, "baseline");
  ws1.receiveJson({
    jsonrpc: "2.0",
    id: subReq1.id,
    result: { subscription_key: "sub-k", mode: "baseline", cut_gseq: "10" },
  });
  await subP;

  ws1.receiveJson({
    jsonrpc: "2.0",
    method: "subscription.snapshot",
    params: {
      subscription_key: "sub-k",
      cut_gseq: "10",
      chunk_index: "0",
      complete: true,
      timeline: [],
      live_blocks: [],
    },
  });
  ws1.receiveJson({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: { subscription_key: "sub-k", gseq: "10", log_epoch: "epoch-1" },
  });

  assert.equal(client.appliedCursor?.gseq, "10");

  // Simulate disconnect and manual reconnect
  ws1.close(4411, "reset");
  const connectP2 = client.connect();
  const ws2 = MockWebSocket.instances[1];
  ws2.open();
  const initReq2 = JSON.parse(ws2.sent[0]);
  ws2.receiveJson({ jsonrpc: "2.0", id: initReq2.id, result: initRes });
  await connectP2;

  const subP2 = client.subscribe(["sess-1"], true);
  const subReq2 = JSON.parse(ws2.sent[1]);
  assert.equal(subReq2.params.mode, "resume");
  assert.equal(subReq2.params.cursor.gseq, "10");
  ws2.receiveJson({
    jsonrpc: "2.0",
    id: subReq2.id,
    result: { subscription_key: "sub-k", mode: "resume", cut_gseq: "12" },
  });
  await subP2;

  // Server sends frozen live block via stream.snapshot
  ws2.receiveJson({
    jsonrpc: "2.0",
    method: "stream.snapshot",
    params: {
      session_id: "sess-1",
      message_id: "msg-live-2",
      rev: "7",
      text: "Recovered live output",
    },
  });
  ws2.receiveJson({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: { subscription_key: "sub-k", gseq: "12", log_epoch: "epoch-1" },
  });

  let state = createInitialState();
  for (const n of notifications) {
    if (n.type === "baseline.commit") {
      state = reduceState(state, { type: "baseline.commit", baseline: n.baseline, logEpoch: n.logEpoch });
    } else if (n.type === "stream.snapshot") {
      state = reduceState(state, { type: "stream.snapshot", block: n.block });
    }
  }
  assert.equal(state.sessions["sess-1"].liveBlocks["msg-live-2"].text, "Recovered live output");
  assert.equal(state.sessions["sess-1"].liveBlocks["msg-live-2"].rev, "7");
  client.disconnect();
});

test("4. repeated click on same mutation sends only one command with one idempotent command.id", async () => {
  MockWebSocket.instances = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
  });

  const cp = client.connect();
  const ws = MockWebSocket.instances[0];
  ws.open();
  const initReq = JSON.parse(ws.sent[0]);
  ws.receiveJson({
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
    expected_seq: "1",
    content: [{ type: "text", text: "hi" }],
    delivery: "queue",
  });
  const p2 = client.mutate("turn.send", {
    session_id: "sess-1",
    expected_seq: "1",
    content: [{ type: "text", text: "hi" }],
    delivery: "queue",
  });

  assert.equal(p1, p2);
  // Only 1 initialize + 1 turn.send should have been sent
  assert.equal(ws.sent.length, 2);
  const mutReq = JSON.parse(ws.sent[1]);
  assert.equal(mutReq.method, "turn.send");
  assert.ok(mutReq.params.command.id);

  ws.receiveJson({
    jsonrpc: "2.0",
    id: mutReq.id,
    result: { input_id: "in-1", seq: "2", status: "queued", effective_at: "next_turn" },
  });
  const [r1, r2] = await Promise.all([p1, p2]);
  assert.deepEqual(r1, r2);
  client.disconnect();
});

test("5. settings tier rebinding and one-click switch to Vanilla Classic mode (all flags off)", () => {
  let state = createInitialState();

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
  assert.deepEqual(rpcParams.primary, {
    provider_id: "claude",
    model_id: "sonnet",
    default_thinking: "high",
  });

  // One-click switch to vanilla_classic (原生经典模式)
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

test("6. CAPABILITY_UNSUPPORTED (-32007) marks method unavailable without crashing or faking identity", async () => {
  MockWebSocket.instances = [];
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
    onInitialized: (init) => {
      state = reduceState(state, {
        type: "connection.initialized",
        serverInstanceId: init.server_instance_id,
        logEpoch: init.log_epoch,
        device: init.device,
        advertisedMethods: init.capabilities.methods,
      });
    },
    onCapabilityUnsupported: (method) => {
      state = reduceState(state, { type: "capability.unsupported", method });
    },
  });

  const cp = client.connect();
  const ws = MockWebSocket.instances[0];
  ws.open();
  const initReq = JSON.parse(ws.sent[0]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: initReq.id,
    result: {
      server_instance_id: "srv-1",
      protocol: { major: 1, minor: 0 },
      device: { id: "real-dev-123", scopes: ["read", "send"] },
      limits: { max_frame_bytes: 1048576 },
      capabilities: { methods: ["event.subscribe", "session.events"] },
      log_epoch: "epoch-1",
    },
  });
  await cp;

  const p = client.mutate("session.revert", {
    session_id: "sess-1",
    expected_seq: "1",
    target_checkpoint_id: "cp-1",
    mode: "both",
  });
  const req = JSON.parse(ws.sent[1]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req.id,
    error: {
      code: -32007,
      message: "CAPABILITY_UNSUPPORTED",
      data: { code_name: "CAPABILITY_UNSUPPORTED" },
    },
  });

  await assert.rejects(p, (err: unknown) => {
    return err instanceof RpcError && err.isCapabilityUnsupported && err.method === "session.revert";
  });

  assert.equal(state.connection.unsupportedMethods["session.revert"], true);
  // Device identity must remain intact (never fabricated or swapped)
  assert.equal(state.connection.device?.id, "real-dev-123");
  assert.ok(state.notices.some((n) => n.includes("CAPABILITY_UNSUPPORTED")));
  client.disconnect();
});
