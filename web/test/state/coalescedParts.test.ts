import assert from "node:assert/strict";
import test from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { pendingTurnTails, turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import { readArchivedSession } from "../../src/rpc/history.ts";
import { needsPartBaseline } from "../../src/state/applyEvent.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";

const part = (gseq: number, text: string, from?: number) =>
  ({
    event_id: "e" + gseq,
    stream_id: "s",
    seq: String(gseq),
    gseq: String(gseq),
    type: "message.part",
    event_version: 1,
    at_ms: gseq,
    data: { message_id: "m", step_id: "x", kind: "text", text, ...(from ? { coalesced_from_gseq: String(from) } : {}) },
  }) as DurableEvent;

test("live suffix stays visible across a batch, then yields to the identical durable timeline", () => {
  const events: DurableEvent[] = [
    { ...part(1, ""), type: "input.enqueued", data: { message_id: "u", input_id: "i" } },
    { ...part(2, ""), type: "run.started", run_id: "r", data: { input_ids: ["i"] } },
    part(3, "先🦀 "),
  ];
  const render = (rows: DurableEvent[], text: string, reasoning = "") => {
    const p = getSessionTimelineProjection(rows);
    const pending = pendingTurnTails(p, [{ session_id: "s", message_id: "m", rev: "4", text, reasoning }]).get("u");
    return turnFlow(p.byAnchor.get("u")!, { liveTail: true, pending }).map((s) => ("text" in s ? s.text : s.kind));
  };
  assert.deepEqual(render(events, "先🦀 后"), ["先🦀 后"]);
  assert.deepEqual(render(events, "先🦀 "), ["先🦀"]); // no writes to the projection cache
  const tool: DurableEvent = { ...part(5, ""), type: "tool.state", data: { call_id: "tool", name: "read" } };
  const next = [...events, part(4, "后"), tool];
  const expected = ["先🦀 后", "tool", "思考", "新步骤"];
  assert.deepEqual(render(next, "先🦀 后\n新步骤", "思考"), expected);
  const step = (seq: number, kind: string, text: string) => ({
    ...part(seq, text),
    data: { message_id: "m", step_id: "y", kind, text },
  });
  const reasoning = [...next, step(6, "reasoning", "思考")];
  assert.deepEqual(render(reasoning, "先🦀 后\n新步骤", "思考"), expected);
  const committed = [...reasoning, step(7, "text", "新")];
  assert.deepEqual(render(committed, "先🦀 后\n新步骤", "思考"), expected);
  assert.deepEqual(render([...committed, step(8, "text", "步骤")], "先🦀 后\n新步骤", "思考"), expected);
});

test("a count of thinking tokens is a tail of its own while no new text has come", () => {
  const events = [
    { ...part(1, ""), type: "input.enqueued", data: { message_id: "u", input_id: "i" } },
    { ...part(2, ""), type: "run.started", run_id: "r", data: { input_ids: ["i"] } },
    part(3, "stored"),
  ];
  const tail = (thinking_tokens?: number) =>
    pendingTurnTails(getSessionTimelineProjection(events), [
      { session_id: "s", message_id: "m", rev: "4", text: "stored", reasoning: "", thinking_tokens },
    ]).get("u");
  assert.deepEqual(tail(120), { messageId: "m", text: "", reasoning: "", thinkingTokens: 120 });
  assert.equal(tail(), undefined);
});

test("合并分块替换已收到的旧分块 / a coalesced part replaces held deltas", () => {
  let state = createInitialState();
  for (const event of [part(1, "a"), part(2, "b")]) state = reduceState(state, { type: "event.received", event });
  state = reduceState(state, { type: "event.received", event: part(4, "abcd", 1) });
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.data.text),
    ["abcd"],
  );
});

test("switching back atomically replaces differently grouped baseline and dedupe indexes", () => {
  let state = createInitialState();
  const baseline = (stream: string, timeline: DurableEvent[]) => {
    state = reduceState(state, {
      type: "baseline.commit",
      logEpoch: "epoch",
      baseline: {
        subscriptionKey: stream,
        cutGseq: "5",
        sessionIds: [stream],
        timeline,
        liveBlocks: [],
      },
    });
  };
  baseline("s", [part(5, "ABCD", 1)]); // Other session wrote at gseq 3, not in this view.
  const other = { ...part(3, "other"), stream_id: "other" };
  baseline("other", [other]);
  const previous = state.sessions.s;
  baseline("s", [part(2, "AB", 1), part(5, "CD", 4)]);
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.data.text),
    ["AB", "CD"],
  );
  assert.deepEqual(Object.keys(state.sessions.s.seenEventIds), ["e2", "e5"]);
  assert.deepEqual(Object.keys(previous.seenEventIds), ["e5"]);
  assert.deepEqual(state.sessions.other.events, [other]);
  baseline("s", []);
  assert.deepEqual(state.sessions.s.events, []);
  assert.deepEqual(state.sessions.s.seenGseqs, {});
});

test("incremental overlap is checked by coverage, not the final event ID", () => {
  let state = createInitialState();
  for (const event of [part(2, "B"), part(2, "AB", 1), part(1, "A"), part(3, "C")]) {
    state = reduceState(state, { type: "event.received", event });
  }
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.data.text),
    ["AB", "C"],
  );
});

test("a crossing legacy aggregate requests an authoritative baseline instead of losing its uncovered suffix", () => {
  const state = reduceState(createInitialState(), { type: "event.received", event: part(2, "AB", 1) });
  assert.equal(needsPartBaseline(state.sessions.s, part(3, "BC", 2)), true);
  assert.equal(needsPartBaseline(state.sessions.s, part(2, "AB", 1)), false);
  assert.equal(needsPartBaseline(state.sessions.s, part(3, "ABC", 1)), false);
});

test("opening an archive replaces crossing cached ranges after all pages arrive", async () => {
  const act = (timeline: DurableEvent[]) => ({
    type: "baseline.commit" as const,
    logEpoch: "epoch",
    baseline: {
      subscriptionKey: "active",
      cutGseq: "4",
      sessionIds: ["s"],
      timeline,
      liveBlocks: [],
    },
  });
  let state = reduceState(createInitialState(), act([part(1, "A"), part(4, "BC", 3)]));
  state = reduceState(state, {
    type: "session.directory_synced",
    items: [{ session_id: "s", title: "archive title", archived: true, last_event_gseq: "5", seq: "5" }],
  });
  const before = state.sessions.s;
  assert.equal(before.archived, true);
  const client = new HarnessRpcClient({ url: "ws://localhost" });
  client.handleRawMessage(
    JSON.stringify({
      method: "subscription.watermark",
      params: { subscription_key: "active", log_epoch: "epoch", gseq: "4" },
    }),
  );
  const cursor = client.appliedCursor;
  assert.equal(cursor?.gseq, "4");
  let pages = 0;
  client.call = (async () =>
    ++pages === 1
      ? { events: [part(3, "AB", 1)], through_seq: "5", next_cursor: "3" }
      : { events: [part(5, "CD", 4)], through_seq: "5", next_cursor: null }) as HarnessRpcClient["call"];
  await readArchivedSession(
    client,
    "s",
    () => true,
    (events) => {
      assert.equal(pages, 2);
      state = reduceState(state, { type: "session.history_loaded", sessionId: "s", events });
    },
  );
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.data.text),
    ["AB", "CD"],
  );
  assert.deepEqual(state.sessions.s.seenEventIds, { e3: true, e5: true });
  assert.deepEqual(state.sessions.s.seenGseqs, { 3: true, 5: true });
  assert.deepEqual(
    before.events.map((e) => e.data.text),
    ["A", "BC"],
  );
  assert.equal(state.sessions.s.title, "archive title");
  assert.equal(state.sessions.s.archived, true);
  assert.equal(client.appliedCursor, cursor);
});

test("authoritative baseline keeps hydrated text only for the same finalized event ID", () => {
  const final: DurableEvent = {
    ...part(6, "preview"),
    type: "message.finalized",
    data: { message_id: "large", role: "assistant", text: "preview", content_deferred: true },
  };
  const act = (timeline: DurableEvent[]) => ({
    type: "baseline.commit" as const,
    logEpoch: "epoch",
    baseline: {
      subscriptionKey: "s",
      cutGseq: "6",
      sessionIds: ["s"],
      timeline,
      liveBlocks: [],
    },
  });
  let state = reduceState(createInitialState(), act([part(4, "old parts", 1), final]));
  state = reduceState(state, {
    type: "message.content.loaded",
    sessionId: "s",
    messageId: "large",
    text: "完整正文🙂",
  });
  state = reduceState(state, act([part(2, "new parts"), final]));
  assert.equal(state.sessions.s.messages[0].text, "完整正文🙂");
  assert.equal(state.sessions.s.messages[0].contentDeferred, false);
  assert.equal(state.sessions.s.events[1].data.text, "完整正文🙂");
  assert.equal(state.sessions.s.events[1].data.content_deferred, false);
  assert.deepEqual(state.sessions.s.seenEventIds, { e2: true, e6: true });
  assert.deepEqual(
    state.sessions.s.events.map((e) => e.event_id),
    ["e2", "e6"],
  );
  assert.equal(final.data.text, "preview");
  state = reduceState(state, act([{ ...final, event_id: "new-final" }]));
  assert.equal(state.sessions.s.messages[0].text, "preview");
  assert.equal(state.sessions.s.messages[0].contentDeferred, true);
  assert.deepEqual(state.sessions.s.seenEventIds, { "new-final": true });
});

test("authoritative baseline keeps hydrated user input text", () => {
  const input: DurableEvent = {
    ...part(6, "preview"),
    type: "input.enqueued",
    data: { input_id: "in", text: "preview", content_deferred: true },
  };
  const act = {
    type: "baseline.commit" as const,
    logEpoch: "epoch",
    baseline: {
      subscriptionKey: "s",
      cutGseq: "6",
      sessionIds: ["s"],
      timeline: [input],
      liveBlocks: [],
    },
  };
  let state = reduceState(createInitialState(), act);
  state = reduceState(state, { type: "message.content.loaded", sessionId: "s", messageId: "in", text: "full input" });
  state = reduceState(state, act);
  assert.equal(state.sessions.s.messages[0].text, "full input");
  assert.equal(state.sessions.s.messages[0].contentDeferred, false);
});

test("an older archive snapshot does not lower the directory revision", () => {
  let state = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [{ session_id: "s", title: "renamed", archived: true, last_event_gseq: "9", seq: "9" }],
  });
  state = reduceState(state, { type: "session.history_loaded", sessionId: "s", events: [part(5, "old")] });
  assert.equal(state.sessions.s.lastSeq, "9");
  assert.equal(state.sessions.s.lastEventGseq, "9");
});
