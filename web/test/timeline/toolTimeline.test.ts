import assert from "node:assert/strict";
import { test } from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { groupTimeline, timelineMark } from "../../src/features/timeline/toolTimeline.ts";
import type { DurableEvent } from "../../src/types.ts";

const callEvents = (events: DurableEvent[], owner: string) =>
  (getSessionTimelineProjection(events).byAnchor.get(owner) ?? []).filter((e) => e.data.call_id);

test("prefetch before run.started belongs below second user message on live and replay", () => {
  const e = (seq: number, type: string, data: Record<string, unknown>) =>
    ({ seq: String(seq), type, data }) as DurableEvent;
  const events = [
    e(1, "input.enqueued", { message_id: "u1" }),
    e(2, "tool.state", { call_id: "bash", name: "bash" }),
    e(3, "input.enqueued", { message_id: "u2" }),
    e(4, "subagent.started", { call_id: "pf" }),
    e(5, "subagent.completed", { call_id: "pf" }),
    e(6, "run.started", {}),
  ];
  assert.deepEqual(
    callEvents(events, "u1").map((e) => e.data.call_id),
    ["bash"],
  );
  assert.deepEqual(
    callEvents(events, "u2").map((e) => e.data.call_id),
    ["pf", "pf"],
  );
  assert.deepEqual(callEvents([...events].reverse(), "u2"), events.slice(3, 5));
});

test("local prefetch progress stays under its owning message on reverse replay", () => {
  const e = (seq: number, type: string, data: Record<string, unknown>) =>
    ({ seq: String(seq), type, data }) as DurableEvent;
  const es = [
    e(1, "input.enqueued", { message_id: "a" }),
    e(2, "prefetch.progress", { call_id: "p", phase: "local" }),
    e(3, "input.enqueued", { message_id: "b" }),
    e(4, "prefetch.progress", { call_id: "p", state: "completed" }),
  ];
  assert.deepEqual(
    callEvents(es.reverse(), "a").map((e) => e.seq),
    ["2", "4"],
  );
});

// ---- 1. 工具时间线 / Tool timeline
test("one mark per step, the rest as a number, and running steps count in the total", () => {
  assert.equal(timelineMark({ state: "running" }), "running");
  assert.equal(timelineMark({ state: "failed" }), "failed");
  assert.equal(timelineMark({ state: "failed", final: {} }), "done");
  assert.equal(timelineMark({ state: "cancelled" }), "stopped");
  assert.equal(timelineMark({ state: "completed" }), "done");
  const tools = [
    ...Array.from({ length: 14 }, () => ({ state: "completed", duration_ms: 100 })),
    { state: "failed", duration_ms: 50 },
    { state: "running", started_at_ms: 1_000 },
  ];
  const tl = groupTimeline(tools, 3_000, 12);
  assert.equal(tl.marks.length, 12);
  assert.equal(tl.more, 4);
  assert.deepEqual(tl.marks.slice(-2), ["failed", "running"]);
  assert.equal(tl.totalMs, 14 * 100 + 50 + 2_000);
});
