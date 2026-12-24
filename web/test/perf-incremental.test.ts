import assert from "node:assert/strict";
import fs from "node:fs";
import { performance } from "node:perf_hooks";
import test from "node:test";
import solidPlugin from "vite-plugin-solid";
import type { DurableEvent } from "../src/types.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  root: new URL("..", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1"),
  appType: "custom",
  plugins: [solidPlugin({ ssr: true })],
  ssr: { noExternal: true },
  optimizeDeps: { noDiscovery: true },
  server: { middlewareMode: true, ws: false, watch: null },
});

test.after(async () => {
  await vite.close();
});

const turnCore = (await vite.ssrLoadModule("/src/turnCore.ts")) as typeof import("../src/turnCore.ts");
const stateCore = (await vite.ssrLoadModule("/src/stateCore.ts")) as typeof import("../src/stateCore.ts");
const subagentCore = (await vite.ssrLoadModule("/src/subagentCore.ts")) as typeof import("../src/subagentCore.ts");
const runStatusCore = (await vite.ssrLoadModule("/src/runStatusCore.ts")) as typeof import("../src/runStatusCore.ts");

test("middle tool-content replacement refreshes the turn index and a replacement plus append invalidates the shared cache", () => {
  const event = (seq: string, type: string, data: DurableEvent["data"]): DurableEvent =>
    ({ stream_id: "cache-regression", gseq: seq, seq, type, data }) as DurableEvent;
  const start = event("1", "run.started", {});
  const deferred = event("2", "tool.state", { call_id: "tool", deferred: true });
  const full = event("2", "tool.state", { call_id: "tool", output: "loaded" });
  const part = event("3", "message.part", { text: "tail" });
  const tail = event("4", "run.finished", {});
  const original = [start, deferred, part];
  const scan = stateCore.createTurnAuxScanner(() => false);
  assert.equal(scan(original).callData.get("tool")?.[0], deferred);
  assert.equal(scan([start, full, part]).callData.get("tool")?.[0], full);
  const cache: import("../src/stateCore.ts").AppendCacheEntry<DurableEvent[]>[] = [];
  const project = (events: DurableEvent[]) =>
    stateCore.runAppendCache(
      cache,
      events,
      2,
      () => [] as DurableEvent[],
      (out, e) => {
        out.push(e);
      },
    );
  assert.equal(project(original)[1], deferred);
  assert.equal(project([start, full, part, tail])[1], full);
});

test("incremental turn projection & flow keep historical references stable and run fast on large sanitized session", async (t) => {
  const fixture = JSON.parse(
    fs.readFileSync(new URL("./fixtures/large-session-sanitized.json", import.meta.url), "utf8"),
  );
  const allEvents: DurableEvent[] = fixture.events;
  const splitIdx = allEvents.length - 200;
  const baseEvents = allEvents.slice(0, splitIdx);
  const streamParts = allEvents
    .slice(splitIdx)
    .filter((e) => e.type === "message.part")
    .slice(0, 100);
  const sid: string = fixture.stream_id;

  let state = stateCore.createInitialState();
  for (const e of baseEvents) {
    state = stateCore.reduceState(state, { type: "event.received", event: e });
  }

  const prevLayout = turnCore.layoutTurnEvents(state.sessions[sid].events, state.sessions[sid].activeRunId);
  const prevDelivery = turnCore.inputDeliveryByMessage(state.sessions[sid].events);
  const prevUsages = turnCore.turnUsageByRun(state.sessions[sid].events);
  const prevNotices = stateCore.backendNotices(state.sessions[sid].events);

  const timings = {
    reduceState: 0,
    runIdsByUserTurn: 0,
    orderMessagesByRun: 0,
    layoutTurnEvents: 0,
    inputDeliveryByMessage: 0,
    turnUsageByRun: 0,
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
    curState = stateCore.reduceState(curState, { type: "event.received", event: part });
    timings.reduceState += performance.now() - t0;

    const sess = curState.sessions[sid];
    const events = sess.events;

    t0 = performance.now();
    const runIds = turnCore.runIdsByUserTurn(events);
    timings.runIdsByUserTurn += performance.now() - t0;

    t0 = performance.now();
    turnCore.orderMessagesByRun(sess.messages, events, runIds);
    timings.orderMessagesByRun += performance.now() - t0;

    t0 = performance.now();
    const layout = turnCore.layoutTurnEvents(events, sess.activeRunId);
    timings.layoutTurnEvents += performance.now() - t0;

    t0 = performance.now();
    turnCore.inputDeliveryByMessage(events);
    timings.inputDeliveryByMessage += performance.now() - t0;

    t0 = performance.now();
    turnCore.turnUsageByRun(events);
    timings.turnUsageByRun += performance.now() - t0;

    t0 = performance.now();
    turnCore.turnQuotaByRun(events);
    timings.turnQuotaByRun += performance.now() - t0;

    t0 = performance.now();
    stateCore.backendNotices(events);
    timings.backendNotices += performance.now() - t0;

    t0 = performance.now();
    for (const [, anchorEvents] of layout.byAnchor) {
      if (turnCore.hasDurableParts(anchorEvents)) {
        turnCore.turnFlow(anchorEvents, { liveTail: true });
      }
    }
    timings.turnFlowAllTurns += performance.now() - t0;

    t0 = performance.now();
    subagentCore.mergeSubagentItems([], events, !sess.activeRunId);
    timings.mergeSubagentItems += performance.now() - t0;

    t0 = performance.now();
    stateCore.runPhaseLabel(events, sess.activeRunId);
    runStatusCore.runActivity(events, sess.activeRunId, 0);
    timings.runPhaseAndActivity += performance.now() - t0;
  }
  const perPartMs = (performance.now() - tTotal0) / streamParts.length;

  const finalEvents = curState.sessions[sid].events;
  const finalLayout = turnCore.layoutTurnEvents(finalEvents, curState.sessions[sid].activeRunId);
  const finalDelivery = turnCore.inputDeliveryByMessage(finalEvents);
  const finalUsages = turnCore.turnUsageByRun(finalEvents);
  const finalNotices = stateCore.backendNotices(finalEvents);

  // Verify historical anchor arrays kept === identity (at least N-1 anchors unchanged)
  let unchangedAnchors = 0;
  for (const [anchor, prevArr] of prevLayout.byAnchor) {
    if (finalLayout.byAnchor.get(anchor) === prevArr) unchangedAnchors++;
  }
  assert.ok(
    unchangedAnchors >= prevLayout.byAnchor.size - 1,
    `expected historical anchors unchanged, got ${unchangedAnchors}/${prevLayout.byAnchor.size}`,
  );
  assert.equal(finalDelivery, prevDelivery);
  assert.equal(finalUsages, prevUsages);
  assert.equal(finalNotices, prevNotices);

  // Verify incremental build matches clean out-of-order rebuild
  const reversedCopy = [...finalEvents].reverse();
  const rebuiltLayout = turnCore.layoutTurnEvents(reversedCopy, curState.sessions[sid].activeRunId);
  assert.deepEqual([...finalLayout.byAnchor.keys()], [...rebuiltLayout.byAnchor.keys()]);
  for (const [k, v] of finalLayout.byAnchor) {
    assert.equal(v.length, rebuiltLayout.byAnchor.get(k)?.length);
    assert.deepEqual(
      turnCore.turnFlow(v, { liveTail: true }),
      turnCore.turnFlow(rebuiltLayout.byAnchor.get(k)!, { liveTail: true }),
    );
  }

  // Child session incremental build equivalence & timing
  const tChild0 = performance.now();
  let collected: DurableEvent[] = [];
  for (let i = 0; i < allEvents.length; i += 500) {
    collected = [...allEvents.slice(Math.max(0, allEvents.length - i - 500), allEvents.length - i), ...collected];
    const merged = subagentCore.mergeChildEvents([], collected);
    subagentCore.buildChildSessionView(merged);
  }
  const childMs = performance.now() - tChild0;
  const childViewInc = subagentCore.buildChildSessionView(allEvents);
  const childViewRebuilt = subagentCore.buildChildSessionView([...allEvents].reverse());
  assert.equal(childViewInc.assistantText.length, childViewRebuilt.assistantText.length);
  assert.equal(childViewInc.reasoningText.length, childViewRebuilt.reasoningText.length);
  assert.equal(childViewInc.earlier.length, childViewRebuilt.earlier.length);

  t.diagnostic(
    `AFTER per-part avg: ${perPartMs.toFixed(3)}ms, childView(14 pages): ${childMs.toFixed(2)}ms, breakdown=${JSON.stringify(Object.fromEntries(Object.entries(timings).map(([k, v]) => [k, +(v / streamParts.length).toFixed(3)])))}`,
  );
  assert.ok(perPartMs < 3, `per-part compute too slow: ${perPartMs.toFixed(3)}ms`);
});
