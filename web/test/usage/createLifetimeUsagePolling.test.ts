import assert from "node:assert/strict";
import test from "node:test";
import { stubPage } from "../helpers/mountNodes.ts";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();
const { createRoot, createSignal } = await load("solid-js");
const { createLifetimeUsagePolling } = await load("/src/features/usage/createLifetimeUsagePolling.ts");
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

test("lifetime polling uses lightweight RPC, does not display stale session receipts, and is independently paced", async (t) => {
  let clean = () => {};
  t.after(() => clean());
  stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"], now: Date.UTC(2030, 0, 1) });
  const calls: Array<{ params: Record<string, unknown>; resolve: (x: object) => void }> = [];
  const client = {
    initResult: {},
    isConnected: true,
    call: (_method: string, params: Record<string, unknown>) =>
      new Promise((resolve) => calls.push({ params, resolve })),
  };
  const row = { tokens: 0, reported_attempts: 1 };
  const receipt = (session_id: string) => ({
    lifetime_usage: {
      version: 1,
      session_id,
      scope: "session_and_descendants",
      cost_basis: "stored_or_local_api_equivalent_not_invoice",
      coverage: { total: 1, complete: 1, partial: 0, unknown: 0 },
      totals: Object.fromEntries(
        ["total_tokens", "input_uncached", "cache_read", "cache_write", "output", "reasoning"].map((key) => [key, row]),
      ),
      cost: { usd: 0, reported_attempts: 1, estimated_attempts: 1, stored_attempts: 0, inferred_attempts: 0 },
      by_model: [],
    },
  });
  const view = createRoot((dispose: () => void) => {
    clean = dispose;
    const [sessionId, setSession] = createSignal("a");
    const [running, setRunning] = createSignal(true);
    return { ...createLifetimeUsagePolling({ client, ready: () => true, sessionId, running }), setSession, setRunning };
  });
  await flush();
  assert.deepEqual(calls[0].params, { session_id: "a", include: "lifetime_usage" });
  view.setSession("b");
  await flush();
  assert.equal(calls.length, 2);
  calls[0].resolve(receipt("a"));
  await flush();
  assert.equal(view.value(), null);
  calls[1].resolve(receipt("b"));
  await flush();
  assert.equal(view.value()?.session_id, "b");
  for (let i = 0; i < 5; i++) {
    t.mock.timers.tick(5000);
    await flush();
  }
  assert.equal(calls.length, 2);
  t.mock.timers.tick(5000);
  await flush();
  assert.equal(calls.length, 3);
  calls[2].resolve(receipt("b"));
  await flush();
  view.setRunning(false);
  for (let i = 0; i < 11; i++) {
    t.mock.timers.tick(5000);
    await flush();
  }
  assert.equal(calls.length, 3);
  t.mock.timers.tick(5000);
  await flush();
  assert.equal(calls.length, 4);
});
