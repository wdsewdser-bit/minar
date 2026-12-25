import assert from "node:assert/strict";
import { test } from "node:test";
import { reduceState } from "../../src/state/reducer.ts";
import { createEmptySession, createInitialState } from "../../src/state/selectors.ts";
import { event, streamEvent } from "../helpers/events.ts";

function directoryItem(title: string, lastEventGseq: string) {
  return {
    session_id: "s1",
    title,
    baseline_tier: "med" as const,
    active_tier: "med" as const,
    archived: false,
    seq: lastEventGseq,
    last_active_at_ms: 1000 + Number(lastEventGseq),
    last_event_gseq: lastEventGseq,
  };
}

function sessionWithCreated() {
  let state = createInitialState();
  state = reduceState(state, { type: "session.select", sessionId: "s1", title: "Session 1" });
  state = reduceState(state, {
    type: "event.received",
    event: streamEvent(1, "s1", "session.created", {
      session_id: "s1",
      title: "Session 1",
      baseline_tier: "med",
      active_tier: "med",
    }),
  });
  return state;
}

test("create timing keeps the server placeholder title before and after directory sync", () => {
  let state = sessionWithCreated();
  assert.equal(state.sessions.s1.title, "Session 1");
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [directoryItem("Session 1", "1")],
  });
  assert.equal(state.sessions.s1.title, "Session 1");
  // An unloaded session has no client-invented title (no session id leak).
  assert.equal(createEmptySession("ses_abc").title, "");
});

test("first message timing: input.enqueued never derives a title; session.changed is authoritative", () => {
  let state = sessionWithCreated();
  state = reduceState(state, {
    type: "event.received",
    event: streamEvent(2, "s1", "input.enqueued", {
      message_id: "u1",
      text: "Explain the deployment failure in the long log",
    }),
  });
  assert.equal(state.sessions.s1.title, "Session 1");
  // The server folds the first line into the canonical title and emits session.changed.
  state = reduceState(state, {
    type: "event.received",
    event: streamEvent(3, "s1", "session.changed", {
      session_id: "s1",
      patch: { title: "Explain the deployment failure in the long" },
      revision_reason: "first_user_message",
    }),
  });
  assert.equal(state.sessions.s1.title, "Explain the deployment failure in the long");
  // A second message must not change the settled title.
  state = reduceState(state, {
    type: "event.received",
    event: streamEvent(4, "s1", "input.enqueued", { message_id: "u2", text: "second message" }),
  });
  assert.equal(state.sessions.s1.title, "Explain the deployment failure in the long");
});

test("reconnect timing: baseline replay settles the title and stale directory snapshots cannot revert it", () => {
  let state = createInitialState();
  const timeline = [
    streamEvent(1, "s1", "session.created", {
      session_id: "s1",
      title: "Session 1",
      baseline_tier: "med",
      active_tier: "med",
    }),
    streamEvent(2, "s1", "input.enqueued", { message_id: "u1", text: "Fix the deploy script" }),
    streamEvent(3, "s1", "session.changed", {
      session_id: "s1",
      patch: { title: "Fix the deploy script" },
      revision_reason: "first_user_message",
    }),
  ];
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "e1",
    baseline: { timeline, liveBlocks: [], subscriptionKey: "s1", cutGseq: "3" } as never,
  });
  assert.equal(state.sessions.s1.title, "Fix the deploy script");

  // A directory response computed before the first message arrives late; it must not win.
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [directoryItem("Session 1", "1")],
  });
  assert.equal(state.sessions.s1.title, "Fix the deploy script");

  // A directory response computed after the message carries the same title; still stable.
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [directoryItem("Fix the deploy script", "3")],
  });
  assert.equal(state.sessions.s1.title, "Fix the deploy script");

  // Replaying the same timeline again (another reconnect) is idempotent.
  state = reduceState(state, {
    type: "baseline.commit",
    logEpoch: "e1",
    baseline: { timeline, liveBlocks: [], subscriptionKey: "s1", cutGseq: "3" } as never,
  });
  assert.equal(state.sessions.s1.title, "Fix the deploy script");
});

test("the title comes from the server, not from the first message", () => {
  let s = createInitialState();
  s = reduceState(s, {
    type: "event.received",
    event: event(1, "session.created", { title: "会话 / Session 1", baseline_tier: "med" }),
  });
  s = reduceState(s, {
    type: "event.received",
    event: event(2, "input.enqueued", { message_id: "u", text: "自动标题来自这里" }),
  });
  assert.equal(s.sessions.s.title, "会话 / Session 1");
  assert.equal(s.sessions.s.lastActivityAtMs, 2);
  s = reduceState(s, {
    type: "event.received",
    event: event(3, "session.changed", { patch: { title: "自动标题来自这里", baseline_tier: "low" } }),
  });
  assert.equal(s.sessions.s.title, "自动标题来自这里");
  assert.equal(s.sessions.s.activeTier, "low");
  assert.equal(Object.keys(s.sessions).length, 1);
});
