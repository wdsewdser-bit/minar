import assert from "node:assert/strict";
import { test } from "node:test";
import { orderMessagesByRun } from "../../src/features/timeline/messageOrder.ts";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent, TimelineMessage } from "../../src/types.ts";
import { nextEvent, restartEvents } from "../helpers/events.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

function makeEvent(
  gseq: string,
  seq: string,
  type: string,
  data: Record<string, unknown>,
  runId?: string,
): DurableEvent {
  return {
    event_id: `evt-${gseq}`,
    stream_id: "s1",
    seq,
    gseq,
    type,
    event_version: 1,
    at_ms: 1_794_614_400_000,
    ...(runId ? { run_id: runId } : {}),
    data,
  };
}

const { load } = await ssrServer();

const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

test("a message that ends late stands before the next input, also in long sessions", () => {
  const N = 1500;
  const events: DurableEvent[] = [];
  const messages: TimelineMessage[] = [];
  const inputRuns = new Map<string, string>();
  let seq = 1;
  for (let i = 0; i < N; i++) {
    const runId = `r-${i}`;
    const uSeq = String(seq++);
    const startSeq = String(seq++);
    events.push(makeEvent(uSeq, uSeq, "input.enqueued", { input_id: `u-${i}`, role: "user", text: `ask ${i}` }));
    events.push(makeEvent(startSeq, startSeq, "run.started", { run_id: runId }, runId));
    inputRuns.set(`u-${i}`, runId);
    messages.push({
      session_id: "s1",
      message_id: `u-${i}`,
      role: "user",
      text: `ask ${i}`,
      finalized: true,
      seq: uSeq,
    });
    // Every other turn, place the previous turn's assistant message LATE (after the next user turn).
    if (i > 0) {
      messages.push({
        session_id: "s1",
        message_id: `a-${i - 1}`,
        run_id: `r-${i - 1}`,
        role: "assistant",
        text: `ans ${i - 1}`,
        finalized: true,
        seq: String(seq++),
      });
    }
  }
  messages.push({
    session_id: "s1",
    message_id: `a-${N - 1}`,
    run_id: `r-${N - 1}`,
    role: "assistant",
    text: `ans ${N - 1}`,
    finalized: true,
    seq: String(seq++),
  });

  const t0 = performance.now();
  const ordered = orderMessagesByRun(messages, events, inputRuns);
  const dt = performance.now() - t0;
  assert.equal(ordered.length, N * 2);
  assert.equal(ordered[0].message_id, "u-0");
  assert.equal(ordered[1].message_id, "a-0");
  assert.equal(ordered[2].message_id, "u-1");
  assert.equal(ordered[3].message_id, "a-1");
  assert.equal(ordered[ordered.length - 2].message_id, `u-${N - 1}`);
  assert.equal(ordered[ordered.length - 1].message_id, `a-${N - 1}`);
  assert.ok(dt < 500, `orderMessagesByRun on ${N * 2} messages should be linear & fast, took ${dt.toFixed(1)}ms`);
});

test("a message of the last run that ends late stands above the next turn", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u26", input_id: "i26", text: "q26" }),
    nextEvent("run.started", { input_ids: ["i26"] }, "r26"),
    nextEvent("run.finished", { status: "succeeded" }, "r26"),
    nextEvent("input.enqueued", { message_id: "u27", input_id: "i27", text: "q27" }),
    nextEvent(
      "message.finalized",
      { message_id: "a26", role: "assistant", text: "answer 26", reasoning: "old thinking", raw_thinking_tokens: 784 },
      "r26",
    ),
    nextEvent("run.started", { input_ids: ["i27"] }, "r27"),
    nextEvent("tool.state", { call_id: "t1", name: "run_code", state: "running" }),
    nextEvent("message.part", { message_id: "m27", kind: "reasoning", text: "live thinking" }, "r27"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const session = state.sessions.s;
  const order = orderMessagesByRun(
    session.messages,
    session.events,
    getSessionTimelineProjection(session.events).runIdsByUserTurn,
  ).map((m) => m.message_id);
  assert.ok(order.indexOf("a26") < order.indexOf("u27"), order.join(","));
  const html = htmlOf(() =>
    MessageList({
      session: { ...session, activeRunId: "r27" },
      live: [],
      noProvider: false,
      waiting: { seconds: 1705, phase: null, activity: "思考中", lastOutputSeconds: 3 },
      idleNote: null,
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
  const a26 = html.indexOf('data-message-id="a26"');
  const u27 = html.indexOf('data-message-id="u27"');
  assert.ok(a26 >= 0 && u27 > a26, "previous answer renders before the next input");
  assert.ok(html.indexOf("live thinking") > u27, "the running turn's thinking renders under its own input");
  assert.match(html, /回合已运行 28 分 25 秒/);
  assert.match(html, /class="run-activity">思考中/);
  assert.match(html, /最后输出 3 秒前/);
});

test("a late input of an earlier run moves up too", () => {
  restartEvents();
  const events = [
    nextEvent("run.started", { input_ids: ["i26"] }, "r26"),
    nextEvent("input.enqueued", { message_id: "u27", input_id: "i27", text: "q27" }),
    nextEvent("message.finalized", { message_id: "u26", role: "user", text: "q26" }, "r26"),
    nextEvent("message.finalized", { message_id: "a26", role: "assistant", text: "answer 26" }, "r26"),
    nextEvent("run.started", { input_ids: ["i27"] }, "r27"),
  ];
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const s = state.sessions.s;
  assert.deepEqual(
    orderMessagesByRun(s.messages, s.events, getSessionTimelineProjection(s.events).runIdsByUserTurn).map(
      (m) => m.message_id,
    ),
    ["u26", "a26", "u27"],
  );
});
