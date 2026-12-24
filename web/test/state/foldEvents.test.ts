import assert from "node:assert/strict";
import test from "node:test";
import { turnParts } from "../../src/features/timeline/projection.ts";
import { createFoldCache, foldEvents } from "../../src/state/foldEvents.ts";
import type { DurableEvent } from "../../src/types.ts";

const event = (seq: number, data: Record<string, unknown> = {}, type = "tool.state"): DurableEvent =>
  ({ stream_id: "s", gseq: String(seq), seq: String(seq), type, data }) as DurableEvent;

/** Folds lists into the seqs in the order they were seen and counts the steps. */
function recorder(restarts?: (seen: string[], event: DurableEvent) => boolean) {
  const cache = createFoldCache<string[]>();
  const counted = { steps: 0, starts: 0 };
  const fold = (events: DurableEvent[]) =>
    foldEvents(
      cache,
      2,
      events,
      () => {
        counted.starts++;
        return [] as string[];
      },
      (seen, e) => {
        counted.steps++;
        seen.push(e.seq);
      },
      restarts,
    );
  return { fold, counted };
}

test("a new event costs one step", () => {
  const { fold, counted } = recorder();
  const events = [event(1), event(2), event(3)];
  fold(events);
  assert.deepEqual(fold(events), ["1", "2", "3"]);
  assert.deepEqual(counted, { steps: 3, starts: 1 });
  const longer = [...events, event(4)];
  assert.deepEqual(fold(longer), ["1", "2", "3", "4"]);
  longer.push(event(5));
  assert.deepEqual(fold(longer), ["1", "2", "3", "4", "5"], "a list that grows in place");
  assert.deepEqual(counted, { steps: 5, starts: 1 });
  assert.deepEqual(fold(events), ["1", "2", "3"], "the shorter list does not see later events");
});

test("a replaced event in the middle starts the fold again", () => {
  const { fold, counted } = recorder();
  const [first, second, third] = [event(1), event(2), event(3)];
  fold([first, second, third]);
  fold([first, event(2, { output: "loaded" }), third, event(4)]);
  assert.equal(counted.starts, 2);
});

test("a list whose seen events were changed in place starts the fold again", () => {
  const { fold, counted } = recorder();
  const events = [event(1), event(2), event(4)];
  fold(events);
  events.splice(2, 0, event(3));
  assert.deepEqual(fold(events), ["1", "2", "3", "4"]);
  assert.equal(counted.starts, 2);
});

test("events are folded in the order of their seq", () => {
  const { fold, counted } = recorder();
  assert.deepEqual(fold([event(2), event(10), event(1)]), ["1", "2", "10"]);
  const events = [event(1), event(3)];
  fold(events);
  assert.deepEqual(fold([...events, event(2)]), ["1", "2", "3"]);
  assert.deepEqual(fold([...events, event(2), event(4)]), ["1", "2", "3", "4"]);
  assert.equal(counted.starts, 4);
});

test("an event that changes what earlier events mean starts the fold again", () => {
  const { fold, counted } = recorder((_seen, e) => e.type === "input.cancelled");
  const events = [event(1), event(2)];
  fold(events);
  assert.deepEqual(fold([...events, event(3, {}, "input.cancelled")]), ["1", "2", "3"]);
  assert.deepEqual(counted, { steps: 5, starts: 2 });
});

test("a tool result that was left out at first replaces the short one in its turn", () => {
  const start = event(1, {}, "run.started");
  const short = event(2, { call_id: "tool", deferred: true });
  const full = event(2, { call_id: "tool", output: "loaded" });
  const reply = event(3, { text: "tail" }, "message.part");
  assert.deepEqual(turnParts([start, short, reply]).byCall.get("tool"), [short]);
  assert.deepEqual(turnParts([start, full, reply]).byCall.get("tool"), [full]);
  assert.equal(turnParts([start, full, reply]).hasReply, true);
});
