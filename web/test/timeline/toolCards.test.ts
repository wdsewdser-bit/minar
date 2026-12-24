import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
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
  assert.doesNotMatch(textOf(second), /完成/);
  setEvents([...history, call("c"), call("b", { duration_ms: 1500 })]);
  assert.ok(cards(root)[1] === second, "the card of the call that went on is the same one");
  assert.match(textOf(second), /完成.*1\.5/);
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
  const [events, setEvents] = createSignal<object[]>([deferred]);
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
  assert.match(textOf(root), /正在加载完整工具输出/);
  setEvents([deferred, call("next")]);
  assert.equal(reads.length, 1, "another event of the turn does not read the same output again");

  reads[0].fail(new Error("offline"));
  await settled();
  assert.match(textOf(root), /完整工具输出尚未加载/);
  click(button(root, "重试"));
  assert.equal(reads.length, 2);
  assert.equal(button(root, "重试"), undefined);

  setEvents([deferred, { ...call("late", { replay_content_deferred: false, output: "line one" }), seq: "7" }]);
  reads[1].done();
  await settled();
  assert.match(textOf(root), /line one/);
  assert.doesNotMatch(textOf(root), /完整工具输出/);
});

test("a prefetch offers to be skipped while it runs, and says when that failed", async (t) => {
  const running = {
    type: "prefetch.progress",
    data: { call_id: "p1", input_id: "i1", state: "running", skippable: true },
  };
  const [events, setEvents] = createSignal<object[]>([running]);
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
  click(button(root, "跳过调查，继续本轮"));
  await settled();
  assert.deepEqual(skipped, ["p1"]);
  assert.match(textOf(root), /跳过失败，请重试/);
  setEvents([running, { type: "prefetch.completed", data: { input_id: "i1", action: "skipped" } }]);
  assert.equal(button(root, "跳过调查，继续本轮"), undefined);
  assert.doesNotMatch(textOf(root), /跳过失败/);
});

const dispatch = (callId: string, data: object = {}) =>
  call(callId, { name: "subagent", state: "running", child_id: "c1", child_session: true, ...data });

test("the row of a subagent shows its name, its last report and its time", (t) => {
  const [events, setEvents] = createSignal<object[]>([dispatch("d1")]);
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
  assert.match(row(), /派发.*worker.*half of the files are done.*已 2 分/s);

  setEvents([dispatch("d1", { state: "completed", summary: "parser is fine", duration_ms: 90_000 })]);
  assert.match(row(), /worker.*parser is fine.*1 分 30 秒/s);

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
