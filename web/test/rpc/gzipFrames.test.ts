import assert from "node:assert/strict";
import test from "node:test";
import { gzipSync } from "node:zlib";
import { HarnessRpcClient, type RpcNotification } from "../../src/rpc/client.ts";
import { supportsGzipDecompression } from "../../src/rpc/codec.ts";

class MockWs {
  static instances: MockWs[] = [];
  readyState = 0;
  binaryType = "blob";
  sent: string[] = [];
  closedWith: Array<{ code?: number; reason?: string }> = [];
  private listeners = new Map<string, Array<(ev: any) => void>>();

  url: string;
  protocols?: string | string[];

  constructor(url: string, protocols?: string | string[]) {
    this.url = url;
    this.protocols = protocols;
    MockWs.instances.push(this);
  }

  addEventListener(type: string, fn: (ev: any) => void) {
    const list = this.listeners.get(type) ?? [];
    list.push(fn);
    this.listeners.set(type, list);
  }

  send(data: string) {
    this.sent.push(data);
  }

  close(code?: number, reason?: string) {
    this.closedWith.push({ code, reason });
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.emit("close", { code: code ?? 1000, reason: reason ?? "" });
  }

  open() {
    this.readyState = 1;
    this.emit("open", {});
  }

  receiveText(obj: unknown) {
    this.emit("message", { data: JSON.stringify(obj) });
  }

  receiveGzipArrayBuffer(obj: unknown) {
    const gz = gzipSync(Buffer.from(JSON.stringify(obj), "utf8"));
    const ab = gz.buffer.slice(gz.byteOffset, gz.byteOffset + gz.byteLength);
    this.emit("message", { data: ab });
  }

  receiveGzipBlob(obj: unknown) {
    const gz = gzipSync(Buffer.from(JSON.stringify(obj), "utf8"));
    this.emit("message", { data: new Blob([gz]) });
  }

  receiveRawBinary(bytes: Uint8Array) {
    this.emit("message", { data: bytes });
  }

  emit(type: string, ev: any) {
    for (const fn of this.listeners.get(type) ?? []) fn(ev);
  }
}

function makeInitReply(id: string, maxFrameBytes = 1024 * 1024) {
  return {
    jsonrpc: "2.0",
    id,
    result: {
      server_instance_id: "srv-1",
      protocol: { major: 1, minor: 0 },
      device: { id: "dev-1", scopes: ["read", "send"] },
      limits: { max_frame_bytes: maxFrameBytes },
      capabilities: {
        methods: ["event.subscribe"],
        timeline_window_v1: true,
        baseline_resume_v1: true,
        baseline_compact_v1: true,
        baseline_gzip_v1: true,
      },
      log_epoch: "epoch-1",
    },
  };
}

async function flushAsync() {
  for (let i = 0; i < 10; i++) {
    await new Promise((r) => setTimeout(r, 5));
  }
}

test("negotiates baseline_gzip_v1 only when DecompressionStream is supported", async () => {
  MockWs.instances = [];
  assert.equal(supportsGzipDecompression(), true);

  const client1 = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: MockWs as any,
    reconnectDelayMs: 50000,
  });
  const p1 = client1.connect();
  const ws1 = MockWs.instances[0]!;
  ws1.open();
  const init1 = JSON.parse(ws1.sent[0]!);
  assert.ok(init1.params.features.includes("baseline_gzip_v1"));
  ws1.receiveText(makeInitReply(init1.id));
  await p1;
  client1.disconnect();

  const orig = globalThis.DecompressionStream;
  (globalThis as any).DecompressionStream = undefined;
  try {
    assert.equal(supportsGzipDecompression(), false);
    const client2 = new HarnessRpcClient({
      url: "ws://test.invalid/rpc",
      WebSocketImpl: MockWs as any,
      reconnectDelayMs: 50000,
    });
    const p2 = client2.connect();
    const ws2 = MockWs.instances[1]!;
    ws2.open();
    const init2 = JSON.parse(ws2.sent[0]!);
    assert.equal(init2.params.features.includes("baseline_gzip_v1"), false);
    ws2.receiveText(makeInitReply(init2.id));
    await p2;
    client2.disconnect();
  } finally {
    globalThis.DecompressionStream = orig;
  }
});

test("preserves strict frame order across interleaved gzip binary and text frames", async () => {
  MockWs.instances = [];
  const notes: RpcNotification[] = [];
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: MockWs as any,
    reconnectDelayMs: 50000,
    onNotification: (n) => notes.push(n),
  });
  const conn = client.connect();
  const ws = MockWs.instances[0]!;
  assert.equal(ws.binaryType, "arraybuffer");
  ws.open();
  const initReq = JSON.parse(ws.sent[0]!);
  ws.receiveText(makeInitReply(initReq.id));
  await conn;

  const subPromise = client.subscribe(["s-1"], true);
  const subReq = JSON.parse(ws.sent[1]!);
  ws.receiveText({
    jsonrpc: "2.0",
    id: subReq.id,
    result: { subscription_key: "sub-1", cut_gseq: "10", log_epoch: "epoch-1" },
  });

  // Fire binary snapshot, sync text synced, binary Blob event, and sync text event back-to-back.
  ws.receiveGzipArrayBuffer({
    jsonrpc: "2.0",
    method: "subscription.snapshot",
    params: {
      subscription_key: "sub-1",
      cut_gseq: "10",
      chunk_index: "0",
      complete: true,
      timeline: [
        {
          event_id: "e-1",
          stream_id: "s-1",
          seq: "1",
          gseq: "10",
          type: "message.finalized",
          event_version: 1,
          at_ms: 1,
          data: { message_id: "m-1", role: "assistant", text: "hi" },
        },
      ],
      live_blocks: [],
    },
  });
  ws.receiveText({
    jsonrpc: "2.0",
    method: "subscription.synced",
    params: { subscription_key: "sub-1", gseq: "10", log_epoch: "epoch-1" },
  });
  ws.receiveGzipBlob({
    jsonrpc: "2.0",
    method: "event",
    params: {
      event_id: "e-2",
      stream_id: "s-1",
      seq: "2",
      gseq: "11",
      type: "example",
      event_version: 1,
      at_ms: 2,
      data: { order: 1 },
    },
  });
  ws.receiveText({
    jsonrpc: "2.0",
    method: "event",
    params: {
      event_id: "e-3",
      stream_id: "s-1",
      seq: "3",
      gseq: "12",
      type: "example",
      event_version: 1,
      at_ms: 3,
      data: { order: 2 },
    },
  });

  await subPromise;
  await flushAsync();

  assert.equal(notes.length, 3, `got notes: ${JSON.stringify(notes.map((n) => n.type))}`);
  assert.equal(notes[0]!.type, "baseline.commit");
  assert.equal(notes[1]!.type, "event");
  assert.equal((notes[1] as any).event.gseq, "11");
  assert.equal(notes[2]!.type, "event");
  assert.equal((notes[2] as any).event.gseq, "12");
  assert.equal(client.appliedCursor?.gseq, "12");
  client.disconnect();
});

test("enforces decompressed frame size limit, retains baseline checkpoint, and closes on decode error", async () => {
  MockWs.instances = [];
  const statuses: Array<{ status: string; detail?: string }> = [];
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: MockWs as any,
    reconnectDelayMs: 50000,
    onStatusChange: (status, detail) => statuses.push({ status, detail }),
  });

  const conn = client.connect();
  const ws = MockWs.instances[0]!;
  ws.open();
  const initReq = JSON.parse(ws.sent[0]!);
  ws.receiveText(makeInitReply(initReq.id, 256));
  await conn;

  const subPromise = client.subscribe(["s-1"], false).catch((e) => e);
  const subReq = JSON.parse(ws.sent[1]!);
  ws.receiveText({
    jsonrpc: "2.0",
    id: subReq.id,
    result: { subscription_key: "sub-1", cut_gseq: "10", log_epoch: "epoch-1" },
  });
  ws.receiveText({
    jsonrpc: "2.0",
    method: "subscription.snapshot",
    params: {
      subscription_key: "sub-1",
      cut_gseq: "10",
      chunk_index: "0",
      timeline: [],
      live_blocks: [],
      baseline_checkpoint: '{"cut":10,"after":5,"next_part":0,"proof":"p"}',
    },
  });

  // Exceeds 256-byte decompressed limit.
  ws.receiveGzipArrayBuffer({
    jsonrpc: "2.0",
    method: "subscription.snapshot",
    params: {
      subscription_key: "sub-1",
      cut_gseq: "10",
      chunk_index: "1",
      timeline: [{ padding: "x".repeat(400) }],
      live_blocks: [],
    },
  });

  // Wait for the async gzip frame to hit the size limit and close ws.
  await flushAsync();
  await subPromise;

  assert.ok(statuses.some((s) => s.status === "error" && /exceeds limit/i.test(s.detail ?? "")));
  assert.ok(statuses.some((s) => s.status === "disconnected"));
  assert.equal(ws.closedWith[0]?.code, 4002);

  // Reconnect (without manual disconnect, which clears partial baseline) should carry the retained baseline_checkpoint.
  const conn2 = client.connect();
  const ws2 = MockWs.instances[1]!;
  ws2.open();
  const initReq2 = JSON.parse(ws2.sent[0]!);
  ws2.receiveText(makeInitReply(initReq2.id, 1024 * 1024));
  await conn2;

  const sub2 = client.subscribe(["s-1"], false);
  const subReq2 = JSON.parse(ws2.sent[1]!);
  assert.equal(subReq2.params.baseline_checkpoint, '{"cut":10,"after":5,"next_part":0,"proof":"p"}');
  ws2.receiveText({
    jsonrpc: "2.0",
    id: subReq2.id,
    result: { subscription_key: "sub-1", cut_gseq: "10", log_epoch: "epoch-1" },
  });
  await sub2;

  // Also verify corrupt gzip closes and ignores subsequent queued text frames.
  const notificationsAfterCorrupt: RpcNotification[] = [];
  (client as any).opts.onNotification = (n: RpcNotification) => notificationsAfterCorrupt.push(n);
  ws2.receiveRawBinary(new Uint8Array([0x1f, 0x8b, 0x08, 0x00, 0xff, 0xff, 0x00]));
  ws2.receiveText({
    jsonrpc: "2.0",
    method: "event",
    params: {
      event_id: "e-late",
      stream_id: "s-1",
      seq: "1",
      gseq: "1",
      type: "example",
      event_version: 1,
      at_ms: 1,
      data: {},
    },
  });
  await flushAsync();
  assert.equal(ws2.closedWith[0]?.code, 4002);
  assert.equal(notificationsAfterCorrupt.length, 0);
  client.disconnect();
});

test("discards late decompression results from stale connections", async () => {
  MockWs.instances = [];
  const notes: RpcNotification[] = [];
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: MockWs as any,
    reconnectDelayMs: 50000,
    onNotification: (n) => notes.push(n),
  });

  const p1 = client.connect();
  const ws1 = MockWs.instances[0]!;
  ws1.open();
  const init1 = JSON.parse(ws1.sent[0]!);
  ws1.receiveText(makeInitReply(init1.id));
  await p1;

  // Start async gzip decompression on ws1, then immediately disconnect and reconnect on ws2.
  ws1.receiveGzipArrayBuffer({
    jsonrpc: "2.0",
    method: "event",
    params: {
      event_id: "stale",
      stream_id: "s-1",
      seq: "1",
      gseq: "99",
      type: "example",
      event_version: 1,
      at_ms: 1,
      data: {},
    },
  });
  client.disconnect();

  const p2 = client.connect();
  const ws2 = MockWs.instances[1]!;
  ws2.open();
  const init2 = JSON.parse(ws2.sent[0]!);
  ws2.receiveText(makeInitReply(init2.id));
  await p2;

  await flushAsync();
  assert.equal(notes.length, 0, "stale connection frame must not leak into new connection");
  client.disconnect();
});

test("broken compact baseline on text and gzip frames retries whole bodies, then pauses until explicit reconnect", async () => {
  MockWs.instances = [];
  let paused = 0;
  const notes: RpcNotification[] = [];
  const client = new HarnessRpcClient({
    url: "ws://test.invalid/rpc",
    WebSocketImpl: MockWs as any,
    reconnectDelayMs: 50_000,
    onRecoveryPaused: () => paused++,
    onNotification: (n) => notes.push(n),
  });
  try {
    for (let i = 0; i < 4; ++i) {
      const opening = client.connect();
      const ws = MockWs.instances.at(-1)!;
      ws.open();
      const init = JSON.parse(ws.sent[0]);
      assert.equal(init.params.features.includes("baseline_compact_v1"), i === 0);
      ws.receiveText(makeInitReply(init.id));
      await opening;
      const sub = client.setTimelineSession("s");
      const rejected = i < 3 ? assert.rejects(sub, /closed during subscription/) : undefined;
      await Promise.resolve();
      const request = JSON.parse(ws.sent[1]);
      assert.equal(request.params.mode, "baseline");
      assert.equal(request.params.baseline_checkpoint, undefined);
      ws.receiveText({ id: request.id, result: {} });
      const snapshot = {
        method: "subscription.snapshot",
        params: {
          chunk_index: "0",
          complete: true,
          subscription_key: "sub",
          cut_gseq: "2",
          baseline_checkpoint: "discard-me",
          timeline:
            i < 3 ? [{ type: "message.finalized", data: { message_id: "m", baseline_from_parts: { text: "1" } } }] : [],
        },
      };
      const sync = { method: "subscription.synced", params: { subscription_key: "sub", gseq: "2" } };
      if (i === 1) {
        ws.receiveText(sync);
        ws.receiveGzipArrayBuffer(snapshot);
      } else {
        ws.receiveText(snapshot);
        ws.receiveText(sync);
      }
      if (rejected) {
        await rejected;
        assert.equal(ws.closedWith[0]?.code, 4002);
        assert.equal(paused, i === 2 ? 1 : 0);
        assert.equal(notes.length, 0);
      } else {
        await sub;
        assert.equal(notes[0].type, "baseline.commit");
      }
    }
  } finally {
    client.disconnect();
  }
});
