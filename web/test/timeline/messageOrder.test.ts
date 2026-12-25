import assert from "node:assert/strict";
import { test } from "node:test";
import { orderMessages } from "../../src/features/timeline/messageOrder.ts";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent, TimelineMessage } from "../../src/types.ts";
import { nextEvent, restartEvents } from "../helpers/events.ts";
import { htmlOf } from "../helpers/html.ts";
import { sessionHtml } from "../helpers/timeline.ts";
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

/** The message ids of a session from top to bottom. */
function shownOrder(events: DurableEvent[]): string[] {
  let state = createInitialState();
  for (const event of events) state = reduceState(state, { type: "event.received", event });
  const { messages, events: log } = state.sessions.s;
  return orderMessages(messages, getSessionTimelineProjection(log).order).map((m) => m.message_id);
}

const asks = (id: string, more: Record<string, unknown> = {}) =>
  nextEvent("input.enqueued", { message_id: id, input_id: id, text: id, requested_delivery: "queue", ...more });
const notifies = (id: string) => asks(id, { role: "system_notification" });
const starts = (run: string, input: string) => nextEvent("run.started", { input_ids: [input] }, run);
const answers = (id: string, run: string) =>
  nextEvent("message.finalized", { message_id: id, role: "assistant", text: id }, run);
const ends = (run: string) => nextEvent("run.finished", { status: "succeeded" }, run);
const withdraws = (id: string) =>
  nextEvent("input.cancelled", { input_id: id, message_id: id, reason: "user_cancelled_before_delivery" });
const takes = (id: string, run: string) =>
  nextEvent("input.delivered", { input_id: id, message_id: id, effective_at: "next_step" }, run);

test("a message that ends late stands before the next input, also in long sessions", () => {
  const N = 1500;
  const events: DurableEvent[] = [];
  const messages: TimelineMessage[] = [];
  let seq = 1;
  for (let i = 0; i < N; i++) {
    const runId = `r-${i}`;
    const uSeq = String(seq++);
    const startSeq = String(seq++);
    events.push(makeEvent(uSeq, uSeq, "input.enqueued", { input_id: `u-${i}`, role: "user", text: `ask ${i}` }));
    events.push(makeEvent(startSeq, startSeq, "run.started", { run_id: runId }, runId));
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
  const ordered = orderMessages(messages, getSessionTimelineProjection(events).order);
  const dt = performance.now() - t0;
  assert.equal(ordered.length, N * 2);
  assert.equal(ordered[0].message_id, "u-0");
  assert.equal(ordered[1].message_id, "a-0");
  assert.equal(ordered[2].message_id, "u-1");
  assert.equal(ordered[3].message_id, "a-1");
  assert.equal(ordered[ordered.length - 2].message_id, `u-${N - 1}`);
  assert.equal(ordered[ordered.length - 1].message_id, `a-${N - 1}`);
  assert.ok(dt < 500, `ordering ${N * 2} messages took ${dt.toFixed(1)}ms`);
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
  assert.deepEqual(shownOrder(events), ["u26", "a26", "u27"]);
  const html = htmlOf(() =>
    MessageList({
      session: { ...session, activeRunId: "r27" },
      live: [],
      noProvider: false,
      waiting: { seconds: 1705, phase: null, activity: "Thinking", lastOutputSeconds: 3 },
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
  assert.match(html, /The turn has been running for 28 min 25 s/);
  assert.match(html, /class="run-activity">Thinking/);
  assert.match(html, /last output 3 s ago/);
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
  assert.deepEqual(shownOrder(events), ["u26", "a26", "u27"]);
});

// Seen live: the usage of the turn before stood below "are you done?", which was still to be answered.
test("a question that waited through another turn stands below the end of that turn", () => {
  restartEvents();
  const events = [asks("u1"), starts("r1", "u1"), notifies("n1"), asks("u2"), answers("a1", "r1"), ends("r1")];
  events.push(starts("r2", "n1"));
  assert.deepEqual(shownOrder(events), ["u1", "a1", "n1", "u2"], "it still waits");
  events.push(answers("b1", "r2"), ends("r2"), starts("r3", "u2"), answers("a2", "r3"));
  assert.deepEqual(shownOrder(events), ["u1", "a1", "n1", "b1", "u2", "a2"]);
});

test("a message that was withdrawn stands behind the turn and does not cut it in two", () => {
  restartEvents();
  const events = [
    asks("u1"),
    starts("r1", "u1"),
    nextEvent("tool.state", { call_id: "t1", name: "first_tool", state: "completed" }),
    nextEvent("message.part", { message_id: "a1", kind: "text", text: "half" }, "r1"),
    asks("typo"),
    withdraws("typo"),
    nextEvent("tool.state", { call_id: "t2", name: "second_tool", state: "completed" }),
  ];
  assert.deepEqual([...getSessionTimelineProjection(events).byAnchor.keys()], ["u1"]);
  const html = sessionHtml(MessageList, events, "r1");
  const second = html.indexOf("second_tool");
  assert.ok(second > 0 && second < html.indexOf('data-message-id="typo"'), html);
  events.push(asks("u2", { requested_delivery: "steer" }), answers("a1", "r1"), ends("r1"), starts("r2", "u2"));
  assert.deepEqual(shownOrder(events), ["u1", "a1", "typo", "u2"]);
});

test("a message that came into a turn stays where it came in, also when the turn runs again", () => {
  restartEvents();
  const events = [asks("u1"), starts("r1", "u1"), answers("a1", "r1"), asks("u2"), asks("u3"), answers("a2", "r1")];
  assert.deepEqual(shownOrder(events), ["u1", "a1", "a2", "u2", "u3"], "both wait");
  events.push(takes("u2", "r1"), answers("a3", "r1"), notifies("n1"), withdraws("u3"), ends("r1"));
  events.push(starts("r2", "n1"), answers("b1", "r2"), ends("r2"));
  assert.deepEqual(shownOrder(events), ["u1", "a1", "u2", "a2", "a3", "u3", "n1", "b1"]);
  events.push(starts("r3", "u1"), answers("a4", "r3"));
  assert.deepEqual(shownOrder(events), ["n1", "b1", "u1", "a1", "u2", "a2", "a3", "a4", "u3"]);
});

test("a notification that a later input passed stays in its place until it runs after all", () => {
  restartEvents();
  const events = [asks("u1"), starts("r1", "u1"), notifies("n1"), asks("u2"), answers("a1", "r1"), ends("r1")];
  events.push(starts("r2", "u2"), answers("a2", "r2"), ends("r2"));
  assert.deepEqual(shownOrder(events), ["u1", "a1", "n1", "u2", "a2"]);
  events.push(starts("r3", "n1"), answers("b1", "r3"));
  assert.deepEqual(shownOrder(events), ["u1", "a1", "u2", "a2", "n1", "b1"]);
});

test("messages that are in order stay the same list", () => {
  restartEvents();
  const { order } = getSessionTimelineProjection([asks("u1"), starts("r1", "u1"), asks("u2")]);
  const messages = [{ message_id: "u1" }, { message_id: "a1", run_id: "r1" }, { message_id: "u2" }];
  assert.equal(orderMessages(messages, order), messages);
  const unknown = [{ message_id: "u1" }, { message_id: "u2" }, { message_id: "x", run_id: "before the log" }];
  assert.equal(orderMessages(unknown, order), unknown, "a message of an unknown run stays behind the one before it");
});
