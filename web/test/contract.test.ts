import assert from "node:assert/strict";
import test from "node:test";
import { undoableRevert } from "../src/interactionCore.ts";
import {
  BaselineAssembler,
  HarnessRpcClient,
  interruptTurn,
  probeAuthSession,
  RPC_SUBPROTOCOL,
  RpcError,
} from "../src/rpcCore.ts";
import { applyPreset, buildTierSetParams, detectPreset, updateTierBinding } from "../src/settingsCore.ts";
import { backendNotices, backgroundJobsFromEvents, createInitialState, reduceState } from "../src/stateCore.ts";
import { eventsByTurn, turnFlow, turnUsageByRun } from "../src/turnCore.ts";
import type { DurableEvent, InitializeResult } from "../src/types.ts";
import { randomUuid } from "../src/uuid.ts";

test("stop retries a lost HTTP reply with the same run-bound command, without a socket", async () => {
  const attempts: RequestInit[] = [];
  const submit: typeof fetch = async (url, options) => {
    assert.equal(url, "/api/turn/interrupt");
    attempts.push(options!);
    if (attempts.length === 1) throw new TypeError("response lost");
    return Response.json({ status: "requested" });
  };
  assert.deepEqual(await interruptTurn("session", "run", "csrf", submit), { status: "requested" });
  assert.equal(attempts.length, 2);
  assert.equal(attempts[0].body, attempts[1].body);
  assert.equal(new Headers(attempts[0].headers).get("x-harness-csrf"), "csrf");
  assert.equal(attempts[0].credentials, "same-origin");
  const sent = JSON.parse(String(attempts[0].body));
  assert.deepEqual([sent.session_id, sent.run_id, sent.reason], ["session", "run", "user_stop"]);
  assert.ok(sent.command.id);
});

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
    capabilities: {
      methods: ["event.subscribe", "session.events"],
      ephemeral_blocks_v1: true,
      live_block_delta_v1: true,
    },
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
      live_blocks: [{ session_id: "sess-1", message_id: "msg-live-2", rev: "1", text: "Old output" }],
    },
  });
  ws1.receiveJson({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: { subscription_key: "sub-k", gseq: "10", log_epoch: "epoch-1" },
  });

  ws1.receiveJson({
    jsonrpc: "2.0",
    method: "stream.delta",
    params: {
      session_id: "sess-1",
      message_id: "msg-live-2",
      base_rev: "1",
      rev: "2",
      text: { append: " before disconnect" },
    },
  });
  assert.equal(notifications.at(-1)?.block?.text, "Old output before disconnect");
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

  // The old connection's base must not be usable before a resume snapshot.
  const beforeResume = notifications.length;
  ws2.receiveJson({
    jsonrpc: "2.0",
    method: "stream.delta",
    params: {
      session_id: "sess-1",
      message_id: "msg-live-2",
      base_rev: "2",
      rev: "3",
      text: { append: " without a new baseline" },
    },
  });
  assert.equal(notifications.length, beforeResume);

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

  assert.ok(initReq2.params.features.includes("live_block_delta_v1"));
  // The view can clear live blocks when a previous queued run finally ends.
  ws2.receiveJson({
    jsonrpc: "2.0",
    method: "event",
    params: makeEvent("13", "1", "run.finished", { run_id: "previous" }),
  });
  const beforeDelta = notifications.length;
  const delta = {
    session_id: "sess-1",
    message_id: "msg-live-2",
    base_rev: "7",
    rev: "10",
    text: { append: " 🌍" },
    reasoning: { replace: "Recovered reasoning" },
  };
  ws2.receiveJson({ jsonrpc: "2.0", method: "stream.delta", params: delta });
  ws2.receiveJson({ jsonrpc: "2.0", method: "stream.delta", params: delta });
  ws2.receiveJson({ jsonrpc: "2.0", method: "stream.delta", params: { ...delta, base_rev: "8", rev: "11" } });

  assert.equal(notifications.length, beforeDelta + 1);
  let state = createInitialState();
  for (const n of notifications) {
    if (n.type === "baseline.commit") {
      state = reduceState(state, { type: "baseline.commit", baseline: n.baseline, logEpoch: n.logEpoch });
    } else if (n.type === "stream.snapshot") {
      state = reduceState(state, { type: "stream.snapshot", block: n.block });
    } else if (n.type === "event") {
      state = reduceState(state, { type: "event.received", event: n.event });
    }
  }
  const block = state.sessions["sess-1"].liveBlocks["msg-live-2"];
  assert.equal(block.text, "Recovered live output 🌍");
  assert.equal(block.reasoning, "Recovered reasoning");
  assert.equal(block.rev, "10");
  assert.equal(client.appliedCursor?.gseq, "13");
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
  assert.throws(() => buildTierSetParams("project", med), /工作区 ID/);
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

import {
  bootstrapSessionSubscription,
  readArchivedSession,
  readOlderTimeline,
  readSessionEventsNewestFirst,
  readToolContent,
  refreshProviderCatalog,
  sendComposerDraft,
} from "../src/rpcCore.ts";
import { isMethodUnsupported } from "../src/stateCore.ts";

async function connectMockClient(
  initOverrides: Partial<InitializeResult> = {},
  onNotification?: ConstructorParameters<typeof HarnessRpcClient>[0]["onNotification"],
): Promise<{ client: HarnessRpcClient; ws: MockWebSocket }> {
  MockWebSocket.instances = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
    reconnectDelayMs: 50000,
    onNotification,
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
      device: { id: "dev-1", scopes: ["read", "send", "approve", "manage", "exec"] },
      limits: { max_frame_bytes: 1048576 },
      capabilities: {
        methods: ["event.subscribe", "session.events"],
        ephemeral_blocks_v1: true,
      },
      log_epoch: "epoch-1",
      ...initOverrides,
    },
  });
  await cp;
  return { client, ws };
}

test("compact replay restores final bodies and preserves timeline, jobs, ledger, quota and revert UI", () => {
  const row = (n: number, type: string, data: Record<string, unknown>) => makeEvent(String(n), String(n), type, data);
  const reasoning = "中文🦀".repeat(40);
  const text = "same durable text ".repeat(20);
  const context = {
    context_tokens: 11,
    context_window: 88,
    used_percent: 12.5,
    source: "reported_canonical",
    provider_id: "p",
    model_id: "m",
    observed_at_ms: 123,
  };
  const lease = {
    job_id: "bg",
    background: true,
    kind: "exec",
    state: "running",
    command_summary: "background command",
  };
  const done = { job_id: "bg", background: true, state: "succeeded", output_summary: "result" };
  const final = { message_id: "assistant", role: "assistant", reasoning, text, raw_thinking_tokens: 8 };
  const full = [
    row(1, "session.created", { title: "s" }),
    row(2, "input.enqueued", { input_id: "i", message_id: "u", text: "question" }),
    { ...row(3, "run.started", { input_ids: ["i"] }), run_id: "r" },
    row(4, "message.part", { message_id: "assistant", kind: "reasoning", text: "中文🦀".repeat(20) }),
    row(5, "tool.state", {
      name: "read",
      call_id: "call",
      state: "completed",
      output: "visible",
      h_summary: { ignored: 1 },
    }),
    row(6, "decision.completed", { debug: "unused" }),
    row(7, "message.part", { message_id: "assistant", kind: "reasoning", text: "中文🦀".repeat(20) }),
    row(8, "message.part", { message_id: "assistant", kind: "text", text }),
    { ...row(9, "message.finalized", final), run_id: "r" },
    row(10, "job.changed", { job_id: "foreground", state: "running", background: false }),
    row(11, "job.changed", { ...lease, hidden: "ignored" }),
    row(12, "job.changed", { ...done, hidden: "ignored" }),
    row(13, "usage.recorded", { cache_ttl_remaining_ms: 4200, other: 19 }),
    row(14, "context.usage", context),
    row(15, "note.recorded", { note_id: "n", kind: "progress", content: "ledger note" }),
    row(16, "pin.changed", { target_kind: "message", target_id: "assistant", pinned: true }),
    row(17, "quota.updated", { quota_bucket_id: "q", provider_id: "p", label: "quota" }),
    { ...row(18, "run.finished", { status: "completed" }), run_id: "r" },
    { ...row(19, "file.change", { path: "private.txt" }), operation_id: "both" },
    { ...row(20, "context.activated", { reason: "revert" }), operation_id: "both" },
  ];
  const { reasoning: _reasoning, text: _text, ...metadata } = final;
  const compact = full.map((event) => {
    const data = (
      {
        "5": { name: "read", call_id: "call", state: "completed", output: "visible" },
        "6": {},
        "9": { ...metadata, baseline_from_parts: { reasoning: "4", text: "8" } },
        "10": {},
        "11": lease,
        "12": done,
        "13": { cache_ttl_remaining_ms: 4200 },
        "19": {},
      } as Record<string, Record<string, unknown>>
    )[event.seq];
    return data ? { ...event, data } : event;
  });
  const run = (timeline: DurableEvent[]) => {
    const assembler = new BaselineAssembler();
    const cut = { subscription_key: "s", cut_gseq: "20", live_blocks: [] };
    assembler.pushChunk({
      ...cut,
      chunk_index: "0",
      complete: false,
      timeline: timeline.slice(0, 5),
      baseline_checkpoint: "cp",
    });
    assert.equal(assembler.retainCheckpoint(), "cp");
    assembler.pushChunk({ ...cut, chunk_index: "1", complete: true, timeline: timeline.slice(5) });
    assembler.markSynced("s", "20");
    const baseline = assembler.commit();
    const state = reduceState(createInitialState(), { type: "baseline.commit", baseline, logEpoch: "epoch" });
    const session = state.sessions["sess-1"];
    const panel = backgroundJobsFromEvents(session.events).map(
      ({ job_id, kind, state, command_summary, output_summary }) => ({
        job_id,
        kind,
        state,
        command_summary,
        output_summary,
      }),
    );
    return {
      messages: session.messages,
      lastSeq: session.lastSeq,
      lastGseq: session.lastEventGseq,
      ledger: session.ledgerNotes,
      pins: session.pinnedItems,
      quota: state.quotaBuckets,
      ttl: state.cacheTtlRemainingMs,
      context: session.contextUsage,
      undo: undoableRevert(session.events),
      panel,
      flow: turnFlow(eventsByTurn(session.events).get("u") ?? []),
      usage: turnUsageByRun(session.events),
    };
  };
  const reference = run(full);
  assert.equal(reference.messages.find((m) => m.message_id === "assistant")?.reasoning, reasoning);
  assert.equal(reference.panel[0]?.output_summary, "result");
  assert.equal(reference.undo, false);
  assert.deepEqual(run(compact), reference);
});

test("first baseline reconnect keeps its durable chunk and commits exactly once", async () => {
  const commits: string[][] = [];
  const { client, ws } = await connectMockClient(
    { capabilities: { methods: [], baseline_resume_v1: true } },
    (note) => {
      if (note.type === "baseline.commit") commits.push(note.baseline.timeline.map((e) => e.event_id));
    },
  );
  const cut = { subscription_key: "s", cut_gseq: "20" };
  const accept = (socket: MockWebSocket) => socket.receiveJson({ id: JSON.parse(socket.sent.at(-1)!).id, result: cut });
  const first = client.subscribe(["sess-1"]);
  accept(ws);
  await first;
  ws.receiveJson({
    method: "subscription.snapshot",
    params: {
      ...cut,
      chunk_index: "0",
      complete: false,
      timeline: [makeEvent("10", "1", "input.enqueued", { input_id: "a" })],
      live_blocks: [],
      baseline_checkpoint: "opaque",
    },
  });
  ws.close(1006);
  assert.deepEqual(commits, []);
  const failedRetry = client.connect();
  const transient = MockWebSocket.instances.at(-1)!;
  transient.open();
  transient.close(1006);
  await assert.rejects(failedRetry, /before initialize/);
  const reconnect = async () => {
    const connected = client.connect();
    const replacement = MockWebSocket.instances.at(-1)!;
    replacement.open();
    replacement.receiveJson({
      id: JSON.parse(replacement.sent[0]).id,
      result: { log_epoch: "epoch-1", capabilities: { methods: [], baseline_resume_v1: true } },
    });
    await connected;
    return replacement;
  };
  (await reconnect()).close(1006); // Initialization succeeded; catalog/bootstrap did not.
  const replacement = await reconnect();
  const continued = client.subscribe(["sess-1"]);
  assert.equal(JSON.parse(replacement.sent.at(-1)!).params.baseline_checkpoint, "opaque");
  accept(replacement);
  await continued;
  replacement.receiveJson({
    method: "subscription.snapshot",
    params: {
      ...cut,
      chunk_index: "1",
      complete: true,
      timeline: [makeEvent("20", "2", "message.finalized", { message_id: "b" })],
      live_blocks: [],
    },
  });
  replacement.receiveJson({ method: "subscription.synced", params: { subscription_key: "s", gseq: "20" } });
  assert.deepEqual(commits, [["evt-10", "evt-20"]]);
  assert.equal(client.appliedCursor?.gseq, "20");
  client.disconnect();
});

test("older pages use a fixed exclusive bound and merge around live events without duplicates", async () => {
  const old = makeEvent("1", "1", "input.enqueued", { input_id: "old", text: "old" });
  const meta = makeEvent("2", "2", "session.changed", { patch: { title: "kept" } });
  const recent = makeEvent("9", "9", "input.enqueued", { input_id: "recent", text: "recent" });
  const live = makeEvent("10", "10", "input.enqueued", { input_id: "live", text: "live" });
  const requests: Record<string, unknown>[] = [];
  const client = new HarnessRpcClient({ url: "ws://localhost" });
  client.handleRawMessage(
    JSON.stringify({ method: "subscription.watermark", params: { subscription_key: "s", log_epoch: "e", gseq: "10" } }),
  );
  const cursor = client.appliedCursor;
  assert.equal(cursor?.gseq, "10");
  client.call = (async (_: string, params: Record<string, unknown>) => {
    requests.push(params);
    return requests.length === 1
      ? { events: [old], next_cursor: "1", history_before_seq: null }
      : { events: [meta], next_cursor: null };
  }) as HarnessRpcClient["call"];
  const page = (await readOlderTimeline(client, "sess-1", "9", () => true))!;
  assert.deepEqual(
    requests.map((p) => [p.before_seq, p.after_seq, p.recent]),
    [
      ["9", "0", true],
      ["9", "1", undefined],
    ],
  );
  let state = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "e",
    baseline: {
      subscriptionKey: "s",
      cutGseq: "9",
      sessionIds: ["sess-1"],
      timeline: [meta, recent],
      liveBlocks: [],
      historyBeforeSeq: "9",
    },
  });
  state = reduceState(state, { type: "event.received", event: live });
  state = reduceState(state, { type: "session.history_prepended", sessionId: "sess-1", before: "9", ...page });
  assert.deepEqual(
    state.sessions["sess-1"].events.map((e) => e.seq),
    ["1", "2", "9", "10"],
  );
  assert.deepEqual(
    state.sessions["sess-1"].messages.map((m) => m.text),
    ["old", "recent", "live"],
  );
  assert.equal(state.sessions["sess-1"].lastSeq, "10");
  assert.equal(state.sessions["sess-1"].historyBeforeSeq, undefined);
  assert.equal(client.appliedCursor, cursor);
});

test("tool output is recovered from bounded chunks for exactly the requested event", async () => {
  const calls: unknown[] = [];
  const client = {
    call: async (method: string, params: { offset: number }) => {
      calls.push({ method, ...params });
      return params.offset === 0
        ? { text: '{"output":"中文', next_offset: 17 }
        : { text: '🦀","error":null}', next_offset: null };
    },
  } as Pick<HarnessRpcClient, "call">;
  assert.deepEqual(await readToolContent(client, "sess-1", "12"), { output: "中文🦀", error: null });
  assert.deepEqual(
    calls,
    [0, 17].map((offset) => ({ method: "tool.content", session_id: "sess-1", seq: "12", offset })),
  );
});

test("7. duplicate chunk is idempotent and missing middle chunk keeps isReady false", () => {
  const assembler = new BaselineAssembler();
  const c0 = {
    subscription_key: "sub-1",
    cut_gseq: "20",
    chunk_index: "0",
    complete: false,
    timeline: [makeEvent("10", "1", "session.created", { title: "A" })],
    live_blocks: [],
  };
  const c2 = {
    subscription_key: "sub-1",
    cut_gseq: "20",
    chunk_index: "2",
    complete: true,
    timeline: [makeEvent("20", "3", "session.changed", { patch: { title: "C" } })],
    live_blocks: [],
  };

  assembler.pushChunk(c0);
  // Duplicate chunk 0
  assembler.pushChunk(c0);
  assembler.pushChunk(c2);
  assembler.markSynced("sub-1", "20");

  // Middle chunk 1 is missing -> must NOT be ready
  assert.equal(assembler.isReady(), false);

  // Now chunk 1 arrives
  assembler.pushChunk({
    subscription_key: "sub-1",
    cut_gseq: "20",
    chunk_index: "1",
    complete: false,
    timeline: [makeEvent("15", "2", "session.changed", { patch: { title: "B" } })],
    live_blocks: [],
  });
  assert.equal(assembler.isReady(), true);

  const merged = assembler.commit();
  assert.equal(merged.timeline.length, 3);
  assert.deepEqual(
    merged.timeline.map((e) => e.gseq),
    ["10", "15", "20"],
  );
});

for (const [code, codeName] of [
  [-32011, "RESET_REQUIRED"],
  [-32012, "CURSOR_EXPIRED"],
  [-32013, "CURSOR_AHEAD"],
] as const) {
  test(`8. resume receiving ${codeName} (${code}) clears cursor and falls back to baseline`, async () => {
    const { client, ws } = await connectMockClient({ log_epoch: "epoch-1" });
    client.appliedCursor = { subscription_key: "sub-k", log_epoch: "epoch-1", gseq: "10" };

    const subP = client.subscribe(["sess-1"], true);
    const req1 = JSON.parse(ws.sent[1]);
    assert.equal(req1.params.mode, "resume");
    ws.receiveJson({
      jsonrpc: "2.0",
      id: req1.id,
      error: { code, message: codeName, data: { code_name: codeName } },
    });

    // Should automatically send baseline subscribe
    await new Promise((r) => setTimeout(r, 0));
    const req2 = JSON.parse(ws.sent[2]);
    assert.equal(req2.params.mode, "baseline");
    assert.equal(client.appliedCursor, null);
    ws.receiveJson({
      jsonrpc: "2.0",
      id: req2.id,
      result: { subscription_key: "sub-k", mode: "baseline", cut_gseq: "15" },
    });
    const res = await subP;
    assert.equal(res.mode, "baseline");
    client.disconnect();
  });
}

test("9. log_epoch change skips resume and goes directly to baseline", async () => {
  const { client, ws } = await connectMockClient({ log_epoch: "epoch-2" });
  client.appliedCursor = { subscription_key: "sub-k", log_epoch: "epoch-1", gseq: "10" };

  const subP = client.subscribe(["sess-1"], true);
  const req1 = JSON.parse(ws.sent[1]);
  assert.equal(req1.params.mode, "baseline");
  assert.equal(req1.params.cursor, undefined);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req1.id,
    result: { subscription_key: "sub-k", mode: "baseline", cut_gseq: "1" },
  });
  await subP;
  client.disconnect();
});

test("10. late stream.delta, stream.snapshot, message.started after finalized do not resurrect live block, and old rev is ignored", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "event.received",
    event: makeEvent("1", "1", "message.started", { message_id: "m1", role: "assistant" }),
  });
  state = reduceState(state, {
    type: "stream.delta",
    delta: { session_id: "sess-1", message_id: "m1", rev: "5", delta: "Final text" },
  });
  // Old rev delta ignored
  state = reduceState(state, {
    type: "stream.delta",
    delta: { session_id: "sess-1", message_id: "m1", rev: "3", text: "Stale text" },
  });
  assert.equal(state.sessions["sess-1"].liveBlocks["m1"].text, "Final text");

  // Finalize
  state = reduceState(state, {
    type: "event.received",
    event: makeEvent("2", "2", "message.finalized", { message_id: "m1", role: "assistant" }),
  });
  assert.equal(state.sessions["sess-1"].liveBlocks["m1"], undefined);

  // Late delta, snapshot, and message.started must NOT resurrect
  state = reduceState(state, {
    type: "stream.delta",
    delta: { session_id: "sess-1", message_id: "m1", rev: "6", delta: "Zombie" },
  });
  state = reduceState(state, {
    type: "stream.snapshot",
    block: { session_id: "sess-1", message_id: "m1", rev: "6", text: "Zombie" },
  });
  state = reduceState(state, {
    type: "event.received",
    event: makeEvent("3", "3", "message.started", { message_id: "m1", role: "assistant" }),
  });
  assert.equal(state.sessions["sess-1"].liveBlocks["m1"], undefined);
  assert.equal(state.sessions["sess-1"].messages[0].text, "Final text");
});

test("11. disconnect mid-resume does not advance appliedCursor", async () => {
  const { client, ws } = await connectMockClient({ log_epoch: "epoch-1" });
  client.appliedCursor = { subscription_key: "sub-k", log_epoch: "epoch-1", gseq: "10" };

  const subP = client.subscribe(["sess-1"], true);
  const req1 = JSON.parse(ws.sent[1]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req1.id,
    result: { subscription_key: "sub-k", mode: "resume", cut_gseq: "15" },
  });
  await subP;

  // Replay event arrives before subscription.synced
  ws.receiveJson({
    jsonrpc: "2.0",
    method: "event",
    params: makeEvent("12", "2", "session.changed", { patch: { title: "Mid" } }),
  });
  // Disconnect before subscription.synced
  ws.close(1006, "dropped");

  assert.equal(client.appliedCursor?.gseq, "10");
  client.disconnect();
});

const turn = () => new Promise<void>((resolve) => setTimeout(resolve, 0));
const reply = (ws: MockWebSocket, index: number, result: unknown) =>
  ws.receiveJson({ jsonrpc: "2.0", id: JSON.parse(ws.sent[index]).id, result });
const method = (ws: MockWebSocket, index: number) => JSON.parse(ws.sent[index]).method;
function syncBaseline(ws: MockWebSocket, key: string) {
  ws.receiveJson({
    jsonrpc: "2.0",
    method: "subscription.snapshot",
    params: {
      subscription_key: key,
      cut_gseq: "12",
      chunk_index: "0",
      complete: true,
      timeline: [],
      live_blocks: [],
    },
  });
  ws.receiveJson({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: {
      subscription_key: key,
      gseq: "12",
      log_epoch: "epoch-1",
    },
  });
}

test("bootstrap and automatic reconnect replay the chosen timeline before a slow catalog reply", async () => {
  MockWebSocket.instances = [];
  let applied = 0;
  let catalogSettled = false;
  let reconnect: Promise<unknown> | undefined;
  let picked = "open";
  const boot = () =>
    bootstrapSessionSubscription(client, {
      onProviders: () => {
        applied |= 1;
      },
      onTiers: () => {
        applied |= 2;
      },
      onCatalogSettled: (loaded) => {
        catalogSettled = loaded;
      },
      applyDirectory: () => {
        applied |= 4;
      },
      activeSession: () => picked,
    });
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: MockWebSocket as any,
    reconnectDelayMs: 1,
    onReconnect: async () => {
      reconnect = boot();
      await reconnect;
    },
  });
  const initialize = (ws: MockWebSocket) => {
    ws.open();
    assert.equal(method(ws, 0), "initialize");
    reply(ws, 0, { log_epoch: "epoch-1", capabilities: {} });
  };
  const replay = async (ws: MockWebSocket, id: string | null) => {
    assert.deepEqual(
      ws.sent.map((req) => JSON.parse(req).method),
      ["initialize", "session.list", "provider.list", "tier.list"],
    );
    assert.deepEqual(JSON.parse(ws.sent[1]).params, { limit: 500 });
    reply(ws, 1, {
      items: [
        { session_id: "archived", archived: true },
        { session_id: "other" },
        { session_id: "open" },
        { session_id: "legacy-archived", state: "archived" },
      ],
    });
    await turn();
    assert.equal(applied, 4, "directory is applied without waiting for either catalog reply");
    const sub = JSON.parse(ws.sent[4]);
    assert.equal(sub.method, "event.subscribe");
    assert.deepEqual(sub.params, { session_ids: id ? [id] : [], include_global: true, mode: "baseline" });
    reply(ws, 4, { subscription_key: id ?? "global", mode: "baseline", cut_gseq: "12" });
    syncBaseline(ws, id ?? "global");
  };
  const catalog = async (ws: MockWebSocket) => {
    assert.equal(catalogSettled, false);
    reply(ws, 3, { tiers: [], available_models: [] });
    reply(ws, 2, { items: [] });
    await turn();
    assert.equal(applied, 7);
    assert.equal(catalogSettled, true);
  };
  try {
    const connected = client.connect();
    const ws = MockWebSocket.instances[0];
    initialize(ws);
    await connected;
    const first = boot();
    void first.catch(() => {}); // If a wire assertion fails, disconnect also rejects bootstrap.
    await replay(ws, "open");
    assert.deepEqual(await first, { count: 4, listSupported: true });
    await catalog(ws);

    picked = "archived";
    applied = 0;
    catalogSettled = false;
    ws.close(1006, "link lost");
    await turn();
    const next = MockWebSocket.instances[1];
    initialize(next);
    await turn();
    await replay(next, null);
    await reconnect;
    await catalog(next);
  } finally {
    client.disconnect();
  }
});

test("superseded parallel catalog replies cannot overwrite newer provider and tier snapshots", async () => {
  const { client, ws } = await connectMockClient();
  const received: string[] = [];
  const targets = {
    onProviders: (rows: any[]) => {
      received.push(rows[0].provider_id);
    },
    onTiers: (_: any[], models: any[]) => {
      received.push(models[0].model_id);
    },
  };
  try {
    const older = refreshProviderCatalog(client, targets);
    const newer = refreshProviderCatalog(client, targets);
    reply(ws, 3, { items: [{ provider_id: "new provider" }] });
    reply(ws, 4, { tiers: [], available_models: [{ model_id: "new model" }] });
    await newer;
    reply(ws, 1, { items: [{ provider_id: "old provider" }] });
    reply(ws, 2, { tiers: [], available_models: [{ model_id: "old model" }] });
    await older;
    assert.deepEqual(received, ["new provider", "new model"]);
  } finally {
    client.disconnect();
  }
});

test("switching timelines waits for synced and replaces the subscription, coalescing intermediate selections", async () => {
  const { client, ws } = await connectMockClient();
  try {
    const pending = client.setTimelineSession("first");
    await turn();
    reply(ws, 1, { subscription_key: "first", mode: "baseline", cut_gseq: "12" });
    client.setTimelineSession("skipped");
    client.setTimelineSession("last");
    await turn();
    assert.equal(ws.sent.length, 2, "acceptance is not the replay barrier");
    syncBaseline(ws, "first");
    await turn();
    assert.deepEqual(JSON.parse(ws.sent[2]).params.session_ids, ["last"]);
    reply(ws, 2, { subscription_key: "last", mode: "baseline", cut_gseq: "12" });
    syncBaseline(ws, "last");
    await pending;
  } finally {
    client.disconnect();
  }
});

test("an overlap repair waits for the current barrier, then requests the same timeline without a cursor", async () => {
  const { client, ws } = await connectMockClient();
  try {
    const pending = client.setTimelineSession("s");
    await turn();
    reply(ws, 1, { subscription_key: "s", mode: "baseline", cut_gseq: "12" });
    assert.equal(client.rebaselineTimeline(), pending);
    assert.equal(client.rebaselineTimeline(), pending);
    await turn();
    assert.equal(ws.sent.length, 2);
    syncBaseline(ws, "s");
    await turn();
    assert.deepEqual(JSON.parse(ws.sent[2]).params, { session_ids: ["s"], include_global: true, mode: "baseline" });
    reply(ws, 2, { subscription_key: "s", mode: "baseline", cut_gseq: "12" });
    syncBaseline(ws, "s");
    await pending;
  } finally {
    client.disconnect();
  }
});

test("child session history loads newest window first, then prepends older windows", async () => {
  const { client, ws } = await connectMockClient();
  try {
    const pages: string[][] = [];
    const reading = readSessionEventsNewestFirst(client, "child", () => true, {
      window: 2,
      onPage: (events) => pages.push(events.map((e) => e.seq)),
    });
    const probe = JSON.parse(ws.sent[1]);
    assert.deepEqual(probe.params, { session_id: "child", after_seq: "0", limit: 1, bounded: true });
    reply(ws, 1, { events: [makeEvent("1", "1", "session.created", {})], through_seq: "5", next_cursor: "1" });
    await turn();
    const newest = JSON.parse(ws.sent[2]).params;
    assert.equal(newest.after_seq, "3");
    assert.equal(newest.before_seq, "6");
    reply(ws, 2, {
      events: [makeEvent("4", "4", "session.changed", {}), makeEvent("5", "5", "session.changed", {})],
      through_seq: "5",
      next_cursor: null,
    });
    await turn();
    assert.deepEqual(pages, [["4", "5"]]);
    const older = JSON.parse(ws.sent[3]).params;
    assert.equal(older.after_seq, "1");
    assert.equal(older.before_seq, "4");
    reply(ws, 3, {
      events: [makeEvent("2", "2", "session.changed", {}), makeEvent("3", "3", "session.changed", {})],
      through_seq: "5",
      next_cursor: null,
    });
    await turn();
    const oldest = JSON.parse(ws.sent[4]).params;
    assert.equal(oldest.after_seq, "0");
    assert.equal(oldest.before_seq, "2");
    reply(ws, 4, { events: [makeEvent("1", "1", "session.created", {})], through_seq: "5", next_cursor: null });
    const all = await reading;
    assert.deepEqual(
      all.map((e) => e.seq),
      ["1", "2", "3", "4", "5"],
    );
    assert.deepEqual(
      pages.map((p) => p[0]),
      ["4", "2", "1"],
    );
  } finally {
    client.disconnect();
  }
});

test("child view history sends view:child, keeps a small first window and widens older windows", async () => {
  const { client, ws } = await connectMockClient();
  try {
    const reading = readSessionEventsNewestFirst(client, "child", () => true, { view: "child" });
    const probe = JSON.parse(ws.sent[1]);
    assert.equal(probe.params.view, undefined);
    reply(ws, 1, { events: [], through_seq: "12000", next_cursor: "1" });
    await turn();
    const newest = JSON.parse(ws.sent[2]).params;
    assert.equal(newest.view, "child");
    assert.equal(newest.after_seq, "11500");
    assert.equal(newest.before_seq, "12001");
    reply(ws, 2, { events: [makeEvent("11990", "11990", "tool.state", {})], through_seq: "12000", next_cursor: null });
    await turn();
    const older = JSON.parse(ws.sent[3]).params;
    assert.equal(older.view, "child");
    assert.equal(older.after_seq, "6500");
    assert.equal(older.before_seq, "11501");
    reply(ws, 3, { events: [], through_seq: "12000", next_cursor: null });
    await turn();
    const third = JSON.parse(ws.sent[4]).params;
    assert.equal(third.after_seq, "1500");
    assert.equal(third.before_seq, "6501");
    reply(ws, 4, { events: [], through_seq: "12000", next_cursor: null });
    await turn();
    reply(ws, 5, { events: [makeEvent("1", "1", "session.created", {})], through_seq: "12000", next_cursor: null });
    const all = await reading;
    assert.deepEqual(
      all.map((e) => e.seq),
      ["1", "11990"],
    );
  } finally {
    client.disconnect();
  }
});

test("opening an archive pages read-only history without sending a subscription", async () => {
  const { client, ws } = await connectMockClient();
  try {
    let history: DurableEvent[] = [];
    const reading = readArchivedSession(
      client,
      "archived",
      () => true,
      (events) => {
        history = events;
      },
    );
    const first = JSON.parse(ws.sent[1]);
    assert.equal(first.method, "session.events");
    assert.deepEqual(first.params, { session_id: "archived", after_seq: "0", limit: 100, bounded: true });
    reply(ws, 1, { events: [makeEvent("1", "1", "session.created", {})], through_seq: "2", next_cursor: "1" });
    await turn();
    assert.equal(history.length, 0);
    const next = JSON.parse(ws.sent[2]);
    assert.equal(next.method, "session.events");
    assert.equal(next.params.after_seq, "1");
    assert.equal(next.params.before_seq, "3");
    reply(ws, 2, { events: [makeEvent("2", "2", "session.changed", {})], through_seq: "2", next_cursor: null });
    await reading;
    assert.deepEqual(
      history.map((event) => event.seq),
      ["1", "2"],
    );
    assert.deepEqual(client.getSubscribedSessions(), []);
  } finally {
    client.disconnect();
  }
});

test("bootstrap keeps a global-only subscription if session.list is unsupported or all sessions are archived", async () => {
  for (const unsupported of [false, true]) {
    const { client, ws } = await connectMockClient();
    try {
      const boot = bootstrapSessionSubscription(client, {
        onProviders: () => {},
        onTiers: () => {},
        applyDirectory: () => {},
        activeSession: () => "archive",
      });
      reply(ws, 2, { items: [] });
      reply(ws, 3, { tiers: [], available_models: [] });
      if (unsupported) {
        ws.receiveJson({
          jsonrpc: "2.0",
          id: JSON.parse(ws.sent[1]).id,
          error: {
            code: -32007,
            message: "CAPABILITY_UNSUPPORTED",
            data: { code_name: "CAPABILITY_UNSUPPORTED" },
          },
        });
      } else reply(ws, 1, { items: [{ session_id: "archive", archived: true }] });
      await turn();
      assert.deepEqual(JSON.parse(ws.sent[4]).params.session_ids, []);
      reply(ws, 4, { subscription_key: "global", mode: "baseline", cut_gseq: "12" });
      syncBaseline(ws, "global");
      assert.deepEqual(await boot, { count: unsupported ? 0 : 1, listSupported: !unsupported });
    } finally {
      client.disconnect();
    }
  }
});

test("13. advertised capabilities.methods marks unadvertised methods unavailable initially", () => {
  const advertised = ["event.subscribe", "session.events"];
  assert.equal(isMethodUnsupported(advertised, {}, "event.subscribe"), false);
  assert.equal(isMethodUnsupported(advertised, {}, "turn.send"), true);
  assert.equal(isMethodUnsupported(advertised, {}, "tier.set"), true);
  assert.equal(isMethodUnsupported([], { "tier.set": true }, "tier.set"), true);
});

test("14. composer input is preserved when turn.send fails and cleared on success", async () => {
  const { client, ws } = await connectMockClient();
  let draft = "hello world";

  // Failure preserves draft
  const failP = sendComposerDraft(
    client,
    { session_id: "sess-1", expected_seq: "0", text: draft, delivery: "queue" },
    () => {
      draft = "";
    },
  );
  const req1 = JSON.parse(ws.sent[1]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req1.id,
    error: { code: -32007, message: "CAPABILITY_UNSUPPORTED", data: { code_name: "CAPABILITY_UNSUPPORTED" } },
  });
  await assert.rejects(failP);
  assert.equal(draft, "hello world");

  // Success clears draft
  const okP = sendComposerDraft(
    client,
    {
      session_id: "sess-1",
      expected_seq: "0",
      text: draft,
      delivery: "queue",
      tier_override: "high",
      model_override: "claude-bridge/claude-haiku-5-5",
    },
    () => {
      draft = "";
    },
  );
  const req2 = JSON.parse(ws.sent[2]);
  assert.equal(req2.params.tier_override, "high");
  assert.equal(req2.params.model_override, "claude-bridge/claude-haiku-5-5");
  assert.equal("tier_override" in req1.params, false);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req2.id,
    result: { input_id: "in-1", seq: "1", status: "queued", effective_at: "next_turn" },
  });
  await okP;
  assert.equal(draft, "");
  client.disconnect();
});

test("15. concurrent clicks on once/always/reject for same permission send only one command", async () => {
  const { client, ws } = await connectMockClient();
  const dedupeKey = "permission.reply:perm-42";

  const pOnce = client.mutate("permission.reply", { permission_id: "perm-42", decision: "once" }, { dedupeKey });
  const pAlways = client.mutate("permission.reply", { permission_id: "perm-42", decision: "always" }, { dedupeKey });
  const pReject = client.mutate("permission.reply", { permission_id: "perm-42", decision: "reject" }, { dedupeKey });

  assert.equal(pOnce, pAlways);
  assert.equal(pOnce, pReject);
  // Only initialize + 1 permission.reply
  assert.equal(ws.sent.length, 2);

  const req = JSON.parse(ws.sent[1]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req.id,
    result: { status: "applied", decision: "once", seq: "5" },
  });
  await Promise.all([pOnce, pAlways, pReject]);
  client.disconnect();
});

test("W17 backend warnings and whitelist loss stay user-visible after reconnect", () => {
  const events = [
    makeEvent("1", "1", "provider.warning", {
      code: "AGY_QUOTA_LOW",
      message: "AGY_QUOTA_LOW: quota nearly exhausted",
    }),
    makeEvent("2", "2", "run.finished", {
      status: "failed",
      reason: "[REWIND_WHITELIST_LOST] explicit caller decision required",
    }),
  ];
  let online = createInitialState();
  for (const event of events) online = reduceState(online, { type: "event.received", event });
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "w17",
    baseline: { subscriptionKey: "w17", cutGseq: "2", timeline: events, liveBlocks: [] },
  });
  const notices = backendNotices(online.sessions["sess-1"].events);
  assert.equal(notices.length, 2);
  assert.match(notices[0], /AGY_QUOTA_LOW/);
  assert.match(notices[1], /REWIND_WHITELIST_LOST/);
  assert.deepEqual(backendNotices(replay.sessions["sess-1"].events), notices);
});

test("W17 r1 squash then revert restores retained messages online and on reconnect", () => {
  const events = [
    makeEvent("1", "1", "message.finalized", { message_id: "u1", role: "user", text: "original question" }),
    makeEvent("2", "2", "message.finalized", { message_id: "a1", role: "assistant", text: "original answer" }),
    makeEvent("3", "3", "message.finalized", { message_id: "summary", role: "system", text: "squashed" }),
    makeEvent("4", "4", "context.activated", { active_message_ids: ["summary"] }),
    makeEvent("5", "5", "context.activated", { active_message_ids: ["u1", "a1"] }),
  ];
  let online = createInitialState();
  for (const event of events.slice(0, 4)) online = reduceState(online, { type: "event.received", event });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["summary"],
  );
  online = reduceState(online, { type: "event.received", event: events[4] });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.text),
    ["original question", "original answer"],
  );
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "r1",
    baseline: { subscriptionKey: "r1", cutGseq: "5", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
});

test("W17 r1 deferred content hydration survives squash and reactivation", () => {
  let state = reduceState(createInitialState(), {
    type: "event.received",
    event: makeEvent("1", "1", "message.finalized", {
      message_id: "large",
      role: "user",
      text: "preview",
      content_deferred: true,
    }),
  });
  assert.equal(state.sessions["sess-1"].messages[0].contentDeferred, true);
  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "sess-1",
    messageId: "large",
    text: "complete body",
  });
  for (const event of [
    makeEvent("2", "2", "context.activated", { active_message_ids: [] }),
    makeEvent("3", "3", "context.activated", { active_message_ids: ["large"] }),
  ])
    state = reduceState(state, { type: "event.received", event });
  assert.equal(state.sessions["sess-1"].messages[0].text, "complete body");
  assert.equal(state.sessions["sess-1"].messages[0].contentDeferred, false);
});

test("window handoff keeps visible history, shows one switch card, and survives a later revert", () => {
  const events = [
    makeEvent("1", "1", "message.finalized", { message_id: "u1", role: "user", text: "original question" }),
    makeEvent("2", "2", "message.finalized", { message_id: "a1", role: "assistant", text: "original answer" }),
    makeEvent("3", "3", "context.activated", {
      reason: "skeletal_handoff",
      epoch_id: "epoch-2",
      active_message_ids: [],
    }),
    makeEvent("4", "4", "context.bridge_handoff", { epoch_id: "epoch-2", reason: "force", input_tokens: 503752 }),
    makeEvent("5", "5", "message.finalized", { message_id: "u2", role: "user", text: "next" }),
    makeEvent("6", "6", "context.activated", { reason: "revert", through_seq: "2", active_message_ids: [] }),
  ];
  let online = createInitialState();
  for (const event of events.slice(0, 5)) online = reduceState(online, { type: "event.received", event });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["u1", "a1", "u2"],
  );
  const cards = turnFlow(events.slice(0, 5)).filter((s) => s.kind === "window");
  assert.deepEqual(
    cards.map((c) => (c as { detail: string }).detail),
    ["超过上限，自动换窗 · 换窗前约 504k tokens"],
  );
  online = reduceState(online, { type: "event.received", event: events[5] });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["u1", "a1"],
  );
  const early = reduceState(online, {
    type: "event.received",
    event: makeEvent("7", "7", "context.activated", { reason: "revert", through_seq: "1", active_message_ids: [] }),
  });
  assert.deepEqual(
    early.sessions["sess-1"].messages.map((m) => m.message_id),
    ["u1"],
  );
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "h",
    baseline: { subscriptionKey: "h", cutGseq: "6", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
});

test("activation keeps never-finalized inputs from cancelled turns before the cut", () => {
  const events = [
    makeEvent("1", "1", "input.enqueued", { message_id: "cancelled", input_id: "i1", text: "original task" }),
    makeEvent("2", "2", "message.finalized", { message_id: "partial", role: "assistant", text: "" }),
    makeEvent("3", "3", "input.enqueued", { message_id: "u2", input_id: "i2", text: "continue" }),
    makeEvent("4", "4", "message.finalized", { message_id: "u2", role: "user", text: "continue" }),
    makeEvent("5", "5", "context.activated", {
      reason: "rewind_squash",
      through_seq: "4",
      active_message_ids: ["partial", "u2"],
    }),
  ];
  let online = createInitialState();
  for (const event of events) online = reduceState(online, { type: "event.received", event });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["cancelled", "partial", "u2"],
  );
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "c",
    baseline: { subscriptionKey: "c", cutGseq: "5", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
  const paged = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "c",
    baseline: {
      subscriptionKey: "c",
      cutGseq: "5",
      timeline: events.slice(2),
      liveBlocks: [],
      historyBeforeSeq: "3",
      sessionIds: ["sess-1"],
    },
  });
  const full = reduceState(paged, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "3",
    events: events.slice(0, 2),
  });
  assert.deepEqual(
    full.sessions["sess-1"].messages.map((m) => m.message_id),
    ["cancelled", "partial", "u2"],
  );
  const reverted = reduceState(online, {
    type: "event.received",
    event: makeEvent("6", "6", "context.activated", { reason: "revert", through_seq: "0", active_message_ids: [] }),
  });
  assert.deepEqual(reverted.sessions["sess-1"].messages, []);
});

test("rewind squash keeps a human input that interrupted an automatic wake", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>, run_id?: string) => ({
    ...makeEvent(String(seq), String(seq), type, data),
    run_id,
    at_ms: seq * 1000,
  });
  const events = [
    event(1, "input.enqueued", {
      message_id: "wake",
      input_id: "iw",
      role: "system_notification",
      text: "Job completed",
    }),
    event(2, "run.started", { input_ids: ["iw"] }, "auto"),
    event(3, "input.enqueued", {
      message_id: "human",
      input_id: "ih",
      text: "New request",
      attachment_delivery: "files",
    }),
    event(4, "message.finalized", { message_id: "wake", role: "system_notification", text: "Job completed" }, "auto"),
    event(5, "run.finished", { status: "cancelled", reason: "cancelled" }, "auto"),
    event(
      6,
      "message.finalized",
      { message_id: "interrupted", role: "assistant", text: "", finish: "cancelled" },
      "auto",
    ),
    event(7, "run.started", { input_ids: ["ih"] }, "requested"),
    event(8, "message.part", { message_id: "reply", kind: "text", text: "Response" }, "requested"),
    event(9, "message.finalized", { message_id: "human", role: "user", text: "New request" }, "requested"),
    event(10, "message.finalized", { message_id: "reply", role: "assistant", text: "Response" }, "requested"),
    event(11, "input.enqueued", {
      message_id: "later-wake",
      input_id: "il",
      role: "system_notification",
      text: "Another job completed",
    }),
    event(
      12,
      "message.finalized",
      { message_id: "later-wake", role: "system_notification", text: "Another job completed" },
      "later",
    ),
    event(13, "message.finalized", { message_id: "summary", role: "system", text: "Squashed context" }),
    event(14, "context.activated", {
      reason: "rewind_squash",
      through_seq: "12",
      active_message_ids: ["later-wake", "summary"],
    }),
  ];
  const receive = (state: ReturnType<typeof createInitialState>, event: DurableEvent) =>
    reduceState(state, { type: "event.received", event });
  const replay = (timeline: DurableEvent[], historyBeforeSeq?: string) =>
    reduceState(createInitialState(), {
      type: "baseline.commit",
      logEpoch: "wake",
      baseline: {
        subscriptionKey: "wake",
        cutGseq: timeline.at(-1)!.gseq,
        timeline,
        liveBlocks: [],
        sessionIds: ["sess-1"],
        historyBeforeSeq,
      },
    });
  const before = events.slice(0, 10).reduce(receive, createInitialState());
  const online = events.slice(10).reduce(receive, before);
  const paged = replay(events.slice(2), "3");
  const full = reduceState(paged, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "3",
    events: events.slice(0, 2),
  });
  for (const state of [online, replay(events), paged, full]) {
    const session = state.sessions["sess-1"];
    assert.deepEqual(
      session.messages.map((m) => m.message_id),
      ["human", "later-wake", "summary"],
    );
    assert.equal(session.messages[0].text, "New request");
    assert.equal(session.messages[0].attachmentDelivery, "files");
    assert.deepEqual(
      turnFlow(eventsByTurn(session.events).get("human") ?? []).map((part) => part.kind),
      ["text"],
    );
  }
  const ids = before.sessions["sess-1"].messages.map((m) => m.message_id);
  assert.ok(ids.indexOf("human") < ids.indexOf("reply"));
  const reverted = receive(
    online,
    event(15, "context.activated", { reason: "revert", through_seq: "2", active_message_ids: [] }),
  );
  assert.ok(!reverted.sessions["sess-1"].messages.some((m) => m.message_id === "human"));
});

test("rewind squash keeps a notification whose run produced tool calls and text", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>, run_id?: string) => ({
    ...makeEvent(String(seq), String(seq), type, data),
    run_id,
    at_ms: seq * 1000,
  });
  const events = [
    event(1, "input.enqueued", {
      message_id: "wake",
      input_id: "iw",
      role: "system_notification",
      text: "Daemon finished",
    }),
    event(2, "run.started", { input_ids: ["iw"] }, "auto"),
    event(3, "message.part", { message_id: "reply", kind: "text", text: "Checking" }, "auto"),
    event(4, "tool.state", { call_id: "call-1", name: "run_code", state: "running" }),
    event(5, "tool.state", { call_id: "call-1", name: "run_code", state: "completed" }),
    event(6, "message.finalized", { message_id: "wake", role: "system_notification", text: "Daemon finished" }, "auto"),
    event(7, "message.finalized", { message_id: "reply", role: "assistant", text: "Checking" }, "auto"),
    event(8, "run.finished", { status: "succeeded" }, "auto"),
    event(9, "input.enqueued", {
      message_id: "idle-wake",
      input_id: "ii",
      role: "system_notification",
      text: "Nothing to do",
    }),
    event(10, "run.started", { input_ids: ["ii"] }, "idle"),
    event(
      11,
      "message.finalized",
      { message_id: "idle-wake", role: "system_notification", text: "Nothing to do" },
      "idle",
    ),
    event(12, "run.finished", { status: "cancelled", reason: "cancelled" }, "idle"),
    event(13, "input.enqueued", { message_id: "human", input_id: "ih", text: "Next request" }),
    event(14, "run.started", { input_ids: ["ih"] }, "requested"),
    event(15, "message.finalized", { message_id: "human", role: "user", text: "Next request" }, "requested"),
    event(16, "message.finalized", { message_id: "summary", role: "system", text: "Squashed context" }),
    event(17, "context.activated", {
      reason: "rewind_squash",
      through_seq: "16",
      active_message_ids: ["human", "summary"],
    }),
  ];
  const receive = (state: ReturnType<typeof createInitialState>, event: DurableEvent) =>
    reduceState(state, { type: "event.received", event });
  const replay = (timeline: DurableEvent[], historyBeforeSeq?: string) =>
    reduceState(createInitialState(), {
      type: "baseline.commit",
      logEpoch: "notif",
      baseline: {
        subscriptionKey: "notif",
        cutGseq: timeline.at(-1)!.gseq,
        timeline,
        liveBlocks: [],
        sessionIds: ["sess-1"],
        historyBeforeSeq,
      },
    });
  const online = events.reduce(receive, createInitialState());
  const paged = replay(events.slice(8), "9");
  const full = reduceState(paged, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "9",
    events: events.slice(0, 8),
  });
  for (const [name, state] of [
    ["online", online],
    ["replay", replay(events)],
    ["prepended", full],
  ] as const) {
    const session = state.sessions["sess-1"];
    assert.deepEqual(
      session.messages.map((m) => m.message_id),
      ["wake", "human", "summary"],
      name,
    );
    assert.equal(session.messages[0].role, "system_notification", name);
    assert.deepEqual(
      turnFlow(eventsByTurn(session.events).get("wake") ?? []).map((part) => part.kind),
      ["text", "tool"],
      name,
    );
  }
  // 只加载了较新一页时，更早的通知回合还没读到，不该凭空出现 / With only the newer page loaded the older run is not there yet.
  assert.deepEqual(
    paged.sessions["sess-1"].messages.map((m) => m.message_id),
    ["human", "summary"],
  );
});

test("session.history_prepended preserves already hydrated deferred message content", () => {
  const older = [
    makeEvent("1", "1", "input.enqueued", { input_id: "i1", message_id: "u1", text: "Older question" }),
    makeEvent("2", "2", "message.finalized", { message_id: "a1", role: "assistant", text: "Older answer" }),
  ];
  const newer = [
    makeEvent("3", "3", "input.enqueued", { input_id: "i2", message_id: "u2", text: "Newer question" }),
    makeEvent("4", "4", "message.finalized", {
      message_id: "a2",
      role: "assistant",
      text: "Preview...",
      content_deferred: true,
    }),
  ];
  let state = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "ep",
    baseline: {
      subscriptionKey: "sub",
      cutGseq: "4",
      timeline: newer,
      liveBlocks: [],
      sessionIds: ["sess-1"],
      historyBeforeSeq: "3",
    },
  });
  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "sess-1",
    messageId: "a2",
    text: "Full expanded answer text",
  });
  assert.equal(state.sessions["sess-1"].messages.find((m) => m.message_id === "a2")?.contentDeferred, false);
  state = reduceState(state, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "3",
    events: older,
  });
  const hydrated = state.sessions["sess-1"].messages.find((m) => m.message_id === "a2");
  assert.equal(hydrated?.text, "Full expanded answer text");
  assert.equal(hydrated?.contentDeferred, false);
});

test("user finalization and context activation keep the original send timestamp", () => {
  const input = {
    ...makeEvent("1", "1", "input.enqueued", { input_id: "i", message_id: "u", text: "Request" }),
    at_ms: 1000,
  };
  const reply = {
    ...makeEvent("2", "2", "message.part", { message_id: "reply", kind: "text", text: "Response" }),
    at_ms: 2000,
  };
  const finalized = {
    ...makeEvent("3", "3", "message.finalized", { message_id: "u", role: "user", text: "Request" }),
    at_ms: 3000,
  };
  const activation = makeEvent("4", "4", "context.activated", {
    reason: "rewind_squash",
    through_seq: "3",
    active_message_ids: ["u"],
  });
  let online = createInitialState();
  for (const event of [input, reply, finalized, activation]) {
    online = reduceState(online, { type: "event.received", event });
    const message = online.sessions["sess-1"].messages[0];
    assert.deepEqual([message.seq, message.at_ms], [input.seq, input.at_ms]);
    assert.ok(message.at_ms! < reply.at_ms);
  }
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "send-time",
    baseline: {
      subscriptionKey: "send-time",
      cutGseq: "4",
      timeline: [input, reply, finalized, activation],
      liveBlocks: [],
    },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
});

test("W17 context activation yields identical online and reconnect message projections", () => {
  const events = [
    makeEvent("1", "1", "message.finalized", { message_id: "keep", role: "user", text: "preserved" }),
    makeEvent("2", "2", "message.finalized", { message_id: "discard", role: "assistant", text: "discarded branch" }),
    makeEvent("3", "3", "message.finalized", { message_id: "squash", role: "system", text: "snapshot diff" }),
    makeEvent("4", "4", "context.activated", { reason: "rewind_squash", active_message_ids: ["keep", "squash"] }),
    makeEvent("5", "5", "checkpoint.sealed", { checkpoint_id: "cp-w17" }),
  ];
  let online = createInitialState();
  for (const event of events) online = reduceState(online, { type: "event.received", event });
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "w17",
    baseline: { subscriptionKey: "w17", cutGseq: "5", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(online.sessions["sess-1"].messages, replay.sessions["sess-1"].messages);
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["keep", "squash"],
  );
  assert.deepEqual(online.sessions["sess-1"].checkpoints, ["cp-w17"]);
});

test("16. baseline.commit restores cacheTtlRemainingMs from usage.recorded", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "epoch-1",
    baseline: {
      subscriptionKey: "sub-1",
      cutGseq: "5",
      timeline: [
        makeEvent("4", "4", "usage.recorded", {
          usage_id: "u1",
          cache_ttl_remaining_ms: 245000,
        }),
      ],
      liveBlocks: [],
    },
  });
  assert.equal(state.cacheTtlRemainingMs, 245000);
  assert.equal(state.cacheTtlObservedAtMs, 1794614400000);
});

async function connectedClient() {
  MockWebSocket.instances = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
    reconnectDelayMs: 50000,
    onNotification: () => {},
  });
  const p = client.connect();
  const ws = MockWebSocket.instances[0];
  ws.open();
  const init = JSON.parse(ws.sent[0]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: init.id,
    result: {
      server_instance_id: "s",
      protocol: { major: 1, minor: 0 },
      device: { id: "d", scopes: ["read"] },
      limits: { max_frame_bytes: 1048576 },
      capabilities: { methods: ["event.subscribe"], ephemeral_blocks_v1: true },
      log_epoch: "e1",
    },
  });
  await p;
  return { client, ws };
}

test("19. rejected baseline subscribe resets phase instead of sticking at baseline_pending", async () => {
  const { client, ws } = await connectedClient();
  const sub = client.subscribe(["sess-1"], true);
  const req = JSON.parse(ws.sent[1]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: req.id,
    error: { code: -32602, message: "bad", data: { code_name: "INVALID_PARAMS" } },
  });
  await assert.rejects(sub);
  assert.equal((client as any).subscribePhase, "idle");
});

test("a failed event or watermark application never acknowledges its cursor", () => {
  let fail = true;
  const client = new HarnessRpcClient({
    url: "ws://localhost",
    onNotification() {
      if (fail) throw new Error("reducer failed");
    },
  });
  const cursor = { subscription_key: "k", log_epoch: "e", gseq: "1" };
  client.appliedCursor = cursor;
  (client as any).subscribePhase = "live";
  const event = JSON.stringify({ method: "event", params: makeEvent("2", "1", "run.started", {}) });
  const watermark = JSON.stringify({ method: "subscription.watermark", params: { ...cursor, gseq: "3" } });
  for (const raw of [event, watermark]) {
    assert.throws(() => client.handleRawMessage(raw), /reducer failed/);
    assert.deepEqual(client.appliedCursor, cursor);
  }
  fail = false;
  client.handleRawMessage(event);
  assert.equal(client.appliedCursor.gseq, "2");
  client.handleRawMessage(watermark);
  assert.equal(client.appliedCursor.gseq, "3");
});

test("21. 4401 revocation never reconnects and surfaces SESSION_REVOKED", async () => {
  MockWebSocket.instances = [];
  const notifications: any[] = [];
  const statuses: string[] = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
    reconnectDelayMs: 5,
    onNotification: (n) => notifications.push(n),
    onStatusChange: (s) => statuses.push(s),
  });
  const connectP = client.connect();
  const ws = MockWebSocket.instances[0];
  ws.open();
  const initReq = JSON.parse(ws.sent[0]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: initReq.id,
    result: {
      server_instance_id: "srv-rev",
      protocol: { major: 1, minor: 0 },
      device: { id: "phone-1", scopes: ["read", "send", "approve"] },
      limits: { max_frame_bytes: 1048576 },
      capabilities: { methods: ["event.subscribe"], ephemeral_blocks_v1: true },
      log_epoch: "epoch-rev",
    },
  });
  await connectP;
  ws.close(4401, "revoked");
  await new Promise((resolve) => setTimeout(resolve, 40));
  const warnings = notifications.filter((n) => n.type === "server.warning");
  assert.equal(warnings.length, 1);
  assert.equal(warnings[0].warning.code, "SESSION_REVOKED");
  assert.equal(MockWebSocket.instances.length, 1, "revoked devices must not reconnect");
  assert.ok(statuses.includes("disconnected"));
  client.disconnect();
});

test("22. plain-http LAN without crypto.randomUUID still constructs, sends and approves", async () => {
  const cryptoObj = globalThis.crypto as any;
  const hadOwn = Object.prototype.hasOwnProperty.call(cryptoObj, "randomUUID");
  const previous = cryptoObj.randomUUID;
  Object.defineProperty(cryptoObj, "randomUUID", { value: undefined, configurable: true, writable: true });
  try {
    assert.equal(typeof cryptoObj.randomUUID, "undefined");
    const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
    assert.match(randomUuid(), uuidRe);
    assert.notEqual(randomUuid(), randomUuid());

    const { client, ws } = await connectedClient();
    const initReq = JSON.parse(ws.sent[0]);
    assert.match(initReq.params.client_instance_id, uuidRe);

    const sendPromise = client.mutate("turn.send", {
      session_id: "s-1",
      expected_seq: "0",
      content: [{ type: "text", text: "hi" }],
      delivery: "queue",
    });
    const sendReq = JSON.parse(ws.sent[ws.sent.length - 1]);
    assert.match(sendReq.params.command.id, uuidRe);
    ws.receiveJson({ jsonrpc: "2.0", id: sendReq.id, result: { accepted: true } });
    assert.deepEqual(await sendPromise, { accepted: true });

    const approvePromise = client.mutate("permission.reply", { permission_id: "perm-1", decision: "once" });
    const approveReq = JSON.parse(ws.sent[ws.sent.length - 1]);
    assert.match(approveReq.params.command.id, uuidRe);
    assert.notEqual(approveReq.params.command.id, sendReq.params.command.id);
    ws.receiveJson({ jsonrpc: "2.0", id: approveReq.id, result: { ok: true } });
    assert.deepEqual(await approvePromise, { ok: true });
    client.disconnect();
  } finally {
    if (hadOwn) Object.defineProperty(cryptoObj, "randomUUID", { value: previous, configurable: true, writable: true });
    else delete cryptoObj.randomUUID;
  }
});

test("23. handshake failure probes /auth/session and stops after 401 but retries on network errors", async () => {
  const realFetch = globalThis.fetch;
  try {
    globalThis.fetch = (async () => new Response("{}", { status: 401 })) as any;
    assert.equal(await probeAuthSession(), "invalid");
    globalThis.fetch = (async () => new Response("{}", { status: 403 })) as any;
    assert.equal(await probeAuthSession(), "invalid");
    globalThis.fetch = (async () => new Response("{}", { status: 500 })) as any;
    assert.equal(await probeAuthSession(), "unknown");
    globalThis.fetch = (async () => {
      throw new Error("offline");
    }) as any;
    assert.equal(await probeAuthSession(), "unknown");

    // 401：握手没打开就失败 → 停止重连并回到配对态 / 401 on the upgrade: stop retrying.
    globalThis.fetch = (async () => new Response("{}", { status: 401 })) as any;
    const notifications: any[] = [];
    MockWebSocket.instances = [];
    const client = new HarnessRpcClient({
      url: "ws://127.0.0.1:8787/rpc",
      WebSocketImpl: MockWebSocket as any,
      reconnectDelayMs: 5,
      onNotification: (n) => notifications.push(n),
    });
    const failed = client.connect().catch(() => null);
    const ws = MockWebSocket.instances[0];
    ws.close(1006, "handshake rejected");
    await failed;
    await new Promise((resolve) => setTimeout(resolve, 40));
    assert.equal(MockWebSocket.instances.length, 1, "revoked session must not retry");
    const warnings = notifications.filter((n) => n.type === "server.warning");
    assert.equal(warnings.length, 1);
    assert.equal(warnings[0].warning.code, "SESSION_REVOKED");
    client.disconnect();

    // 网络错误：照常退避重试 / Network errors keep backing off.
    globalThis.fetch = (async () => {
      throw new Error("offline");
    }) as any;
    MockWebSocket.instances = [];
    const retrying = new HarnessRpcClient({
      url: "ws://127.0.0.1:8787/rpc",
      WebSocketImpl: MockWebSocket as any,
      reconnectDelayMs: 5,
    });
    const failedAgain = retrying.connect().catch(() => null);
    MockWebSocket.instances[0].close(1006, "offline");
    await failedAgain;
    await new Promise((resolve) => setTimeout(resolve, 60));
    assert.ok(MockWebSocket.instances.length >= 2, "network errors must keep retrying");
    retrying.disconnect();
  } finally {
    globalThis.fetch = realFetch;
  }
});

test("W16d expired pair/local hashchange keeps exactly one initialized socket", async () => {
  const { watchLoginFragments } = await import("../src/pairingCore.ts");
  for (const hash of ["#p=01234567", "#local=" + "a".repeat(64)]) {
    const { client, ws } = await connectedClient();
    const before = MockWebSocket.instances.length;
    await client.connect();
    assert.equal(MockWebSocket.instances.length, before);
    const location = { hash: "", pathname: "/", search: "" };
    const handlers = new Set<() => void>();
    const target = {
      location,
      history: {
        replaceState() {
          location.hash = "";
        },
      },
      addEventListener(_n: string, f: () => void) {
        handlers.add(f);
      },
      removeEventListener(_n: string, f: () => void) {
        handlers.delete(f);
      },
    };
    let recoveries = 0;
    const watcher = watchLoginFragments(
      target,
      async () => false,
      async () => {
        recoveries++;
        if (!client.isConnected) await client.connect();
        return true;
      },
    );
    await watcher.initial;
    location.hash = hash;
    for (const f of handlers) f();
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(recoveries, 1);
    assert.equal(MockWebSocket.instances.length, before);
    assert.equal(client.isConnected, true);
    assert.equal(ws.readyState, 1);
    watcher.dispose();
    client.disconnect();
  }
});

test("E disconnect rejects old mutations and a retry gets a fresh Promise", async () => {
  MockWebSocket.instances = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: MockWebSocket as any,
    autoReconnect: false,
  });
  const open = client.connect();
  const ws = MockWebSocket.instances.at(-1)!;
  ws.open();
  const init = JSON.parse(ws.sent[0]);
  ws.receiveJson({
    jsonrpc: "2.0",
    id: init.id,
    result: { protocol: { major: 1, minor: 0 }, device: { id: "d", scopes: ["read", "send"] }, log_epoch: "e" },
  });
  await open;
  const old = client.mutate("turn.send", { session_id: "s", content: [] });
  const rejected = assert.rejects(old, /disconnect|closed/);
  client.disconnect();
  await rejected;
  const reconnect = client.connect();
  const next = MockWebSocket.instances.at(-1)!;
  next.open();
  const initialize = JSON.parse(next.sent[0]);
  next.receiveJson({
    jsonrpc: "2.0",
    id: initialize.id,
    result: { protocol: { major: 1, minor: 0 }, device: { id: "d", scopes: ["read", "send"] }, log_epoch: "e" },
  });
  await reconnect;
  const retry = client.mutate("turn.send", { session_id: "s", content: [] });
  assert.notEqual(retry, old);
  const request = JSON.parse(next.sent.at(-1)!);
  next.receiveJson({ jsonrpc: "2.0", id: request.id, result: { status: "queued" } });
  await retry;
  client.disconnect();
});
