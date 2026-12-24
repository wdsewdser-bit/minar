import assert from "node:assert/strict";
import { test } from "node:test";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState, latestLiveBlockSeq, runPhaseLabel } from "../../src/state/selectors.ts";
import type { AppState, DurableEvent, LiveBlock } from "../../src/types.ts";
import { baselineCommit, event, s1Event } from "../helpers/events.ts";
import { mountServer } from "../helpers/mountNodes.ts";

const { load } = await mountServer();

const { createAppStore } = await load("/src/state/store.ts");

const ev = (seq: number, type: string, data?: Record<string, unknown>) => event(seq, type, data, { run_id: "r" });

const live = (rev: string, fields: Partial<LiveBlock> = {}): LiveBlock => ({
  session_id: "s",
  message_id: "m",
  rev,
  text: "",
  reasoning: "",
  ...fields,
});

type Step = DurableEvent | LiveBlock;

type Page = { name: string; feed: (...steps: Step[]) => void; state: () => AppState };

const action = (step: Step) =>
  "event_id" in step
    ? { type: "event.received" as const, event: step }
    : { type: "stream.snapshot" as const, block: step };

/** The page keeps its state in the store, but older tests only cover the reducer. Both must agree. */
function pages(): Page[] {
  let reduced = createInitialState();
  const store = createAppStore();
  return [
    {
      name: "reducer",
      feed: (...steps) => {
        for (const step of steps) reduced = reduceState(reduced, action(step));
      },
      state: () => reduced,
    },
    {
      name: "store",
      feed: (...steps) => {
        for (const step of steps) store.dispatch(action(step));
      },
      state: store.state,
    },
  ];
}

const block = (page: Page) => page.state().sessions.s.liveBlocks.m;

const phase = (page: Page) => {
  const session = page.state().sessions.s;
  const blocks = Object.values(session.liveBlocks);
  return runPhaseLabel(session.events, "r", blocks.length > 0, latestLiveBlockSeq(blocks));
};

const liveText = (id: string, text: string) => ({
  session_id: "s1",
  message_id: id,
  rev: "1",
  text,
  role: "assistant",
});

test("finished live text leaves the state", () => {
  const { state, dispatch } = createAppStore();
  const ids = () => Object.keys(state().sessions.s1.liveBlocks);
  dispatch(baselineCommit([s1Event(1, "session.created", { session_id: "s1", title: "t" })]));
  dispatch({ type: "stream.snapshot", block: liveText("m1", "第 1 轮的完整回答") });
  assert.deepEqual(ids(), ["m1"]);
  dispatch({
    type: "event.received",
    event: s1Event(2, "message.finalized", { message_id: "m1", role: "assistant", text: "第 1 轮的完整回答" }),
  });
  assert.deepEqual(ids(), [], "a finalized answer must not keep its live copy");

  // The window slid past m2 while another session was open: the new baseline no longer mentions it.
  dispatch({ type: "stream.snapshot", block: liveText("m2", "第 2 轮的回答") });
  dispatch(baselineCommit([s1Event(9, "session.changed", {})]));
  assert.deepEqual(ids(), []);
});

for (const page of pages()) {
  test(`thinking that streams only a token count ends the retry state: ${page.name}`, () => {
    page.feed(ev(1, "run.started"), live("1", { thinking_tokens: 10 }));
    page.feed(ev(2, "provider.warning", { code: "PROVIDER_RETRYING", message: "上游重试中" }));
    assert.equal(phase(page), "上游重试中");
    page.feed(live("2", { thinking_tokens: 40 }));
    assert.equal(phase(page), null);
  });
}

for (const page of pages()) {
  test(`the thinking token count goes away with the first text: ${page.name}`, () => {
    page.feed(ev(1, "run.started"), live("1", { thinking_tokens: 8400, updated_at_ms: 5 }));
    assert.equal(block(page).thinking_tokens, 8400);
    page.feed(live("2", { text: "answer" }));
    assert.equal(block(page).thinking_tokens, undefined);
    assert.equal(block(page).updated_at_ms, undefined);
    assert.equal(block(page).text, "answer");
  });
}

for (const page of pages()) {
  test(`an old revision and a finished message leave the page alone: ${page.name}`, () => {
    page.feed(ev(1, "message.started", { message_id: "m", role: "assistant" }), live("5", { text: "final text" }));
    page.feed(live("3", { text: "stale" }));
    assert.equal(block(page).text, "final text");
    assert.equal(block(page).role, "assistant");
    page.feed(ev(2, "message.finalized", { message_id: "m", role: "assistant" }), live("6", { text: "zombie" }));
    page.feed(ev(3, "message.started", { message_id: "m", role: "assistant" }));
    assert.equal(block(page), undefined);
    assert.equal(page.state().sessions.s.messages[0].text, "final text");
  });
}

for (const page of pages()) {
  test(`a live block of a session that is not loaded yet creates it: ${page.name}`, () => {
    page.feed(live("1", { text: "hello" }));
    assert.equal(block(page).text, "hello");
    assert.equal(page.state().sessions.s.session_id, "s");
  });
}
