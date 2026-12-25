import assert from "node:assert/strict";
import { test } from "node:test";
import { HarnessRpcClient } from "../../src/rpc/client.ts";
import {
  readArchivedSession,
  readOlderTimeline,
  readSessionEventsNewestFirst,
  readToolContent,
} from "../../src/rpc/history.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { answer, connectedClient, nextTurn } from "../helpers/connectedClient.ts";
import { orderedEvent } from "../helpers/events.ts";

test("older pages use a fixed exclusive bound and merge around live events without duplicates", async () => {
  const old = orderedEvent("1", "1", "input.enqueued", { input_id: "old", text: "old" });
  const meta = orderedEvent("2", "2", "session.changed", { patch: { title: "kept" } });
  const recent = orderedEvent("9", "9", "input.enqueued", { input_id: "recent", text: "recent" });
  const live = orderedEvent("10", "10", "input.enqueued", { input_id: "live", text: "live" });
  const requests: Record<string, unknown>[] = [];
  const client = new HarnessRpcClient({ url: "ws://localhost" });
  client.handleRawMessage(
    JSON.stringify({ method: "subscription.watermark", params: { subscription_key: "s", log_epoch: "e", gseq: "10" } }),
  );
  const cursor = client.appliedCursor;
  assert.equal(cursor?.gseq, "10");
  client.call = (async (_: string, params: Record<string, unknown>) => {
    requests.push(params);
    return requests.length === 1
      ? { events: [old], next_cursor: "1", history_before_seq: null }
      : { events: [meta], next_cursor: null };
  }) as HarnessRpcClient["call"];
  const page = (await readOlderTimeline(client, "sess-1", "9", () => true))!;
  assert.deepEqual(
    requests.map((p) => [p.before_seq, p.after_seq, p.recent]),
    [
      ["9", "0", true],
      ["9", "1", undefined],
    ],
  );
  let state = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "e",
    baseline: {
      subscriptionKey: "s",
      cutGseq: "9",
      sessionIds: ["sess-1"],
      timeline: [meta, recent],
      liveBlocks: [],
      historyBeforeSeq: "9",
    },
  });
  state = reduceState(state, { type: "event.received", event: live });
  state = reduceState(state, { type: "session.history_prepended", sessionId: "sess-1", before: "9", ...page });
  assert.deepEqual(
    state.sessions["sess-1"].events.map((e) => e.seq),
    ["1", "2", "9", "10"],
  );
  assert.deepEqual(
    state.sessions["sess-1"].messages.map((m) => m.text),
    ["old", "recent", "live"],
  );
  assert.equal(state.sessions["sess-1"].lastSeq, "10");
  assert.equal(state.sessions["sess-1"].historyBeforeSeq, undefined);
  assert.equal(client.appliedCursor, cursor);
});

test("the output of a tool is read in chunks for exactly the requested event", async () => {
  const calls: unknown[] = [];
  const client = {
    call: async (method: string, params: { offset: number }) => {
      calls.push({ method, ...params });
      return params.offset === 0
        ? { text: '{"output":"中文', next_offset: 17 }
        : { text: '🦀","error":null}', next_offset: null };
    },
  } as Pick<HarnessRpcClient, "call">;
  assert.deepEqual(await readToolContent(client, "sess-1", "12"), { output: "中文🦀", error: null });
  assert.deepEqual(
    calls,
    [0, 17].map((offset) => ({ method: "tool.content", session_id: "sess-1", seq: "12", offset })),
  );
});

test("the log of a subagent shows its newest window first, then older ones above", async () => {
  const { client, ws } = await connectedClient();
  try {
    const pages: string[][] = [];
    const reading = readSessionEventsNewestFirst(client, "child", () => true, {
      window: 2,
      onPage: (events) => pages.push(events.map((e) => e.seq)),
    });
    const probe = JSON.parse(ws.sent[1]);
    assert.deepEqual(probe.params, { session_id: "child", after_seq: "0", limit: 1, bounded: true });
    answer(ws, 1, { events: [orderedEvent("1", "1", "session.created", {})], through_seq: "5", next_cursor: "1" });
    await nextTurn();
    const newest = JSON.parse(ws.sent[2]).params;
    assert.equal(newest.after_seq, "3");
    assert.equal(newest.before_seq, "6");
    answer(ws, 2, {
      events: [orderedEvent("4", "4", "session.changed", {}), orderedEvent("5", "5", "session.changed", {})],
      through_seq: "5",
      next_cursor: null,
    });
    await nextTurn();
    assert.deepEqual(pages, [["4", "5"]]);
    const older = JSON.parse(ws.sent[3]).params;
    assert.equal(older.after_seq, "1");
    assert.equal(older.before_seq, "4");
    answer(ws, 3, {
      events: [orderedEvent("2", "2", "session.changed", {}), orderedEvent("3", "3", "session.changed", {})],
      through_seq: "5",
      next_cursor: null,
    });
    await nextTurn();
    const oldest = JSON.parse(ws.sent[4]).params;
    assert.equal(oldest.after_seq, "0");
    assert.equal(oldest.before_seq, "2");
    answer(ws, 4, { events: [orderedEvent("1", "1", "session.created", {})], through_seq: "5", next_cursor: null });
    const all = await reading;
    assert.deepEqual(
      all.map((e) => e.seq),
      ["1", "2", "3", "4", "5"],
    );
    assert.deepEqual(
      pages.map((p) => p[0]),
      ["4", "2", "1"],
    );
  } finally {
    client.disconnect();
  }
});

test("the log of a subagent starts with a small page and asks for wider ones", async () => {
  const { client, ws } = await connectedClient();
  try {
    const reading = readSessionEventsNewestFirst(client, "child", () => true, { view: "child" });
    const probe = JSON.parse(ws.sent[1]);
    assert.equal(probe.params.view, undefined);
    answer(ws, 1, { events: [], through_seq: "12000", next_cursor: "1" });
    await nextTurn();
    const newest = JSON.parse(ws.sent[2]).params;
    assert.equal(newest.view, "child");
    assert.equal(newest.after_seq, "11500");
    assert.equal(newest.before_seq, "12001");
    answer(ws, 2, {
      events: [orderedEvent("11990", "11990", "tool.state", {})],
      through_seq: "12000",
      next_cursor: null,
    });
    await nextTurn();
    const older = JSON.parse(ws.sent[3]).params;
    assert.equal(older.view, "child");
    assert.equal(older.after_seq, "6500");
    assert.equal(older.before_seq, "11501");
    answer(ws, 3, { events: [], through_seq: "12000", next_cursor: null });
    await nextTurn();
    const third = JSON.parse(ws.sent[4]).params;
    assert.equal(third.after_seq, "1500");
    assert.equal(third.before_seq, "6501");
    answer(ws, 4, { events: [], through_seq: "12000", next_cursor: null });
    await nextTurn();
    answer(ws, 5, { events: [orderedEvent("1", "1", "session.created", {})], through_seq: "12000", next_cursor: null });
    const all = await reading;
    assert.deepEqual(
      all.map((e) => e.seq),
      ["1", "11990"],
    );
  } finally {
    client.disconnect();
  }
});

test("an archive is read page by page without a subscription", async () => {
  const { client, ws } = await connectedClient();
  try {
    let history: DurableEvent[] = [];
    const reading = readArchivedSession(
      client,
      "archived",
      () => true,
      (events) => {
        history = events;
      },
    );
    const first = JSON.parse(ws.sent[1]);
    assert.equal(first.method, "session.events");
    assert.deepEqual(first.params, { session_id: "archived", after_seq: "0", limit: 100, bounded: true });
    answer(ws, 1, { events: [orderedEvent("1", "1", "session.created", {})], through_seq: "2", next_cursor: "1" });
    await nextTurn();
    assert.equal(history.length, 0);
    const next = JSON.parse(ws.sent[2]);
    assert.equal(next.method, "session.events");
    assert.equal(next.params.after_seq, "1");
    assert.equal(next.params.before_seq, "3");
    answer(ws, 2, { events: [orderedEvent("2", "2", "session.changed", {})], through_seq: "2", next_cursor: null });
    await reading;
    assert.deepEqual(
      history.map((event) => event.seq),
      ["1", "2"],
    );
    assert.ok(!ws.sent.some((sent) => JSON.parse(sent).method === "event.subscribe"));
  } finally {
    client.disconnect();
  }
});
