import assert from "node:assert/strict";
import { test } from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { RPC_SUBPROTOCOL } from "../../src/rpc/codec.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { InitializeResult } from "../../src/types.ts";
import { connectedClient } from "../helpers/connectedClient.ts";
import { event, orderedEvent } from "../helpers/events.ts";
import { fakeSockets } from "../helpers/fakeSocket.ts";

test("a reconnect resumes after the last event and gets the live blocks back", async () => {
  const { Socket, sockets } = fakeSockets();
  const notifications: any[] = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: Socket,
    reconnectDelayMs: 50000,
    onNotification: (n) => notifications.push(n),
  });

  // Connect #1
  const connectP = client.connect();
  const ws1 = sockets[0];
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
  ws1.receive({ jsonrpc: "2.0", id: initReq1.id, result: initRes });
  await connectP;

  // Baseline subscribe
  const subP = client.subscribe(["sess-1"], true);
  const subReq1 = JSON.parse(ws1.sent[1]);
  assert.equal(subReq1.params.mode, "baseline");
  ws1.receive({
    jsonrpc: "2.0",
    id: subReq1.id,
    result: { subscription_key: "sub-k", mode: "baseline", cut_gseq: "10" },
  });
  await subP;

  ws1.receive({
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
  ws1.receive({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: { subscription_key: "sub-k", gseq: "10", log_epoch: "epoch-1" },
  });

  ws1.receive({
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
  const ws2 = sockets[1];
  ws2.open();
  const initReq2 = JSON.parse(ws2.sent[0]);
  ws2.receive({ jsonrpc: "2.0", id: initReq2.id, result: initRes });
  await connectP2;

  const subP2 = client.subscribe(["sess-1"], true);
  const subReq2 = JSON.parse(ws2.sent[1]);
  assert.equal(subReq2.params.mode, "resume");
  assert.equal(subReq2.params.cursor.gseq, "10");
  ws2.receive({
    jsonrpc: "2.0",
    id: subReq2.id,
    result: { subscription_key: "sub-k", mode: "resume", cut_gseq: "12" },
  });
  await subP2;

  // The old connection's base must not be usable before a resume snapshot.
  const beforeResume = notifications.length;
  ws2.receive({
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
  ws2.receive({
    jsonrpc: "2.0",
    method: "stream.snapshot",
    params: {
      session_id: "sess-1",
      message_id: "msg-live-2",
      rev: "7",
      text: "Recovered live output",
    },
  });
  ws2.receive({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: { subscription_key: "sub-k", gseq: "12", log_epoch: "epoch-1" },
  });

  assert.ok(initReq2.params.features.includes("live_block_delta_v1"));
  // The view can clear live blocks when a previous queued run finally ends.
  ws2.receive({
    jsonrpc: "2.0",
    method: "event",
    params: orderedEvent("13", "1", "run.finished", { run_id: "previous" }),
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
  ws2.receive({ jsonrpc: "2.0", method: "stream.delta", params: delta });
  ws2.receive({ jsonrpc: "2.0", method: "stream.delta", params: delta });
  ws2.receive({ jsonrpc: "2.0", method: "stream.delta", params: { ...delta, base_rev: "8", rev: "11" } });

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

test("a connection lost during a resume does not move the cursor", async () => {
  const { client, ws } = await connectedClient({ log_epoch: "epoch-1" });
  client.feed.appliedCursor = { subscription_key: "sub-k", log_epoch: "epoch-1", gseq: "10" };

  const subP = client.subscribe(["sess-1"], true);
  const req1 = JSON.parse(ws.sent[1]);
  ws.receive({
    jsonrpc: "2.0",
    id: req1.id,
    result: { subscription_key: "sub-k", mode: "resume", cut_gseq: "15" },
  });
  await subP;

  // Replay event arrives before subscription.synced
  ws.receive({
    jsonrpc: "2.0",
    method: "event",
    params: orderedEvent("12", "2", "session.changed", { patch: { title: "Mid" } }),
  });
  // Disconnect before subscription.synced
  ws.close(1006, "dropped");

  assert.equal(client.appliedCursor?.gseq, "10");
  client.disconnect();
});

test("an event that could not be applied is never acknowledged", () => {
  let fail = true;
  const client = new HarnessRpcClient({
    url: "ws://localhost",
    onNotification() {
      if (fail) throw new Error("reducer failed");
    },
  });
  const cursor = { subscription_key: "k", log_epoch: "e", gseq: "1" };
  client.feed.appliedCursor = cursor;
  (client as any).feed.subscribePhase = "live";
  const event = JSON.stringify({ method: "event", params: orderedEvent("2", "1", "run.started", {}) });
  const watermark = JSON.stringify({ method: "subscription.watermark", params: { ...cursor, gseq: "3" } });
  for (const raw of [event, watermark]) {
    assert.throws(() => client.handleRawMessage(raw), /reducer failed/);
    assert.deepEqual(client.appliedCursor, cursor);
  }
  fail = false;
  client.handleRawMessage(event);
  assert.equal(client.appliedCursor?.gseq, "2");
  client.handleRawMessage(watermark);
  assert.equal(client.appliedCursor?.gseq, "3");
});

test("the checkpoint moves only after an event was applied", () => {
  const cursor = { subscription_key: "k", log_epoch: "e", gseq: "1" };
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://localhost",
    onNotification(note) {
      if (note.type === "event") state = reduceState(state, { type: "event.received", event: note.event });
    },
  });
  Object.assign(client.feed, {
    appliedCursor: cursor,
    activeSubscribeMode: "resume",
    subscribePhase: "resume_pending",
  });
  const deliver = (method: string, params: unknown) => {
    client.handleRawMessage(JSON.stringify({ method, params }));
    return client.appliedCursor?.gseq;
  };
  assert.equal(deliver("event", event(2, "session.created")), "1");
  assert.equal(deliver("subscription.synced", { ...cursor, gseq: "2" }), "2");
  assert.equal(deliver("event", event(3, "run.started")), "3");
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.gseq),
    ["2", "3"],
  );
});

for (const [code, codeName] of [
  [-32011, "RESET_REQUIRED"],
  [-32012, "CURSOR_EXPIRED"],
  [-32013, "CURSOR_AHEAD"],
] as const) {
  test(`8. resume receiving ${codeName} (${code}) clears cursor and falls back to baseline`, async () => {
    const { client, ws } = await connectedClient({ log_epoch: "epoch-1" });
    client.feed.appliedCursor = { subscription_key: "sub-k", log_epoch: "epoch-1", gseq: "10" };

    const subP = client.subscribe(["sess-1"], true);
    const req1 = JSON.parse(ws.sent[1]);
    assert.equal(req1.params.mode, "resume");
    ws.receive({
      jsonrpc: "2.0",
      id: req1.id,
      error: { code, message: codeName, data: { code_name: codeName } },
    });

    // Should automatically send baseline subscribe
    await new Promise((r) => setTimeout(r, 0));
    const req2 = JSON.parse(ws.sent[2]);
    assert.equal(req2.params.mode, "baseline");
    assert.equal(client.appliedCursor, null);
    ws.receive({
      jsonrpc: "2.0",
      id: req2.id,
      result: { subscription_key: "sub-k", mode: "baseline", cut_gseq: "15" },
    });
    const res = await subP;
    assert.equal(res.mode, "baseline");
    client.disconnect();
  });
}
