import assert from "node:assert/strict";
import test from "node:test";
import type { DurableEvent } from "../../src/types.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const { load } = await mountServer();
const { createAppStore } = await load("/src/state/store.ts");

const ev = (seq: number, type: string, data: Record<string, unknown>) =>
  ({
    event_id: `${type}-${seq}`,
    stream_id: "s",
    seq: String(seq),
    gseq: String(seq),
    at_ms: seq,
    type,
    data,
  }) as DurableEvent;
const usage = (context_tokens: number) => ({
  context_tokens,
  context_window: 1000,
  used_percent: context_tokens / 10,
  source: "reported_canonical",
  provider_id: "p",
  model_id: "m",
  observed_at_ms: context_tokens,
});

test("a later event never rewrites an earlier one in the log", () => {
  const { state, dispatch } = createAppStore();
  const events = [
    ev(1, "session.created", { title: "t", auto_tier_selection: { mode: "auto", floor: "low" } }),
    ev(2, "context.usage", usage(100)),
    ev(3, "session.changed", { patch: { auto_tier_selection: { mode: "off", floor: "high" } } }),
    ev(4, "session.changed", { patch: { auto_tier_selection: { mode: "auto", floor: "med" } } }),
    ev(5, "context.usage", usage(900)),
  ];
  const sent = structuredClone(events);
  for (const event of events) dispatch({ type: "event.received", event });
  const session = state().sessions.s;
  assert.equal(session.contextUsage.context_tokens, 900);
  assert.equal(session.auto_tier_selection.floor, "med");
  assert.deepEqual(structuredClone(sent), JSON.parse(JSON.stringify(session.events)));
});

test("a restored database can reuse the numbers of events that the page already saw", () => {
  const { state, dispatch } = createAppStore();
  const baseline = (logEpoch: string, ...timeline: DurableEvent[]) =>
    dispatch({
      type: "baseline.commit",
      logEpoch,
      baseline: { subscriptionKey: "k", cutGseq: "1", timeline, liveBlocks: [], sessionIds: ["s"] },
    });
  const titles = () => state().sessions.s.events.map((event: DurableEvent) => event.type);
  baseline("first", ev(1, "session.created", { title: "before" }));
  dispatch({ type: "event.received", event: ev(2, "session.changed", { patch: { title: "lost" } }) });

  baseline("restored", ev(1, "session.created", { title: "restored" }));
  assert.equal(state().sessions.s.title, "restored");
  dispatch({ type: "event.received", event: ev(2, "checkpoint.sealed", { checkpoint_id: "c" }) });
  assert.deepEqual(titles(), ["session.created", "checkpoint.sealed"]);
  // The same event twice is still one event.
  dispatch({ type: "event.received", event: ev(2, "checkpoint.sealed", { checkpoint_id: "c" }) });
  assert.equal(titles().length, 2);
});
