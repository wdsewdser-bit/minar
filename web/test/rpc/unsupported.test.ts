import assert from "node:assert/strict";
import { test } from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { RpcError } from "../../src/rpc/codec.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState, isMethodUnsupported } from "../../src/state/selectors.ts";
import { fakeSockets } from "../helpers/fakeSocket.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const METHODS = ["turn.send", "session.revert", "session.subagents"];

const { load, inRoot } = await mountServer();

const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");

const { RpcError: PageRpcError } = await load("/src/rpc/codec.ts");

const { createSubagentSync } = await load("/src/features/subagents/createSubagentSync.ts");

const { createAppStore } = await load("/src/state/store.ts");

test("a method that the server refuses is marked unavailable and nothing else changes", async () => {
  const { Socket, sockets } = fakeSockets();
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://127.0.0.1:8787/rpc",
    WebSocketImpl: Socket,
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
  const ws = sockets[0];
  ws.open();
  const initReq = JSON.parse(ws.sent[0]);
  ws.receive({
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
    mode: "both",
  });
  const req = JSON.parse(ws.sent[1]);
  ws.receive({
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

test("methods that the server does not offer are unavailable from the start", () => {
  const advertised = ["event.subscribe", "session.events"];
  assert.equal(isMethodUnsupported(advertised, {}, "event.subscribe"), false);
  assert.equal(isMethodUnsupported(advertised, {}, "turn.send"), true);
  assert.equal(isMethodUnsupported(advertised, {}, "tier.set"), true);
  assert.equal(isMethodUnsupported([], { "tier.set": true }, "tier.set"), true);
});

test("only a missing method is marked, a refused request keeps the feature and tells its reason", async () => {
  const { Socket, sockets } = fakeSockets();
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://test/rpc",
    WebSocketImpl: Socket,
    onCapabilityUnsupported: (method) => {
      state = reduceState(state, { type: "capability.unsupported", method });
    },
  });
  const connected = client.connect();
  const ws = sockets[0];
  ws.initialize({ capabilities: { methods: METHODS } });
  await connected;

  const reason = "当前模型不支持看图，请更换模型 / MODEL_VISION_UNSUPPORTED";
  const send = client.mutate("turn.send", {
    session_id: "s1",
    content: [{ type: "text", text: "What is in this picture?" }],
    delivery: "queue",
  });
  ws.fail(1, -32007, reason);
  await assert.rejects(
    send,
    (err: unknown) => err instanceof RpcError && !err.isCapabilityUnsupported && err.message === reason,
  );
  assert.equal(isMethodUnsupported(METHODS, state.connection.unsupportedMethods, "turn.send"), false);
  assert.equal(client.unsupportedMethods.size, 0);

  for (const [index, method, code, message] of [
    [2, "session.revert", -32007, "CAPABILITY_UNSUPPORTED"],
    [3, "session.subagents", -32601, "METHOD_NOT_FOUND"],
  ] as const) {
    const call = client.call(method, {} as never);
    ws.fail(index, code, message);
    await assert.rejects(call);
    assert.equal(isMethodUnsupported(METHODS, state.connection.unsupportedMethods, method), true, method);
  }
  client.disconnect();
});

test("a refused request with the code of a missing method is told", async () => {
  const notices: string[] = [];
  const safeRpc = createSafeRpc((action: { type: string; message?: string }) => {
    if (action.type === "notice.push") notices.push(action.message!);
  });
  const fail = (code: number, message: string) => () =>
    Promise.reject(new PageRpcError(code, message, "tier.set", message));
  await safeRpc(fail(-32007, "PERSISTENT_IS_SESSION_ONLY"));
  await safeRpc(fail(-32007, "CAPABILITY_UNSUPPORTED"));
  await safeRpc(fail(-32601, "METHOD_NOT_FOUND"));
  assert.deepEqual(notices, ["tier.set: PERSISTENT_IS_SESSION_ONLY"]);

  await inRoot(async () => {
    let error = new PageRpcError(-32007, "SESSION_NOT_READY", "session.subagents", "SESSION_NOT_READY");
    const sync = createSubagentSync({
      client: { call: () => Promise.reject(error) },
      state: () => createInitialState(),
      ready: () => false,
      activeSession: () => null,
      activeSessionId: () => null,
      agentsTabOpen: () => false,
    });
    await sync.refreshSubagents("s1");
    assert.equal(sync.subagentListErrors().s1, "SESSION_NOT_READY");
    error = new PageRpcError(-32007, "CAPABILITY_UNSUPPORTED", "session.subagents", "CAPABILITY_UNSUPPORTED");
    await sync.refreshSubagents("s2");
    assert.equal(sync.subagentListErrors().s2, undefined);
  });
});

test("a reconnect forgets what was unsupported", async () => {
  const { Socket, sockets } = fakeSockets();
  const { state, dispatch } = createAppStore();
  const client = new HarnessRpcClient({
    url: "ws://test/rpc",
    WebSocketImpl: Socket,
    reconnectDelayMs: 1,
    onReconnect: async () => {},
    onInitialized: (init) =>
      dispatch({
        type: "connection.initialized",
        serverInstanceId: init.server_instance_id,
        logEpoch: init.log_epoch,
        device: init.device,
        advertisedMethods: init.capabilities.methods ?? [],
      }),
    onCapabilityUnsupported: (method) => dispatch({ type: "capability.unsupported", method }),
  });
  const connected = client.connect();
  sockets[0].initialize({ capabilities: { methods: METHODS } });
  await connected;
  const revert = client.call("session.revert", {} as never);
  sockets[0].fail(1, -32007, "CAPABILITY_UNSUPPORTED");
  await assert.rejects(revert);
  const unsupported = () =>
    isMethodUnsupported(state().connection.advertisedMethods, state().connection.unsupportedMethods, "session.revert");
  assert.equal(unsupported(), true);

  sockets[0].close(1006);
  for (let i = 0; i < 200 && sockets.length < 2; i++) await new Promise((resolve) => setTimeout(resolve, 5));
  sockets[1].initialize({ capabilities: { methods: METHODS } });
  for (let i = 0; i < 20; i++) await Promise.resolve();
  assert.equal(unsupported(), false);
  assert.equal(client.unsupportedMethods.size, 0);
  client.disconnect();
});
