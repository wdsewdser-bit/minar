import test from "node:test";
import assert from "node:assert/strict";
import { createInitialState, reduceState } from "../src/stateCore.ts";
import type { DurableEvent } from "../src/types.ts";

const part = (gseq: number, text: string, from?: number) => ({
  event_id: "e" + gseq, stream_id: "s", seq: String(gseq), gseq: String(gseq), type: "message.part", event_version: 1, at_ms: gseq,
  data: { message_id: "m", step_id: "x", kind: "text", text, ...(from ? { coalesced_from_gseq: String(from) } : {}) },
}) as DurableEvent;

test("合并分块替换已收到的旧分块 / a coalesced part replaces held deltas", () => {
  let state = createInitialState();
  for (const event of [part(1, "a"), part(2, "b")]) state = reduceState(state, { type: "event.received", event });
  state = reduceState(state, { type: "event.received", event: part(4, "abcd", 1) });
  assert.deepEqual(state.sessions.s.events.map((e) => e.data.text), ["abcd"]);
});
