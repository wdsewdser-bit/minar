import assert from "node:assert/strict";
import { after, test } from "node:test";
import { createServer } from "vite";
import solid from "vite-plugin-solid";
import { HarnessRpcClient, RpcError } from "../src/rpcCore.ts";
import { createInitialState, isMethodUnsupported, reduceState } from "../src/stateCore.ts";
import type { DurableEvent } from "../src/types.ts";

// Browser reactive runtime: the store keeps the same merge semantics as in the page.
const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: false })],
  resolve: { conditions: ["browser"] },
  ssr: { resolve: { conditions: ["browser"], externalConditions: ["browser"] }, noExternal: ["solid-js"] },
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const solidReactive = await vite.ssrLoadModule("solid-js");
const { createAppStore } = await vite.ssrLoadModule("/src/state.tsx");
const { createSafeRpc } = await vite.ssrLoadModule("/src/appRpc.ts");
const { useSubagentSync } = await vite.ssrLoadModule("/src/hooks/useSubagentSync.ts");
const { RpcError: PageRpcError } = await vite.ssrLoadModule("/src/rpcCore.ts");

class MockWebSocket {
  static instances: MockWebSocket[] = [];
  readyState = 0;
  sent: string[] = [];
  private listeners = new Map<string, Array<(ev: unknown) => void>>();
  constructor() { MockWebSocket.instances.push(this); }
  addEventListener(type: string, fn: (ev: unknown) => void) { this.listeners.set(type, [...(this.listeners.get(type) ?? []), fn]); }
  send(data: string) { this.sent.push(data); }
  close(code = 1000, reason = "") { this.readyState = 3; this.emit("close", { code, reason }); }
  emit(type: string, ev: unknown) { for (const fn of this.listeners.get(type) ?? []) fn(ev); }
  receive(msg: unknown) { this.emit("message", { data: JSON.stringify(msg) }); }
  /** Answer the initialize request that every new socket sends first. */
  initialize(methods: string[]) {
    this.readyState = 1;
    this.emit("open", {});
    this.receive({ jsonrpc: "2.0", id: JSON.parse(this.sent[0]).id, result: {
      server_instance_id: "srv", protocol: { major: 1, minor: 0 }, device: { id: "dev", scopes: ["read", "send"] },
      limits: { max_frame_bytes: 1048576 }, capabilities: { methods }, log_epoch: "epoch",
    } });
  }
  fail(index: number, code: number, message: string) {
    this.receive({ jsonrpc: "2.0", id: JSON.parse(this.sent[index]).id, error: { code, message, data: { code_name: message } } });
  }
}

const METHODS = ["turn.send", "session.revert", "session.subagents"];

test("A1. only a missing method is marked unsupported; a business error keeps the feature and shows its reason", async () => {
  MockWebSocket.instances = [];
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://test/rpc",
    WebSocketImpl: MockWebSocket as never,
    onCapabilityUnsupported: (method) => { state = reduceState(state, { type: "capability.unsupported", method }); },
  });
  const connected = client.connect();
  const ws = MockWebSocket.instances[0];
  ws.initialize(METHODS);
  await connected;

  const reason = "当前模型不支持看图，请更换模型 / MODEL_VISION_UNSUPPORTED";
  const send = client.mutate("turn.send", { text: "看图" });
  ws.fail(1, -32007, reason);
  await assert.rejects(send, (err: unknown) => err instanceof RpcError && !err.isCapabilityUnsupported && err.message === reason);
  assert.equal(isMethodUnsupported(METHODS, state.connection.unsupportedMethods, "turn.send"), false);
  assert.equal(client.unsupportedMethods.size, 0);

  for (const [index, method, code, message] of [
    [2, "session.revert", -32007, "CAPABILITY_UNSUPPORTED"],
    [3, "session.subagents", -32601, "METHOD_NOT_FOUND"],
  ] as const) {
    const call = client.call(method, {});
    ws.fail(index, code, message);
    await assert.rejects(call);
    assert.equal(isMethodUnsupported(METHODS, state.connection.unsupportedMethods, method), true, method);
  }
  client.disconnect();
});

test("A1. safeRpc and the subagent list report a business error that shares the -32007 code", async () => {
  const notices: string[] = [];
  const safeRpc = createSafeRpc((action: { type: string; message?: string }) => { if (action.type === "notice.push") notices.push(action.message!); });
  const fail = (code: number, message: string) => () => Promise.reject(new PageRpcError(code, message, "tier.set", message));
  await safeRpc(fail(-32007, "PERSISTENT_IS_SESSION_ONLY"));
  await safeRpc(fail(-32007, "CAPABILITY_UNSUPPORTED"));
  await safeRpc(fail(-32601, "METHOD_NOT_FOUND"));
  assert.deepEqual(notices, ["tier.set: PERSISTENT_IS_SESSION_ONLY"]);

  await solidReactive.createRoot(async (dispose: () => void) => {
    let error = new PageRpcError(-32007, "SESSION_NOT_READY", "session.subagents", "SESSION_NOT_READY");
    const sync = useSubagentSync({
      client: { call: () => Promise.reject(error) }, state: () => createInitialState(), ready: () => false,
      activeSession: () => null, activeSessionId: () => null, boardPanelOpen: () => false, teamBoardOpen: () => false, subagentListOpen: () => false,
    });
    await sync.refreshSubagents("s1");
    assert.equal(sync.subagentListErrors().s1, "SESSION_NOT_READY");
    error = new PageRpcError(-32007, "CAPABILITY_UNSUPPORTED", "session.subagents", "CAPABILITY_UNSUPPORTED");
    await sync.refreshSubagents("s2");
    assert.equal(sync.subagentListErrors().s2, undefined);
    dispose();
  });
});

test("A1. a reconnect clears earlier unsupported marks", async () => {
  MockWebSocket.instances = [];
  const { state, dispatch } = createAppStore();
  const client = new HarnessRpcClient({
    url: "ws://test/rpc",
    WebSocketImpl: MockWebSocket as never,
    reconnectDelayMs: 1,
    onReconnect: () => {},
    onInitialized: (init) => dispatch({
      type: "connection.initialized", serverInstanceId: init.server_instance_id, logEpoch: init.log_epoch,
      device: init.device, advertisedMethods: init.capabilities.methods ?? [],
    }),
    onCapabilityUnsupported: (method) => dispatch({ type: "capability.unsupported", method }),
  });
  const connected = client.connect();
  MockWebSocket.instances[0].initialize(METHODS);
  await connected;
  const revert = client.call("session.revert", {});
  MockWebSocket.instances[0].fail(1, -32007, "CAPABILITY_UNSUPPORTED");
  await assert.rejects(revert);
  const unsupported = () => isMethodUnsupported(state().connection.advertisedMethods, state().connection.unsupportedMethods, "session.revert");
  assert.equal(unsupported(), true);

  MockWebSocket.instances[0].close(1006);
  for (let i = 0; i < 200 && MockWebSocket.instances.length < 2; i++) await new Promise((resolve) => setTimeout(resolve, 5));
  MockWebSocket.instances[1].initialize(METHODS);
  for (let i = 0; i < 20; i++) await Promise.resolve();
  assert.equal(unsupported(), false);
  assert.equal(client.unsupportedMethods.size, 0);
  client.disconnect();
});

const event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
  event_id: `evt-${seq}`, stream_id: "s1", seq: String(seq), gseq: String(seq), type, data, at_ms: seq,
} as unknown as DurableEvent);
const live = (id: string, text: string) => ({ session_id: "s1", message_id: id, rev: "1", text, role: "assistant" });
const baseline = (timeline: DurableEvent[]) => ({
  type: "baseline.commit", logEpoch: "epoch",
  baseline: { subscriptionKey: "k", mode: "baseline", cutGseq: "99", sessions: [], timeline, liveBlocks: [], sessionIds: ["s1"] },
});

test("B5. finished live blocks leave the store, so switching back never shows an old answer at the bottom", () => {
  const { state, dispatch } = createAppStore();
  const ids = () => Object.keys(state().sessions.s1.liveBlocks);
  dispatch(baseline([event(1, "session.created", { session_id: "s1", title: "t" })]));
  dispatch({ type: "stream.snapshot", block: live("m1", "第 1 轮的完整回答") });
  assert.deepEqual(ids(), ["m1"]);
  dispatch({ type: "event.received", event: event(2, "message.finalized", { message_id: "m1", role: "assistant", text: "第 1 轮的完整回答" }) });
  assert.deepEqual(ids(), [], "a finalized answer must not keep its live copy");

  // The window slid past m2 while another session was open: the new baseline no longer mentions it.
  dispatch({ type: "stream.snapshot", block: live("m2", "第 2 轮的回答") });
  dispatch(baseline([event(9, "session.changed", {})]));
  assert.deepEqual(ids(), []);
});
