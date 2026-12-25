import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { getSessionTimelineProjection } from "../../src/features/timeline/projection.ts";
import { callInBackground, callRunEnded } from "../../src/features/timeline/turnFlow.ts";
import type { DurableEvent } from "../../src/types.ts";
import { nextEvent, restartEvents } from "../helpers/events.ts";
import {
  button,
  click,
  findAll,
  type MountedNode,
  mountServer,
  mountWith,
  stubPage,
  textOf,
} from "../helpers/mountNodes.ts";
import { sessionHtml } from "../helpers/timeline.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load, nodes } = await mountServer();

const { createSignal } = await load("solid-js");

const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");

const { ToolGroup } = await load("/src/features/timeline/ToolGroup.tsx");

const { ChildSessionOpener, SubagentLive, ToolContentReader } = await load("/src/features/timeline/toolContext.ts");

const { setFoldOpen } = await load("/src/lib/foldState.ts");

const call = (id: string, data: object = {}) => ({
  type: "tool.state",
  data: { call_id: id, name: "read", state: "completed", ...data },
});

const cards = (root: MountedNode) =>
  findAll(root, (node) => node.tag === "details" && String(node.props.class).includes("tool-card"));

/** The cards of these events below a context, as the page provides it. */
const within = (t: TestContext, context: { Provider: unknown }, value: unknown, events: () => object[]) =>
  mounted(t, context.Provider, {
    value,
    get children() {
      return nodes.createComponent(ToolActivity, {
        get events() {
          return events();
        },
      });
    },
  });

const settled = () => new Promise(setImmediate);

/** Mounts a component on a visible page and ends it before the page goes away. */
function mounted(t: TestContext, component: unknown, props: object) {
  let dispose = () => {};
  t.after(() => dispose());
  stubPage(t);
  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });
  const view = mountWith(nodes, component, props);
  dispose = view.dispose;
  return view.root;
}

const dispatch = (callId: string, data: object = {}) =>
  call(callId, { name: "subagent", state: "running", child_id: "c1", child_session: true, ...data });

/** A call about subagents that are already there. */
const action = (callId: string, name: string, data: object = {}) =>
  call(callId, { name: "subagent", arguments: { action: name, names: ["scan"], text: null }, ...data });

const { load: loadHtml } = await ssrServer();

const { MessageList } = await loadHtml("/src/features/timeline/MessageList.tsx");

test("a new event leaves the cards of the other calls in place", (t) => {
  const history = [call("a"), call("b", { state: "running" })];
  const [events, setEvents] = createSignal(history);
  const root = mounted(t, ToolActivity, {
    get events() {
      return events();
    },
  });
  const [first, second] = cards(root);
  setEvents([...history, call("c")]);
  assert.deepEqual(
    cards(root).map((card) => [first, second].indexOf(card)),
    [0, 1, -1],
  );
  assert.doesNotMatch(textOf(second), /Finished/);
  setEvents([...history, call("c"), call("b", { duration_ms: 1500 })]);
  assert.ok(cards(root)[1] === second, "the card of the call that went on is the same one");
  assert.match(textOf(second), /Finished.*1\.5/);
});

test("a call that waits for the user under a closed group keeps its card while other steps go on", (t) => {
  const waiting = [call("ask", { name: "bash", state: "pending" })];
  const [events, setEvents] = createSignal(new Map([["ask", waiting]]));
  const items = ["ask", "work"].map((callId) => ({ kind: "tool", key: callId, callId }));
  const root = mounted(t, ToolGroup, {
    foldId: "group:ask",
    items,
    get callData() {
      return events();
    },
    settled: () => false,
    inBackground: () => false,
    now: 0,
    streaming: true,
    thinkingScroll: new Map(),
    layoutOrder: [],
    reasoningFoldId: () => "",
  });
  const [card] = cards(root);
  assert.ok(card, "the waiting call shows although the group is closed");
  setEvents(
    new Map([
      ["ask", waiting],
      ["work", [call("work", { state: "running" })]],
    ]),
  );
  assert.ok(cards(root)[0] === card);
});

test("output that a replay left out is read when its card opens, and again on request", async (t) => {
  const deferred = { ...call("late", { replay_content_deferred: true }), stream_id: "s1", seq: "7" };
  const [events, setEvents] = createSignal([deferred]);
  const reads: { of: string; done: () => void; fail: (error: Error) => void }[] = [];
  const read = (sessionId: string, seq: string) =>
    new Promise<void>((done, fail) => reads.push({ of: `${sessionId}/${seq}`, done, fail }));
  const root = within(t, ToolContentReader, read, events);
  assert.equal(reads.length, 0, "a closed card reads nothing");

  setFoldOpen("tool:late", true);
  assert.deepEqual(
    reads.map((r) => r.of),
    ["s1/7"],
  );
  assert.match(textOf(root), /Loading the full output of the tool…/);
  setEvents([deferred, call("next")]);
  assert.equal(reads.length, 1, "another event of the turn does not read the same output again");

  reads[0].fail(new Error("offline"));
  await settled();
  assert.match(textOf(root), /The full output of the tool is not loaded/);
  click(button(root, "Try again"));
  assert.equal(reads.length, 2);
  assert.equal(button(root, "Try again"), undefined);

  setEvents([deferred, { ...call("late", { replay_content_deferred: false, output: "line one" }), seq: "7" }]);
  reads[1].done();
  await settled();
  assert.match(textOf(root), /line one/);
  assert.doesNotMatch(textOf(root), /Loading the full output of the tool…/);
});

test("a prefetch offers to be skipped while it runs, and says when that failed", async (t) => {
  const running = {
    type: "prefetch.progress",
    data: { call_id: "p1", input_id: "i1", state: "running", skippable: true },
  };
  const [events, setEvents] = createSignal([running]);
  const skipped: string[] = [];
  const root = mounted(t, ToolActivity, {
    get events() {
      return events();
    },
    onSkipPrefetch: async (callId: string) => {
      skipped.push(callId);
      throw new Error("offline");
    },
  });
  click(button(root, "Skip the search and go on"));
  await settled();
  assert.deepEqual(skipped, ["p1"]);
  assert.match(textOf(root), /Could not be skipped\. Try again/);
  setEvents([running, { type: "prefetch.completed", data: { input_id: "i1", action: "skipped" } }]);
  assert.equal(button(root, "Skip the search and go on"), undefined);
  assert.doesNotMatch(textOf(root), /Could not be skipped\. Try again/);
});

test("the row of a subagent shows its name, its last report and its time", (t) => {
  const [events, setEvents] = createSignal([dispatch("d1")]);
  const item = {
    child_id: "c1",
    call_id: "d1",
    name: "worker",
    task_summary: "check the parser",
    started_at_ms: Date.now() - 125_000,
    latest_report: { text: "**half** of the files are done\nmore" },
  };
  const live = { lookup: (childId?: string) => (childId === "c1" ? item : undefined), now: () => Date.now() };
  const root = within(t, SubagentLive, live, events);
  const row = () => textOf(cards(root)[0]);
  assert.match(row(), /Dispatch.*worker.*half of the files are done.*for 2 min/s);

  setEvents([dispatch("d1", { state: "completed", summary: "parser is fine", duration_ms: 90_000 })]);
  assert.match(row(), /worker.*parser is fine.*1 min 30 s/s);

  // The child went on with a new task: an earlier dispatch keeps its own words.
  setEvents([dispatch("d0", { state: "completed", task_summary: "first task" })]);
  assert.match(row(), /worker.*first task/s);
  assert.doesNotMatch(row(), /half of the files/);
});

test("the button of a subagent row opens its session", (t) => {
  const opened: string[] = [];
  const root = within(
    t,
    ChildSessionOpener,
    (id: string) => opened.push(id),
    () => [dispatch("d1")],
  );
  click(findAll(root, (node) => node.props.class === "sa-open")[0]);
  assert.deepEqual(opened, ["c1"]);
});

test("a call about subagents at work names them, and says what came of each", (t) => {
  const started = action("w1", "wait", { state: "running" });
  const answer = { items: [{ child_id: "c1", report: "The parser drops the last line." }, { child_id: "c2" }] };
  const children = [
    { name: "scan", child_id: "c1", state: "completed", note: null },
    { name: "build", child_id: "c2", state: "failed", note: "no space left" },
  ];
  const ended = (output: string) => call("w1", { name: "subagent", children, output, duration_ms: 2000 });
  const [events, setEvents] = createSignal([started]);
  const root = mounted(t, ToolActivity, {
    get events() {
      return events();
    },
  });
  const card = () => textOf(cards(root)[0]);
  assert.match(card(), /Wait.*In progress.*scan/s);

  setFoldOpen("tool:w1", true);
  setEvents([started, ended(JSON.stringify(answer))]);
  assert.match(card(), /scan, build.*scan · Finished.*The parser drops.*build · Failed.*no space left/s);
  assert.doesNotMatch(card(), /child_id/);

  // An answer that was cut is no JSON any more: it is shown as far as it goes.
  setEvents([started, ended(JSON.stringify(answer).slice(0, -9))]);
  assert.match(card(), /scan · Finished.*build · Failed.*child_id/s);

  setEvents([started, call("w1", { name: "subagent", state: "failed", children: null, error: "unknown child scan" })]);
  assert.match(card(), /Wait.*Failed.*unknown child scan/s);
});

test("a message that a subagent has not read yet says so until its outcome is known", (t) => {
  const text = "Leave the README alone.\nThe rest as planned.";
  const sending = action("m1", "send", { state: "running", arguments: { action: "send", names: ["scan"], text } });
  const queued = { name: "scan", child_id: "c1", state: "queued", note: "The child is in the middle of a step" };
  const sent = [sending, call("m1", { name: "subagent", children: [queued], output: "{}" })];
  const outcome = (state: string, reason: string | null = null) => ({
    type: "subagent.message",
    data: { message_id: "msg-1", call_id: "m1", child_id: "c1", child_name: "scan", text, state, reason },
  });
  const [events, setEvents] = createSignal(sent as object[]);
  const root = mounted(t, ToolActivity, {
    get events() {
      return events();
    },
  });
  setFoldOpen("tool:m1", true);
  const card = () => textOf(cards(root)[0]);
  assert.match(card(), /Message.*Queued.*scan · Leave the README alone\..*The rest as planned\..*scan · Queued/s);
  assert.doesNotMatch(card(), /in the middle of a step/, "the note is for the model");

  setEvents([...sent, outcome("ended")]);
  assert.match(card(), /Message.*Not read.*scan · Not read/s);
  setEvents([...sent, outcome("failed", "the bridge is closed")]);
  assert.match(card(), /Did not arrive.*the bridge is closed/s);
  setEvents([...sent, outcome("delivered")]);
  assert.match(card(), /scan · Delivered/);
  assert.doesNotMatch(card(), /Queued/);
  assert.equal(cards(root).length, 1, "the outcome has no row of its own");

  // The turn was stopped while the call waited: there is no answer, but the message went its way.
  setEvents([sending, outcome("ended")]);
  assert.match(card(), /scan · Not read/);
});

test("a message to a subagent that has ended is its next task, and shows as a dispatch", (t) => {
  const started = { type: "subagent.started", data: { call_id: "m1", child_id: "c1", child_session: true } };
  const root = mounted(t, ToolActivity, { events: [action("m1", "send", { state: "running" }), started] });
  assert.match(textOf(cards(root)[0]), /Dispatch/);
});

test("the question of a subagent is open until the subagent goes on", (t) => {
  const [item, setItem] = createSignal({ call_id: "d1" });
  const live = { lookup: item, now: () => 0 };
  const asks = dispatch("d1", { state: "completed", status: "waiting", summary: "Which branch?" });
  const root = within(t, SubagentLive, live, () => [asks]);
  setFoldOpen("tool:d1", true);
  const card = () => textOf(cards(root)[0]);
  assert.match(card(), /Waits for an answer.*Question of the subagent.*Which branch\?/s);
  setItem({ call_id: "d2" });
  assert.match(card(), /Answered/);
});

test("what a subagent tells the main session is a line in the log of either", (t) => {
  const text = "The port is taken.\nI use the next one.";
  const args = { text, mode: "continue" };
  const told = {
    message_id: "msg-1",
    call_id: "a1",
    child_name: "scan",
    direction: "to_parent",
    text,
    state: "delivered",
  };
  const refused = call("a2", { name: "ask_parent", state: "failed", arguments: args, error: "its parent has ended" });
  const root = mounted(t, ToolActivity, {
    events: [call("a1", { name: "ask_parent", arguments: args }), { type: "subagent.message", data: told }, refused],
  });
  setFoldOpen("tool:a2", true);
  const own = cards(root).map(textOf);
  assert.equal(own.length, 2);
  assert.match(own[0], /Report.*The port is taken\./s);
  assert.match(own[1], /Report.*Did not arrive.*its parent has ended/s);

  // The main session has ended its turn. The message stands below it.
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("run.finished", { status: "succeeded" }, "r1"),
    nextEvent("subagent.message", told),
  ];
  assert.match(sessionHtml(MessageList, events, null), /Report.*scan: The port is taken\./s);
});

test("a group counts the subagents at work, not the calls that wait for them", (t) => {
  const calls = { d1: dispatch("d1"), w1: action("w1", "wait", { state: "running" }) };
  const root = mounted(t, ToolGroup, {
    foldId: "group:d1",
    items: Object.keys(calls).map((callId) => ({ kind: "tool", key: callId, callId })),
    callData: new Map(Object.entries(calls).map(([callId, event]) => [callId, [event]])),
    settled: () => false,
    inBackground: () => false,
    now: 0,
    streaming: true,
    thinkingScroll: new Map(),
    layoutOrder: [],
    reasoningFoldId: () => "",
  });
  assert.match(textOf(root), /1 subagent running/);
});

test("the outcome of a message to a subagent reaches the call that sent it, also in a later run", () => {
  restartEvents();
  const call = { call_id: "m1", name: "subagent", arguments: { action: "send", names: ["scan"], text: "stop" } };
  const children = [{ name: "scan", child_id: "c1", state: "queued" }];
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("tool.state", { ...call, state: "running" }),
    nextEvent("tool.state", { ...call, state: "completed", children }),
    nextEvent("run.finished", { status: "succeeded" }, "r1"),
    nextEvent("input.enqueued", { message_id: "u2", input_id: "i2", text: "q2" }),
    nextEvent("run.started", { input_ids: ["i2"] }, "r2"),
    nextEvent("subagent.message", { message_id: "msg-1", call_id: "m1", child_id: "c1", state: "ended" }),
  ];
  assert.match(sessionHtml(MessageList, events.slice(0, -1), "r2"), /Queued/);
  const html = sessionHtml(MessageList, events, "r2");
  assert.match(html, /Not read/);
  assert.doesNotMatch(html, /Queued/);
});

// Seen live: a restart cut the turn off, the tool never got its last event, and in the history it kept spinning
// after the session had started a new turn.
test("a tool that an interrupted run left running stops once another run starts", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("tool.state", { call_id: "old", name: "run_code", state: "running" }),
    nextEvent("run.finished", { status: "interrupted" }, "r1"),
    nextEvent("input.enqueued", { message_id: "u2", input_id: "i2", text: "q2" }),
    nextEvent("run.started", { input_ids: ["i2"] }, "r2"),
    nextEvent("tool.state", { call_id: "new", name: "run_code", state: "running" }),
  ];
  const calls = getSessionTimelineProjection(events).callRuns;
  assert.equal(calls.get("old"), "r1");
  assert.equal(calls.get("new"), "r2");
  assert.equal(callRunEnded(calls, "old", "r2"), true);
  assert.equal(callRunEnded(calls, "new", "r2"), false);
  assert.equal(callRunEnded(calls, "new", null), true, "an idle session has nothing running");
  assert.equal(callRunEnded(calls, "never-seen", "r2"), false, "a call with no known run is left alone");
  const html = sessionHtml(MessageList, events, "r2");
  const next = html.indexOf('data-message-id="u2"');
  assert.ok(next > 0);
  assert.ok(
    !/tool-card[^"]*is-running/.test(html.slice(0, next)),
    "the interrupted run's tool must not show a running dot",
  );
  assert.match(html.slice(0, next), /Interrupted/);
  assert.ok(/tool-card[^"]*is-running/.test(html.slice(next)), "the running run's tool still shows a running dot");
});

test("a tool that went to the background runs there and is not interrupted", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    nextEvent("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "running",
      background: true,
      call_id: "long",
      origin_run_id: "r1",
    }),
    nextEvent("run.finished", { status: "succeeded" }, "r1"),
    nextEvent("input.enqueued", { message_id: "u2", input_id: "i2", text: "Message" }),
    nextEvent("run.started", { input_ids: ["i2"] }, "r2"),
  ];
  assert.equal(callInBackground(getSessionTimelineProjection(events).backgroundCalls, "long"), true);
  const html = sessionHtml(MessageList, events, "r2");
  assert.doesNotMatch(html, /Interrupted/);
  assert.match(html, /Running in the background/);
  // The same while the session is idle: the job is still running.
  const idle = sessionHtml(MessageList, [...events, nextEvent("run.finished", { status: "succeeded" }, "r2")], null);
  assert.doesNotMatch(idle, /Interrupted/);
  assert.match(idle, /Running in the background/);
  // The job is gone without a result, as after a restart: interrupted again.
  const lost = [
    ...events,
    nextEvent("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "interrupted",
      background: true,
      call_id: "long",
    }),
  ];
  assert.equal(callInBackground(getSessionTimelineProjection(lost).backgroundCalls, "long"), false);
  assert.match(sessionHtml(MessageList, lost, "r2"), /Interrupted/);
  // The job finishes and the tool gets its result.
  const done = [
    ...events,
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "completed" }),
    nextEvent("job.changed", { job_id: "j1", kind: "run_code", state: "succeeded", background: true, call_id: "long" }),
  ];
  const finished = sessionHtml(MessageList, done, "r2");
  assert.doesNotMatch(finished, /Interrupted|Running in the background/);
  // The result lands while the next run is open: it stays on the original call, and the tool is not interrupted
  // once that run ends.
  const toolStates = (owner: string, list: DurableEvent[]) =>
    (getSessionTimelineProjection(list).byAnchor.get(owner) ?? []).filter((e) => e.type === "tool.state").length;
  assert.equal(toolStates("u1", done), 2);
  assert.equal(toolStates("u2", done), 0);
  assert.equal(getSessionTimelineProjection(done).callRuns.get("long"), "r1");
  assert.doesNotMatch(
    sessionHtml(MessageList, [...done, nextEvent("run.finished", { status: "succeeded" }, "r2")], null),
    /Interrupted|Running in the background/,
  );
});

test("the result of a job without a call id still reaches its call", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    nextEvent("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "running",
      background: true,
      origin_run_id: "r1",
    }),
    nextEvent("run.finished", { status: "succeeded" }, "r1"),
    nextEvent("input.enqueued", { message_id: "u2", input_id: "i2", text: "Message" }),
    nextEvent("run.started", { input_ids: ["i2"] }, "r2"),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "completed" }),
    nextEvent("job.changed", {
      job_id: "j1",
      kind: "run_code",
      state: "succeeded",
      background: true,
      origin_run_id: "r1",
    }),
    nextEvent("run.finished", { status: "succeeded" }, "r2"),
  ];
  const toolStates = (owner: string, list: DurableEvent[]) =>
    (getSessionTimelineProjection(list).byAnchor.get(owner) ?? []).filter((e) => e.type === "tool.state").length;
  assert.equal(toolStates("u1", events), 2);
  assert.equal(toolStates("u2", events), 0);
  assert.doesNotMatch(sessionHtml(MessageList, events, null), /Interrupted/);
  // A call that starts again under the same id in the next run is a new call and stays there.
  const reused = [
    ...events.slice(0, 7),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "completed" }),
  ];
  assert.equal(toolStates("u1", reused), 1);
  assert.equal(toolStates("u2", reused), 2);
});

test("a message during a run does not interrupt its earlier tool", () => {
  restartEvents();
  const events = [
    nextEvent("input.enqueued", { message_id: "u1", input_id: "i1", text: "q1" }),
    nextEvent("run.started", { input_ids: ["i1"] }, "r1"),
    nextEvent("tool.state", { call_id: "long", name: "run_code", state: "running" }),
    nextEvent("input.enqueued", { message_id: "u2", input_id: "i2", text: "还有一件事" }),
    nextEvent("tool.state", { call_id: "after", name: "run_code", state: "running" }),
  ];
  const calls = getSessionTimelineProjection(events).callRuns;
  assert.equal(calls.get("long"), "r1");
  assert.equal(calls.get("after"), "r1");
  assert.equal(callRunEnded(calls, "long", "r1"), false);
  const html = sessionHtml(MessageList, events, "r1");
  const next = html.indexOf('data-message-id="u2"');
  assert.ok(next > 0);
  assert.ok(/tool-card[^"]*is-running/.test(html.slice(0, next)), "the first block's tool is still running");
});
