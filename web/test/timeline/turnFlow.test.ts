import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { windowSwitchDetail } from "../../src/features/timeline/windowSwitch.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent } from "../../src/types.ts";
import { event, nextEvent, restartEvents, runEvent } from "../helpers/events.ts";
import { htmlOf } from "../helpers/html.ts";
import { sessionHtml } from "../helpers/timeline.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const windowSwitch = (seq: number, epoch_id?: string) =>
  event(seq, "context.activated", { reason: "skeletal_handoff", epoch_id, active_message_ids: [] });

const handoff = (seq: number, epoch_id: string, reason: string, input_tokens: number) =>
  event(seq, "context.bridge_handoff", { epoch_id, reason, input_tokens });

const cards = (events: DurableEvent[]) =>
  turnFlow(events).flatMap((segment) => (segment.kind === "window" ? [segment.detail] : []));

const { load } = await ssrServer();

const { MessageList } = await load("/src/features/timeline/MessageList.tsx");

test("a window card shows only the reason of its own handoff", () => {
  const events = [windowSwitch(1, "first"), windowSwitch(2, "second"), handoff(3, "second", "force", 200_000)];
  const second = "New window, the limit was reached · about 200k tokens before";
  assert.deepEqual(cards(events), ["", second]);

  // The reason of the first window arrives last, and one that names no known window changes nothing.
  const late = [...events, handoff(4, "first", "requested", 90_000), handoff(5, "elsewhere", "force", 1_000)];
  assert.deepEqual(cards(late), [
    "New window, the model asked for it after writing the ledger · about 90k tokens before",
    second,
  ]);
});

test("a window card without an epoch keeps an empty reason", () => {
  assert.deepEqual(cards([windowSwitch(1), handoff(2, "first", "force", 5_000)]), [""]);
});

test("a window card between two turns words the reason like one inside a turn", () => {
  const events = [
    windowSwitch(1, "first"),
    handoff(2, "first", "force", 120_400),
    handoff(3, "second", "requested", 1),
  ];
  assert.equal(windowSwitchDetail(events[0], events), cards(events)[0]);
});

test("an input that waits stands below the live work and above the status", () => {
  // Minimal SQLite replay: original seq/gseq and relationships, anonymized IDs and display text.
  const timeline: DurableEvent[] = JSON.parse(
    readFileSync(new URL("../fixtures/streaming-reasoning-run-33.json", import.meta.url), "utf8"),
  );
  const state = reduceState(createInitialState(), {
    type: "baseline.commit",
    logEpoch: "test",
    baseline: {
      subscriptionKey: "session",
      sessionIds: ["session"],
      cutGseq: timeline.at(-1)!.gseq,
      timeline,
      liveBlocks: [],
    },
  });
  const session = state.sessions.session;
  assert.equal(session.activeRunId, "run-33");
  const html = htmlOf(() =>
    MessageList({
      session,
      live: [],
      noProvider: false,
      waiting: { seconds: 632, phase: null, lastOutputSeconds: 3 },
      unsupported: () => false,
      onConfigure() {},
      onPin() {},
      onRevert() {},
      onLoadFull() {},
      onSkipPrefetch: async () => {},
      onFeedback() {},
    }),
  );
  const queued = html.indexOf('data-message-id="queued"');
  const second = html.indexOf("second tool</span>");
  const thinking = html.indexOf("in progress · After second tool: streaming reasoning.");
  const status = html.indexOf('class="run-status"');
  assert.match(html, /Queued · delivered after the tool that runs now/);
  assert.equal(
    html.indexOf("first tool</span>"),
    -1,
    "both tools are one folded group, the message does not cut it in two",
  );
  const places = [second, thinking, queued, status];
  assert.ok(second >= 0, places.join(", "));
  assert.deepEqual(
    places,
    places.toSorted((a, b) => a - b),
  );
});

test("an input that a run takes splits the display of the run and nothing else", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { input_id: "i1", message_id: "u1" }),
    nextEvent("run.started", { input_ids: ["i1"], run_id: "r1" }),
    nextEvent("tool.state", { call_id: "c", name: "run_code", state: "running" }),
    nextEvent("message.part", { message_id: "m", kind: "text", text: 'The text<note kind="fact">inner ' }, "r1"),
    nextEvent("input.enqueued", { input_id: "i2", message_id: "u2", requested_delivery: "queue" }),
    nextEvent("tool.state", { call_id: "c", name: "run_code", state: "completed" }),
    nextEvent("message.part", { message_id: "m", kind: "text", text: "note</note>" }, "r1"),
    nextEvent("input.delivered", { input_id: "i2", message_id: "u2", effective_at: "next_step" }, "r1"),
    nextEvent("message.part", { message_id: "m", kind: "text", text: "好的，先做这个。" }, "r1"),
    nextEvent("tool.state", { call_id: "d", name: "run_code", state: "completed" }),
    nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "继续分析" }, "r1"),
  ];
  const layout = getSessionTimelineProjection([...events].reverse());
  assert.deepEqual([...layout.partTurns], ["u1"], "the whole run still belongs to its first input");
  assert.deepEqual(layout.byAnchor.get("u1"), [events[2], events[3], events[5], events[6]]);
  assert.deepEqual(layout.byAnchor.get("u2"), events.slice(8));
  assert.deepEqual(turnFlow(layout.byAnchor.get("u1")!).at(-1), {
    kind: "text",
    key: "4",
    text: "The text",
    messageId: "m",
  });
  assert.equal(layout.runningAnchorByRun.get("r1"), "u2");
});

test("a notification that waited does not take the tools of the run", () => {
  // From a live session: thinking parts carry a run_id, tool.state does not. A notification queued before the
  // turn must not take its tools.
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { input_id: "i1", message_id: "u1", requested_delivery: "steer" }),
    nextEvent("run.finished", { run_id: "r0", status: "completed" }, "r0"),
    nextEvent("input.enqueued", { input_id: "j1", message_id: "notice", role: "system_notification" }),
    nextEvent("run.started", { input_ids: ["i1"], run_id: "r1" }, "r1"),
    nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "先看代码" }, "r1"),
    nextEvent("tool.state", { call_id: "c", name: "run_code", state: "running" }),
    nextEvent("tool.state", { call_id: "c", name: "run_code", state: "completed" }),
    nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "再跑测试" }, "r1"),
    nextEvent("tool.state", { call_id: "d", name: "run_code", state: "completed" }),
    nextEvent("message.part", { message_id: "m", kind: "reasoning", text: "正在想下一步" }, "r1"),
  ];
  const layout = getSessionTimelineProjection(events);
  assert.deepEqual([...layout.byAnchor.keys()], ["u1"]);
  assert.deepEqual(layout.byAnchor.get("u1"), events.slice(4));
  assert.equal(layout.runningAnchorByRun.get("r1"), "u1");
  const flow = turnFlow(layout.byAnchor.get("u1")!, { liveTail: true });
  assert.deepEqual(
    flow.map((s) => s.kind),
    ["group", "reasoning"],
  );
  assert.deepEqual(flow.at(-1), { kind: "reasoning", key: "10", text: "正在想下一步", messageId: "m" });
  const group = flow[0] as Extract<(typeof flow)[number], { kind: "group" }>;
  assert.deepEqual(
    group.items.map((s) => s.kind),
    ["reasoning", "tool", "reasoning", "tool"],
  );
});

// Seen live: a system message that arrived during a turn stayed at the end of the timeline without a word of
// explanation.
test("a notification behind a running turn is queued until its own run starts", () => {
  restartEvents();
  const waiting = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("tool.state", { call_id: "c1", name: "run_code", state: "running" }),
    nextEvent("input.enqueued", {
      message_id: "jn1",
      input_id: "n1",
      role: "system_notification",
      text: "后台守护命令 bench 已结束",
    }),
  ];
  assert.match(
    getSessionTimelineProjection(waiting).inputDelivery.get("jn1")?.label ?? "",
    /Queued · its turn comes after the tool that runs now/,
  );
  const html = sessionHtml(MessageList, waiting, "r1");
  assert.match(
    html.slice(html.indexOf('data-message-id="jn1"')),
    /Queued · its turn comes after the tool that runs now/,
  );
  const started = [
    ...waiting,
    nextEvent("run.finished", { status: "succeeded" }, "r1"),
    nextEvent("run.started", { input_ids: ["n1"] }, "r2"),
  ];
  assert.equal(getSessionTimelineProjection(started).inputDelivery.get("jn1"), undefined);
  assert.ok(!sessionHtml(MessageList, started, "r2").includes("Queued · delivered after the tool that runs now"));
});

test("another account removes only the old quota card and keeps the running answer", () => {
  restartEvents();
  const waiting = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("input.enqueued", {
      message_id: "old",
      input_id: "old-in",
      role: "system_notification",
      text: "old account wrap",
    }),
    nextEvent("message.part", { message_id: "assistant", kind: "text", text: "still working" }, "r1"),
  ];
  assert.match(sessionHtml(MessageList, waiting, "r1"), /old account wrap/);
  const cancelled = [
    ...waiting,
    nextEvent("input.cancelled", { input_id: "old-in", message_id: "old", reason: "quota_account_switched" }),
    nextEvent("input.enqueued", {
      message_id: "fresh",
      input_id: "fresh-in",
      role: "system_notification",
      text: "new account wrap",
    }),
  ];
  const projected = getSessionTimelineProjection(cancelled);
  assert.equal(projected.inputDelivery.has("old"), false);
  assert.equal(projected.runningAnchorByRun.get("r1"), "u1");
  assert.equal(projected.inputDelivery.has("fresh"), true);
  const html = sessionHtml(MessageList, cancelled, "r1");
  assert.doesNotMatch(html, /old account wrap/);
  assert.match(html, /still working/);
  assert.match(html, /new account wrap/);
});

test("texts and tools stand in the order they came, one place per call", () => {
  const events = [
    runEvent(7, "message.part", { message_id: "m", kind: "reasoning", text: "Let me " }, "r1"),
    runEvent(8, "message.part", { message_id: "m", kind: "reasoning", text: "look" }, "r1"),
    runEvent(9, "message.part", { message_id: "m", kind: "text", text: "我来检查。" }, "r1"),
    runEvent(11, "tool.state", { call_id: "c1", name: "read", state: "running" }, "r1"),
    runEvent(12, "tool.state", { call_id: "c1", name: "read", state: "completed" }, "r1"),
    runEvent(15, "message.part", { message_id: "m", kind: "text", text: "结果如下。" }, "r1"),
  ];
  const flow = turnFlow([...events].reverse());
  assert.deepEqual(
    flow.map((s) => s.kind),
    ["reasoning", "text", "tool", "text"],
  );
  assert.equal((flow[0] as { text: string }).text, "Let me look");
});

test("a run belongs to its input, and a call id used again stays in its own run", () => {
  const events = [
    runEvent(1, "input.enqueued", { message_id: "u1", input_id: "i1" }),
    runEvent(2, "run.started", { input_ids: ["i1"] }, "r1"),
    runEvent(3, "tool.state", { call_id: "call_read_1", state: "running" }, "r1"),
    runEvent(4, "message.part", { message_id: "m1", kind: "text", text: "a" }, "r1"),
    runEvent(5, "input.enqueued", { message_id: "u2", input_id: "i2" }),
    runEvent(6, "input.enqueued", { message_id: "u3", input_id: "i3" }),
    runEvent(7, "run.started", { input_ids: ["i2"] }, "r2"),
    runEvent(8, "tool.state", { call_id: "call_read_1", state: "running" }, "r2"),
    runEvent(9, "prefetch.completed", { input_id: "i2", action: "pass" }),
  ];
  const { byAnchor, runOwners } = getSessionTimelineProjection(events);
  const shown = [...byAnchor].map(([message, list]) => [message, list.map((e) => e.seq)]);
  assert.deepEqual(Object.fromEntries(runOwners), { r1: "u1", r2: "u2" });
  assert.deepEqual(shown, [
    ["u1", ["3", "4"]],
    ["u2", ["8", "9"]],
  ]);
});
