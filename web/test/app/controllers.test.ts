import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { ComposerDrafts } from "../../src/features/composer/composerDrafts.ts";
import { FirstSession } from "../../src/features/composer/firstSession.ts";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { SessionRevisions } from "../../src/state/revisions.ts";
import type { SessionView } from "../../src/types.ts";
import { reactiveServer, ssrServer } from "../helpers/viteServer.ts";

const { load: loadHtml } = await ssrServer();
const { App } = await loadHtml("/src/app/App.tsx");

const { load } = await reactiveServer();
const solidReactive = await load("solid-js");
const { createAppStore, createLogMemo } = await load("/src/state/store.ts");
const { isMethodUnsupported, partitionSessions } = await load("/src/state/selectors.ts");
const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");
const { createAuth } = await load("/src/features/auth/createAuth.ts");
const { createRpcBootstrap } = await load("/src/app/createRpcBootstrap.ts");
const { createSessionCrud } = await load("/src/features/sessions/createSessionCrud.ts");
const { createUsagePolling } = await load("/src/features/usage/createUsagePolling.ts");
const { createComposerSubmit } = await load("/src/features/composer/createComposerSubmit.ts");
const { createSubagentSync } = await load("/src/features/subagents/createSubagentSync.ts");

function withStubDocument<T>(fn: () => T): T {
  const hadDoc = "document" in globalThis;
  const prevDoc = (globalThis as Record<string, unknown>).document;
  if (!hadDoc) {
    (globalThis as Record<string, unknown>).document = {
      hidden: true,
      visibilityState: "hidden",
      addEventListener() {},
      removeEventListener() {},
    };
  }
  const restore = () => {
    if (!hadDoc) delete (globalThis as Record<string, unknown>).document;
    else (globalThis as Record<string, unknown>).document = prevDoc;
  };
  try {
    const res = fn();
    if (res && typeof (res as Promise<unknown>).finally === "function") {
      return (res as unknown as Promise<unknown>).finally(restore) as unknown as T;
    }
    restore();
    return res;
  } catch (err) {
    restore();
    throw err;
  }
}

test("App renders cleanly without TDZ errors or ErrorBoundary fallback on initial mount", () => {
  const html = renderToString(() => App());
  assert.ok(html.length > 0, "App should render non-empty markup");
  assert.ok(!html.includes("页面暂时无法显示"), "App must not fall into ErrorBoundary on initial mount");
  assert.ok(html.includes("Minar"), "App shell should render brand header");
  assert.ok(html.includes("今天做点什么？"), "App should render home prompt without crashing");
});

test("Full reactive App hook wiring (createSessionCrud -> createUsagePolling -> createComposerSubmit -> createSubagentSync) initializes cleanly in browser createRoot", async () => {
  const { createMemo, createRoot, createSignal } = solidReactive;
  let setUsageRefreshCallsDuringInit = 0;
  let initialized = false;
  const mutateCalls: Array<{ method: string; params: Record<string, unknown> }> = [];

  await withStubDocument(() =>
    createRoot(async (dispose: () => void) => {
      try {
        const { state, dispatch } = createAppStore();
        const safeRpc = createSafeRpc(dispatch);
        const client = new HarnessRpcClient({ url: "ws://127.0.0.1:8787/rpc" });
        (
          client as unknown as { mutate: (method: string, params: Record<string, unknown>) => Promise<{ seq: string }> }
        ).mutate = async (method, params) => {
          mutateCalls.push({ method, params });
          return { seq: "2" };
        };
        let usageReply = {};
        (client as unknown as { call: () => Promise<unknown> }).call = async () => usageReply;

        const [view, setView] = createSignal<"chat" | "settings">("chat");
        const [settingsDirty, setSettingsDirty] = createSignal(false);
        const [, setSheet] = createSignal<null | "sessions" | "controls" | "quota">(null);
        const [, setSessionFilter] = createSignal<"active" | "archived" | "all">("active");
        const [actionFeedback, setActionFeedback] = createSignal("");
        const [timelineContainer] = createSignal<HTMLDivElement>();

        const composerDrafts = new ComposerDrafts();
        const firstSession = new FirstSession();
        const sessionRevisions = new SessionRevisions();

        const auth = createAuth({
          client,
          connectAndBootstrap: async () => {},
          resetBootstrap: () => {},
          openSettings: () => {},
          settingsDirty,
          setSettingsDirty,
          setActionFeedback,
        });

        const ready = createMemo(() => !!auth.authSession() && state().connection.status === "connected");
        const activeSession = createMemo(() => {
          const sid = state().activeSessionId;
          return sid ? (state().sessions[sid] ?? null) : null;
        });
        const activeSessionId = createMemo(() => activeSession()?.session_id ?? null);
        const activeEvents = createLogMemo(() => activeSession()?.events ?? []);
        const activeRunId = createMemo(() => activeSession()?.activeRunId ?? null);
        const activeArchived = createMemo(() => Boolean(activeSession()?.archived));
        const running = () => !!activeSession()?.activeRunId;
        const partitionedSessions = createMemo(() => partitionSessions(state().sessions));
        const activeSessions = createMemo(() => partitionedSessions().active);
        const canManage = createMemo(() =>
          (state().connection.device?.scopes ?? auth.authSession()?.scopes ?? []).includes("manage"),
        );
        const isUnsupported = (method: string) =>
          isMethodUnsupported(state().connection.advertisedMethods, state().connection.unsupportedMethods, method);

        const bootstrap = createRpcBootstrap({
          client,
          safeRpc,
          state,
          dispatch,
          ready,
          activeSession,
          timelineContainer,
        });

        const sessionCrud = createSessionCrud({
          client,
          safeRpc,
          state,
          dispatch,
          ready,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          canManage,
          activeSession,
          activeSessions,
          draftSession: () => state().activeSessionId ?? undefined,
          composerDrafts,
          firstSession,
          sessionRevisions,
          tierReady: bootstrap.tierReady,
          providerReady: bootstrap.providerReady,
          providerUnavailable: bootstrap.providerUnavailable,
          refreshSessionDirectory: async () => true,
          purgeSessionCaches: () => {},
          setSessionFilter,
          leaveSettings: () => {
            setView("chat");
            return true;
          },
          setSheet,
          setUsageRefreshPending: (pending: boolean) => {
            if (!initialized) setUsageRefreshCallsDuringInit += 1;
            usage.setUsageRefreshPending(pending);
          },
          setActionFeedback,
        });

        assert.equal(
          setUsageRefreshCallsDuringInit,
          0,
          "createSessionCrud must never call setUsageRefreshPending synchronously during init",
        );

        const usage = createUsagePolling({
          client,
          safeRpc,
          state,
          dispatch,
          ready,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          running,
          activeSession,
          activeEvents,
          currentTarget: sessionCrud.currentTarget,
        });
        initialized = true;

        const composer = createComposerSubmit({
          client,
          safeRpc,
          state,
          dispatch,
          ready,
          running,
          view,
          authSession: auth.authSession,
          activeSession,
          activeSessionId,
          activeArchived,
          creating: sessionCrud.creating,
          providers: bootstrap.providers,
          catalogState: bootstrap.catalogState,
          checkWaitExpired: bootstrap.checkWaitExpired,
          providerStatus: bootstrap.providerStatus,
          currentTarget: sessionCrud.currentTarget,
          isUnsupported,
          firstSession,
          composerDrafts,
          sessionRevisions,
          homeWorkspace: sessionCrud.homeWorkspace,
          createDefaultSession: sessionCrud.createDefaultSession,
          refreshSessionDirectory: async () => true,
          setSessionFilter,
          setSheet,
          actionFeedback,
          setActionFeedback,
          getDraftOwner: () => undefined,
        });

        const subagents = createSubagentSync({
          client,
          safeRpc,
          state,
          ready,
          activeSession,
          activeSessionId,
          activeEvents,
          activeRunId,
          agentsTabOpen: () => false,
        });

        // Synchronous memos must be immediately valid (never undefined).
        const cacheState = usage.promptCacheState();
        assert.ok(
          cacheState && typeof cacheState === "object",
          "promptCacheState() must be defined immediately after init",
        );
        assert.equal(cacheState.status, "unknown");
        assert.equal(cacheState.remainingMs, null);
        assert.equal(usage.contextUsage(), undefined);
        assert.deepEqual(sessionCrud.currentTarget(), {
          provider_id: "",
          model_id: "",
          default_thinking: "off",
        });
        assert.equal(composer.routeChecking(), false);
        assert.deepEqual(subagents.activeSubagents(), []);

        // Reactive update: applying usage.get payload updates both contextUsage() and promptCacheState().
        const now = Date.now();
        usageReply = {
          context_usage: {
            context_tokens: 96_000,
            context_window: 1_000_000,
            used_percent: 9.6,
            source: "reported_canonical",
            provider_id: "anthropic",
            model_id: "claude-opus-4-6",
            observed_at_ms: now - 5_000,
          },
          cache_ttl_ms: 3_600_000,
          cache_last_activity_ms: now - 5_000,
        };
        await usage.readUsage();
        assert.equal(usage.contextUsage()?.context_tokens, 96_000);
        assert.equal(usage.promptCacheState().status, "warm");
        assert.ok((usage.promptCacheState().remainingMs ?? 0) > 3_500_000);

        // Async handler: changeSession invokes setUsageRefreshPending(true) only after RPC mutation resolves.
        usage.setUsageRefreshPending(false);
        dispatch({ type: "session.select", sessionId: "s-1", title: "Session 1" });
        await sessionCrud.changeSession({ baseline_tier: "high" });
        assert.equal(mutateCalls.length, 1);
        assert.equal(mutateCalls[0].method, "session.update");
        assert.equal(usage.usageRefreshPending(), true);
      } finally {
        dispose();
      }
    }),
  );
});

test("createUsagePolling computes contextUsage and promptCacheState from activeSession + model default TTL without circular opts", () => {
  const { createRoot } = solidReactive;
  const now = Date.now();
  const active: SessionView = {
    session_id: "s-live",
    title: "Live Session",
    baselineTier: "med",
    activeTier: "med",
    explicitModel: "anthropic/claude-opus-4-6",
    thinking: "high",
    events: [],
    seenGseqs: {},
    seenEventIds: {},
    liveBlocks: {},
    messages: [],
    activeRunId: null,
    lastSeq: "5",
    pendingPermissions: [],
    ledgerNotes: [],
    pinnedItems: [],
    checkpoints: [],
    contextUsageSeq: "5",
    contextUsage: {
      context_tokens: 120_000,
      context_window: 1_000_000,
      used_percent: 12,
      source: "reported_canonical",
      provider_id: "anthropic",
      model_id: "claude-opus-4-6",
      observed_at_ms: now - 10_000,
    },
  };

  withStubDocument(() =>
    createRoot((dispose: () => void) => {
      try {
        const { state, dispatch } = createAppStore();
        const safeRpc = createSafeRpc(dispatch);
        const client = new HarnessRpcClient({ url: "ws://127.0.0.1:8787/rpc" });
        dispatch({
          type: "tiers.updated",
          tiers: [
            {
              tier: "med",
              primary: { provider_id: "anthropic", model_id: "claude-opus-4-6", default_thinking: "high" },
              fallback: null,
            },
          ],
          availableModels: [
            {
              provider_id: "anthropic",
              model_id: "claude-opus-4-6",
              default_cache_ttl_secs: 3600,
            },
          ],
        });

        const sessionCrud = createSessionCrud({
          client,
          safeRpc,
          state,
          dispatch,
          ready: () => true,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          canManage: () => true,
          activeSession: () => active,
          activeSessions: () => [active],
          draftSession: () => active.session_id,
          composerDrafts: new ComposerDrafts(),
          firstSession: new FirstSession(),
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
        });

        const usage = createUsagePolling({
          client,
          safeRpc,
          state,
          dispatch,
          ready: () => true,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          running: () => false,
          activeSession: () => active,
          activeEvents: () => active.events,
          currentTarget: sessionCrud.currentTarget,
        });

        assert.equal(usage.contextUsage()?.context_tokens, 120_000);
        const cacheState = usage.promptCacheState();
        assert.equal(cacheState.status, "warm");
        assert.ok(
          cacheState.remainingMs !== null && cacheState.remainingMs > 3_500_000 && cacheState.remainingMs <= 3_600_000,
          `expected ~3590s remaining from 3600s model default TTL, got ${cacheState.remainingMs}`,
        );
      } finally {
        dispose();
      }
    }),
  );
});

test("refreshing the quota asks for a new reading once and stays busy until it arrives", async () => {
  const { createRoot } = solidReactive;
  const calls: Array<Record<string, unknown>> = [];
  const replies = [{ refreshing: true }, { refreshing: false }];
  await withStubDocument(() =>
    createRoot(async (dispose: () => void) => {
      try {
        const { state, dispatch } = createAppStore();
        const client = new HarnessRpcClient({ url: "ws://127.0.0.1:8787/rpc" });
        (client as unknown as { call: (method: string, params: Record<string, unknown>) => Promise<unknown> }).call =
          async (method, params) => {
            assert.equal(method, "usage.get");
            calls.push(params);
            return replies[calls.length - 1] ?? {};
          };
        const usage = createUsagePolling({
          client,
          safeRpc: createSafeRpc(dispatch),
          state,
          dispatch,
          ready: () => true,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          running: () => false,
          activeSession: () => null,
          activeEvents: () => [],
          currentTarget: () => ({ provider_id: "agy", model_id: "gemini", default_thinking: "off" }),
        });
        const asked = usage.refreshQuota();
        assert.equal(usage.quotaRefreshing(), true);
        await asked;
        assert.equal(calls[0].refresh, true);
        assert.equal(usage.quotaRefreshing(), true, "the server is still probing");
        await usage.readUsage();
        assert.equal(calls[1].refresh, undefined, "automatic polls keep using the cache");
        assert.equal(usage.quotaRefreshing(), false);
      } finally {
        dispose();
      }
    }),
  );
});

test("a change while the usage is being read asks for another reading", async () => {
  const { createRoot } = solidReactive;
  await withStubDocument(() =>
    createRoot(async (dispose: () => void) => {
      try {
        const { state, dispatch } = createAppStore();
        const client = new HarnessRpcClient({ url: "ws://127.0.0.1:8787/rpc" });
        let answer: (reply: object) => void = () => {};
        (client as unknown as { call: () => Promise<unknown> }).call = () =>
          new Promise((resolve) => {
            answer = resolve;
          });
        const usage = createUsagePolling({
          client,
          safeRpc: createSafeRpc(dispatch),
          state,
          dispatch,
          ready: () => true,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          running: () => false,
          activeSession: () => null,
          activeEvents: () => [],
          currentTarget: () => ({ provider_id: "agy", model_id: "gemini", default_thinking: "off" }),
        });
        const first = usage.readUsage();
        assert.equal(usage.usageRefreshPending(), false, "the running read answers what was asked so far");
        usage.setUsageRefreshPending(true);
        answer({});
        await first;
        assert.equal(usage.usageRefreshPending(), true, "this answer may be older than the change");

        const second = usage.readUsage();
        answer({});
        await second;
        assert.equal(usage.usageRefreshPending(), false);
      } finally {
        dispose();
      }
    }),
  );
});

test("the session cache totals come from usage.get and are dropped when another session opens", async () => {
  const { createRoot } = solidReactive;
  const totals = {
    input_tokens: 1_000,
    uncached_input_tokens: 200,
    output_tokens: 50,
    cache_read_tokens: 800,
    cache_hit_rate: 0.8,
  };
  await withStubDocument(() =>
    createRoot(async (dispose: () => void) => {
      try {
        const { state, dispatch } = createAppStore();
        const client = new HarnessRpcClient({ url: "ws://127.0.0.1:8787/rpc" });
        (client as unknown as { call: () => Promise<unknown> }).call = async () => ({ session_usage: totals });
        const usage = createUsagePolling({
          client,
          safeRpc: createSafeRpc(dispatch),
          state,
          dispatch,
          ready: () => true,
          can: (method: string) => state().connection.advertisedMethods.includes(method),
          running: () => false,
          activeSession: () => null,
          activeEvents: () => [],
          currentTarget: () => ({ provider_id: "agy", model_id: "gemini", default_thinking: "off" }),
        });
        dispatch({ type: "session.select", sessionId: "s-one" });
        await usage.readUsage();
        assert.deepEqual(usage.sessionUsage(), { ...totals, cache_write_tokens: null });
        dispatch({ type: "session.select", sessionId: "s-two" });
        await Promise.resolve();
        assert.equal(usage.sessionUsage(), null, "the previous session's rate must not linger");
      } finally {
        dispose();
      }
    }),
  );
});
