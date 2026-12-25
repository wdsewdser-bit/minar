import assert from "node:assert/strict";
import test from "node:test";
import { HANG_MS } from "../../test/child.mjs";
import { finishBridgeOnEof } from "../main.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

for (const scenario of ["release", "timeout", "early", "terminate", "early-terminal"]) {
  test("keeper gate: " + scenario, { timeout: HANG_MS }, async () => {
    const events = [];
    const nextBatch = Promise.withResolvers();
    const atNested = Promise.withResolvers();
    const parked = Promise.withResolvers();
    const batch = { session_id: "native-fixture", tool_calls: [{ tool_use_id: "one" }] };
    let decision,
      queries = 0;
    const session = new ClaudeBridgeSession({
      channel: "sdk",
      selfCheckFn: async () => ({ preferred_transport: "sdk" }),
      emitEvent(e) {
        events.push(e);
        if (e.event === "hot_parked") parked.resolve(e);
      },
      sdkQuery: ({ options }) =>
        (async function* () {
          queries++;
          yield { type: "system", subtype: "init", session_id: batch.session_id };
          await nextBatch.promise;
          const hook = options.hooks.PostToolBatch[0].hooks[0];
          assert.equal(options.hooks.PostToolBatch[0].timeout, undefined);
          assert.deepEqual(await hook({ ...batch, agent_id: "sdk-nested" }), {});
          atNested.resolve();
          decision = await hook(batch);
          if (decision.continue !== false) {
            assert.deepEqual(await hook(batch), {}, "a released gate cannot fire twice");
          }
          yield {
            type: "result",
            subtype: "success",
            session_id: batch.session_id,
            stop_reason: "end_turn",
            is_error: false,
            usage: { input_tokens: 3, output_tokens: 2 },
          };
        })(),
    });
    try {
      await session.initialize();
      const turn = await session.sendTurn({ turn_id: "run-one", prompt: "Fixture", poll_quota: false });
      const params = { deploy_id: 9, turn_id: "run-one" };
      assert.deepEqual(session.hot.arm({ ...params, turn_id: "stale-turn" }), { armed: false });
      assert.deepEqual(session.hot.arm(params), { armed: true, turn_id: "run-one" });
      assert.throws(() => session.hot.canFence(params), { code: "HOT_NOT_PARKED" });
      const early = scenario.startsWith("early");
      const terminal = scenario.includes("terminat") || scenario === "early-terminal";
      const line = scenario === "release" ? undefined : terminal ? "recovery failed" : "not switched: still old";
      if (early) session.hot.release({ ...params, line }, terminal);
      nextBatch.resolve();
      await atNested.promise;
      if (!early) {
        assert.equal((await parked.promise).turn_id, "run-one");
        assert.equal(decision, undefined, "the model cannot continue while parked");
        session.hot.canFence(params);
        assert.deepEqual(session.hot.release({ ...params, line }, terminal), { released: true });
      }
      await turn.completion;
      assert.equal(queries, 1);
      assert.equal(events.filter((e) => e.event === "hot_parked").length, early ? 0 : 1);
      assert.deepEqual(
        decision,
        terminal
          ? { continue: false, stopReason: line }
          : line
            ? { hookSpecificOutput: { hookEventName: "PostToolBatch", additionalContext: line } }
            : {},
      );
      assert.deepEqual(session.hot.release(params), { released: false });
    } finally {
      nextBatch.resolve();
      await session.stop();
    }
  });
}

for (const scenario of ["unparked abort", "lost release", "overlapping hooks"]) {
  test("background run_code continues after " + scenario, { timeout: HANG_MS }, async (t) => {
    const start = Promise.withResolvers(),
      parked = Promise.withResolvers();
    const events = [];
    const session = new ClaudeBridgeSession({
      channel: "sdk",
      selfCheckFn: async () => ({ preferred_transport: "sdk" }),
      emitEvent(e) {
        events.push(e);
        if (e.event === "hot_parked") parked.resolve();
      },
      sdkQuery: ({ options }) =>
        (async function* () {
          yield { type: "system", subtype: "init", session_id: "fixture" };
          const hook = options.hooks.PostToolBatch[0].hooks[0];
          await start.promise;
          const background = hook({
            session_id: "fixture",
            tool_calls: [
              {
                tool_use_id: "job",
                tool_name: "mcp__harness__run_code",
                tool_response: { job_id: "bg", background: true },
              },
            ],
          });
          const next = () => hook({ session_id: "fixture", tool_calls: [{ tool_use_id: "read" }] });
          if (scenario === "overlapping hooks") await Promise.all([background, next()]);
          else {
            await background;
            await next();
          }
          yield { type: "assistant", message: { id: "continued", content: [{ type: "text", text: "continued" }] } };
          yield { type: "result", subtype: "success", session_id: "fixture", is_error: false };
        })(),
    });
    try {
      await session.initialize();
      const turn = await session.sendTurn({ turn_id: "run", prompt: "fixture", poll_quota: false });
      if (scenario === "lost release") t.mock.timers.enable({ apis: ["setTimeout"] });
      const params = { deploy_id: 42, turn_id: "run" };
      assert.ok(session.hot.arm(params).armed);
      if (scenario === "unparked abort") {
        assert.ok(session.hot.release({ ...params, line: "batch rendezvous deadline" }).released);
        assert.equal(session.activeTurn.hotGate, undefined);
      }
      start.resolve();
      if (scenario !== "unparked abort") {
        await parked.promise;
        await new Promise((resolve) => setImmediate(resolve));
        if (scenario === "lost release") t.mock.timers.tick(300_000);
        else assert.ok(session.hot.release(params).released);
      }
      await turn.completion;
      assert.equal(events.filter((e) => e.event === "hot_parked").length, scenario === "unparked abort" ? 0 : 1);
      assert.ok(events.some((e) => e.event === "stream_message" && e.data.message?.id === "continued"));
    } finally {
      start.resolve();
      await session.stop();
    }
  });
}

test("keeper EOF unblocks the host fence and parked batch before draining dispatches", {
  timeout: HANG_MS,
}, async () => {
  const armed = Promise.withResolvers(),
    parked = Promise.withResolvers();
  const session = new ClaudeBridgeSession({
    channel: "sdk",
    selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    emitEvent(e) {
      if (e.event === "hot_parked") parked.resolve();
    },
    sdkQuery: ({ options }) =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "fixture" };
        await armed.promise;
        const decision = await options.hooks.PostToolBatch[0].hooks[0]({ session_id: "fixture" });
        assert.equal(decision.continue, false);
        yield { type: "result", subtype: "success", session_id: "fixture", is_error: false };
      })(),
  });
  try {
    await session.initialize();
    const turn = await session.sendTurn({ prompt: "fixture", poll_quota: false });
    assert.ok(session.hot.arm({ deploy_id: 43 }).armed);
    armed.resolve();
    await parked.promise;
    await session.hot.freeze({ deploy_id: 43 });
    const fence = session.activeTurn.hotGate.hostRelease.promise;
    let code;
    await finishBridgeOnEof(
      {
        session,
        cleanup() {},
        async flushStdout() {},
        async waitForInFlight() {
          assert.equal(await fence, false);
          await turn.completion;
        },
      },
      {
        exit: (result) => {
          code = result;
        },
      },
    );
    assert.equal(code, 0);
  } finally {
    armed.resolve();
    await session.stop();
  }
});

test("the fence drains a late window.observe and defers the next buffered observe until release", {
  timeout: HANG_MS,
}, async (t) => {
  const armed = Promise.withResolvers(),
    parked = Promise.withResolvers();
  const started = Promise.withResolvers(),
    firstReply = Promise.withResolvers();
  const yieldSecond = Promise.withResolvers(),
    secondYielded = Promise.withResolvers();
  const observed = [];
  t.mock.method(globalThis, "fetch", async (url, { body }) => {
    assert.equal(url, "http://fixture.invalid/window");
    const op = JSON.parse(body);
    if (op.op === "observe") {
      observed.push(op.request);
      if (op.request === "first") {
        started.resolve();
        await firstReply.promise;
      }
    }
    return Response.json({});
  });
  const msg = (id) => ({
    type: "stream_event",
    session_id: "native-fixture",
    event: {
      type: "message_start",
      message: { id, model: "probe", usage: { input_tokens: 1 } },
    },
  });
  const session = new ClaudeBridgeSession({
    channel: "sdk",
    selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    emitEvent(e) {
      if (e.event === "hot_parked") parked.resolve();
    },
    sdkQuery: ({ options }) =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "native-fixture" };
        await armed.promise;
        // Model the real SDK's independent iterator and callback dispatch.
        const hook = options.hooks.PostToolBatch[0].hooks[0]({ session_id: "native-fixture" });
        await parked.promise;
        yield msg("first");
        await yieldSecond.promise;
        yield msg("late");
        secondYielded.resolve();
        await hook;
        yield {
          type: "result",
          subtype: "success",
          session_id: "native-fixture",
          stop_reason: "end_turn",
          is_error: false,
          usage: { input_tokens: 1, output_tokens: 1 },
        };
      })(),
  });
  const params = { deploy_id: 9 };
  try {
    await session.initialize();
    const turn = await session.sendTurn({
      prompt: "fixture",
      poll_quota: false,
      mcp_servers: {
        harness: { env: { HARNESS_MCP_TOKEN: "test" } },
      },
      context_handoff: {
        endpoint: "http://fixture.invalid/window",
        nonce: "fixture",
        catalog_id: "fixture",
      },
    });
    assert.ok(session.hot.arm(params).armed);
    armed.resolve();
    await started.promise;
    let fenced = false;
    const fence = session.hot.freeze(params).then(() => {
      fenced = true;
    });
    yieldSecond.resolve();
    await secondYielded.promise;
    assert.equal(fenced, false, "the already admitted old-brain call is not durable yet");
    firstReply.resolve();
    await fence;
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(observed, ["first"], "late callback stays local without touching the old endpoint");
    session.hot.release(params);
    await turn.completion;
    assert.deepEqual(observed, ["first", "late"]);
  } finally {
    armed.resolve();
    firstReply.resolve();
    yieldSecond.resolve();
    await session.stop();
  }
});

test("waiting batch parks only after message_stop and exact SDK wait ID coverage", { timeout: HANG_MS }, async () => {
  const armed = Promise.withResolvers(),
    tools = Promise.withResolvers(),
    stop = Promise.withResolvers(),
    stopped = Promise.withResolvers(),
    release = Promise.withResolvers();
  const params = { deploy_id: 7, turn_id: "fixture-run" };
  const events = [];
  const session = new ClaudeBridgeSession({
    channel: "sdk",
    selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    emitEvent: (e) => events.push(e),
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "fixture-native" };
        await armed.promise;
        yield { type: "stream_event", event: { type: "message_start", message: { id: "fixture-msg" } } };
        yield {
          type: "assistant",
          message: {
            id: "fixture-msg",
            content: [
              { type: "tool_use", id: "left", name: "mcp__harness__write" },
              { type: "tool_use", id: "right", name: "mcp__harness__edit" },
            ],
          },
        };
        tools.resolve();
        await stop.promise;
        yield { type: "stream_event", event: { type: "message_stop" } };
        stopped.resolve();
        await release.promise;
        yield { type: "result", subtype: "success", session_id: "fixture-native", is_error: false };
      })(),
  });
  try {
    await session.initialize();
    const turn = await session.sendTurn({ turn_id: "fixture-run", prompt: "Fixture", poll_quota: false });
    assert.ok(session.hot.arm(params).armed);
    armed.resolve();
    await tools.promise;
    const park = (ids) => session.hot.parkWait({ ...params, tool_use_ids: ids }).parked;
    assert.equal(park(["left", "right"]), false, "model stream still open");
    stop.resolve();
    await stopped.promise;
    assert.equal(park(["left"]), false, "another tool is not attached");
    assert.equal(park(["left", "wrong"]), false, "count is not identity");
    assert.equal(park(["right", "left"]), true);
    assert.equal(events.filter((e) => e.event === "hot_parked").length, 1);
    await session.hot.freeze(params);
    session.hot.release(params);
    release.resolve();
    await turn.completion;
  } finally {
    armed.resolve();
    stop.resolve();
    release.resolve();
    await session.stop();
  }
});

test("a turn inside one model stream can be cut once, and only with nothing open", { timeout: HANG_MS }, async () => {
  const armed = Promise.withResolvers(),
    streaming = Promise.withResolvers(),
    tool = Promise.withResolvers(),
    toolSeen = Promise.withResolvers(),
    release = Promise.withResolvers();
  const params = { deploy_id: 11, turn_id: "stream-run" };
  const events = [];
  const session = new ClaudeBridgeSession({
    channel: "sdk",
    selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    emitEvent: (e) => events.push(e),
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "fixture-native" };
        await armed.promise;
        yield { type: "stream_event", event: { type: "message_start", message: { id: "m1" } } };
        yield {
          type: "stream_event",
          event: { type: "content_block_delta", index: 0, delta: { type: "thinking_delta", thinking: "..." } },
        };
        streaming.resolve();
        await tool.promise;
        yield {
          type: "assistant",
          message: { id: "m1", content: [{ type: "tool_use", id: "late", name: "mcp__harness__read" }] },
        };
        toolSeen.resolve();
        await release.promise;
        yield { type: "result", subtype: "success", session_id: "fixture-native", is_error: false };
      })(),
  });
  try {
    await session.initialize();
    const turn = await session.sendTurn({ turn_id: "stream-run", prompt: "Fixture", poll_quota: false });
    assert.deepEqual(session.hot.parkStream(params), { parked: false, reason: "not armed" }, "not armed yet");
    assert.ok(session.hot.arm(params).armed);
    armed.resolve();
    await streaming.promise;
    assert.deepEqual(
      session.hot.parkStream({ ...params, deploy_id: 12 }),
      { parked: false, reason: "not armed" },
      "another deployment",
    );
    assert.deepEqual(session.hot.parkStream(params), { parked: true });
    assert.deepEqual(session.hot.parkStream(params), { parked: false, reason: "already parked" }, "cut only once");
    assert.equal(events.filter((e) => e.event === "hot_parked").length, 1);
    session.hot.canFence(params);
    await session.hot.freeze(params);
    tool.resolve();
    await toolSeen.promise;
    assert.equal(events.filter((e) => e.event === "hot_parked").length, 1, "later tool events stay behind the fence");
    session.hot.release(params);
    release.resolve();
    await turn.completion;
  } finally {
    armed.resolve();
    tool.resolve();
    release.resolve();
    await session.stop();
  }
});

test("a stream with an open tool cannot be cut", { timeout: HANG_MS }, async () => {
  const armed = Promise.withResolvers(),
    opened = Promise.withResolvers(),
    release = Promise.withResolvers();
  const params = { deploy_id: 13, turn_id: "open-tool-run" };
  const session = new ClaudeBridgeSession({
    channel: "sdk",
    selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    emitEvent: () => {},
    sdkQuery: () =>
      (async function* () {
        yield { type: "system", subtype: "init", session_id: "fixture-native" };
        await armed.promise;
        yield { type: "stream_event", event: { type: "message_start", message: { id: "m1" } } };
        yield {
          type: "assistant",
          message: { id: "m1", content: [{ type: "tool_use", id: "open", name: "mcp__harness__bash" }] },
        };
        opened.resolve();
        await release.promise;
        yield { type: "result", subtype: "success", session_id: "fixture-native", is_error: false };
      })(),
  });
  try {
    await session.initialize();
    const turn = await session.sendTurn({ turn_id: "open-tool-run", prompt: "Fixture", poll_quota: false });
    assert.ok(session.hot.arm(params).armed);
    armed.resolve();
    await opened.promise;
    assert.deepEqual(session.hot.parkStream(params), { parked: false, reason: "open tools" });
    assert.throws(() => session.hot.canFence(params), { code: "HOT_NOT_PARKED" });
    session.hot.release(params);
    release.resolve();
    await turn.completion;
  } finally {
    armed.resolve();
    release.resolve();
    await session.stop();
  }
});

test("a long tool heartbeat is not nested SDK work", { timeout: HANG_MS }, async () => {
  for (const nested of [false, true]) {
    const armed = Promise.withResolvers(),
      streaming = Promise.withResolvers(),
      release = Promise.withResolvers();
    const params = { deploy_id: 14, turn_id: "heartbeat-run" };
    const session = new ClaudeBridgeSession({
      channel: "sdk",
      selfCheckFn: async () => ({ preferred_transport: "sdk" }),
      emitEvent: () => {},
      sdkQuery: () =>
        (async function* () {
          yield { type: "system", subtype: "init", session_id: "fixture-native" };
          await armed.promise;
          yield {
            type: "assistant",
            parent_tool_use_id: null,
            message: { id: "m1", content: [{ type: "tool_use", id: "slow", name: "mcp__harness__run_code" }] },
          };
          // Exact shape the real SDK sends once a top-level tool has run for 30s.
          yield {
            type: "tool_progress",
            tool_use_id: "slow-heartbeat-0",
            parent_tool_use_id: "slow",
            tool_name: "mcp__harness__run_code",
            elapsed_time_seconds: 30,
          };
          if (nested) yield { type: "assistant", parent_tool_use_id: "slow", message: { id: "child", content: [] } };
          yield {
            type: "user",
            parent_tool_use_id: null,
            message: { content: [{ type: "tool_result", tool_use_id: "slow", content: "ok" }] },
          };
          yield { type: "stream_event", event: { type: "message_start", message: { id: "m2" } } };
          streaming.resolve();
          await release.promise;
          yield { type: "result", subtype: "success", session_id: "fixture-native", is_error: false };
        })(),
    });
    try {
      await session.initialize();
      const turn = await session.sendTurn({ turn_id: "heartbeat-run", prompt: "Fixture", poll_quota: false });
      assert.ok(session.hot.arm(params).armed);
      armed.resolve();
      await streaming.promise;
      assert.deepEqual(
        session.hot.parkStream(params),
        nested ? { parked: false, reason: "nested SDK work" } : { parked: true },
      );
      session.hot.release(params);
      release.resolve();
      await turn.completion;
    } finally {
      armed.resolve();
      release.resolve();
      await session.stop();
    }
  }
});

test("hot replacement waits for the SDK result tail and background work", { timeout: HANG_MS }, async () => {
  const sessionId = "native-fixture";
  const finishTurn = Promise.withResolvers();
  const finishTail = Promise.withResolvers();
  const readNotification = Promise.withResolvers();
  let calls = 0;
  const session = new ClaudeBridgeSession({
    channel: "sdk",
    selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    sdkQuery: () => {
      const call = ++calls;
      const q = (async function* () {
        yield { type: "system", subtype: "init", session_id: sessionId };
        if (call === 1) {
          yield {
            type: "system",
            subtype: "task_started",
            task_id: "bg",
            is_backgrounded: true,
            session_id: sessionId,
          };
          await finishTurn.promise;
        }
        yield {
          type: "result",
          subtype: "success",
          session_id: sessionId,
          is_error: false,
          usage: { input_tokens: 1, output_tokens: 1 },
        };
        if (call === 1) {
          await finishTail.promise;
          yield {
            type: "system",
            subtype: "task_notification",
            status: "completed",
            task_id: "bg",
            session_id: sessionId,
          };
          readNotification.resolve();
        }
      })();
      q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET = async () => ({});
      return q;
    },
  });
  try {
    await session.initialize({ session_id: sessionId });
    const turn = await session.sendTurn({ prompt: "fixture", poll_quota: true, quota_run_id: "adopted" });
    assert.equal(session.getStatus().hot_replace_ready, false, "active turn cannot be replaced");
    finishTurn.resolve();
    await turn.completion;
    assert.equal(session.getStatus().state, "Idle");
    assert.equal(session.getStatus().hot_replace_ready, false, "result does not end background work");
    finishTail.resolve();
    await readNotification.promise;
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(session.getStatus().hot_replace_ready, true, "task and result tail have settled");

    // A task can still be outstanding after the SDK result reader itself closed.
    const taskStatus = async () => {
      const s = new ClaudeBridgeSession({
        channel: "sdk",
        selfCheckFn: async () => ({ preferred_transport: "sdk" }),
        sdkQuery: () =>
          (async function* () {
            yield { type: "system", subtype: "init", session_id: sessionId };
            yield {
              type: "system",
              subtype: "background_tasks_changed",
              tasks: [{ task_id: "live" }],
              session_id: sessionId,
            };
            yield {
              type: "result",
              subtype: "success",
              session_id: sessionId,
              is_error: false,
              usage: { input_tokens: 1 },
            };
          })(),
      });
      try {
        await s.initialize({ session_id: sessionId });
        await (await s.sendTurn({ prompt: "fixture", poll_quota: false })).completion;
        return s.getStatus().hot_replace_ready;
      } finally {
        await s.stop();
      }
    };
    assert.equal(await taskStatus(), false, "no replacement while a background task has no terminal evidence");
  } finally {
    finishTurn.resolve();
    finishTail.resolve();
    await session.stop();
  }
});
