import assert from "node:assert/strict";
import { test } from "node:test";
import { probeAuthSession } from "../../src/rpc/auth.ts";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { fakeSockets } from "../helpers/fakeSocket.ts";

test("a revoked device does not reconnect and the user is told", async () => {
  const { Socket, sockets } = fakeSockets();
  const notifications: any[] = [];
  const statuses: string[] = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: Socket,
    reconnectDelayMs: 5,
    onNotification: (n) => notifications.push(n),
    onStatusChange: (s) => statuses.push(s),
  });
  const connectP = client.connect();
  const ws = sockets[0];
  ws.open();
  const initReq = JSON.parse(ws.sent[0]);
  ws.receive({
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
  assert.equal(sockets.length, 1, "revoked devices must not reconnect");
  assert.ok(statuses.includes("disconnected"));
  client.disconnect();
});

test("a refused handshake asks for the login: 401 ends it, a network error tries again", async () => {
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
    const { Socket, sockets } = fakeSockets();
    const client = new HarnessRpcClient({
      url: "ws://127.0.0.1:8787/rpc",
      WebSocketImpl: Socket,
      reconnectDelayMs: 5,
      onNotification: (n) => notifications.push(n),
    });
    const failed = client.connect().catch(() => null);
    const ws = sockets[0];
    ws.close(1006, "handshake rejected");
    await failed;
    await new Promise((resolve) => setTimeout(resolve, 40));
    assert.equal(sockets.length, 1, "revoked session must not retry");
    const warnings = notifications.filter((n) => n.type === "server.warning");
    assert.equal(warnings.length, 1);
    assert.equal(warnings[0].warning.code, "SESSION_REVOKED");
    client.disconnect();

    // 网络错误：照常退避重试 / Network errors keep backing off.
    globalThis.fetch = (async () => {
      throw new Error("offline");
    }) as any;
    const offline = fakeSockets();
    const retrying = new HarnessRpcClient({
      url: "ws://127.0.0.1:8787/rpc",
      WebSocketImpl: offline.Socket,
      reconnectDelayMs: 5,
    });
    const failedAgain = retrying.connect().catch(() => null);
    offline.sockets[0].close(1006, "offline");
    await failedAgain;
    await new Promise((resolve) => setTimeout(resolve, 60));
    assert.ok(offline.sockets.length >= 2, "network errors must keep retrying");
    retrying.disconnect();
  } finally {
    globalThis.fetch = realFetch;
  }
});

// W5: initialize 失败后主动关闭 socket 并安排重连
test("a failed initialize closes the socket and tries again", async () => {
  class FakeWebSocket {
    static instances: FakeWebSocket[] = [];
    readyState = 0;
    binaryType = "blob";
    sent: string[] = [];
    closedWith: Array<{ code?: number; reason?: string }> = [];
    private listeners = new Map<string, Array<(ev: any) => void>>();

    url: string;
    protocols?: string[];
    constructor(url: string, protocols?: string[]) {
      this.url = url;
      this.protocols = protocols;
      FakeWebSocket.instances.push(this);
    }

    addEventListener(type: string, fn: (ev: any) => void) {
      const list = this.listeners.get(type) ?? [];
      list.push(fn);
      this.listeners.set(type, list);
    }

    send(data: string) {
      this.sent.push(data);
    }

    open() {
      this.readyState = 1;
      for (const fn of this.listeners.get("open") ?? []) fn({});
    }

    receive(obj: unknown) {
      const data = JSON.stringify(obj);
      for (const fn of this.listeners.get("message") ?? []) fn({ data });
    }

    close(code?: number, reason?: string) {
      this.closedWith.push({ code, reason });
      if (this.readyState === 3) return;
      this.readyState = 3;
      for (const fn of this.listeners.get("close") ?? []) fn({ code, reason });
    }
  }

  FakeWebSocket.instances = [];
  const statuses: string[] = [];
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: FakeWebSocket as any,
    reconnectDelayMs: 15,
    maxReconnectDelayMs: 15,
    onStatusChange: (status) => statuses.push(status),
  });

  const connectP = client.connect();
  const ws1 = FakeWebSocket.instances[0];
  ws1.open();
  const initReq = JSON.parse(ws1.sent[0]);
  assert.equal(initReq.method, "initialize");

  ws1.receive({
    jsonrpc: "2.0",
    id: initReq.id,
    error: { code: -32600, message: "bad protocol", data: { code: "BAD_PROTOCOL" } },
  });

  await assert.rejects(connectP, /bad protocol/);
  assert.deepEqual(ws1.closedWith, [{ code: 4003, reason: "initialize failed" }]);
  assert.ok(statuses.includes("error"));
  assert.ok(statuses.includes("disconnected"));

  // Wait for scheduled reconnect to create a second WebSocket instance
  await new Promise((r) => setTimeout(r, 40));
  assert.ok(FakeWebSocket.instances.length >= 2, "expected reconnect to open a new socket");

  client.disconnect();
});
