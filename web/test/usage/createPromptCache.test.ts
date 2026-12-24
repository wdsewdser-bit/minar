import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { stubPage } from "../helpers/mountNodes.ts";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();
const { createRoot, createSignal } = await load("solid-js");
const { createAppStore } = await load("/src/state/store.ts");
const { createPromptCache } = await load("/src/features/usage/createPromptCache.ts");
const { createUsagePolling } = await load("/src/features/usage/createUsagePolling.ts");

const NOW = Date.UTC(2030, 0, 1);
const TARGET = { provider_id: "p1", model_id: "m1", default_thinking: "off" };

/** The prompt cache of one open session; usage.get answers with `reply`. */
function start(t: TestContext, model: object = { default_cache_ttl_secs: 3600 }) {
  let dispose = () => {};
  t.after(() => dispose());
  stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"], now: NOW });
  return createRoot((disposeRoot: () => void) => {
    dispose = disposeRoot;
    const { state, dispatch } = createAppStore();
    dispatch({ type: "tiers.updated", tiers: [], availableModels: [{ provider_id: "p1", model_id: "m1", ...model }] });
    dispatch({ type: "session.select", sessionId: "s-one" });
    const [running, setRunning] = createSignal(false);
    let reply = {};
    const deps = {
      client: { initResult: {}, isConnected: true, call: async () => reply },
      safeRpc: async (call: () => Promise<unknown>) => ({ ok: true, value: await call() }),
      state,
      dispatch,
      ready: () => false,
      can: () => false,
      running,
      activeSession: () => state().sessions["s-one"],
      activeEvents: () => [],
      currentTarget: () => TARGET,
    };
    const usage = createUsagePolling(deps);
    const cache = createPromptCache({ ...deps, usage });
    return {
      cache,
      setRunning,
      read: async (answer: object) => {
        reply = answer;
        await usage.readUsage();
      },
      wait: (seconds: number) => t.mock.timers.tick(seconds * 1000),
    };
  });
}

test("without any activity the state of the cache is unknown", (t) => {
  const { cache } = start(t);
  assert.equal(cache.cacheState().status, "unknown");
  assert.equal(cache.cacheState().remainingMs, null);
});

test("what the server says is left is counted down until the next answer", async (t) => {
  const { cache, read, wait } = start(t);
  await read({ cache_ttl_remaining_ms: 90_000 });
  assert.deepEqual([cache.cacheState().status, cache.cacheState().remainingMs], ["warm", 90_000]);
  wait(60);
  assert.equal(cache.cacheState().remainingMs, 30_000);
  wait(60);
  assert.deepEqual([cache.cacheState().status, cache.cacheState().remainingMs], ["expired", 0]);
});

test("the last request and the TTL of the model give the time when the server sends none", async (t) => {
  const { cache, read, wait } = start(t);
  await read({ context_usage: { context_tokens: 1, source: "reported_canonical", observed_at_ms: NOW - 600_000 } });
  assert.equal(cache.cacheState().remainingMs, 3_000_000);
  wait(60);
  assert.equal(cache.cacheState().remainingMs, 2_940_000);
});

test("a model without a TTL of its own keeps the cache for five minutes", async (t) => {
  const { cache, read } = start(t, { default_cache_ttl_secs: 0 });
  await read({ context_usage: { context_tokens: 1, source: "reported_canonical", observed_at_ms: NOW } });
  assert.equal(cache.cacheState().remainingMs, 300_000);
});

test("text that still arrives keeps the cache of a running turn warm", (t) => {
  const { cache, setRunning, wait } = start(t);
  setRunning(true);
  assert.deepEqual([cache.cacheState().status, cache.cacheState().remainingMs], ["active_turn", null]);
  cache.noteStreamActivity("s-one");
  wait(1);
  assert.equal(cache.cacheState().remainingMs, 3_599_000);
  cache.noteStreamActivity("s-one");
  wait(1);
  assert.equal(cache.cacheState().remainingMs, 3_599_000);
  cache.noteStreamActivity("s-two");
  cache.forgetSession("s-one");
  assert.equal(cache.cacheState().remainingMs, null);
});
