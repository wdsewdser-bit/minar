import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import test from "node:test";
import { mergeWindows, quotaSampleOrder, rateLimitWindow, usageWindows } from "../quota.mjs";

test("quota order is comparable after bridge spawn and restart", () => {
  const moduleUrl = new URL("../quota.mjs", import.meta.url).href;
  const readFromBridge = () =>
    BigInt(
      execFileSync(
        process.execPath,
        [
          "--input-type=module",
          "--eval",
          `import { quotaSampleOrder } from ${JSON.stringify(moduleUrl)}; console.log(quotaSampleOrder().toString())`,
        ],
        { encoding: "utf8", windowsHide: true },
      ),
    );
  const before = quotaSampleOrder();
  const original = readFromBridge();
  const restarted = readFromBridge();
  const after = quotaSampleOrder();
  assert(before < original && original < restarted && restarted < after);
});

test("rejected quota reports exhaustion and retains the reset without utilization", () => {
  const [w] = rateLimitWindow({ status: "rejected", rateLimitType: "five_hour", resetsAt: 100 }, 50);
  assert.deepEqual(w, {
    id: "five_hour",
    used_percent: 100,
    reset_at_ms: 100000,
    observed_at_ms: 50,
    source: "claude:rate_limit_event",
  });
});

import { ClaudeBridgeSession } from "../session.mjs";

test("usage projects percentages and ISO resets without retaining secrets", () => {
  const w = usageWindows(
    {
      token: "SECRET",
      rate_limits: {
        five_hour: { utilization: 42, resets_at: "2030-01-01T00:00:00Z", token: "SECRET" },
        seven_day: { utilization: 12, resets_at: null },
      },
    },
    123,
  );
  assert.equal(w[0].used_percent, 42);
  assert.equal(w[0].reset_at_ms, 1893456000000);
  assert.equal(w[1].reset_at_ms, null);
  assert(!JSON.stringify(w).includes("SECRET"));
  assert.equal(w[0].observed_at_ms, 123);
});
test("rate limit events use fractional utilization and epoch seconds", () => {
  const w = rateLimitWindow({ rateLimitType: "five_hour", utilization: 0.8, resetsAt: 10 }, 456);
  assert.equal(w[0].used_percent, 80);
  assert.equal(w[0].reset_at_ms, 10000);
  assert.equal(mergeWindows(usageWindows({ rate_limits: { seven_day: { utilization: 10 } } }), w).length, 2);
  assert.deepEqual(rateLimitWindow({ rateLimitType: "unknown", utilization: 0.1 }), []);
});
test("unified rate limit windows take precedence and scalar data fills missing windows", () => {
  const info = {
    rateLimitType: "seven_day",
    utilization: 0.95,
    resetsAt: 20,
    unifiedWindows: {
      five_hour: { utilization: 0.42, resetsAt: 10, token: "SECRET" },
      seven_day: { utilization: 0.9, resetsAt: 30 },
      unknown: { utilization: 0.7 },
    },
  };
  const expected = [
    ["five_hour", 42, 10000],
    ["seven_day", 90, 30000],
  ];
  for (const raw of [info, { unifiedWindows: info.unifiedWindows }]) {
    const windows = rateLimitWindow(raw, 50);
    assert.deepEqual(
      windows.map((w) => [w.id, w.used_percent, w.reset_at_ms]),
      expected,
    );
    assert(windows.every((w) => w.observed_at_ms === 50 && w.source === "claude:rate_limit_event"));
    assert(!JSON.stringify(windows).includes("SECRET"));
  }
  delete info.unifiedWindows.seven_day;
  assert.deepEqual(
    rateLimitWindow(info, 50).map((w) => w.used_percent),
    [42, 95],
  );
});

test("active SDK queries usage proactively then keeps timestamped cache on failure", async () => {
  const events = [];
  let calls = 0;
  let askAgain;
  const asked = new Promise((resolve) => {
    askAgain = resolve;
  });
  const q = {
    usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET: async (opts) => {
      assert.equal(opts.skipBehaviors, true);
      if (++calls > 1) throw Error("SECRET");
      return { rate_limits_available: true, rate_limits: { five_hour: { utilization: 35, resets_at: null } } };
    },
    async *[Symbol.asyncIterator]() {
      yield { type: "system", subtype: "init", session_id: "quota-session" };
      yield {
        type: "rate_limit_event",
        rate_limit_info: { rateLimitType: "seven_day", utilization: 0.2, resetsAt: 100 },
      };
      await asked;
      yield {
        type: "result",
        session_id: "quota-session",
        is_error: false,
        result: "ok",
        usage: { input_tokens: 1, output_tokens: 1 },
      };
    },
    close() {},
  };
  const session = new ClaudeBridgeSession({
    quotaMinIntervalMs: 0,
    quotaBackoffMaxMs: 0,
    emitEvent: (e) => events.push(e),
    sdkQuery: () => q,
    selfCheckFn: async () => ({
      checked_at: 1,
      sdk: { available: true, version: "fixture", resume_session_at_supported: true },
      cli: { available: false },
      rewind_available: true,
      preferred_transport: "sdk",
      warnings: [],
    }),
  });
  await session.initialize({ cwd: process.cwd(), model: "haiku" });
  const turn = await session.sendTurn({ prompt: "test", streaming_input: true });
  while (events.filter((e) => e.event === "quota").length < 2) await new Promise(setImmediate);
  await session.queryUsage();
  askAgain();
  await turn.completion;
  const quota = await session.queryUsage();
  assert.equal(calls, 2);
  assert.equal(quota.windows.find((w) => w.id === "five_hour").used_percent, 35);
  assert.equal(quota.windows.find((w) => w.id === "seven_day").used_percent, 20);
  assert.equal(quota.stale, true);
  assert.equal(typeof quota.observed_at_ms, "number");
  assert(!JSON.stringify(events).includes("SECRET"));
  assert(!events.some((e) => e.event === "stream_message" && e.data.type === "rate_limit_event"));
  await session.stop();
});
test("quota events and cached RPC replies carry only the latest update, not unrelated local windows", async () => {
  for (const failedRefresh of [false, true]) {
    const updates = [];
    let calls = 0;
    let askAgain;
    const asked = new Promise((resolve) => {
      askAgain = resolve;
    });
    const session = new ClaudeBridgeSession({
      quotaMinIntervalMs: 0,
      emitEvent: (event) => {
        if (event.event === "quota") updates.push(event.data);
      },
      selfCheckFn: async () => ({
        sdk: { available: true },
        cli: { available: false },
        preferred_transport: "sdk",
        warnings: [],
      }),
      sdkQuery: () => ({
        async usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET() {
          if (++calls === 1) return { rate_limits: { five_hour: { utilization: 35 } } };
          if (failedRefresh) throw new Error("fixture");
          return { rate_limits: { seven_day: { utilization: 14 } } };
        },
        async *[Symbol.asyncIterator]() {
          yield { type: "system", subtype: "init", session_id: "A" };
          yield { type: "rate_limit_event", rate_limit_info: { rateLimitType: "seven_day", utilization: 0.13 } };
          await asked;
          yield { type: "result", session_id: "A", is_error: false, result: "ok" };
        },
        close() {},
      }),
    });
    try {
      await session.initialize({ cwd: process.cwd(), model: "haiku" });
      const turn = await session.sendTurn({ prompt: "fixture", streaming_input: true });
      while (updates.length < 2) await new Promise(setImmediate);
      await session.queryUsage();
      askAgain();
      await turn.completion;
      assert.deepEqual(
        updates.map((u) => u.windows.map((w) => w.used_percent)),
        [[35], [13], [failedRefresh ? 13 : 14]],
      );
      assert.equal(updates[2].stale, failedRefresh);
      assert.deepEqual(await session.queryUsageFrame(), updates[2]);
      assert.equal(calls, 2);
    } finally {
      await session.stop();
    }
  }
});
test("SDK rejection with a generic terminal error preserves its structured reset", async () => {
  const events = [];
  const reset = Math.ceil(Date.now() / 1000) + 3600;
  const session = new ClaudeBridgeSession({
    emitEvent: (e) => events.push(e),
    selfCheckFn: async () => ({
      sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false },
      preferred_transport: "sdk",
      warnings: [],
    }),
    sdkQuery: () => ({
      async *[Symbol.asyncIterator]() {
        yield { type: "system", subtype: "init", session_id: "rejected-quota" };
        yield {
          type: "rate_limit_event",
          rate_limit_info: { status: "rejected", rateLimitType: "five_hour", resetsAt: reset, private_value: "SECRET" },
        };
        yield { type: "result", session_id: "rejected-quota", is_error: true, errors: ["generic error"] };
      },
      close() {},
    }),
  });
  await session.initialize({ cwd: process.cwd(), model: "haiku" });
  const turn = await session.sendTurn({ prompt: "test", streaming_input: true, poll_quota: false });
  await turn.completion;
  const summary = events.find((e) => e.event === "turn_completed")?.data;
  assert.equal(summary?.is_error, true);
  assert.equal(summary?.result_text, "Claude usage limit rejected: " + JSON.stringify({ reset_at_ms: reset * 1000 }));
  assert(!JSON.stringify(events).includes("SECRET"));
  await session.stop();
});

test("no active query is unknown and does not start a paid conversation", async () => {
  const session = new ClaudeBridgeSession({ emitEvent: () => {} });
  assert.deepEqual(await session.queryUsage(), { windows: [], observed_at_ms: null, stale: true });
});
test("usage polling is throttled by default and backs off after failures", async () => {
  let calls = 0,
    fail = false;
  let now = 1_000_000;
  const realNow = Date.now;
  Date.now = () => now;
  try {
    const q = {
      usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET: async () => {
        calls++;
        if (fail) throw Error("429");
        return { rate_limits: { five_hour: { utilization: 10, resets_at: null } } };
      },
      async *[Symbol.asyncIterator]() {
        yield { type: "system", subtype: "init", session_id: "s" };
        await new Promise((r) => {
          q.release = r;
        });
        yield {
          type: "result",
          session_id: "s",
          is_error: false,
          result: "ok",
          usage: { input_tokens: 1, output_tokens: 1 },
        };
      },
      close() {
        q.release?.();
      },
    };
    const session = new ClaudeBridgeSession({
      emitEvent: () => {},
      sdkQuery: () => q,
      selfCheckFn: async () => ({
        checked_at: 1,
        sdk: { available: true, version: "fixture", resume_session_at_supported: true },
        cli: { available: false },
        rewind_available: true,
        preferred_transport: "sdk",
        warnings: [],
      }),
    });
    await session.initialize({ cwd: process.cwd(), model: "haiku" });
    const turn = await session.sendTurn({ prompt: "t", streaming_input: true });
    for (let i = 0; i < 50 && !q.release; i++) await new Promise((r) => setImmediate(r));
    assert.equal(calls, 1, "init queries once");
    for (let i = 0; i < 8; i++) {
      now += 15_000;
      await session.queryUsage();
    }
    assert.equal(calls, 3, "15s UI polling hits the endpoint once per minute");
    fail = true;
    now += 60_000;
    await session.queryUsage();
    assert.equal(calls, 4);
    now += 60_000;
    await session.queryUsage();
    assert.equal(calls, 5, "first failure waits 1 min");
    now += 60_000;
    await session.queryUsage();
    assert.equal(calls, 5, "second failure backs off to 2 min");
    now += 60_000;
    await session.queryUsage();
    assert.equal(calls, 6);
    now += 60 * 60_000;
    fail = false;
    await session.queryUsage();
    assert.equal(calls, 7, "backoff caps at 60 min");
    now += 60_000;
    await session.queryUsage();
    assert.equal(calls, 8, "an answer resets the backoff");
    now += 60_000;
    q.release();
    await turn.completion;
    assert.equal(calls, 8, "the end of a turn asks for nothing by itself");
    await session.stop();
  } finally {
    Date.now = realNow;
  }
});

test("fresh boundary query sends no user input and does not share a throttled active poll", async () => {
  let polls = 0,
    samples = 0,
    releaseTurn,
    releaseSample,
    inputRead;
  const waitTurn = new Promise((resolve) => {
    releaseTurn = resolve;
  });
  const waitSample = new Promise((resolve) => {
    releaseSample = resolve;
  });
  const usage = (utilization) => ({ rate_limits: { seven_day: { utilization, resets_at: "2030-01-01T00:00:00Z" } } });
  const method = "usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET";
  const session = new ClaudeBridgeSession({
    emitEvent: () => {},
    selfCheckFn: async () => ({
      checked_at: 1,
      sdk: { available: true, resume_session_at_supported: true },
      cli: { available: false },
      preferred_transport: "sdk",
      warnings: [],
    }),
    sdkQuery: ({ prompt, options }) =>
      prompt.initialPrompt === null
        ? {
            async [method](args) {
              assert.equal(options.persistSession, false);
              assert.deepEqual(args, { skipBehaviors: true });
              inputRead = prompt[Symbol.asyncIterator]().next();
              samples++;
              await waitSample;
              return usage(15);
            },
          }
        : {
            async [method]() {
              polls++;
              return usage(12);
            },
            async *[Symbol.asyncIterator]() {
              yield { type: "system", subtype: "init", session_id: "quota-test" };
              await waitTurn;
              yield { type: "result", session_id: "quota-test", is_error: false, result: "ok" };
            },
            close() {
              releaseTurn();
            },
          },
  });
  await session.initialize({ cwd: process.cwd(), model: "haiku" });
  const enabled = await session.sendTurn({ prompt: "test", poll_quota: true });
  while (!polls) await new Promise((resolve) => setImmediate(resolve));
  assert.equal((await session.queryUsage()).windows[0].used_percent, 12);
  const fresh = session.sampleUsage();
  releaseTurn();
  await enabled.completion;
  const disabled = await session.sendTurn({ prompt: "test", poll_quota: false });
  await disabled.completion; // Still completes while the fresh query is outstanding.
  assert.equal(samples, 1);
  assert.equal(polls, 1);
  releaseSample();
  assert.equal((await fresh).windows[0].used_percent, 15);
  assert.deepEqual(await inputRead, { done: true, value: undefined });
  await session.stop();
});

for (const oldRepliesFirst of [false, true]) {
  test(`final result samples stay with their queries (${oldRepliesFirst ? "old" : "new"} replies first)`, async () => {
    let releaseFirst, releaseNext, releaseLast;
    const firstPending = new Promise((resolve) => {
      releaseFirst = resolve;
    });
    const nextPending = new Promise((resolve) => {
      releaseNext = resolve;
    });
    const lastPending = new Promise((resolve) => {
      releaseLast = resolve;
    });
    const published = [];
    const transports = [];
    const session = new ClaudeBridgeSession({
      emitEvent: (ev) => {
        if (ev.event === "quota") published.push(ev.data?.windows?.[0]?.used_percent);
      },
      selfCheckFn: async () => ({
        sdk: { available: true },
        cli: { available: false },
        preferred_transport: "sdk",
        warnings: [],
      }),
      sdkQuery: ({ prompt }) => {
        const id = transports.length;
        const input = prompt[Symbol.asyncIterator]();
        const transport = { phase: "init", finalCalls: 0, closed: false, inputEnded: false };
        transports.push(transport);
        return {
          async usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET({ skipBehaviors }) {
            assert.equal(skipBehaviors, true);
            if (transport.phase !== "result") return {};
            transport.finalCalls++;
            const remaining = input.next().then((next) => {
              transport.inputEnded = next.done;
            });
            if (id === 0) await firstPending;
            if (id === 1) await nextPending;
            if (id === 2) await lastPending;
            assert(!transport.inputEnded, "old input is still open at the end of the usage request");
            transport.remaining = remaining;
            return { rate_limits: { seven_day: { utilization: 15 + id } } };
          },
          async *[Symbol.asyncIterator]() {
            await input.next();
            yield { type: "system", subtype: "init", session_id: "sample-" + id };
            transport.phase = "result";
            yield { type: "result", session_id: "sample-" + id, result: "ok" };
          },
          close() {
            transport.closed = true;
          },
        };
      },
    });
    await session.initialize({ cwd: process.cwd(), model: "haiku" });
    const send = (id) =>
      session.sendTurn({ prompt: "test", streaming_input: false, poll_quota: true, quota_run_id: id });
    const a = await send("old-run");
    await a.completion;
    const pending = session.sampleUsage("old-run");
    assert(!transports[0].inputEnded && !transports[0].closed);
    const b = await send("next-run");
    await b.completion;
    const next = session.sampleUsage("next-run");
    assert.deepEqual((await session.sampleUsage("not-a-run")).windows, []);
    assert(!transports[0].closed);
    if (oldRepliesFirst) {
      releaseFirst();
      assert.equal((await pending).windows[0].used_percent, 15);
      assert.equal(published.at(-1), 15);
      releaseNext();
    } else {
      releaseNext();
      assert.equal((await next).windows[0].used_percent, 16);
      assert.equal(published.at(-1), 16);
      releaseFirst();
    }
    const [reading, newest] = await Promise.all([pending, next]);
    assert.equal(reading.run_id, "old-run");
    assert.equal(reading.windows[0].used_percent, 15);
    assert.equal(Boolean(reading.superseded), !oldRepliesFirst);
    assert.equal(newest.run_id, "next-run");
    assert.equal(newest.windows[0].used_percent, 16);
    assert.equal(newest.superseded, undefined);
    assert(BigInt(reading.sample_order) < BigInt(newest.sample_order));
    assert.equal(published.at(-1), 16, "account keeps the latest initiated sample");
    assert(reading.boundary_at_ms <= reading.windows[0].observed_at_ms);
    assert.equal(transports[0].finalCalls, 1);
    await transports[0].remaining;
    assert(transports[0].inputEnded);
    const c = await send("stop-run");
    await c.completion;
    const stopped = session.sampleUsage("stop-run");
    await session.stop();
    assert(transports.every((q) => q.closed));
    assert((await stopped).stale);
    releaseLast();
  });
}
