import assert from "node:assert/strict";
import { test } from "node:test";
import { turnParts } from "../../src/features/timeline/turnParts.ts";
import { createFoldCache, foldEvents } from "../../src/state/foldEvents.ts";
import type { DurableEvent } from "../../src/types.ts";
import { baselineCommit, event, s1Event } from "../helpers/events.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const toolEvent = (seq: number, data: Record<string, unknown> = {}, type = "tool.state") => event(seq, type, data);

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

const { load, solid } = await mountServer();

const { createAppStore, createLogMemo } = await load("/src/state/store.ts");

const { unwrap } = await load("solid-js/store");

const live = (id: string, text: string) => ({ session_id: "s1", message_id: id, rev: "1", text, role: "assistant" });

test("a new event costs one step", () => {
  const { fold, counted } = recorder();
  const events = [toolEvent(1), toolEvent(2), toolEvent(3)];
  fold(events);
  assert.deepEqual(fold(events), ["1", "2", "3"]);
  assert.deepEqual(counted, { steps: 3, starts: 1 });
  const longer = [...events, toolEvent(4)];
  assert.deepEqual(fold(longer), ["1", "2", "3", "4"]);
  longer.push(toolEvent(5));
  assert.deepEqual(fold(longer), ["1", "2", "3", "4", "5"], "a list that grows in place");
  assert.deepEqual(counted, { steps: 5, starts: 1 });
  assert.deepEqual(fold(events), ["1", "2", "3"], "the shorter list does not see later events");
});

test("a replaced event in the middle starts the fold again", () => {
  const { fold, counted } = recorder();
  const [first, second, third] = [toolEvent(1), toolEvent(2), toolEvent(3)];
  fold([first, second, third]);
  fold([first, toolEvent(2, { output: "loaded" }), third, toolEvent(4)]);
  assert.equal(counted.starts, 2);
});

test("a list whose seen events were changed in place starts the fold again", () => {
  const { fold, counted } = recorder();
  const events = [toolEvent(1), toolEvent(2), toolEvent(4)];
  fold(events);
  events.splice(2, 0, toolEvent(3));
  assert.deepEqual(fold(events), ["1", "2", "3", "4"]);
  assert.equal(counted.starts, 2);
});

test("events are folded in the order of their seq", () => {
  const { fold, counted } = recorder();
  assert.deepEqual(fold([toolEvent(2), toolEvent(10), toolEvent(1)]), ["1", "2", "10"]);
  const events = [toolEvent(1), toolEvent(3)];
  fold(events);
  assert.deepEqual(fold([...events, toolEvent(2)]), ["1", "2", "3"]);
  assert.deepEqual(fold([...events, toolEvent(2), toolEvent(4)]), ["1", "2", "3", "4"]);
  assert.equal(counted.starts, 4);
});

test("an event that changes what earlier events mean starts the fold again", () => {
  const { fold, counted } = recorder((_seen, e) => e.type === "input.cancelled");
  const events = [toolEvent(1), toolEvent(2)];
  fold(events);
  assert.deepEqual(fold([...events, toolEvent(3, {}, "input.cancelled")]), ["1", "2", "3"]);
  assert.deepEqual(counted, { steps: 5, starts: 2 });
});

test("a tool result that was left out at first replaces the short one in its turn", () => {
  const start = toolEvent(1, {}, "run.started");
  const short = toolEvent(2, { call_id: "tool", deferred: true });
  const full = toolEvent(2, { call_id: "tool", output: "loaded" });
  const reply = toolEvent(3, { text: "tail" }, "message.part");
  assert.deepEqual(turnParts([start, short, reply]).byCall.get("tool"), [short]);
  assert.deepEqual(turnParts([start, full, reply]).byCall.get("tool"), [full]);
  assert.equal(turnParts([start, full, reply]).hasReply, true);
});

test("a memo over the log gives the plain list and wakes its readers when the log changes", () => {
  const { state, dispatch } = createAppStore();
  const start = s1Event(1, "session.created", { session_id: "s1", title: "t" });
  dispatch(baselineCommit([start]));
  const sizes: number[] = [];
  const { log, dispose } = solid.createRoot((dispose: () => void) => {
    const log = createLogMemo(() => state().sessions.s1.events);
    solid.createMemo(() => {
      sizes.push(log().length);
    });
    return { log, dispose };
  });
  assert.ok(
    log() === unwrap(state().sessions.s1.events),
    "a scan of thousands of events must not go through the store proxy",
  );
  dispatch({ type: "stream.snapshot", block: live("m1", "Writing") });
  assert.deepEqual(sizes, [1], "streamed text is not a log change");
  dispatch({ type: "event.received", event: s1Event(2, "session.changed", {}) });
  dispatch(baselineCommit([start, s1Event(2, "session.changed", {}), s1Event(3, "session.changed", {})]));
  assert.deepEqual(sizes, [1, 2, 3], "an append and a replacement each wake the readers once");
  dispose();
});
