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
import { ssrServer } from "../helpers/viteServer.ts";

const { load, openTools } = await ssrServer();

const { ChildSessionOpener } = await load("/src/features/timeline/toolContext.ts");

const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");

const { ToolCard } = await load("/src/features/timeline/ToolCard.tsx");

const { toolActivity } = await load("/src/features/timeline/toolCalls.ts");

const { childProcessCounts } = await load("/src/features/subagents/ChildProcess.tsx");

const { ChildLog } = await load("/src/features/subagents/ChildLog.tsx");

const { cleanRationale } = await load("/src/features/timeline/toolText.ts");

const finalized = (seq: string) => event(seq, "message.finalized");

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
      data: { kind: "reasoning", text: "thinking..." },
    },
    {
      event_id: "5",
      stream_id: "c1",
      seq: "5",
      gseq: "5",
      type: "message.part",
      event_version: 1,
      at_ms: 14,
      data: { kind: "text", text: "partial " },
    },
  ];
  const liveView = buildChildSessionView(page1);
  assert.equal(liveView.finished, false);
  assert.equal(liveView.taskText, "check repo");
  assert.equal(liveView.assistantText, "partial ");
  assert.equal(liveView.reasoningText, "thinking...");
  assert.equal(liveView.toolEvents.length, 1);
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
      data: { kind: "text", text: "partial " },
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
      data: { role: "assistant", text: "final conclusion" },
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
  assert.equal(doneView.assistantText, "final conclusion");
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
  assert.equal(view.assistantText, "");
  assert.equal(view.toolEvents.length, 0);
  assert.equal(view.lastSeq, "7");
  assert.equal(view.earlier.length, 1);
  assert.equal(view.earlier[0].assistantText, "first conclusion");
  assert.equal(view.earlier[0].toolEvents.length, 1);
});

test("what the main session tells a child at work is a line of its log, not a new task", () => {
  const view = buildChildSessionView([
    event(1, "input.enqueued", { text: "check the parser" }),
    event(2, "message.finalized", { role: "user", text: "You are a subagent.\ncheck the parser" }),
    event(3, "run.started"),
    event(4, "tool.state", { call_id: "a", name: "read", state: "completed" }),
    event(5, "subagent.message", { message_id: "m1", call_id: "p1", text: "skip the tests", state: "delivered" }),
    event(6, "message.finalized", { role: "user", text: "[Message]\n\nskip the tests" }),
    event(7, "subagent.message", { message_id: "m2", call_id: "p2", text: "one more", state: "ended" }),
  ]);
  assert.equal(view.taskText, "You are a subagent.\ncheck the parser");
  assert.equal(childProcessCounts(view).count, 1, "a message is no tool");
  const html = renderToString(() => createComponent(ToolActivity, { events: view.toolEvents }));
  assert.match(html, /Message.*skip the tests.*Message.*Not read.*one more/s);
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
  const log = (data: object) =>
    renderToString(() => createComponent(ChildLog, { sessionId: "c1", data, running: false }));
  assert.match(log(view), /Question of the subagent.*Which branch\?.*Both of them build\./s);
  const work = renderToString(() => createComponent(ToolActivity, { events: view.toolEvents }));
  assert.match(work, /Question.*Which branch\?/s);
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
  const data = buildChildSessionView([
    event(1, "run.started", { tier: "med", model: "claude-opus-5-6" }),
    event(2, "message.part", { kind: "reasoning", text: "Reading the code.\nPlanning the change.\n" }),
    event(3, "tool.state", { call_id: "a", name: "read", state: "failed" }),
    event(4, "run.finished", { status: "failed", reason: "stopped" }),
  ]);
  const html = renderToString(() => createComponent(ChildLog, { sessionId: "c1", data, running: false }));
  assert.match(html, />Planning the change\.</);
});

test("tools left running by a finished child run show as interrupted", () => {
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
  const events = [ev(1, "run.started", {}), ev(2, "tool.state", { call_id: "a", name: "run_code", state: "running" })];
  assert.equal(buildChildSessionView(events).toolEvents[0].data?.state, "running");
  const done = buildChildSessionView([
    ...events,
    ev(3, "run.finished", {
      status: "failed",
      reason: "Interrupted by a restart of the server; it can be tried again",
    }),
  ]);
  assert.equal(done.toolEvents[0].data?.state, "interrupted");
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
    buildChildSessionView(events).toolEvents.map((e) => e.seq),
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

test("deferred child finalization preserves matching streamed text and loaded text survives replay", () => {
  const message = (seq: string, type: string, data: Record<string, unknown>) =>
    ({
      event_id: seq,
      stream_id: "child",
      seq,
      gseq: seq,
      type,
      event_version: 1,
      at_ms: 1,
      data,
    }) as unknown as DurableEvent;
  const deferred = message("3", "message.finalized", {
    message_id: "m1",
    role: "assistant",
    text: "preview",
    content_deferred: true,
  });
  const part = message("2", "message.part", { message_id: "m1", kind: "text", text: "preview with tail" });
  const unrelated = message("1", "message.part", { message_id: "m0", kind: "text", text: "unrelated" });
  const inOrder = buildChildSessionView([unrelated, part, deferred]);
  assert.equal(inOrder.assistantText, "preview with tail");
  assert.deepEqual(buildChildSessionView([deferred, part, unrelated]), inOrder);
  assert.equal(buildChildSessionView([unrelated, deferred]).assistantText, "preview");
  assert.equal(buildChildSessionView([deferred]).deferredAssistantId, "m1");
  const loaded = applyChildMessageContent([deferred], "m1", "preview with full text");
  for (const events of [loaded, mergeChildEvents(loaded, [deferred]), carryLoadedChildContent(loaded, [deferred])]) {
    const view = buildChildSessionView(events);
    assert.equal(view.assistantText, "preview with full text");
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
