import assert from "node:assert/strict";
import { test } from "node:test";
import { createComponent, renderToString } from "solid-js/web";
import {
  applyChildMessageContent,
  applyChildToolContent,
  buildChildSessionView,
  carryLoadedChildContent,
  childViewLoadFailed,
  childViewOpening,
  mergeChildEvents,
  restartChildPollOnDispatch,
} from "../../src/features/subagents/childView.ts";
import { mergeSubagentItems } from "../../src/features/subagents/subagentPoll.ts";
import { turnFlow } from "../../src/features/timeline/turnFlow.ts";
import { stateLabel } from "../../src/lib/labels.ts";
import type { DurableEvent, SubagentItem } from "../../src/types.ts";
import { event } from "../helpers/events.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, openTools } = await ssrServer();

const { ChildSessionOpener } = await load("/src/features/timeline/toolContext.ts");

const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");

const { ToolCard } = await load("/src/features/timeline/ToolCard.tsx");

const { toolActivity } = await load("/src/features/timeline/toolCalls.ts");

const { ChildLog } = await load("/src/features/subagents/ChildLog.tsx");

const { cleanRationale } = await load("/src/features/timeline/toolText.ts");

const finalized = (seq: string) => event(seq, "message.finalized");

/** The parts of a round in their order, short. */
const flowOf = (view: { events: DurableEvent[] }) =>
  turnFlow(view.events).map((s) =>
    "text" in s ? `${s.kind}: ${s.text}` : s.kind === "group" ? `${s.items.length} steps` : s.kind,
  );

const logOf = (events: DurableEvent[], running = false) =>
  htmlOf(() => createComponent(ChildLog, { data: buildChildSessionView(events), running }));

test("tool summary separates the state and cleans the rationale without changing the body text", () => {
  assert.equal(cleanRationale("  操作说明 : 检查目录\n保留下一行"), "检查目录");
  openTools([{ data: { call_id: "clean-rationale" } }]);
  const html = renderToString(() =>
    createComponent(ToolCard, {
      tool: {
        call_id: "clean-rationale",
        name: "read",
        state: "completed",
        rationale: "操作说明：检查目录\n保留下一行",
      },
      now: 0,
    }),
  );
  assert.match(html, /class="st st-completed has-rest">Finished<\/span>/);
  assert.match(html, /class="s">检查目录<\/span>/);
  assert.match(html, /保留下一行/);
  assert.doesNotMatch(html, /操作说明/);
});

test("a matching resumed subagent restarts polling the already-open history", () => {
  const view = { id: "child", parentId: "parent", loading: false };
  const started: DurableEvent = {
    event_id: "resumed",
    stream_id: "parent",
    seq: "40",
    gseq: "250",
    type: "subagent.started",
    event_version: 1,
    at_ms: 250,
    data: { child_id: "child", resumed: true },
  };
  const restarts: string[] = [];
  const restart = (id: string) => {
    restarts.push(id);
  };
  restartChildPollOnDispatch({ ...started, type: "subagent.completed" }, view, restart);
  restartChildPollOnDispatch({ ...started, stream_id: "other-parent" }, view, restart);
  restartChildPollOnDispatch({ ...started, data: { child_id: "another-child" } }, view, restart);
  restartChildPollOnDispatch(started, { ...view, loading: true }, restart);
  assert.deepEqual(restarts, []);
  restartChildPollOnDispatch(started, view, restart);
  assert.deepEqual(restarts, ["child"]);
});

test("attributed child tool events stay out of main timeline while legacy history stays unchanged", () => {
  const events: DurableEvent[] = [
    {
      event_id: "e1",
      stream_id: "s1",
      seq: "1",
      gseq: "1",
      type: "tool.state",
      event_version: 1,
      at_ms: 100,
      data: {
        call_id: "sub-1",
        name: "subagent",
        state: "running",
        child_id: "s1-sub-1",
        child_session: true,
        tier: "med",
        model: "claude-sonnet-5-5",
      },
    },
    {
      event_id: "e2",
      stream_id: "s1",
      seq: "2",
      gseq: "2",
      type: "tool.state",
      event_version: 1,
      at_ms: 110,
      data: {
        call_id: "child-rc-1",
        name: "run_code",
        state: "completed",
        parent_call_id: "sub-1",
        output: "child only",
      },
    },
    {
      event_id: "e3",
      stream_id: "s1",
      seq: "3",
      gseq: "3",
      type: "tool.state",
      event_version: 1,
      at_ms: 120,
      data: { call_id: "legacy-rc", name: "run_code", state: "completed", output: "legacy parent" },
    },
  ];
  const cards = toolActivity(events);
  assert.equal(cards.length, 2);
  assert.deepEqual(
    cards.map((c: Record<string, unknown>) => c.call_id),
    ["sub-1", "legacy-rc"],
  );

  const flow = turnFlow([
    {
      event_id: "p0",
      stream_id: "s1",
      seq: "0",
      gseq: "0",
      type: "message.part",
      event_version: 1,
      at_ms: 90,
      data: { message_id: "m1", kind: "text", text: "hi" },
    },
    ...events,
  ]);
  const flowCalls = flow
    .flatMap((s) => (s.kind === "group" ? s.items : [s]))
    .filter((s) => s.kind === "tool")
    .map((s) => s.callId);
  assert.deepEqual(flowCalls, ["sub-1", "legacy-rc"]);
});

test("running subagent card with child_session exposes clickable button while running", () => {
  const events: DurableEvent[] = [
    {
      event_id: "e1",
      stream_id: "s1",
      seq: "1",
      gseq: "1",
      type: "tool.state",
      event_version: 1,
      at_ms: 100,
      data: { call_id: "sub-run", name: "subagent", state: "running", trigger_reason: "分析代码" },
    },
    {
      event_id: "e2",
      stream_id: "s1",
      seq: "2",
      gseq: "2",
      type: "subagent.started",
      event_version: 1,
      at_ms: 105,
      data: {
        call_id: "sub-run",
        child_id: "s1-sub-run",
        child_session: true,
        tier: "med",
        model: "claude-sonnet-5-5",
      },
    },
  ];
  openTools(events);
  const html = renderToString(() =>
    createComponent(ChildSessionOpener.Provider, {
      value: () => {},
      get children() {
        return createComponent(ToolActivity, { events });
      },
    }),
  );
  assert.match(html, /Open its session/);
  assert.match(html, /is-running/);
  assert(!/disabled/.test(html.match(/<button[^>]*>Open its session<\/button>/)?.[0] ?? ""));
});

test("background dispatch acknowledgments never settle the child card or list", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
    event_id: "bg" + seq,
    stream_id: "s1",
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms: seq,
    data: { call_id: "background", ...data },
  });
  const started = event(1, "subagent.started", { child_id: "s1-child", child_session: true, background: true });
  const ack = event(2, "tool.state", { name: "subagent", state: "completed", output: "dispatched" });
  const terminal = event(3, "subagent.failed", {
    child_id: "s1-child",
    child_session: true,
    background: true,
    state: "cancelled",
  });
  assert.equal(mergeSubagentItems([], [started, ack], true)[0].state, "running");
  assert.equal(toolActivity([started, ack])[0].state, "running");
  assert.equal(mergeSubagentItems([], [started, terminal, ack], true)[0].state, "cancelled");
  assert.equal(toolActivity([started, terminal, ack])[0].state, "cancelled");
});

test("named children retain their identity when the background acknowledgement follows interruption", () => {
  const event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
    event_id: "named" + seq,
    stream_id: "s1",
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms: seq,
    data: { call_id: "delegate", ...data },
  });
  const started = event(1, "subagent.started", {
    child_id: "opaque-id",
    child_session: true,
    background: true,
    subagent_name: "fleet-js",
    task_summary: "Inspect fleet.js",
  });
  const stopped = event(2, "subagent.failed", {
    child_id: "opaque-id",
    state: "cancelled",
    status: "interrupted",
    background: true,
  });
  const ack = event(3, "tool.state", { name: "subagent", state: "completed" });
  const [item] = mergeSubagentItems([], [started, stopped, ack], true);
  assert.equal(item.name, "fleet-js");
  assert.equal(item.task_summary, "Inspect fleet.js");
  assert.equal(item.child_id, "opaque-id");
  assert.equal(item.state, "interrupted");
});

test("mergeSubagentItems merges earlier server items with live events and marks idle running as interrupted", () => {
  const serverItems: SubagentItem[] = [
    {
      child_id: "c-old",
      call_id: "call-old",
      child_session: true,
      state: "completed",
      tier: "med",
      model: "claude-sonnet-5-5",
      brief: "earlier turn task",
      started_at_ms: 1000,
      duration_ms: 500,
    },
    {
      child_id: "c-live",
      call_id: "call-live",
      child_session: true,
      state: "running",
      tier: "high",
      model: "claude-opus",
      brief: "current task",
      started_at_ms: 2000,
    },
  ];
  const liveEvents: DurableEvent[] = [
    {
      event_id: "l1",
      stream_id: "s1",
      seq: "10",
      gseq: "10",
      type: "subagent.started",
      event_version: 1,
      at_ms: 2000,
      data: { call_id: "call-live", child_id: "c-live", child_session: true, tier: "high", model: "claude-opus" },
    },
    {
      event_id: "l2",
      stream_id: "s1",
      seq: "11",
      gseq: "11",
      type: "subagent.completed",
      event_version: 1,
      at_ms: 2500,
      data: {
        call_id: "call-live",
        child_id: "c-live",
        child_session: true,
        duration_ms: 500,
        actual_model: "claude-opus-4",
      },
    },
    {
      event_id: "l3",
      stream_id: "s1",
      seq: "12",
      gseq: "12",
      type: "tool.state",
      event_version: 1,
      at_ms: 3000,
      data: { call_id: "call-legacy", name: "subagent", state: "running", tier: "med", brief: "legacy" },
    },
  ];
  const activeMerged = mergeSubagentItems(serverItems, liveEvents, false);
  assert.equal(activeMerged.length, 3);
  assert.equal(activeMerged[0].child_id, "");
  assert.equal(activeMerged[0].child_session, false);
  assert.equal(activeMerged[0].state, "running");
  assert.equal(activeMerged[1].child_id, "c-live");
  assert.equal(activeMerged[1].state, "completed");
  assert.equal(activeMerged[1].actual_model, "claude-opus-4");
  assert.equal(activeMerged[2].child_id, "c-old");
  assert.equal(activeMerged[2].brief, "earlier turn task");

  const idleMerged = mergeSubagentItems(serverItems, liveEvents, true);
  assert.equal(idleMerged[0].state, "interrupted");
  assert.equal(stateLabel(idleMerged[0].state), "Interrupted");
});

test("a call that waits for subagents is not in the list of subagents, a message that became a task is", () => {
  const call = (seq: number, callId: string, action: string) =>
    event(seq, "tool.state", { call_id: callId, name: "subagent", state: "running", arguments: { action } });
  assert.deepEqual(mergeSubagentItems([], [call(1, "w1", "wait")], false), []);
  const resumed = [call(1, "m1", "send"), event(2, "subagent.started", { call_id: "m1", child_id: "c1" })];
  assert.deepEqual(
    mergeSubagentItems([], resumed, false).map((item) => item.child_id),
    ["c1"],
  );
});

test("buildChildSessionView and mergeChildEvents support incremental live streaming and terminal state", () => {
  const page1: DurableEvent[] = [
    {
      event_id: "1",
      stream_id: "c1",
      seq: "1",
      gseq: "1",
      type: "session.created",
      event_version: 1,
      at_ms: 10,
      data: { active_tier: "med", model: "claude-sonnet-5-5" },
    },
    {
      event_id: "2",
      stream_id: "c1",
      seq: "2",
      gseq: "2",
      type: "message.finalized",
      event_version: 1,
      at_ms: 11,
      data: { role: "user", text: "check repo" },
    },
    {
      event_id: "3",
      stream_id: "c1",
      seq: "3",
      gseq: "3",
      type: "tool.state",
      event_version: 1,
      at_ms: 12,
      data: { call_id: "rc-1", name: "run_code", state: "running" },
    },
    {
      event_id: "4",
      stream_id: "c1",
      seq: "4",
      gseq: "4",
      type: "message.part",
      event_version: 1,
      at_ms: 13,
      data: { message_id: "m1", kind: "reasoning", text: "thinking..." },
    },
    {
      event_id: "5",
      stream_id: "c1",
      seq: "5",
      gseq: "5",
      type: "message.part",
      event_version: 1,
      at_ms: 14,
      data: { message_id: "m1", kind: "text", text: "partial " },
    },
  ];
  const liveView = buildChildSessionView(page1);
  assert.equal(liveView.finished, false);
  assert.equal(liveView.taskText, "check repo");
  assert.deepEqual(flowOf(liveView), ["tool", "reasoning: thinking...", "text: partial"]);
  assert.equal(liveView.lastSeq, "5");

  const page2: DurableEvent[] = [
    {
      event_id: "5",
      stream_id: "c1",
      seq: "5",
      gseq: "5",
      type: "message.part",
      event_version: 1,
      at_ms: 14,
      data: { message_id: "m1", kind: "text", text: "partial " },
    },
    {
      event_id: "6",
      stream_id: "c1",
      seq: "6",
      gseq: "6",
      type: "tool.state",
      event_version: 1,
      at_ms: 15,
      data: { call_id: "rc-1", name: "run_code", state: "completed", output: "ok" },
    },
    {
      event_id: "7",
      stream_id: "c1",
      seq: "7",
      gseq: "7",
      type: "message.finalized",
      event_version: 1,
      at_ms: 16,
      data: { message_id: "m2", role: "assistant", text: "final conclusion" },
    },
    {
      event_id: "8",
      stream_id: "c1",
      seq: "8",
      gseq: "8",
      type: "error.recorded",
      event_version: 1,
      at_ms: 17,
      data: { message_key: "deadline exceeded" },
    },
    {
      event_id: "9",
      stream_id: "c1",
      seq: "9",
      gseq: "9",
      type: "run.finished",
      event_version: 1,
      at_ms: 18,
      data: { status: "failed", reason: "timeout" },
    },
  ];
  const merged = mergeChildEvents(page1, page2);
  assert.equal(merged.length, 9);
  const doneView = buildChildSessionView(merged);
  assert.equal(doneView.finished, true);
  assert.deepEqual(flowOf(doneView), ["tool", "reasoning: thinking...", "text: partial", "text: final conclusion"]);
  assert.equal(doneView.terminalStatus, "failed");
  assert.equal(doneView.terminalReason, "deadline exceeded");
  assert.equal(doneView.lastSeq, "9");
});

test("resumed child shows the latest dispatch state, not an earlier completion", () => {
  const ev = (seq: number, at: number, data: Record<string, unknown>): DurableEvent => ({
    event_id: "r" + seq,
    stream_id: "s1",
    seq: String(seq),
    gseq: String(seq),
    type: "tool.state",
    event_version: 1,
    at_ms: at,
    data: { name: "subagent", child_id: "c1", child_session: true, ...data },
  });
  const events = [
    ev(1, 100, { call_id: "old", state: "running" }),
    ev(2, 200, { call_id: "old", state: "completed", duration_ms: 100, error: "old error" }),
    ev(3, 900, { call_id: "new", state: "running" }),
  ];
  const server: SubagentItem[] = [
    { child_id: "c1", call_id: "new", child_session: true, state: "running", started_at_ms: 900 },
  ];
  const stale: SubagentItem[] = [
    { child_id: "c1", call_id: "old", child_session: true, state: "completed", started_at_ms: 100, duration_ms: 100 },
  ];
  for (const items of [server, stale, []]) {
    const list = mergeSubagentItems(items, events, false);
    assert.equal(list.length, 1);
    assert.equal(list[0].state, "running");
    assert.equal(list[0].call_id, "new");
    assert.equal(list[0].duration_ms, undefined);
    assert.equal(list[0].error, undefined);
  }
  const olderOnly = mergeSubagentItems(server, events.slice(0, 2), false);
  assert.equal(olderOnly[0].state, "running");
});

test("resumed child session view shows the latest round and keeps earlier ones", () => {
  const ev = (seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
    event_id: String(seq),
    stream_id: "c1",
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms: seq,
    data,
  });
  const events = [
    ev(1, "message.finalized", { role: "user", text: "first task" }),
    ev(2, "run.started", {}),
    ev(3, "tool.state", { call_id: "a", name: "run_code", state: "completed" }),
    ev(4, "message.finalized", { role: "assistant", text: "first conclusion" }),
    ev(5, "run.finished", { status: "succeeded" }),
    ev(6, "message.finalized", { role: "user", text: "follow-up task" }),
    ev(7, "run.started", {}),
  ];
  const view = buildChildSessionView(events);
  assert.equal(view.finished, false);
  assert.equal(view.taskText, "follow-up task");
  assert.deepEqual(view.events, []);
  assert.equal(view.lastSeq, "7");
  assert.equal(view.earlier.length, 1);
  assert.deepEqual(flowOf(view.earlier[0]), ["tool", "text: first conclusion"]);
});

/** A subagent on the Claude SDK: one message for the whole run, with its tools in between. */
const oneMessage = (end: DurableEvent[] = []) => {
  const part = (seq: number, text: string, kind = "text") =>
    event(seq, "message.part", { message_id: "m1", kind, text });
  const call = (seq: number, id: string) => event(seq, "tool.state", { call_id: id, name: "read", state: "completed" });
  return [
    event(1, "message.finalized", { role: "user", text: "check the parser" }),
    event(2, "run.started"),
    part(3, "I read the parser."),
    call(4, "a"),
    part(5, "The lexer is next."),
    call(6, "b"),
    call(7, "c"),
    part(8, "Both are fine."),
    ...end,
  ];
};

test("every text of a subagent stands between the steps that it belongs to", () => {
  const working = oneMessage();
  assert.deepEqual(flowOf(buildChildSessionView(working)), [
    "text: I read the parser.",
    "tool",
    "text: The lexer is next.",
    "2 steps",
    "text: Both are fine.",
  ]);
  const inOrder =
    /<p>I read the parser\.<\/p>.*tool-card.*<p>The lexer is next\.<\/p>.*2 actions.*<p>Both are fine\.<\/p>/s;
  assert.match(logOf(working, true), inOrder);
  assert.doesNotMatch(logOf(working, true), /Result of the subagent/);

  // The whole message repeats its parts, and only the text after the last step is the result.
  const whole = "I read the parser.The lexer is next.Both are fine.";
  const done = logOf(
    oneMessage([
      event(9, "message.finalized", { message_id: "m1", role: "assistant", text: whole, content_deferred: true }),
      event(10, "run.finished", { status: "succeeded" }),
    ]),
  );
  assert.match(done, inOrder);
  assert.equal(done.split("Both are fine.").length, 2, "nothing is shown twice");
  const result = /2 actions.*Result of the subagent.*Both are fine\./s;
  assert.match(done, result);
  assert.doesNotMatch(done, /The text may be incomplete/);
  const late = { message_id: "m2", call_id: "p", child_id: "s", text: "one more", state: "ended" };
  const end = [event(9, "run.finished", { status: "succeeded" }), event(10, "subagent.message", late)];
  assert.match(logOf(oneMessage(end)), result, "a message that nobody read comes after the result");

  const stopped = logOf(oneMessage([event(9, "run.finished", { status: "failed", reason: "stopped" })]));
  assert.match(stopped, inOrder);
  assert.doesNotMatch(stopped, /Result of the subagent/);
});

test("an earlier round shows its texts and steps in their order too", () => {
  const events = oneMessage([
    event(9, "run.finished", { status: "succeeded" }),
    event(10, "message.finalized", { role: "user", text: "and the tests" }),
    event(11, "run.started"),
  ]);
  const view = buildChildSessionView(events);
  assert.deepEqual(view.events, []);
  assert.equal(flowOf(view.earlier[0]).length, 5);
  assert.match(logOf(events, true), /Turn 1.*3 tool calls/s);
});

test("what the main session tells a child at work is a line of its log, not a new task", () => {
  const told = (seq: number, id: string, text: string, state: string) =>
    event(seq, "subagent.message", { message_id: "m" + id, call_id: "p" + id, child_id: "s", text, state });
  const step = (seq: number, id: string) => event(seq, "tool.state", { call_id: id, name: "read", state: "completed" });
  const events = [
    event(1, "input.enqueued", { text: "check the parser" }),
    event(2, "message.finalized", { role: "user", text: "You are a subagent.\ncheck the parser" }),
    event(3, "run.started"),
    step(4, "a"),
    step(5, "b"),
    told(6, "1", "skip the tests", "delivered"),
    event(7, "message.finalized", { role: "user", text: "[Message]\n\nskip the tests" }),
    step(8, "c"),
    told(9, "2", "one more", "ended"),
  ];
  const view = buildChildSessionView(events);
  assert.equal(view.taskText, "You are a subagent.\ncheck the parser");
  assert.deepEqual(flowOf(view), ["2 steps", "message", "tool", "message"], "a closed group does not hide a message");
  assert.match(logOf(events, true), /2 actions.*Message.*skip the tests.*Message.*Not read.*one more/s);

  const next = [event(10, "run.finished", { status: "succeeded" }), event(11, "run.started")];
  assert.match(logOf([...events, ...next]), /Turn 1.*3 tool calls/s, "a message is no tool");
  // The main session shows the message at the call that sent it.
  const inMain = events.map((e) => ({ ...e, stream_id: "parent" }));
  assert.deepEqual(flowOf({ events: inMain }), ["3 steps"]);
});

test("a round that ends with a question is no failure, and shows the question until the subagent goes on", () => {
  const text = "Which branch?\nBoth of them build.";
  const asked = [
    event(1, "message.finalized", { role: "user", text: "merge the branch" }),
    event(2, "run.started"),
    event(3, "tool.state", {
      call_id: "q",
      name: "ask_parent",
      arguments: { text, mode: "pause" },
      state: "completed",
    }),
    event(4, "run.finished", { status: "failed", reason: "asks_parent: " + text }),
  ];
  const view = buildChildSessionView(asked);
  assert.deepEqual([view.terminalStatus, view.question, view.terminalReason], ["waiting", text, undefined]);
  const log = (data: object) => htmlOf(() => createComponent(ChildLog, { data, running: false }));
  assert.match(log(view), /Question of the subagent.*Which branch\?.*Both of them build\./s);
  assert.match(log(view), /tool-card.*Question.*Which branch\?/s);
  assert.doesNotMatch(log(view), /role="alert"/);

  const next = buildChildSessionView([
    ...asked,
    event(5, "message.finalized", { role: "user", text: "the newer one" }),
    event(6, "run.started"),
  ]);
  assert.equal(next.question, undefined);
  assert.match(log(next), /Turn 1.*ended with a question/s);
  assert.doesNotMatch(log(next), /Question of the subagent/);
});

test("the closed thought of a subagent on Claude shows its end, also when only the start of the round names the model", () => {
  const html = logOf([
    event(1, "run.started", { tier: "med", model: "claude-opus-5-6" }),
    event(2, "message.part", { kind: "reasoning", text: "Reading the code.\nPlanning the change.\n" }),
    event(3, "tool.state", { call_id: "a", name: "read", state: "failed" }),
    event(4, "run.finished", { status: "failed", reason: "stopped" }),
  ]);
  assert.match(html, />Planning the change\.</);
});

test("tools left running by a finished child run show as interrupted", () => {
  const events = [
    event(1, "run.started"),
    event(2, "tool.state", { call_id: "a", name: "run_code", state: "running" }),
  ];
  assert.match(logOf(events, true), /st-running/);
  const reason = "Interrupted by a restart of the server; it can be tried again";
  const ended = [...events, event(3, "run.finished", { status: "failed", reason })];
  // The list can say that it works again before the new round has an event.
  for (const running of [false, true]) {
    assert.match(logOf(ended, running), /st-interrupted/);
    assert.doesNotMatch(logOf(ended, running), /st-running/);
  }
});

test("child view merges on-demand tool content back into the deferred tool event", async () => {
  const deferred = {
    event_id: "e2",
    stream_id: "child",
    seq: "2",
    gseq: "2",
    type: "tool.state",
    event_version: 1,
    at_ms: 1,
    data: { call_id: "c1", name: "read", state: "completed", h_summary: "sum", replay_content_deferred: true },
  } as unknown as DurableEvent;
  const other = {
    ...deferred,
    event_id: "e3",
    seq: "3",
    gseq: "3",
    data: { call_id: "c2", name: "read", state: "completed", replay_content_deferred: true },
  } as unknown as DurableEvent;
  const events = applyChildToolContent([deferred, other], "2", {
    output: "FULL",
    display: { kind: "text", text: "D" },
  });
  assert.equal(events[0].data.output, "FULL");
  assert.equal(events[0].data.replay_content_deferred, false);
  assert.equal(events[0].data.h_summary, "sum");
  assert.equal(events[1], other);
  assert.deepEqual(
    buildChildSessionView(events).events.map((e) => e.seq),
    ["2", "3"],
  );
  const [loaded, pending] = toolActivity(events);
  assert.equal(loaded.replayContent, undefined);
  assert.equal(loaded.output, "FULL");
  assert.deepEqual(pending.replayContent, { sessionId: "child", seq: "3" });
  // Older-window refills keep content already loaded.
  const refilled = carryLoadedChildContent(events, [deferred, other]);
  assert.equal(refilled[0].data.output, "FULL");
  assert.equal(refilled[1], other);
});

test("a message that came without parts counts as one, and its full text is offered when only the beginning came", () => {
  const whole = (data: object) => event(3, "message.finalized", { message_id: "m1", role: "assistant", ...data });
  const cut = whole({ text: "preview", content_deferred: true, reasoning: "first ideas", reasoning_deferred: true });
  const part = event(2, "message.part", { message_id: "m1", kind: "text", text: "preview with tail" });
  const other = event(1, "message.part", { message_id: "m0", kind: "text", text: "unrelated" });

  const alone = buildChildSessionView([other, cut]);
  assert.deepEqual(flowOf(alone), ["text: unrelated", "reasoning: first ideas…", "text: preview"]);
  assert.equal(alone.deferredAssistantId, "m1");
  // Parts are complete, so nothing is left to load, and a thought does not come after its text.
  const streamed = buildChildSessionView([other, part, cut]);
  assert.deepEqual(flowOf(streamed), ["text: unrelated", "text: preview with tail"]);
  assert.equal(streamed.deferredAssistantId, undefined);
  assert.deepEqual(buildChildSessionView([cut, part, other]), streamed);

  const deferred = whole({ text: "preview", content_deferred: true });
  const loaded = applyChildMessageContent([deferred], "m1", "preview with full text");
  for (const events of [loaded, mergeChildEvents(loaded, [deferred]), carryLoadedChildContent(loaded, [deferred])]) {
    const view = buildChildSessionView(events);
    assert.deepEqual(flowOf(view), ["text: preview with full text"]);
    assert.equal(view.deferredAssistantId, undefined);
  }
});

test("a successful child run does not surface its finish reason as an error", () => {
  const view = (status: string, reason: string) =>
    buildChildSessionView([
      {
        stream_id: "c",
        seq: "1",
        type: "run.finished",
        run_id: "r",
        data: { status, reason },
      } as unknown as DurableEvent,
    ]);
  assert.equal(view("succeeded", "succeeded").terminalReason, undefined);
  const restarted = "Interrupted by a restart of the server; it can be tried again";
  assert.equal(view("cancelled", restarted).terminalReason, restarted);
});

test("a failed older page keeps what the log already shows", () => {
  const shown = { id: "c1", parentId: "p", loading: false, events: [finalized("8"), finalized("9")] };
  const failed = childViewLoadFailed(shown, "c1", "p", "boom");
  assert.deepEqual(failed.events, shown.events);
  assert.equal(failed.error, "boom");
  assert.equal(failed.loading, false);
  const again = childViewOpening(failed, "c1", "p");
  assert.equal(again.loading, false);
  assert.equal(again.loadingMore, true);
  assert.equal(again.error, undefined);
  assert.deepEqual(again.events, shown.events);
  assert.deepEqual(childViewOpening(undefined, "c1", "p"), { id: "c1", parentId: "p", loading: true, events: [] });
  assert.deepEqual(childViewOpening(shown, "c2", "p"), { id: "c2", parentId: "p", loading: true, events: [] });
  assert.deepEqual(childViewLoadFailed(undefined, "c1", "p", "boom"), {
    id: "c1",
    parentId: "p",
    loading: false,
    events: [],
    error: "boom",
  });
  assert.deepEqual(childViewLoadFailed(shown, "c2", "p", "boom").events, []);
});

test("subagent list projection retains dispatch thinking effort across terminal events", () => {
  const started = event(1, "subagent.started", {
    child_id: "child",
    call_id: "call",
    child_session: true,
    tier: "low",
    model: "gpt",
    thinking: "high",
  });
  const completed = event(2, "subagent.completed", { child_id: "child", call_id: "call", state: "completed" });
  assert.equal(mergeSubagentItems([], [started, completed], false)[0].thinking, "high");
  const resumed = event(3, "subagent.started", {
    child_id: "child",
    call_id: "call-2",
    child_session: true,
    tier: "low",
    model: "gpt",
    thinking: "medium",
  });
  assert.equal(mergeSubagentItems([], [started, completed, resumed], false)[0].thinking, "medium");
  const view = buildChildSessionView([
    event(1, "run.started", { model: "gpt", thinking: "high" }),
    event(2, "message.finalized", { role: "assistant", actual_model: "gpt-actual", text: "ok" }),
  ]);
  assert.equal(view.modelLabel, "gpt-actual");
  assert.equal(view.thinking, "high");
});
