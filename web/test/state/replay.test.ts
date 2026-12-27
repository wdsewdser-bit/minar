import assert from "node:assert/strict";
import { test } from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { orderedEvent } from "../helpers/events.ts";
import { noticesOf } from "../helpers/notices.ts";

test("warnings and a lost whitelist stay visible after a reconnect", () => {
  const events = [
    orderedEvent("1", "1", "provider.warning", {
      code: "AGY_QUOTA_LOW",
      message: "AGY_QUOTA_LOW: quota nearly exhausted",
    }),
    orderedEvent("2", "2", "run.finished", {
      status: "failed",
      reason: "[REWIND_WHITELIST_LOST] explicit caller decision required",
    }),
  ];
  let online = createInitialState();
  for (const event of events) online = reduceState(online, { type: "event.received", event });
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "w17",
    baseline: { subscriptionKey: "w17", cutGseq: "2", timeline: events, liveBlocks: [] },
  });
  const notices = noticesOf(online.sessions["sess-1"].events);
  assert.equal(notices.length, 2);
  assert.match(notices[0], /AGY_QUOTA_LOW/);
  assert.match(notices[1], /REWIND_WHITELIST_LOST/);
  assert.deepEqual(noticesOf(replay.sessions["sess-1"].events), notices);
});

test("a squash and a later revert leave the same messages live and after a reconnect", () => {
  const events = [
    orderedEvent("1", "1", "message.finalized", { message_id: "u1", role: "user", text: "original question" }),
    orderedEvent("2", "2", "message.finalized", { message_id: "a1", role: "assistant", text: "original answer" }),
    orderedEvent("3", "3", "message.finalized", { message_id: "summary", role: "system", text: "squashed" }),
    orderedEvent("4", "4", "context.activated", { active_message_ids: ["summary"] }),
    orderedEvent("5", "5", "context.activated", { active_message_ids: ["u1", "a1"] }),
  ];
  let online = createInitialState();
  for (const event of events.slice(0, 4)) online = reduceState(online, { type: "event.received", event });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["summary"],
  );
  online = reduceState(online, { type: "event.received", event: events[4] });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.text),
    ["original question", "original answer"],
  );
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "r1",
    baseline: { subscriptionKey: "r1", cutGseq: "5", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
});

test("text that was loaded later survives a squash and the next context", () => {
  let state = reduceState(createInitialState(), {
    type: "event.received",
    event: orderedEvent("1", "1", "message.finalized", {
      message_id: "large",
      role: "user",
      text: "preview",
      content_deferred: true,
    }),
  });
  assert.equal(state.sessions["sess-1"].messages[0].contentDeferred, true);
  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "sess-1",
    messageId: "large",
    text: "complete body",
  });
  for (const event of [
    orderedEvent("2", "2", "context.activated", { active_message_ids: [] }),
    orderedEvent("3", "3", "context.activated", { active_message_ids: ["large"] }),
  ])
    state = reduceState(state, { type: "event.received", event });
  assert.equal(state.sessions["sess-1"].messages[0].text, "complete body");
  assert.equal(state.sessions["sess-1"].messages[0].contentDeferred, false);
});

test("a new window keeps the history, shows one card, and survives a later revert", () => {
  const events = [
    orderedEvent("1", "1", "message.finalized", { message_id: "u1", role: "user", text: "original question" }),
    orderedEvent("2", "2", "message.finalized", { message_id: "a1", role: "assistant", text: "original answer" }),
    orderedEvent("3", "3", "context.activated", {
      reason: "skeletal_handoff",
      epoch_id: "epoch-2",
      active_message_ids: [],
    }),
    orderedEvent("4", "4", "context.bridge_handoff", { epoch_id: "epoch-2", reason: "force", input_tokens: 503752 }),
    orderedEvent("5", "5", "message.finalized", { message_id: "u2", role: "user", text: "next" }),
    orderedEvent("6", "6", "context.activated", { reason: "revert", through_seq: "2", active_message_ids: [] }),
  ];
  let online = createInitialState();
  for (const event of events.slice(0, 5)) online = reduceState(online, { type: "event.received", event });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["u1", "a1", "u2"],
  );
  const cards = turnFlow(events.slice(0, 5)).filter((s) => s.kind === "window");
  assert.deepEqual(
    cards.map((c) => (c as { detail: string }).detail),
    ["The limit was reached · about 504k tokens before"],
  );
  online = reduceState(online, { type: "event.received", event: events[5] });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["u1", "a1"],
  );
  const early = reduceState(online, {
    type: "event.received",
    event: orderedEvent("7", "7", "context.activated", { reason: "revert", through_seq: "1", active_message_ids: [] }),
  });
  assert.deepEqual(
    early.sessions["sess-1"].messages.map((m) => m.message_id),
    ["u1"],
  );
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "h",
    baseline: { subscriptionKey: "h", cutGseq: "6", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
});

test("a new context keeps the inputs of stopped turns that were never finished", () => {
  const events = [
    orderedEvent("1", "1", "input.enqueued", { message_id: "cancelled", input_id: "i1", text: "original task" }),
    orderedEvent("2", "2", "message.finalized", { message_id: "partial", role: "assistant", text: "" }),
    orderedEvent("3", "3", "input.enqueued", { message_id: "u2", input_id: "i2", text: "continue" }),
    orderedEvent("4", "4", "message.finalized", { message_id: "u2", role: "user", text: "continue" }),
    orderedEvent("5", "5", "context.activated", {
      reason: "rewind_squash",
      through_seq: "4",
      active_message_ids: ["partial", "u2"],
    }),
  ];
  let online = createInitialState();
  for (const event of events) online = reduceState(online, { type: "event.received", event });
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["cancelled", "partial", "u2"],
  );
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "c",
    baseline: { subscriptionKey: "c", cutGseq: "5", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
  const paged = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "c",
    baseline: {
      subscriptionKey: "c",
      cutGseq: "5",
      timeline: events.slice(2),
      liveBlocks: [],
      historyBeforeSeq: "3",
      sessionIds: ["sess-1"],
    },
  });
  const full = reduceState(paged, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "3",
    events: events.slice(0, 2),
  });
  assert.deepEqual(
    full.sessions["sess-1"].messages.map((m) => m.message_id),
    ["cancelled", "partial", "u2"],
  );
  const reverted = reduceState(online, {
    type: "event.received",
    event: orderedEvent("6", "6", "context.activated", { reason: "revert", through_seq: "0", active_message_ids: [] }),
  });
  assert.deepEqual(reverted.sessions["sess-1"].messages, []);
});

test("a squash keeps the message of a person that interrupted an automatic turn", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>, run_id?: string) => ({
    ...orderedEvent(String(seq), String(seq), type, data),
    run_id,
    at_ms: seq * 1000,
  });
  const events = [
    event(1, "input.enqueued", {
      message_id: "wake",
      input_id: "iw",
      role: "system_notification",
      text: "Job completed",
    }),
    event(2, "run.started", { input_ids: ["iw"] }, "auto"),
    event(3, "input.enqueued", {
      message_id: "human",
      input_id: "ih",
      text: "New request",
      attachment_delivery: "files",
    }),
    event(4, "message.finalized", { message_id: "wake", role: "system_notification", text: "Job completed" }, "auto"),
    event(5, "run.finished", { status: "cancelled", reason: "cancelled" }, "auto"),
    event(
      6,
      "message.finalized",
      { message_id: "interrupted", role: "assistant", text: "", finish: "cancelled" },
      "auto",
    ),
    event(7, "run.started", { input_ids: ["ih"] }, "requested"),
    event(8, "message.part", { message_id: "reply", kind: "text", text: "Response" }, "requested"),
    event(9, "message.finalized", { message_id: "human", role: "user", text: "New request" }, "requested"),
    event(10, "message.finalized", { message_id: "reply", role: "assistant", text: "Response" }, "requested"),
    event(11, "input.enqueued", {
      message_id: "later-wake",
      input_id: "il",
      role: "system_notification",
      text: "Another job completed",
    }),
    event(
      12,
      "message.finalized",
      { message_id: "later-wake", role: "system_notification", text: "Another job completed" },
      "later",
    ),
    event(13, "message.finalized", { message_id: "summary", role: "system", text: "Squashed context" }),
    event(14, "context.activated", {
      reason: "rewind_squash",
      through_seq: "12",
      active_message_ids: ["later-wake", "summary"],
    }),
  ];
  const receive = (state: ReturnType<typeof createInitialState>, event: DurableEvent) =>
    reduceState(state, { type: "event.received", event });
  const replay = (timeline: DurableEvent[], historyBeforeSeq?: string) =>
    reduceState(createInitialState(), {
      type: "baseline.commit",
      logEpoch: "wake",
      baseline: {
        subscriptionKey: "wake",
        cutGseq: timeline.at(-1)!.gseq,
        timeline,
        liveBlocks: [],
        sessionIds: ["sess-1"],
        historyBeforeSeq,
      },
    });
  const before = events.slice(0, 10).reduce(receive, createInitialState());
  const online = events.slice(10).reduce(receive, before);
  const paged = replay(events.slice(2), "3");
  const full = reduceState(paged, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "3",
    events: events.slice(0, 2),
  });
  for (const state of [online, replay(events), paged, full]) {
    const session = state.sessions["sess-1"];
    assert.deepEqual(
      session.messages.map((m) => m.message_id),
      ["human", "later-wake", "summary"],
    );
    assert.equal(session.messages[0].text, "New request");
    assert.equal(session.messages[0].attachmentDelivery, "files");
    assert.deepEqual(
      turnFlow(getSessionTimelineProjection(session.events).byAnchor.get("human") ?? []).map((part) => part.kind),
      ["text"],
    );
  }
  const ids = before.sessions["sess-1"].messages.map((m) => m.message_id);
  assert.ok(ids.indexOf("human") < ids.indexOf("reply"));
  const reverted = receive(
    online,
    event(15, "context.activated", { reason: "revert", through_seq: "2", active_message_ids: [] }),
  );
  assert.ok(!reverted.sessions["sess-1"].messages.some((m) => m.message_id === "human"));
});

test("a squash keeps a notification whose turn produced tools and text", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>, run_id?: string) => ({
    ...orderedEvent(String(seq), String(seq), type, data),
    run_id,
    at_ms: seq * 1000,
  });
  const events = [
    event(1, "input.enqueued", {
      message_id: "wake",
      input_id: "iw",
      role: "system_notification",
      text: "Daemon finished",
    }),
    event(2, "run.started", { input_ids: ["iw"] }, "auto"),
    event(3, "message.part", { message_id: "reply", kind: "text", text: "Checking" }, "auto"),
    event(4, "tool.state", { call_id: "call-1", name: "run_code", state: "running" }),
    event(5, "tool.state", { call_id: "call-1", name: "run_code", state: "completed" }),
    event(6, "message.finalized", { message_id: "wake", role: "system_notification", text: "Daemon finished" }, "auto"),
    event(7, "message.finalized", { message_id: "reply", role: "assistant", text: "Checking" }, "auto"),
    event(8, "run.finished", { status: "succeeded" }, "auto"),
    event(9, "input.enqueued", {
      message_id: "idle-wake",
      input_id: "ii",
      role: "system_notification",
      text: "Nothing to do",
    }),
    event(10, "run.started", { input_ids: ["ii"] }, "idle"),
    event(
      11,
      "message.finalized",
      { message_id: "idle-wake", role: "system_notification", text: "Nothing to do" },
      "idle",
    ),
    event(12, "run.finished", { status: "cancelled", reason: "cancelled" }, "idle"),
    event(13, "input.enqueued", { message_id: "human", input_id: "ih", text: "Next request" }),
    event(14, "run.started", { input_ids: ["ih"] }, "requested"),
    event(15, "message.finalized", { message_id: "human", role: "user", text: "Next request" }, "requested"),
    event(16, "message.finalized", { message_id: "summary", role: "system", text: "Squashed context" }),
    event(17, "context.activated", {
      reason: "rewind_squash",
      through_seq: "16",
      active_message_ids: ["human", "summary"],
    }),
  ];
  const receive = (state: ReturnType<typeof createInitialState>, event: DurableEvent) =>
    reduceState(state, { type: "event.received", event });
  const replay = (timeline: DurableEvent[], historyBeforeSeq?: string) =>
    reduceState(createInitialState(), {
      type: "baseline.commit",
      logEpoch: "notif",
      baseline: {
        subscriptionKey: "notif",
        cutGseq: timeline.at(-1)!.gseq,
        timeline,
        liveBlocks: [],
        sessionIds: ["sess-1"],
        historyBeforeSeq,
      },
    });
  const online = events.reduce(receive, createInitialState());
  const paged = replay(events.slice(8), "9");
  const full = reduceState(paged, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "9",
    events: events.slice(0, 8),
  });
  for (const [name, state] of [
    ["online", online],
    ["replay", replay(events)],
    ["prepended", full],
  ] as const) {
    const session = state.sessions["sess-1"];
    assert.deepEqual(
      session.messages.map((m) => m.message_id),
      ["wake", "human", "summary"],
      name,
    );
    assert.equal(session.messages[0].role, "system_notification", name);
    assert.deepEqual(
      turnFlow(getSessionTimelineProjection(session.events).byAnchor.get("wake") ?? []).map((part) => part.kind),
      ["text", "tool"],
      name,
    );
  }
  // With only the newer page loaded the older run is not there yet.
  assert.deepEqual(
    paged.sessions["sess-1"].messages.map((m) => m.message_id),
    ["human", "summary"],
  );
});

test("older pages keep the text that was loaded later", () => {
  const older = [
    orderedEvent("1", "1", "input.enqueued", { input_id: "i1", message_id: "u1", text: "Older question" }),
    orderedEvent("2", "2", "message.finalized", { message_id: "a1", role: "assistant", text: "Older answer" }),
  ];
  const newer = [
    orderedEvent("3", "3", "input.enqueued", { input_id: "i2", message_id: "u2", text: "Newer question" }),
    orderedEvent("4", "4", "message.finalized", {
      message_id: "a2",
      role: "assistant",
      text: "Preview...",
      content_deferred: true,
    }),
  ];
  let state = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "ep",
    baseline: {
      subscriptionKey: "sub",
      cutGseq: "4",
      timeline: newer,
      liveBlocks: [],
      sessionIds: ["sess-1"],
      historyBeforeSeq: "3",
    },
  });
  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "sess-1",
    messageId: "a2",
    text: "Full expanded answer text",
  });
  assert.equal(state.sessions["sess-1"].messages.find((m) => m.message_id === "a2")?.contentDeferred, false);
  state = reduceState(state, {
    type: "session.history_prepended",
    sessionId: "sess-1",
    before: "3",
    events: older,
  });
  const hydrated = state.sessions["sess-1"].messages.find((m) => m.message_id === "a2");
  assert.equal(hydrated?.text, "Full expanded answer text");
  assert.equal(hydrated?.contentDeferred, false);
});

test("finishing a message and a new context keep the time it was sent", () => {
  const input = {
    ...orderedEvent("1", "1", "input.enqueued", { input_id: "i", message_id: "u", text: "Request" }),
    at_ms: 1000,
  };
  const reply = {
    ...orderedEvent("2", "2", "message.part", { message_id: "reply", kind: "text", text: "Response" }),
    at_ms: 2000,
  };
  const finalized = {
    ...orderedEvent("3", "3", "message.finalized", { message_id: "u", role: "user", text: "Request" }),
    at_ms: 3000,
  };
  const activation = orderedEvent("4", "4", "context.activated", {
    reason: "rewind_squash",
    through_seq: "3",
    active_message_ids: ["u"],
  });
  let online = createInitialState();
  for (const event of [input, reply, finalized, activation]) {
    online = reduceState(online, { type: "event.received", event });
    const message = online.sessions["sess-1"].messages[0];
    assert.deepEqual([message.seq, message.at_ms], [input.seq, input.at_ms]);
    assert.ok(message.at_ms! < reply.at_ms);
  }
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "send-time",
    baseline: {
      subscriptionKey: "send-time",
      cutGseq: "4",
      timeline: [input, reply, finalized, activation],
      liveBlocks: [],
    },
  });
  assert.deepEqual(replay.sessions["sess-1"].messages, online.sessions["sess-1"].messages);
});

test("a new context gives the same messages live and after a reconnect", () => {
  const events = [
    orderedEvent("1", "1", "message.finalized", { message_id: "keep", role: "user", text: "preserved" }),
    orderedEvent("2", "2", "message.finalized", { message_id: "discard", role: "assistant", text: "discarded branch" }),
    orderedEvent("3", "3", "message.finalized", { message_id: "squash", role: "system", text: "snapshot diff" }),
    orderedEvent("4", "4", "context.activated", { reason: "rewind_squash", active_message_ids: ["keep", "squash"] }),
    orderedEvent("5", "5", "checkpoint.sealed", { checkpoint_id: "cp-w17" }),
  ];
  let online = createInitialState();
  for (const event of events) online = reduceState(online, { type: "event.received", event });
  const replay = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "w17",
    baseline: { subscriptionKey: "w17", cutGseq: "5", timeline: events, liveBlocks: [] },
  });
  assert.deepEqual(online.sessions["sess-1"].messages, replay.sessions["sess-1"].messages);
  assert.deepEqual(
    online.sessions["sess-1"].messages.map((m) => m.message_id),
    ["keep", "squash"],
  );
  assert.deepEqual(online.sessions["sess-1"].checkpoints, ["cp-w17"]);
});

test("a baseline restores what is left of the prompt cache", () => {
  let state = createInitialState();
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "epoch-1",
    baseline: {
      subscriptionKey: "sub-1",
      cutGseq: "5",
      timeline: [
        orderedEvent("4", "4", "usage.recorded", {
          usage_id: "u1",
          cache_ttl_remaining_ms: 245000,
        }),
      ],
      liveBlocks: [],
    },
  });
  assert.equal(state.cacheTtlRemainingMs, 245000);
  assert.equal(state.cacheTtlObservedAtMs, 1794614400000);
});
