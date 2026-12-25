import assert from "node:assert/strict";
import { test } from "node:test";
import { HarnessRpcClient, type WsLike } from "../../src/rpc/client.ts";
import { answer, connectedClient, nextTurn, syncBaseline } from "../helpers/connectedClient.ts";

class StubSocket implements WsLike {
  static instances: StubSocket[] = [];
  readonly url: string;
  readyState = 0;
  sent: Array<Record<string, unknown>> = [];
  private listeners = new Map<string, Set<(ev: unknown) => void>>();

  constructor(url: string) {
    this.url = url;
    StubSocket.instances.push(this);
  }

  addEventListener(type: string, fn: (ev: unknown) => void) {
    if (!this.listeners.has(type)) this.listeners.set(type, new Set());
    this.listeners.get(type)!.add(fn);
  }

  removeEventListener(type: string, fn: (ev: unknown) => void) {
    this.listeners.get(type)?.delete(fn);
  }

  send(payload: string) {
    this.sent.push(JSON.parse(payload));
  }

  close() {
    this.readyState = 3;
    this.emit("close", { code: 1000, reason: "" });
  }

  open() {
    this.readyState = 1;
    this.emit("open", {});
  }

  receiveJson(obj: unknown) {
    this.emit("message", { data: JSON.stringify(obj) });
  }

  private emit(type: string, ev: unknown) {
    for (const fn of this.listeners.get(type) ?? []) fn(ev);
  }
}

test("another timeline waits for the sync mark, replaces the subscription and skips sessions chosen in between", async () => {
  const { client, ws } = await connectedClient();
  try {
    const pending = client.setTimelineSession("first");
    await nextTurn();
    answer(ws, 1, { subscription_key: "first", mode: "baseline", cut_gseq: "12" });
    client.setTimelineSession("skipped");
    client.setTimelineSession("last");
    await nextTurn();
    assert.equal(ws.sent.length, 2, "acceptance is not the replay barrier");
    syncBaseline(ws, "first");
    await nextTurn();
    assert.deepEqual(JSON.parse(ws.sent[2]).params.session_ids, ["last"]);
    answer(ws, 2, { subscription_key: "last", mode: "baseline", cut_gseq: "12" });
    syncBaseline(ws, "last");
    await pending;
  } finally {
    client.disconnect();
  }
});

test("a repair waits for the running sync, then asks for the same timeline without a cursor", async () => {
  const { client, ws } = await connectedClient();
  try {
    const pending = client.setTimelineSession("s");
    await nextTurn();
    answer(ws, 1, { subscription_key: "s", mode: "baseline", cut_gseq: "12" });
    assert.equal(client.rebaselineTimeline(), pending);
    assert.equal(client.rebaselineTimeline(), pending);
    await nextTurn();
    assert.equal(ws.sent.length, 2);
    syncBaseline(ws, "s");
    await nextTurn();
    assert.deepEqual(JSON.parse(ws.sent[2]).params, { session_ids: ["s"], include_global: true, mode: "baseline" });
    answer(ws, 2, { subscription_key: "s", mode: "baseline", cut_gseq: "12" });
    syncBaseline(ws, "s");
    await pending;
  } finally {
    client.disconnect();
  }
});

test("a gap in the live text asks for the timeline again", async () => {
  StubSocket.instances = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:0/ws",
    WebSocketImpl: StubSocket as unknown as typeof WebSocket,
  });
  try {
    const connectPromise = client.connect();
    const ws = StubSocket.instances[0];
    assert.ok(ws);
    ws.open();
    const initReq = ws.sent.find((m) => m.method === "initialize");
    assert.ok(initReq);
    ws.receiveJson({
      jsonrpc: "2.0",
      id: initReq.id,
      result: {
        protocol: { major: 1, minor: 0 },
        server: { name: "harness", version: "0.2.4" },
        log_epoch: "ep-1",
        capabilities: { live_block_delta_v1: true, methods: ["event.subscribe", "turn.send"] },
        device: { id: "d1", scopes: ["read", "send"] },
      },
    });
    await connectPromise;

    const syncPromise = client.setTimelineSession("s1");
    await new Promise((r) => setTimeout(r, 0));
    const subReq = ws.sent.find((m) => m.method === "event.subscribe");
    assert.ok(subReq);
    ws.receiveJson({
      jsonrpc: "2.0",
      id: subReq.id,
      result: { subscription_key: "sub-1", cut_gseq: "10", log_epoch: "ep-1", mode: "baseline" },
    });
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "subscription.snapshot",
      params: {
        subscription_key: "sub-1",
        cut_gseq: "10",
        chunk_index: "0",
        complete: true,
        timeline: [],
        live_blocks: [],
      },
    });
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "subscription.synced",
      params: { subscription_key: "sub-1", gseq: "10", log_epoch: "ep-1" },
    });
    await syncPromise;

    const sentBefore = ws.sent.filter((m) => m.method === "event.subscribe").length;

    // Seed rev "1" via stream.snapshot, then jump forward to base_rev "5" -> must trigger rebaseline event.subscribe!
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "stream.snapshot",
      params: { session_id: "s1", message_id: "m1", rev: "1", text: "hi", role: "assistant" },
    });
    ws.receiveJson({
      jsonrpc: "2.0",
      method: "stream.delta",
      params: { session_id: "s1", message_id: "m1", rev: "6", base_rev: "5", text: { append: "gap" } },
    });
    await new Promise((r) => setTimeout(r, 15));
    const sentAfter = ws.sent.filter((m) => m.method === "event.subscribe").length;
    assert.equal(sentAfter, sentBefore + 1, "forward base_rev gap should rebaseline via event.subscribe");
  } finally {
    client.disconnect();
  }
});
