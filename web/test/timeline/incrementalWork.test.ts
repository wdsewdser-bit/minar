import assert from "node:assert/strict";
import test from "node:test";
import { buildChildSessionView, mergeChildEvents } from "../../src/features/subagents/childView.ts";
import {
  getSessionTimelineProjection,
  type SessionTimelineProjection,
} from "../../src/features/timeline/projection.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { turnQuotaByRun } from "../../src/features/timeline/turnQuota.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { longSession } from "../helpers/longSession.ts";
import { noticesOf } from "../helpers/notices.ts";

const { id, events } = longSession();
/** The end of the turn that is still writing. */
const LIVE_PARTS = 20;

/** Receives `events` one by one, as the page does while a reply streams in. */
function receiver() {
  let state = createInitialState();
  return (incoming: DurableEvent[]) => {
    for (const event of incoming) state = reduceState(state, { type: "event.received", event });
    return state.sessions[id].events;
  };
}

const flowsOf = (projection: SessionTimelineProjection) =>
  [...projection.byAnchor].map(([anchor, turn]) => [anchor, turnFlow(turn, { liveTail: true })]);

test("a new part of a reply only makes the list of the running turn longer", () => {
  const receive = receiver();
  const settled = receive(events.slice(0, -LIVE_PARTS));
  // A projection is updated in place: what it was has to be copied.
  const { byAnchor, turnUsages } = getSessionTimelineProjection(settled);
  const turns = [...byAnchor].map(([anchor, list]) => ({ anchor, list, length: list.length }));
  const usages = [...turnUsages];
  const [notices, quota] = [noticesOf(settled), turnQuotaByRun(settled)];
  assert.deepEqual([turns.length, usages.length, quota.size, notices.length], [12, 11, 11, 3]);

  const received = receive(events.slice(-LIVE_PARTS));
  const after = getSessionTimelineProjection(received);
  for (const { anchor, list, length } of turns) {
    assert.equal(after.byAnchor.get(anchor), list, `${anchor} is not built again`);
    assert.equal(list.length - length, anchor === "msg_question_12" ? LIVE_PARTS : 0, anchor);
  }
  for (const [run, usage] of usages) assert.equal(after.turnUsages.get(run), usage, run);
  assert.deepEqual(noticesOf(received), notices);
  assert.equal(turnQuotaByRun(received), quota);
});

test("a timeline that grew event by event equals one that is built at once, whatever the order", () => {
  const receive = receiver();
  let grown = getSessionTimelineProjection(receive(events.slice(0, 1)));
  for (let at = 1; at < events.length; at += 97) {
    grown = getSessionTimelineProjection(receive(events.slice(at, at + 97)));
    flowsOf(grown);
  }
  const rebuilt = getSessionTimelineProjection([...events].reverse());
  assert.equal(grown.byAnchor.size, 12);
  assert.deepEqual(flowsOf(grown), flowsOf(rebuilt));
});

test("a child session that is read page by page, newest first, equals one that is read at once", () => {
  let read: DurableEvent[] = [];
  for (let end = events.length; end > 0; end -= 500) {
    read = mergeChildEvents(read, events.slice(Math.max(0, end - 500), end));
    buildChildSessionView(read);
  }
  const whole = buildChildSessionView(events);
  assert.equal(whole.earlier.length, 11);
  assert.deepEqual(buildChildSessionView(read), whole);
  assert.deepEqual(buildChildSessionView([...events].reverse()), whole);
});
