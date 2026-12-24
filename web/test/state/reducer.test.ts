import assert from "node:assert/strict";
import { test } from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { event, orderedEvent } from "../helpers/events.ts";

test("events are applied once, in their global order, and replace their live block", () => {
  let state = createInitialState();

  // Out-of-order events, including > 2^53 gseq
  const e2 = orderedEvent("9007199254740995", "2", "message.started", {
    message_id: "msg-1",
    role: "assistant",
  });
  const e1 = orderedEvent("9007199254740993", "1", "session.created", {
    title: "Test Session",
    baseline_tier: "med",
    active_tier: "med",
  });

  state = reduceState(state, { type: "event.received", event: e2 });
  state = reduceState(state, { type: "event.received", event: e1 });
  // Duplicate e2 should be ignored
  state = reduceState(state, { type: "event.received", event: e2 });

  const sess = state.sessions["sess-1"];
  assert.equal(sess.events.length, 2);
  assert.equal(sess.events[0].gseq, "9007199254740993");
  assert.equal(sess.events[1].gseq, "9007199254740995");
  assert.ok(sess.liveBlocks["msg-1"]);

  // Live output updates the live block
  state = reduceState(state, {
    type: "stream.snapshot",
    block: { session_id: "sess-1", message_id: "msg-1", rev: "1", text: "Hello " },
  });
  state = reduceState(state, {
    type: "stream.snapshot",
    block: { session_id: "sess-1", message_id: "msg-1", rev: "2", text: "Hello World" },
  });
  assert.equal(state.sessions["sess-1"].liveBlocks["msg-1"].text, "Hello World");

  // message.finalized removes live block and appends finalized message
  const e3 = orderedEvent("9007199254740996", "3", "message.finalized", {
    message_id: "msg-1",
    role: "assistant",
    content_ref: "blake3-abc",
  });
  state = reduceState(state, { type: "event.received", event: e3 });

  const after = state.sessions["sess-1"];
  assert.equal(after.liveBlocks["msg-1"], undefined);
  assert.equal(after.messages.length, 1);
  assert.equal(after.messages[0].finalized, true);
  assert.equal(after.messages[0].text, "Hello World");
});

test("a projection that failed can be tried again", () => {
  let state = createInitialState();
  const client = new HarnessRpcClient({
    url: "ws://localhost",
    onNotification(note) {
      if (note.type !== "event") return;
      if (note.event.type === "session.created") {
        Object.defineProperty(note.event.data, "features", {
          get() {
            throw new Error("invalid");
          },
        });
      }
      state = reduceState(state, { type: "event.received", event: note.event });
    },
  });
  client.handleRawMessage(
    JSON.stringify({ method: "subscription.watermark", params: { subscription_key: "k", log_epoch: "e", gseq: "0" } }),
  );
  const deliver = (params: DurableEvent) => client.handleRawMessage(JSON.stringify({ method: "event", params }));
  deliver(event(1, "input.enqueued", { message_id: "m", input_id: "i" }));
  const log = state.sessions.s.events;
  const projection = getSessionTimelineProjection(log);
  assert.throws(() => deliver(event(2, "session.created")), /invalid/);
  assert.equal(log.length, 1);
  assert.equal(client.appliedCursor?.gseq, "1");
  deliver({ ...event(2, "run.started", { input_ids: ["i"] }), run_id: "r" });
  const next = state;
  assert.equal(next.sessions.s.events, log);
  assert.equal(log.length, 2);
  assert.equal(client.appliedCursor?.gseq, "2");
  const after = getSessionTimelineProjection(log);
  assert.equal(after.runStarts, projection.runStarts);
  assert.equal(after.runStarts.get("r"), "2");
});

test("thinking, attachments and the context are part of the state", () => {
  let state = createInitialState();
  for (const e of [
    event(1, "input.enqueued", { message_id: "u", text: "user original", attachments: [{ id: "a", name: "x.txt" }] }),
    event(2, "message.finalized", {
      message_id: "m",
      role: "assistant",
      text: "answer",
      raw_thinking_tokens: 0,
      thinking_status: "not_thought",
      order_source: "durable_parts",
      parts: [],
    }),
    event(3, "context.usage", {
      context_tokens: 25,
      context_window: 100,
      used_percent: 25,
      source: "reported_canonical",
      provider_id: "p",
      model_id: "m",
      observed_at_ms: 3,
    }),
  ])
    state = reduceState(state, { type: "event.received", event: e });
  assert.equal(state.sessions.s.messages.find((m) => m.message_id === "m")?.thinkingStatus, "not_thought");
  assert.equal(state.sessions.s.messages.find((m) => m.message_id === "u")?.attachments?.[0].name, "x.txt");
  assert.equal(state.sessions.s.contextUsage?.used_percent, 25);
});

test("models and tiers come from the server, not from a list in the page", () => {
  const initial = createInitialState();
  assert.deepEqual(initial.tiers, []);
  assert.deepEqual(initial.availableModels, []);
  assert.equal("agy:argon" in initial.quotaBuckets, false);
  assert.equal("agy:gemini" in initial.quotaBuckets, true);
});

test("a baseline does not take the selection from a new session", () => {
  let s = createInitialState();
  s = reduceState(s, { type: "session.select", sessionId: "new-session" });
  s = reduceState(s, {
    type: "baseline.commit",
    logEpoch: "e",
    baseline: {
      timeline: [{ ...event(1, "session.created", { title: "old" }), stream_id: "old" }],
      liveBlocks: [],
      subscriptionKey: "x",
      cutGseq: "1",
    } as any,
  });
  assert.equal(s.activeSessionId, "new-session");
});

test("a stopped run is no longer the active one", () => {
  let s = createInitialState();
  s = reduceState(s, { type: "event.received", event: { ...event(1, "run.started", { run_id: "r" }), run_id: "r" } });
  assert.equal(s.sessions.s.activeRunId, "r");
  s = reduceState(s, {
    type: "event.received",
    event: { ...event(2, "run.finished", { run_id: "r", status: "cancelled" }), run_id: "r" },
  });
  assert.equal(s.sessions.s.activeRunId, null);
});
