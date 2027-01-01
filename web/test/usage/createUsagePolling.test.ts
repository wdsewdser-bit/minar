import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { stubPage } from "../helpers/mountNodes.ts";
import { reactiveServer } from "../helpers/viteServer.ts";

const { load } = await reactiveServer();
const { createRoot, createSignal } = await load("solid-js");
const { createAppStore } = await load("/src/state/store.ts");
const { createSafeRpc } = await load("/src/rpc/safeRpc.ts");
const { createUsagePolling } = await load("/src/features/usage/createUsagePolling.ts");

const NOW = Date.UTC(2030, 0, 1);
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

/** The controller on a visible page. Every usage.get waits until the test answers it. */
function start(t: TestContext) {
  let dispose = () => {};
  t.after(() => dispose());
  stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"], now: NOW });
  const asked: {
    params: Record<string, unknown>;
    answer: (reply: object) => Promise<void>;
    fail: () => Promise<void>;
  }[] = [];
  const client = {
    initResult: {},
    isConnected: true,
    call: (_method: string, params: Record<string, unknown>) =>
      _method === "session.get"
        ? Promise.resolve({})
        : new Promise((resolve, reject) => {
            asked.push({
              params,
              answer: (reply) => {
                resolve(reply);
                return flush();
              },
              fail: () => {
                reject(new Error("no answer"));
                return flush();
              },
            });
          }),
  };
  return createRoot((disposeRoot: () => void) => {
    dispose = disposeRoot;
    const { state, dispatch } = createAppStore();
    const [running, setRunning] = createSignal(false);
    dispatch({ type: "session.select", sessionId: "s-one" });
    const usage = createUsagePolling({
      client,
      safeRpc: createSafeRpc(dispatch),
      state,
      dispatch,
      ready: () => true,
      running,
      activeSession: () => state().sessions[state().activeSessionId ?? ""] ?? null,
    });
    return {
      usage,
      client,
      dispatch,
      setRunning,
      asked,
      open: (sessionId: string) => dispatch({ type: "session.select", sessionId }),
      wait: async (seconds: number) => {
        for (let i = 0; i < seconds; i++) {
          t.mock.timers.tick(1000);
          await flush();
        }
      },
    };
  });
}

test("the usage is read soon after the start, then every 15 s, and every 3 s while a turn runs", async (t) => {
  const { asked, wait, setRunning } = start(t);
  await wait(1);
  assert.equal(asked.length, 1);
  assert.equal(asked[0].params.session_id, "s-one");
  await asked[0].answer({});
  await wait(14);
  assert.equal(asked.length, 1);
  await wait(2);
  assert.equal(asked.length, 2);
  await asked[1].answer({});

  setRunning(true);
  await wait(1);
  assert.equal(asked.length, 3, "a turn that starts is worth a reading");
  await asked[2].answer({});
  await wait(2);
  assert.equal(asked.length, 3);
  await wait(2);
  assert.equal(asked.length, 4);
});

test("one reading at a time, and none while the connection is down", async (t) => {
  const { asked, wait, client } = start(t);
  await wait(60);
  assert.equal(asked.length, 1, "the first one has no answer yet");
  await asked[0].fail();
  client.isConnected = false;
  await wait(60);
  assert.equal(asked.length, 1);
  client.isConnected = true;
  await wait(1);
  assert.equal(asked.length, 2, "a failed reading does not end the polling");
});

test("a change while the usage is being read asks for another reading", async (t) => {
  const { usage, asked, wait } = start(t);
  await wait(1);
  usage.readSoon();
  await asked[0].answer({});
  await wait(1);
  assert.equal(asked.length, 2, "the first answer may be older than the change");
  await asked[1].answer({});
  await wait(3);
  assert.equal(asked.length, 2);
});

test("a quota that the server still asks for is read again at once", async (t) => {
  const { asked, wait } = start(t);
  await wait(1);
  await asked[0].answer({ turn_quota: { session_id: "s-one", readings: {}, pending: true } });
  await wait(1);
  assert.equal(asked.length, 2);
  await asked[1].answer({ turn_quota: { session_id: "s-one", readings: { r1: { before: 1 } }, pending: false } });
  await wait(3);
  assert.equal(asked.length, 2);
});

test("another session starts without the readings of the last one", async (t) => {
  const { usage, asked, wait, open } = start(t);
  const tokens = {
    input_tokens: 1000,
    uncached_input_tokens: 200,
    output_tokens: 50,
    cache_read_tokens: 800,
    cache_hit_rate: 0.8,
  };
  const seen = () => [
    usage.sessionUsage()?.cache_read_tokens,
    usage.activeTurnUsage()?.cache_read_tokens,
    usage.currentProvider()?.provider_id,
    usage.cacheKeepalive()?.enabled,
    usage.contextUsage()?.context_tokens,
  ];
  await wait(1);
  await asked[0].answer({
    session_usage: tokens,
    active_turn_usage: tokens,
    current_provider: { provider_id: "p1", quota_bucket_ids: [] },
    cache_keepalive: { enabled: true },
    context_usage: { context_tokens: 5000, observed_at_ms: NOW, source: "reported_canonical" },
  });
  assert.deepEqual(seen(), [800, 800, "p1", true, 5000]);
  assert.equal(usage.sessionUsage()?.cache_hit_rate, 0.8);

  open("s-two");
  assert.deepEqual(seen(), [undefined, undefined, undefined, undefined, undefined]);
  await wait(1);
  assert.equal(asked[1].params.session_id, "s-two");
});

test("an answer for a session that is no longer open, or from an earlier connection, is dropped", async (t) => {
  const { usage, client, asked, wait, open } = start(t);
  const provider = (id: string) => ({ current_provider: { provider_id: id, quota_bucket_ids: [] } });
  await wait(1);
  open("s-two");
  await asked[0].answer(provider("late"));
  assert.equal(usage.currentProvider(), null);
  await wait(1);
  client.initResult = {};
  await asked[1].answer(provider("late"));
  assert.equal(usage.currentProvider(), null);
});

test("refreshing the quota asks for a new reading once and stays busy until it arrives", async (t) => {
  const { usage, asked, wait } = start(t);
  await wait(1);
  await asked[0].answer({});
  assert.equal(usage.quotaRefreshing(), false);
  const done = usage.refreshQuota();
  assert.equal(usage.quotaRefreshing(), true);
  assert.equal(asked[1].params.refresh, true);
  await asked[1].answer({ refreshing: true });
  await done;
  assert.equal(usage.quotaRefreshing(), true, "the server is still asking the provider");
  await wait(1);
  assert.equal(asked[2].params.refresh, undefined, "the polling reads what the server has");
  await asked[2].answer({ refreshing: false });
  assert.equal(usage.quotaRefreshing(), false);

  const failed = usage.refreshQuota();
  await asked[3].fail();
  await failed;
  assert.equal(usage.quotaRefreshing(), false, "a failed request does not leave the button busy");
});

test("the quota readings of the turns stay with their session until it is forgotten", async (t) => {
  const { usage, asked, wait, open } = start(t);
  const reading = (id: string, readings: object) => ({ turn_quota: { session_id: id, readings, pending: false } });
  await wait(1);
  await asked[0].answer(reading("s-one", { r1: { before: 1 } }));
  open("s-two");
  await wait(1);
  await asked[1].answer(reading("s-two", { r2: { before: 2 } }));
  open("s-one");
  await wait(1);
  await asked[2].answer(reading("s-one", { r3: { before: 3 } }));
  assert.deepEqual(usage.turnQuotaBySession(), {
    "s-one": { r1: { before: 1 }, r3: { before: 3 } },
    "s-two": { r2: { before: 2 } },
  });
  usage.forgetSession("s-one");
  assert.deepEqual(Object.keys(usage.turnQuotaBySession()), ["s-two"]);
});
