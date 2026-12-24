import assert from "node:assert/strict";
import fs from "node:fs";
import { performance } from "node:perf_hooks";
import test from "node:test";
import { runActivity } from "../../src/features/runs/runStatus.ts";
import { buildChildSessionView, mergeChildEvents } from "../../src/features/subagents/childView.ts";
import { mergeSubagentItems } from "../../src/features/subagents/subagentPoll.ts";
import { orderMessagesByRun } from "../../src/features/timeline/messageOrder.ts";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { turnQuotaByRun } from "../../src/features/timeline/turnQuota.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { backendNotices, createInitialState, runPhaseLabel } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";

test("incremental turn projection & flow keep historical references stable and run fast on large sanitized session", async (t) => {
  const fixture = JSON.parse(
    fs.readFileSync(new URL("../fixtures/large-session-sanitized.json", import.meta.url), "utf8"),
  );
  const allEvents: DurableEvent[] = fixture.events;
  const splitIdx = allEvents.length - 200;
  const baseEvents = allEvents.slice(0, splitIdx);
  const streamParts = allEvents
    .slice(splitIdx)
    .filter((e) => e.type === "message.part")
    .slice(0, 100);
  const sid: string = fixture.stream_id;

  let state = createInitialState();
  for (const e of baseEvents) {
    state = reduceState(state, { type: "event.received", event: e });
  }

  const before = getSessionTimelineProjection(state.sessions[sid].events);
  const prevNotices = backendNotices(state.sessions[sid].events);

  const timings = {
    reduceState: 0,
    projection: 0,
    orderMessagesByRun: 0,
    turnQuotaByRun: 0,
    backendNotices: 0,
    turnFlowAllTurns: 0,
    mergeSubagentItems: 0,
    runPhaseAndActivity: 0,
  };

  let curState = state;
  const tTotal0 = performance.now();
  for (const part of streamParts) {
    let t0 = performance.now();
    curState = reduceState(curState, { type: "event.received", event: part });
    timings.reduceState += performance.now() - t0;

    const sess = curState.sessions[sid];
    const events = sess.events;

    t0 = performance.now();
    const projection = getSessionTimelineProjection(events);
    timings.projection += performance.now() - t0;

    t0 = performance.now();
    orderMessagesByRun(sess.messages, events, projection.runIdsByUserTurn);
    timings.orderMessagesByRun += performance.now() - t0;

    t0 = performance.now();
    turnQuotaByRun(events);
    timings.turnQuotaByRun += performance.now() - t0;

    t0 = performance.now();
    backendNotices(events);
    timings.backendNotices += performance.now() - t0;

    t0 = performance.now();
    for (const [, anchorEvents] of projection.byAnchor) {
      if (anchorEvents.some((e) => e.type === "message.part")) {
        turnFlow(anchorEvents, { liveTail: true });
      }
    }
    timings.turnFlowAllTurns += performance.now() - t0;

    t0 = performance.now();
    mergeSubagentItems([], events, !sess.activeRunId);
    timings.mergeSubagentItems += performance.now() - t0;

    t0 = performance.now();
    runPhaseLabel(events, sess.activeRunId);
    runActivity(events, sess.activeRunId, 0);
    timings.runPhaseAndActivity += performance.now() - t0;
  }
  const perPartMs = (performance.now() - tTotal0) / streamParts.length;

  const finalEvents = curState.sessions[sid].events;
  const after = getSessionTimelineProjection(finalEvents);
  const finalNotices = backendNotices(finalEvents);

  // Verify historical anchor arrays kept === identity (at least N-1 anchors unchanged)
  let unchangedAnchors = 0;
  for (const [anchor, prevArr] of before.byAnchor) {
    if (after.byAnchor.get(anchor) === prevArr) unchangedAnchors++;
  }
  assert.ok(
    unchangedAnchors >= before.byAnchor.size - 1,
    `expected historical anchors unchanged, got ${unchangedAnchors}/${before.byAnchor.size}`,
  );
  assert.equal(after.inputDelivery, before.inputDelivery);
  assert.equal(after.turnUsages, before.turnUsages);
  assert.equal(finalNotices, prevNotices);

  // Verify incremental build matches clean out-of-order rebuild
  const reversedCopy = [...finalEvents].reverse();
  const rebuilt = getSessionTimelineProjection(reversedCopy);
  assert.deepEqual([...after.byAnchor.keys()], [...rebuilt.byAnchor.keys()]);
  for (const [k, v] of after.byAnchor) {
    assert.equal(v.length, rebuilt.byAnchor.get(k)?.length);
    assert.deepEqual(turnFlow(v, { liveTail: true }), turnFlow(rebuilt.byAnchor.get(k)!, { liveTail: true }));
  }

  // Child session incremental build equivalence & timing
  const tChild0 = performance.now();
  let collected: DurableEvent[] = [];
  for (let i = 0; i < allEvents.length; i += 500) {
    collected = [...allEvents.slice(Math.max(0, allEvents.length - i - 500), allEvents.length - i), ...collected];
    const merged = mergeChildEvents([], collected);
    buildChildSessionView(merged);
  }
  const childMs = performance.now() - tChild0;
  const childViewInc = buildChildSessionView(allEvents);
  const childViewRebuilt = buildChildSessionView([...allEvents].reverse());
  assert.equal(childViewInc.assistantText.length, childViewRebuilt.assistantText.length);
  assert.equal(childViewInc.reasoningText.length, childViewRebuilt.reasoningText.length);
  assert.equal(childViewInc.earlier.length, childViewRebuilt.earlier.length);

  t.diagnostic(
    `AFTER per-part avg: ${perPartMs.toFixed(3)}ms, childView(14 pages): ${childMs.toFixed(2)}ms, breakdown=${JSON.stringify(Object.fromEntries(Object.entries(timings).map(([k, v]) => [k, +(v / streamParts.length).toFixed(3)])))}`,
  );
});
