import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { after, test } from "node:test";
import { ComposerDrafts } from "../src/composerDraftCore.ts";
import { SessionRevisions } from "../src/interactionCore.ts";
import { HarnessRpcClient, RpcError } from "../src/rpcCore.ts";
import * as settingsCore from "../src/settingsCore.ts";
import { createInitialState, isMethodUnsupported, reduceState } from "../src/stateCore.ts";
import type { DurableEvent } from "../src/types.ts";
import { extractDiffFilesFromEvents } from "../src/workbenchRpc.ts";
import { findAll, mountable, mountWith, textOf } from "./mountNodes.ts";
import { cssRule, flatSource } from "./source.ts";
import { createServer } from "./viteServer.ts";

// Browser reactive runtime: the store keeps the same merge semantics as in the page.
const vite = await createServer({
  configFile: false,
  plugins: mountable(),
  resolve: { conditions: ["browser"] },
  ssr: { resolve: { conditions: ["browser"], externalConditions: ["browser"] }, noExternal: ["solid-js"] },
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());
const solidReactive = await vite.ssrLoadModule("solid-js");
const { unwrap } = await vite.ssrLoadModule("solid-js/store");
const { createAppStore, createLogMemo } = await vite.ssrLoadModule("/src/state.tsx");
const { createSafeRpc } = await vite.ssrLoadModule("/src/appRpc.ts");
const { useSubagentSync } = await vite.ssrLoadModule("/src/hooks/useSubagentSync.ts");
const { useSessionCrud } = await vite.ssrLoadModule("/src/hooks/useSessionCrud.ts");
const { useComposerSubmit, UNCONFIRMED_SEND_HINT } = await vite.ssrLoadModule("/src/hooks/useComposerSubmit.ts");
const { createInspectorData } = await vite.ssrLoadModule("/src/appInspectorData.ts");
const { Markdown } = await vite.ssrLoadModule("/src/Markdown.tsx");
const { ApprovalCards } = await vite.ssrLoadModule("/src/Composer.tsx");
const { WorkbenchInspector } = await vite.ssrLoadModule("/src/WorkbenchInspector.tsx");
const { FeaturesSection } = await vite.ssrLoadModule("/src/settings/FeaturesSection.tsx");
const { AutomationsSection } = await vite.ssrLoadModule("/src/settings/AutomationsSection.tsx");
const { CommandPalette } = await vite.ssrLoadModule("/src/CommandPalette.tsx");
const { SessionPanel } = await vite.ssrLoadModule("/src/Sidebar.tsx");
const { ChatImageThumbs, sessionImages } = await vite.ssrLoadModule("/src/ChatImagePreview.tsx");
const { MessageList } = await vite.ssrLoadModule("/src/Messages.tsx");
const nodes = await vite.ssrLoadModule("virtual:nodes");
const { RpcError: PageRpcError, RpcUnconfirmedError: PageUnconfirmedError } =
  await vite.ssrLoadModule("/src/rpcCore.ts");

/** Runs in a reactive root and always disposes it, so a failed assertion cannot leave timers behind. */
const inRoot = (run: () => Promise<void>) =>
  solidReactive.createRoot(async (dispose: () => void) => {
    try {
      await run();
    } finally {
      dispose();
    }
  });

class MockWebSocket {
  static instances: MockWebSocket[] = [];
  readyState = 0;
  sent: string[] = [];
  private listeners = new Map<string, Array<(ev: unknown) => void>>();
  constructor() {
    MockWebSocket.instances.push(this);
  }
  addEventListener(type: string, fn: (ev: unknown) => void) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), fn]);
  }
  send(data: string) {
    this.sent.push(data);
  }
  close(code = 1000, reason = "") {
    this.readyState = 3;
    this.emit("close", { code, reason });
  }
  emit(type: string, ev: unknown) {
    for (const fn of this.listeners.get(type) ?? []) fn(ev);
  }
  receive(msg: unknown) {
    this.emit("message", { data: JSON.stringify(msg) });
  }
  /** Answer the initialize request that every new socket sends first. */
  initialize(methods: string[]) {
    this.readyState = 1;
    this.emit("open", {});
    this.receive({
      jsonrpc: "2.0",
      id: JSON.parse(this.sent[0]).id,
      result: {
        server_instance_id: "srv",
        protocol: { major: 1, minor: 0 },
        device: { id: "dev", scopes: ["read", "send"] },
        limits: { max_frame_bytes: 1048576 },
        capabilities: { methods },
        log_epoch: "epoch",
      },
    });
  }
  fail(index: number, code: number, message: string) {
    this.receive({
      jsonrpc: "2.0",
      id: JSON.parse(this.sent[index]).id,
      error: { code, message, data: { code_name: message } },
    });
  }
}

const METHODS = ["turn.send", "session.revert", "session.subagents"];

test("A1. only a missing method is marked unsupported; a business error keeps the feature and shows its reason", async () => {
  MockWebSocket.instances = [];
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://test/rpc",
    WebSocketImpl: MockWebSocket as never,
    onCapabilityUnsupported: (method) => {
      state = reduceState(state, { type: "capability.unsupported", method });
    },
  });
  const connected = client.connect();
  const ws = MockWebSocket.instances[0];
  ws.initialize(METHODS);
  await connected;

  const reason = "当前模型不支持看图，请更换模型 / MODEL_VISION_UNSUPPORTED";
  const send = client.mutate("turn.send", { text: "看图" });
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
    const call = client.call(method, {});
    ws.fail(index, code, message);
    await assert.rejects(call);
    assert.equal(isMethodUnsupported(METHODS, state.connection.unsupportedMethods, method), true, method);
  }
  client.disconnect();
});

test("A1. safeRpc and the subagent list report a business error that shares the -32007 code", async () => {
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
    const sync = useSubagentSync({
      client: { call: () => Promise.reject(error) },
      state: () => createInitialState(),
      ready: () => false,
      activeSession: () => null,
      activeSessionId: () => null,
      boardPanelOpen: () => false,
      teamBoardOpen: () => false,
      subagentListOpen: () => false,
    });
    await sync.refreshSubagents("s1");
    assert.equal(sync.subagentListErrors().s1, "SESSION_NOT_READY");
    error = new PageRpcError(-32007, "CAPABILITY_UNSUPPORTED", "session.subagents", "CAPABILITY_UNSUPPORTED");
    await sync.refreshSubagents("s2");
    assert.equal(sync.subagentListErrors().s2, undefined);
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
  MockWebSocket.instances[0].initialize(METHODS);
  await connected;
  const revert = client.call("session.revert", {});
  MockWebSocket.instances[0].fail(1, -32007, "CAPABILITY_UNSUPPORTED");
  await assert.rejects(revert);
  const unsupported = () =>
    isMethodUnsupported(state().connection.advertisedMethods, state().connection.unsupportedMethods, "session.revert");
  assert.equal(unsupported(), true);

  MockWebSocket.instances[0].close(1006);
  for (let i = 0; i < 200 && MockWebSocket.instances.length < 2; i++)
    await new Promise((resolve) => setTimeout(resolve, 5));
  MockWebSocket.instances[1].initialize(METHODS);
  for (let i = 0; i < 20; i++) await Promise.resolve();
  assert.equal(unsupported(), false);
  assert.equal(client.unsupportedMethods.size, 0);
  client.disconnect();
});

const event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent =>
  ({
    event_id: `evt-${seq}`,
    stream_id: "s1",
    seq: String(seq),
    gseq: String(seq),
    type,
    data,
    at_ms: seq,
  }) as unknown as DurableEvent;
const live = (id: string, text: string) => ({ session_id: "s1", message_id: id, rev: "1", text, role: "assistant" });
const baseline = (timeline: DurableEvent[]) => ({
  type: "baseline.commit",
  logEpoch: "epoch",
  baseline: {
    subscriptionKey: "k",
    mode: "baseline",
    cutGseq: "99",
    sessions: [],
    timeline,
    liveBlocks: [],
    sessionIds: ["s1"],
  },
});

test("B5. finished live blocks leave the store, so switching back never shows an old answer at the bottom", () => {
  const { state, dispatch } = createAppStore();
  const ids = () => Object.keys(state().sessions.s1.liveBlocks);
  dispatch(baseline([event(1, "session.created", { session_id: "s1", title: "t" })]));
  dispatch({ type: "stream.snapshot", block: live("m1", "第 1 轮的完整回答") });
  assert.deepEqual(ids(), ["m1"]);
  dispatch({
    type: "event.received",
    event: event(2, "message.finalized", { message_id: "m1", role: "assistant", text: "第 1 轮的完整回答" }),
  });
  assert.deepEqual(ids(), [], "a finalized answer must not keep its live copy");

  // The window slid past m2 while another session was open: the new baseline no longer mentions it.
  dispatch({ type: "stream.snapshot", block: live("m2", "第 2 轮的回答") });
  dispatch(baseline([event(9, "session.changed", {})]));
  assert.deepEqual(ids(), []);
});

test("A2. the inspector starts closed where it would cover the chat, and a stored choice still wins", async () => {
  const saved = ["localStorage", "matchMedia"].map(
    (key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const,
  );
  const openOnLoad = async (name: string, wide: boolean, stored: string | null) => {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      value: { getItem: (key: string) => (/inspector.*open/i.test(key) ? stored : null) },
    });
    Object.defineProperty(globalThis, "matchMedia", { configurable: true, value: () => ({ matches: wide }) });
    return (await import(`../src/prefs.ts?${name}`)).inspectorOpenPref();
  };
  try {
    assert.equal(await openOnLoad("phone", false, null), false);
    assert.equal(await openOnLoad("desktop", true, null), true);
    assert.equal(await openOnLoad("phone-opened", false, "true"), true);
    assert.equal(await openOnLoad("desktop-closed", true, "false"), false);
  } finally {
    for (const [key, descriptor] of saved) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});

const settled = () => new Promise((resolve) => setTimeout(resolve, 0));

/** Inspector data with every method advertised; a test overrides only what it observes. */
const inspectorData = (client: unknown, overrides: Record<string, unknown> = {}) =>
  createInspectorData({
    client,
    safeRpc: createSafeRpc(() => {}),
    ready: () => true,
    inspectorOpen: () => false,
    inspectorTab: () => "ledger",
    activeSession: () => ({ session_id: "s1" }),
    activeEvents: () => [],
    advertisedMethods: () => ["ledger.update", "job.list", "daemon.list", "automation.list"],
    unsupportedMethods: () => ({}),
    autoMakefun: () => undefined,
    setActionFeedback: () => {},
    refreshSessionDirectory: async () => true,
    ...overrides,
  });

test("A3. ledger note buttons work while idle and pause only during an action", async () => {
  await inRoot(async () => {
    let finish = () => {};
    const sent: unknown[] = [];
    const data = inspectorData({
      mutate: (_method: string, params: unknown) => {
        sent.push(params);
        return new Promise<void>((resolve) => {
          finish = resolve;
        });
      },
    });
    assert.equal(data.ledgerNoteActions().disabled, false);
    data.ledgerNoteActions().onUpdateStatus("n1", "done");
    assert.equal(data.ledgerNoteActions().disabled, true);
    finish();
    await settled();
    assert.equal(data.ledgerNoteActions().disabled, false);
    assert.deepEqual(sent, [{ session_id: "s1", action: "upsert", note_id: "n1", status: "done" }]);
    assert.equal(inspectorData({}, { advertisedMethods: () => [] }).ledgerNoteActions(), undefined);
  });
});

/** Session actions against a stub server; a test overrides only what it observes. */
const sessionCrud = (overrides: Record<string, unknown>, state = createInitialState()) => {
  state.connection.advertisedMethods = ["session.fork"];
  return useSessionCrud({
    client: {},
    safeRpc: createSafeRpc(() => {}),
    state: () => state,
    dispatch: () => {},
    ready: () => true,
    canManage: () => true,
    activeSession: () => ({ session_id: "s1", title: "原会话" }),
    activeSessions: () => [],
    draftSession: () => "s1",
    composerDrafts: {},
    firstSession: {},
    sessionRevisions: new SessionRevisions(),
    tierReady: () => true,
    providerReady: () => true,
    providerUnavailable: () => false,
    refreshSessionDirectory: async () => true,
    purgeSessionCaches: () => {},
    setSessionFilter: () => {},
    leaveSettings: () => true,
    setSheet: () => {},
    setUsageRefreshPending: () => {},
    setActionFeedback: () => {},
    ...overrides,
  });
};

test("A4. every way out of settings asks about unsaved edits", async () => {
  const read = (path: string) => readFileSync(new URL(`../src/${path}`, import.meta.url), "utf8");
  const leaves = (text: string) => text.match(/setView\("chat"\)/g)?.length ?? 0;
  assert.equal(leaves(read("App.tsx")), 1, "only leaveSettings() may switch back to the chat");
  for (const file of readdirSync(new URL("../src/hooks/", import.meta.url)))
    assert.equal(leaves(read(`hooks/${file}`)), 0, file);

  await inRoot(async () => {
    let asked = 0;
    const crud = sessionCrud({
      client: { mutate: async () => ({ session_id: "s2" }) },
      leaveSettings: () => {
        asked += 1;
        return false;
      },
    });
    await crud.handleForkSession();
    assert.equal(asked, 1);
  });
});

test("B13. a second click after a lost create receipt confirms the same session instead of creating another", async () => {
  await inRoot(async () => {
    const calls: Array<{ params: Record<string, unknown>; commandId?: string }> = [];
    let answer: () => unknown = () => {
      throw new PageUnconfirmedError("session.create", "连接已断开");
    };
    const state = createInitialState();
    const crud = sessionCrud(
      {
        client: {
          mutate: async (_method: string, params: Record<string, unknown>, options?: { commandId?: string }) => {
            calls.push({ params, commandId: options?.commandId });
            return answer();
          },
        },
      },
      state,
    );
    const submit = () => crud.handleConfirmCreateSession({ preventDefault() {} } as Event);
    crud.openCreateModal();
    await submit();
    assert.ok(crud.createError(), "the dialog explains the lost receipt");
    // The directory caught up meanwhile, so a fresh request would carry another default title.
    state.sessions.s9 = { session_id: "s9" } as never;
    await submit();
    assert.ok(calls[0].commandId);
    assert.deepEqual(calls[1], calls[0]);

    crud.setCreateTitle("换个标题");
    await submit();
    assert.notEqual(calls[2].commandId, calls[0].commandId, "an edited form is a new request");
    answer = () => {
      throw new PageRpcError(-32602, "INVALID_PARAMS", "session.create", "INVALID_PARAMS");
    };
    await submit();
    answer = () => ({ session_id: "s2" });
    await submit();
    assert.notEqual(calls[4].commandId, calls[3].commandId, "a definite refusal ends the old request");
    assert.equal(crud.createModalOpen(), false);
  });
});

test("B14. text that a reload would lose is reported, text kept in local drafts is not", () => {
  const rows = new Map<string, string>();
  const storage = {
    getItem: (key: string) => rows.get(key) ?? null,
    setItem: (key: string, value: string) => void rows.set(key, value),
    removeItem: (key: string) => void rows.delete(key),
  };
  const drafts = new ComposerDrafts();
  drafts.bind(storage as unknown as Storage, "epoch", "dev", () => {});
  assert.equal(drafts.unsaved(), false);
  drafts.set("s1", " \n");
  assert.equal(drafts.unsaved(), false, "blank text is not worth a prompt");
  drafts.set("s1", "没发出的长文字");
  assert.equal(drafts.unsaved(), true);
  drafts.enableLocal(true);
  assert.equal(drafts.unsaved(), false);
  drafts.set(undefined, "首页还没归到会话的文字");
  assert.equal(drafts.unsaved(), true, "home text has no session to be stored under");
  drafts.set(undefined, "");
  drafts.set("s1", "长".repeat(32_001));
  assert.equal(drafts.unsaved(), true, "over the local limit nothing is stored");
  assert.match(
    flatSource("App.tsx"),
    /beforeUnload = .*settingsDirty\(\).*composerDrafts\.unsaved\(\).*attachmentDrafts\.hasDraft\(\)/,
  );
});

test("B15/B17. the jobs tab never shows another session's jobs, and a failed read says so", async () => {
  await inRoot(async () => {
    const [session, setSession] = solidReactive.createSignal({ session_id: "a" });
    const pending: Record<string, { resolve: (value: unknown) => void; reject: (err: unknown) => void }> = {};
    const data = inspectorData(
      {
        call: (method: string, params: { session_id: string }) =>
          method === "job.list"
            ? new Promise((resolve, reject) => {
                pending[params.session_id] = { resolve, reject };
              })
            : Promise.resolve({ daemons: [{ daemon_id: `d-${params.session_id}` }] }),
      },
      { activeSession: session, inspectorOpen: () => true, inspectorTab: () => "jobs" },
    );
    const seen = () => [
      ...data.jobs().map((job: { job_id: string }) => job.job_id),
      ...data.daemons().map((dm: { daemon_id: string }) => dm.daemon_id),
    ];
    const jobs = (id: string) => ({ jobs: [{ job_id: id, kind: "bash", state: "running" }] });
    await settled();
    pending.a.resolve(jobs("job-a"));
    await settled();
    assert.deepEqual(seen(), ["job-a", "d-a"]);

    void data.refreshJobsAndDaemons();
    const late = pending.a;
    setSession({ session_id: "b" });
    assert.deepEqual(seen(), [], "the old session's rows leave at once");
    await settled();
    pending.b.resolve(jobs("job-b"));
    await settled();
    late.resolve(jobs("job-a"));
    await settled();
    assert.deepEqual(seen(), ["job-b", "d-b"], "a late answer for the old session is dropped");

    void data.refreshJobsAndDaemons();
    pending.b.reject(new PageRpcError(-32000, "STORE_BUSY", "job.list", "STORE_BUSY"));
    await settled();
    assert.match(data.jobsError(), /STORE_BUSY/);
    assert.deepEqual(seen(), ["job-b", "d-b"], "a failed read keeps the last known rows");
  });
});

test("B17. a failed automation read is reported instead of looking empty", async () => {
  await inRoot(async () => {
    let fail = true;
    const data = inspectorData({
      call: async () => {
        if (fail) throw new PageRpcError(-32000, "STORE_BUSY", "automation.list", "STORE_BUSY");
        return { automations: [] };
      },
    });
    await data.refreshAutomations();
    assert.match(data.autoError(), /STORE_BUSY/);
    fail = false;
    await data.refreshAutomations();
    assert.equal(data.autoError(), "");
  });
});

test("B16. an unconfirmed “继续” keeps its command for a retry instead of claiming it was not sent", async (t) => {
  await inRoot(async () => {
    const [state, setState] = solidReactive.createSignal(createInitialState());
    state().connection.device = { id: "dev", scopes: ["send"] } as never;
    state().sessions.s1 = { session_id: "s1", lastSeq: "4", events: [] } as never;
    state().activeSessionId = "s1";
    setState({ ...state() });
    const sent: Array<{ params: { text: string }; commandId?: string }> = [];
    let answer: () => unknown = () => {
      throw new PageUnconfirmedError("turn.send", "连接已断开");
    };
    let feedback = "";
    // Every answer comes three minutes later, past the two-minute retry limit.
    t.mock.timers.enable({ apis: ["Date"], now: Date.now() });
    const drafts = new ComposerDrafts();
    const composer = useComposerSubmit({
      client: {
        initResult: { device: { id: "dev" } },
        isConnected: true,
        mutate: async (_method: string, params: { text: string }, options?: { commandId?: string }) => {
          sent.push({ params, commandId: options?.commandId });
          t.mock.timers.setTime(Date.now() + 180_000);
          return answer();
        },
      },
      safeRpc: createSafeRpc(() => {}),
      state,
      dispatch: () => {},
      ready: () => true,
      running: () => false,
      view: () => "chat",
      authSession: () => ({ device_id: "dev" }),
      activeSession: () => state().sessions.s1,
      activeSessionId: () => "s1",
      activeArchived: () => false,
      creating: () => false,
      providers: () => [],
      catalogState: () => "unknown",
      checkWaitExpired: () => true,
      providerStatus: () => undefined,
      currentTarget: () => ({ provider_id: "", model_id: "" }),
      isUnsupported: () => false,
      firstSession: {},
      composerDrafts: drafts,
      sessionRevisions: new SessionRevisions(),
      homeWorkspace: () => "",
      createDefaultSession: async () => undefined,
      refreshSessionDirectory: async () => true,
      setSessionFilter: () => {},
      setSheet: () => {},
      actionFeedback: () => feedback,
      setActionFeedback: (msg: string | ((prev: string) => string)) => {
        feedback = typeof msg === "function" ? msg(feedback) : msg;
      },
      getDraftOwner: () => "dev",
    });
    await composer.sendContinue();
    assert.equal(feedback, UNCONFIRMED_SEND_HINT);
    assert.equal(composer.currentUnconfirmedSend()?.commandId, sent[0].commandId);

    composer.setComposerText("正在写的下一条");
    answer = () => ({ seq: "5", message_id: "m1" });
    await composer.handleSendTurn({ preventDefault() {} } as Event);
    assert.deepEqual(sent[1], sent[0], "the retry confirms the same command");
    assert.equal(composer.currentUnconfirmedSend(), undefined);
    assert.equal(composer.composerText(), "正在写的下一条", "the user's own draft is untouched");

    answer = () => {
      throw new PageRpcError(-32000, "SESSION_BUSY", "turn.send", "SESSION_BUSY");
    };
    await composer.sendContinue();
    assert.match(feedback, /“继续”未发出/, "a definite refusal still says it was not sent");
    assert.equal(composer.currentUnconfirmedSend(), undefined);
  });
});

test("B6. a streamed delta rebuilds only the block it touches", () => {
  const [text, setText] = solidReactive.createSignal("# 标题\n\n第一段\n\n- 条目\n\n```js\nlet a = 1;\n```\n\n尾段");
  const { root, dispose } = mountWith(nodes, Markdown, {
    get text() {
      return text();
    },
    streaming: true,
  });
  const body = root.children[0];
  const kept = (delta: string) => {
    const before = [...body.children];
    setText(text() + delta);
    return before.map((node) => body.children.includes(node));
  };
  assert.deepEqual(kept("继续"), [true, true, true, true, false]);
  assert.deepEqual(kept("\n\n新段"), [true, true, true, true, true]);
  assert.equal(textOf(body.children[5]), "新段");
  dispose();
});

test("B6. a code block keeps its coloured part while it streams and recolours every 100 ms", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const [text, setText] = solidReactive.createSignal("```js\nlet a = 1;");
  const { root, dispose } = mountWith(nodes, Markdown, {
    get text() {
      return text();
    },
    streaming: true,
  });
  const body = root.children[0],
    box = body.children[0];
  const code = () => findAll(body, (node) => node.tag === "code")[0];
  const words = () => findAll(code(), (node) => node.tag === "span").map(textOf);
  const firstWord = () => findAll(code(), (node) => node.tag === "span")[0];
  assert.deepEqual(words(), ["let", "1"]);
  for (const delta of ["\nlet b", " = 2;"]) {
    setText(text() + delta);
    t.mock.timers.tick(60);
    assert.equal(textOf(code()), text().slice(6), "new text shows at once");
  }
  assert.ok(body.children[0] === box, "the box and its copy button stay");
  assert.deepEqual(words(), ["let", "1", "let", "2"], "a steady stream still gets coloured");
  const settled = firstWord();
  setText(text() + "\nlet c = 3;");
  assert.ok(firstWord() === settled, "a delta does not rebuild the coloured part");
  setText(text() + "\n```\n\n完");
  assert.deepEqual(words(), ["let", "1", "let", "2", "let", "3"], "a finished block is coloured right away");
  dispose();
});

test("B8. holding Enter or Esc answers one approval, not the queue behind it", () => {
  const [items, setItems] = solidReactive.createSignal(
    ["p1", "p2", "p3"].map((permission_id) => ({ permission_id, action: "shell.exec", resources: ["git push"] })),
  );
  const replies: string[] = [];
  const { root, dispose } = mountWith(nodes, ApprovalCards, {
    get items() {
      return items();
    },
    submitting: {},
    unsupported: false,
    onReply: (id: string, decision: string) => {
      replies.push(`${id}:${decision}`);
      setItems(items().slice(1));
    },
  });
  const card = root.children[0],
    allow = findAll(root, (node) => node.tag === "button")[0];
  const press = (key: string, repeat: boolean, target: unknown = card) => {
    let prevented = false;
    card.props.onKeyDown({
      key,
      repeat,
      target,
      currentTarget: card,
      isComposing: false,
      preventDefault: () => {
        prevented = true;
      },
      stopPropagation: () => {},
    });
    return prevented;
  };
  press("Enter", false);
  for (let i = 0; i < 5; i++) press("Enter", true);
  assert.deepEqual(replies, ["p1:once"]);
  assert.equal(press("Enter", true, allow), true, "a held Enter on the button does not click it again");
  assert.equal(press("Enter", false, allow), false, "a normal press still clicks the button");
  press("Escape", false);
  for (let i = 0; i < 5; i++) press("Escape", true);
  assert.deepEqual(replies, ["p1:once", "p2:reject"]);
  dispose();
});

test("an approval offers the narrow rule first, and lasting ones only to a device that may set them", () => {
  const replies: unknown[] = [];
  const card = (item: object, canManage = true) => {
    const mounted = mountWith(nodes, ApprovalCards, {
      items: [{ permission_id: "p1", resources: ["x"], ...item }],
      submitting: {},
      unsupported: false,
      canManage,
      onReply: (...reply: unknown[]) => {
        replies.push(reply);
      },
    });
    const buttons = findAll(mounted.root, (node) => node.tag === "button");
    return { ...mounted, buttons, labels: buttons.map(textOf) };
  };
  const command = { action: "h.bash", suggested_rule: { command_prefix: "cargo test" } };
  const shell = card(command);
  assert.match(textOf(shell.root), /运行命令/);
  assert.ok(!textOf(shell.root).includes("h.bash"), "scripts ask under the same plain name");
  assert.deepEqual(shell.labels, ["允许一次", "总是允许 cargo test", "总是允许运行命令", "拒绝"]);
  for (const button of shell.buttons) button.props.onClick();
  assert.deepEqual(replies, [
    ["p1", "once"],
    ["p1", "always", { command_prefix: "cargo test" }],
    ["p1", "always"],
    ["p1", "reject"],
  ]);
  shell.dispose();

  const edit = card({ action: "h.apply_patch", suggested_rule: { directory: "D:\\work\\app\\src" } });
  assert.deepEqual(edit.labels, ["允许一次", "总是允许改 …\\src", "总是允许修改文件", "拒绝"]);
  assert.match(String(edit.buttons[1].props.title), /D:\\work\\app\\src/, "the full folder is one hover away");
  edit.dispose();

  const plain = card({ action: "mcp__files__write" });
  assert.deepEqual(plain.labels, ["允许一次", "本会话总是允许", "拒绝"]);
  plain.dispose();
  const viewer = card(command, false);
  assert.deepEqual(viewer.labels, ["允许一次", "拒绝"], "the server refuses a lasting rule from this device");
  viewer.dispose();
});

test("a suggested rule travels from the request to the reply unchanged", async () => {
  const asked = (suggested_rule: unknown) =>
    reduceState(createInitialState(), {
      type: "event.received",
      event: event(1, "permission.requested", {
        permission_id: "p1",
        call_id: "c1",
        action: "bash",
        resources: ["cargo test"],
        suggested_rule,
      }),
    }).sessions.s1.pendingPermissions[0];
  assert.deepEqual(asked({ command_prefix: "cargo test" }).suggested_rule, { command_prefix: "cargo test" });
  for (const nothing of [null, undefined, "cargo test", ["cargo test"]])
    assert.equal(asked(nothing).suggested_rule, undefined);

  await inRoot(async () => {
    const sent: unknown[] = [];
    const crud = sessionCrud({
      client: {
        mutate: async (method: string, params: object) => {
          sent.push([method, params]);
          return {};
        },
      },
    });
    await crud.handlePermissionReply("p1", "always", { command_prefix: "cargo test" });
    await crud.handlePermissionReply("p2", "always");
    assert.deepEqual(sent, [
      ["permission.reply", { permission_id: "p1", decision: "always", rule: { command_prefix: "cargo test" } }],
      ["permission.reply", { permission_id: "p2", decision: "always" }],
    ]);
  });
});

const inspector = (props: object) => {
  const noop = () => {};
  const mounted = mountWith(nodes, WorkbenchInspector, {
    open: true,
    tab: "context",
    onTab: noop,
    onClose: noop,
    ready: true,
    session: null,
    diffFiles: [],
    contextUsage: null,
    currentWindow: { number: 3, fromStart: true },
    cacheMs: 0,
    turnRunning: false,
    handoffUrgePercent: 65,
    handoffForcePercent: 75,
    revertPreviewAvailable: true,
    jobs: [],
    daemons: [],
    daemonLogs: null,
    automations: [],
    ledgerCount: 0,
    subagentCount: 0,
    runningSubagents: 0,
    busyAction: "",
    ...props,
  });
  return { ...mounted, text: textOf(mounted.root) };
};

test("B9. the context tab shows the real total and counts, never an invented split", () => {
  const session = { session_id: "s1", ledgerNotes: [{}, {}], messages: [{}, {}, {}], checkpoints: [] };
  const known = inspector({
    session,
    contextUsage: {
      context_tokens: 100_000,
      context_window: 200_000,
      used_percent: 50,
      source: "reported_canonical",
      provider_id: "p",
      model_id: "m",
      observed_at_ms: 1,
    },
  });
  assert.match(known.text, /100k \/ 200k tokens/);
  assert.doesNotMatch(known.text, /系统指令与工具/);
  assert.equal(findAll(known.root, (node) => node.props.class === "ctx-stack-bar").length, 0);
  known.dispose();
  const unknown = inspector({ session });
  assert.doesNotMatch(unknown.text, /256k/, "an unknown window is not shown as 256k");
  unknown.dispose();
});

test("B10. empty handoff thresholds are described and shown per channel, as the server resolves them", () => {
  const { applyPreset, effectiveHandoffPercent } = settingsCore;
  assert.deepEqual(effectiveHandoffPercent(null, null, true), { urge: 75, force: 90 });
  assert.deepEqual(effectiveHandoffPercent(null, null, false), { urge: 65, force: 75 });
  assert.deepEqual(effectiveHandoffPercent(70, null, false), { urge: 70, force: 75 });
  assert.deepEqual(effectiveHandoffPercent(80, null, false), { urge: 80, force: 90 });
  assert.deepEqual(effectiveHandoffPercent(95, null, true), { urge: 95, force: 99 });
  assert.deepEqual(effectiveHandoffPercent(null, 70, true), { urge: 60, force: 70 });
  assert.deepEqual(effectiveHandoffPercent(null, 15, true), { urge: 10, force: 15 });
  const { root, dispose } = mountWith(nodes, FeaturesSection, {
    query: "换窗阈值",
    features: applyPreset("balanced"),
    savedFeatures: applyPreset("balanced"),
    featuresUnavailable: false,
    onPatchFeatures: () => {},
  });
  const text = textOf(root);
  assert.match(text, /Claude 75%，其他通道 65%/);
  assert.match(text, /Claude 90%，其他通道 75%/);
  dispose();
});

test("B11. one threshold on its own is saved; only an inverted pair is refused", () => {
  const { validateHandoffThresholds } = settingsCore;
  assert.equal(validateHandoffThresholds(null, 70), null);
  assert.equal(validateHandoffThresholds(92, null), null);
  assert.ok(validateHandoffThresholds(80, 80));
  assert.ok(validateHandoffThresholds(85, 80));
});

test("B12. the revert badge follows real checkpoints and server support", () => {
  const session = (checkpoints: string[]) => ({ session_id: "s1", ledgerNotes: [], messages: [], checkpoints });
  const badge = (props: object) => {
    const { root, dispose } = inspector({ tab: "diff", ...props });
    const card = findAll(root, (node) => node.props.class === "panel-card" && textOf(node).startsWith("三向回退"))[0];
    const found = findAll(card, (node) => String(node.props.class).startsWith("micro-badge"))[0];
    dispose();
    return [textOf(found), String(found.props.class).includes("ok")];
  };
  assert.deepEqual(badge({ session: session(["cp-1"]) }), ["就绪", true]);
  assert.deepEqual(badge({ session: session([]) }), ["还没有检查点", false]);
  assert.deepEqual(badge({ session: null }), ["还没有检查点", false]);
  assert.deepEqual(badge({ session: session(["cp-1"]), revertPreviewAvailable: false }), ["当前服务不支持", false]);
});

test("B17. a switch whose save failed goes back, and one that saved stays", async () => {
  const auto = {
    id: "a1",
    name: "夜间整理",
    template: "generic",
    enabled: true,
    schedule: { kind: "manual" },
    concurrency_limit: 1,
    prompt_template: "",
    completion_markers: [],
  };
  const flip = async (saved: boolean) => {
    const noop = () => {};
    const { root, dispose } = mountWith(nodes, AutomationsSection, {
      automations: [auto],
      loading: false,
      canSave: true,
      canDelete: true,
      canRun: true,
      busyAction: "",
      providers: [],
      pool: [],
      onRefresh: noop,
      onSave: async () => saved,
      onDelete: noop,
      onRun: noop,
      onConfigureProviders: noop,
      onRecheckProvider: async () => {},
    });
    const input = findAll(root, (node) => node.props.role === "switch")[0];
    const el = { checked: false };
    input.props.onChange({ currentTarget: el });
    await new Promise((done) => setTimeout(done));
    dispose();
    return el.checked;
  };
  assert.equal(await flip(false), true, "still enabled on the server, so shown as enabled");
  assert.equal(await flip(true), false);
});

test("B17. the arrow keys keep the chosen command in view", () => {
  const items = Array.from({ length: 30 }, (_, i) => ({
    id: `c${i}`,
    label: `命令 ${i}`,
    category: "命令",
    onSelect: () => {},
  }));
  const { root, dispose } = mountWith(nodes, CommandPalette, { open: true, items, onClose: () => {} });
  Object.assign(findAll(root, (node) => node.tag === "input")[0], { focus: () => {} });
  const dialog = findAll(root, (node) => node.props.role === "dialog")[0];
  const options = findAll(root, (node) => node.props.role === "option");
  const shown: number[] = [];
  options.forEach((node, i) => {
    Object.assign(node, {
      scrollIntoView: (how: { block: string }) => {
        assert.equal(how.block, "nearest");
        shown.push(i);
      },
    });
  });
  for (const key of ["ArrowDown", "ArrowDown", "ArrowUp", "ArrowUp", "ArrowUp"])
    dialog.props.onKeyDown({ key, preventDefault: () => {} });
  assert.deepEqual(shown, [1, 2, 1, 0, 29]);
  assert.equal(options[29].props["aria-selected"], true);
  dispose();
});

test("B17. an empty filter says what is missing instead of “还没有会话”", () => {
  const noop = () => {};
  const session = {
    session_id: "s1",
    title: "写周报",
    pendingPermissions: [],
    activeRunId: null,
    archived: false,
    last_activity_at_ms: 1,
  };
  const emptyAfter = (active: object[], pill: string) => {
    const { root, dispose } = mountWith(nodes, SessionPanel, {
      parts: { active, archived: [] },
      activeSessionId: null,
      nowMs: 1,
      creating: false,
      createUnsupported: false,
      canManage: true,
      archivingId: null,
      deleting: false,
      filter: "active",
      onFilter: noop,
      onCreate: noop,
      onSelect: noop,
      onArchive: noop,
      onRename: noop,
      onDelete: noop,
    });
    findAll(root, (node) => node.props.role === "tab" && textOf(node) === pill)[0].props.onClick();
    const hint = findAll(root, (node) => node.props.class === "empty-hint")
      .map(textOf)
      .join();
    dispose();
    return hint;
  };
  assert.equal(emptyAfter([session], "运行"), "没有运行中的会话");
  assert.equal(emptyAfter([session], "待批"), "没有等你批准的会话");
  assert.equal(emptyAfter([session], "自动"), "没有自动化创建的会话");
  assert.equal(emptyAfter([], "全部"), "还没有会话，点上方“新建会话”开始");
});

test("B17. button text reaches 4.5:1 in every theme and accent", () => {
  const css = readFileSync(new URL("../src/styles.css", import.meta.url), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
  const declared = (selector: string) => {
    const vars: Record<string, string> = {};
    for (const rule of css.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
      if (!rule[1].split(",").some((part) => part.trim() === selector)) continue;
      for (const [, name, value] of rule[2].matchAll(/([\w-]+)\s*:\s*([^;]+);/g)) vars[name] = value.trim();
    }
    return vars;
  };
  const luminance = (hex: string, brightness: number) => {
    const full = hex.length === 4 ? hex.replace(/[^#]/g, "$&$&") : hex;
    const [r, g, b] = [1, 3, 5]
      .map((at) => Math.min(1, (parseInt(full.slice(at, at + 2), 16) / 255) * brightness))
      .map((v) => (v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4));
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const low: string[] = [];
  for (const theme of ["dark", "charcoal", "light"])
    for (const accent of ["teal", "indigo", "terra", "graphite"]) {
      const vars = {
        ...declared(":root"),
        ...declared("[data-theme]"),
        ...declared(`[data-theme="${theme}"]`),
        ...declared(`[data-accent="${accent}"]`),
        ...declared(`[data-theme="${theme}"][data-accent="${accent}"]`),
      };
      const colour = (value: string): string => {
        const name = value.match(/^var\((--[\w-]+)\)$/)?.[1];
        return name ? colour(vars[name]) : value;
      };
      for (const button of [".btn-primary", ".btn-danger"]) {
        const rule = declared(button),
          hover = declared(`${button}:hover:not(:disabled)`);
        const hoverBrightness = Number(hover.filter?.match(/brightness\(([\d.]+)\)/)?.[1] ?? 1);
        for (const [background, brightness] of [
          [rule.background, 1],
          [hover.background ?? rule.background, hoverBrightness],
        ] as const) {
          const [x, y] = [luminance(colour(background), brightness), luminance(colour(rule.color), brightness)].sort(
            (a, b) => b - a,
          );
          const ratio = (x + 0.05) / (y + 0.05);
          if (ratio < 4.5) low.push(`${theme}/${accent} ${button} ${background} ×${brightness} ${ratio.toFixed(2)}`);
        }
      }
    }
  assert.deepEqual([...new Set(low)], []);
});

test("C18. text growing in the chat lays out only the chat", () => {
  const contain = (selector: string) => cssRule(selector)?.match(/contain: ([^;]+);/)?.[1];
  assert.equal(contain(".messages-scroll"), "size");
  assert.equal(
    contain(".chat-col.is-home .messages-scroll"),
    "none",
    "the home column takes its height from its content",
  );
});

test("C18. image layers opened from a tool card are placed against the page, not the message that holds the card", () => {
  // A message slot has layout containment, which makes it the origin of any fixed layer left inside it.
  for (const [file, layer] of [
    ["ChatImagePreview.tsx", "chat-img-hover"],
    ["ToolImages.tsx", "tool-image-backdrop"],
  ]) {
    const before = readFileSync(new URL(`../src/${file}`, import.meta.url), "utf8").split(`class="${layer}"`)[0];
    assert.ok(before.lastIndexOf("<Portal>") > before.lastIndexOf("</Portal>"), `${layer} is mounted on the page`);
  }
});

test("C19. a log memo hands out the plain list and wakes its readers only when the log changes", () => {
  const { state, dispatch } = createAppStore();
  const start = event(1, "session.created", { session_id: "s1", title: "t" });
  dispatch(baseline([start]));
  const sizes: number[] = [];
  const { log, dispose } = solidReactive.createRoot((dispose: () => void) => {
    const log = createLogMemo(() => state().sessions.s1.events);
    solidReactive.createMemo(() => {
      sizes.push(log().length);
    });
    return { log, dispose };
  });
  assert.ok(
    log() === unwrap(state().sessions.s1.events),
    "a scan of thousands of events must not go through the store proxy",
  );
  dispatch({ type: "stream.snapshot", block: live("m1", "正在输出") });
  assert.deepEqual(sizes, [1], "streamed text is not a log change");
  dispatch({ type: "event.received", event: event(2, "session.changed", {}) });
  dispatch(baseline([start, event(2, "session.changed", {}), event(3, "session.changed", {})]));
  assert.deepEqual(sizes, [1, 2, 3], "an append and a replacement each wake the readers once");
  dispose();
});

test("C19. the changed-files list is kept across unrelated events and extended by new changes", () => {
  const change = (seq: number, path: string, diff: string) =>
    event(seq, "file.change", { phase: "applied", path, change_id: `c${seq}`, diff });
  const read = (seq: number) => event(seq, "tool.state", { call_id: `t${seq}`, name: "read", state: "completed" });
  const counts = (list: readonly DurableEvent[]) =>
    extractDiffFilesFromEvents(list).map((file) => [file.path, file.add, file.del]);
  const log = [change(1, "a.ts", "+一"), read(2)];
  const first = extractDiffFilesFromEvents(log);
  log.push(read(3));
  assert.ok(extractDiffFilesFromEvents(log) === first, "an event without file changes must not rebuild the list");
  log.push(change(4, "b.ts", "+二\n+三"), change(5, "a.ts", "-一"));
  assert.deepEqual(counts(log), [
    ["a.ts", 1, 1],
    ["b.ts", 2, 0],
  ]);
  assert.deepEqual(
    first.map((file) => [file.path, file.add, file.del]),
    [["a.ts", 1, 0]],
    "a list already on screen does not change underneath",
  );
  // Deferred content replaces an event in the middle: nothing may be counted twice.
  assert.deepEqual(counts([...log.slice(0, 3), change(4, "b.ts", "+二\n+三\n+补全"), log[4]]), [
    ["a.ts", 1, 1],
    ["b.ts", 3, 0],
  ]);
});

test("C19. a tool card without images leaves the gallery alone, and images keep the card order", () => {
  const image = (digit: string) => ({
    url: `/api/sessions/s1/attachments/att_tool_${digit.repeat(64)}`,
    width: 1,
    height: 1,
  });
  const gallery = () => sessionImages().map((item: { name: string }) => item.name);
  let updates = -1;
  const stop = solidReactive.createRoot((dispose: () => void) => {
    solidReactive.createMemo(() => {
      sessionImages();
      updates++;
    });
    return dispose;
  });
  const [images, setImages] = solidReactive.createSignal(undefined);
  const first = mountWith(nodes, ChatImageThumbs, {
    name: () => "甲",
    get images() {
      return images();
    },
  });
  assert.equal(updates, 0, "every such card would make each new event walk all cards");
  const second = mountWith(nodes, ChatImageThumbs, { name: () => "乙", images: [image("b")] });
  assert.deepEqual(gallery(), ["乙"]);
  setImages([image("a")]);
  assert.deepEqual(gallery(), ["甲", "乙"], "an earlier card whose image arrives late keeps its place");
  setImages([]);
  assert.deepEqual(gallery(), ["乙"]);
  first.dispose();
  second.dispose();
  assert.deepEqual(gallery(), []);
  stop();
});

test("C19. an event reaches only the tool card it belongs to, and that card still follows its call and its run", () => {
  const { state, dispatch } = createAppStore();
  let built = 0;
  const call = (seq: number, id: string, step: string) =>
    event(seq, "tool.state", {
      call_id: id,
      name: "read",
      state: step,
      get rationale() {
        built++;
        return `步骤 ${id}`;
      },
    });
  const say = (seq: number, id: string) =>
    event(seq, "message.part", { message_id: id, step_id: id, kind: "text", text: `正文 ${id}` });
  const inRun = (e: DurableEvent) => ({ ...e, run_id: "r1" });
  dispatch(
    baseline([
      event(1, "session.created", { session_id: "s1", title: "t" }),
      event(2, "input.enqueued", { input_id: "i1", message_id: "u1", role: "user", text: "问题" }),
      ...[
        event(3, "run.started", { run_id: "r1", input_ids: ["i1"] }),
        say(4, "m1"),
        call(5, "甲", "succeeded"),
        say(6, "m2"),
        call(7, "乙", "running"),
        say(8, "m3"),
        call(9, "丙", "running"),
      ].map(inRun),
    ]),
  );
  const page = { hidden: false, addEventListener() {}, removeEventListener() {} };
  for (const key of ["document", "window"]) Object.defineProperty(globalThis, key, { configurable: true, value: page });
  const { root, dispose } = mountWith(nodes, MessageList, {
    get session() {
      return state().sessions.s1;
    },
    live: [],
    noProvider: false,
    waiting: null,
    unsupported: () => false,
    onConfigure() {},
    onPin() {},
    onRevert() {},
    onLoadFull() {},
    onSkipPrefetch: async () => {},
    onFeedback() {},
  });
  try {
    const dots = () =>
      findAll(root, (node) => String(node.props.class ?? "").startsWith("act-dot is-")).map((node) =>
        node.props.class.slice("act-dot is-".length),
      );
    /** How many call events the update read again. */
    const readBy = (e: DurableEvent) => {
      built = 0;
      dispatch({ type: "event.received", event: inRun(e) });
      return built;
    };
    assert.deepEqual(dots(), ["done", "running", "running"]);
    assert.equal(readBy(call(10, "乙", "succeeded")), 2, "only the two events of 乙 itself");
    assert.deepEqual(dots(), ["done", "done", "running"]);
    assert.equal(
      readBy(
        event(11, "run.finished", { run_id: "r1", status: "cancelled", reason: "cancelled", pending_input_ids: [] }),
      ),
      0,
    );
    assert.deepEqual(dots(), ["done", "done", "stopped"], "a call cut off by its run stops spinning");
  } finally {
    dispose();
    for (const key of ["document", "window"]) Reflect.deleteProperty(globalThis, key);
  }
});

test("C20. the first download leaves the settings page out", async () => {
  const eager = new Set<string>();
  const visit = async (url: string) => {
    if (eager.has(url)) return;
    eager.add(url);
    const { deps } = (await vite.transformRequest(url, { ssr: true }))!;
    for (const dep of deps!) if (dep.startsWith("/src/")) await visit(dep);
  };
  await visit("/src/App.tsx");
  assert.ok(eager.has("/src/Sidebar.tsx") && eager.has("/src/turnCore.ts"), "the walk follows static imports");
  assert.deepEqual(
    [...eager].filter((url) => /Settings\.tsx$/.test(url)),
    [],
  );
});

test("C20. a page fetched on first use says it is loading, explains a failure, retries, and opens at once afterwards", async () => {
  const { LazyPage, createLazyPage } = await vite.ssrLoadModule("/src/LazyPage.tsx");
  const fetches: Array<{ arrive: (module: { body: string }) => void; fail: (reason: Error) => void }> = [];
  const page = createLazyPage(
    () =>
      new Promise((arrive, fail) => {
        fetches.push({ arrive, fail });
      }),
  );
  const open = () =>
    mountWith(nodes, LazyPage, { name: "设置", page, children: (module: { body: string }) => module.body });
  const settle = () => new Promise((resolve) => setImmediate(resolve));

  const left = open();
  assert.equal(textOf(left.root), "正在加载设置…");
  left.dispose();
  const { root, dispose } = open();
  assert.equal(fetches.length, 1, "coming back while it is on its way does not fetch it twice");
  fetches[0].fail(new Error("Failed to fetch dynamically imported module"));
  await settle();
  const button = (label: string) => findAll(root, (node) => node.tag === "button" && textOf(node) === label)[0];
  assert.match(textOf(root), /^设置没有加载出来.*Failed to fetch dynamically imported module/);
  assert.ok(button("刷新页面"), "after a release the old file is gone and only a reload helps");
  button("重试").props.onClick();
  assert.equal(textOf(root), "正在加载设置…");
  fetches[1].arrive({ body: "设置内容" });
  await settle();
  assert.equal(textOf(root), "设置内容");
  dispose();

  const again = open();
  assert.equal(textOf(again.root), "设置内容", "no flash of the loading hint");
  assert.equal(fetches.length, 2);
  again.dispose();
});
