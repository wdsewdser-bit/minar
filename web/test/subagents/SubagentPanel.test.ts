import assert from "node:assert/strict";
import { test } from "node:test";
import type { DurableEvent } from "../../src/types.ts";
import { event } from "../helpers/events.ts";
import { button, click, findAll, mountServer, mountWith, stubPage, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { SubagentDetail } = await load("/src/features/subagents/SubagentDetail.tsx");
const { SubagentList } = await load("/src/features/subagents/SubagentList.tsx");
const { applyChildMessageContent } = await load("/src/features/subagents/childView.ts");

let seq = 0;
const childEvent = (type: string, data: object) =>
  event(++seq, type, data as Record<string, unknown>, { stream_id: "child" });
/** The detail of a child session with these events. */
const detail = (events: DurableEvent[], props: object = {}) => ({
  view: { id: "child", loading: false, events },
  tab: "log",
  now: 0,
  onTab() {},
  onScroll() {},
  showLatest: false,
  onLatest() {},
  footer: () => null,
  ...props,
});

const settle = () => new Promise<void>((resolve) => setImmediate(resolve));

test("a list that could not be loaded names the children it is missing and can be retried", (t) => {
  stubPage(t);
  let retries = 0;
  const { root, dispose } = mountWith(nodes, SubagentList, {
    sessionId: "parent",
    items: [],
    loading: false,
    error: "timeout",
    serverTotal: 2,
    now: 0,
    doneOpen: null,
    onDoneToggle() {},
    onOpen() {},
    onRetry: () => retries++,
    memory: { sessionId: "", scrollTop: 0 },
  });
  t.after(dispose);
  const text = textOf(root);
  assert.match(text, /The list could not be loaded: timeout/);
  assert.match(text, /The server knows 2 subagents, but only 0 arrived here\. Press “Refresh”\./);
  assert.doesNotMatch(text, /This session has not used any subagents yet/);
  click(button(root, "Try again"));
  assert.equal(retries, 1);
});

test("a full text that could not be loaded keeps the preview and can be retried", async (t) => {
  stubPage(t);
  const [events, setEvents] = createSignal([
    childEvent("message.finalized", {
      message_id: "m1",
      role: "assistant",
      text: "REPORT-PREVIEW",
      content_deferred: true,
    }),
  ]);
  const asked: string[][] = [];
  const { root, dispose } = mountWith(nodes, SubagentDetail, {
    ...detail([]),
    get view() {
      return { id: "child", loading: false, events: events() };
    },
    readMessage: async (...ids: string[]) => {
      if (asked.push(ids) === 1) throw new Error("timeout");
      setEvents((prev: DurableEvent[]) => applyChildMessageContent(prev, "m1", "REPORT-PREVIEW and the conclusion"));
    },
  });
  t.after(dispose);
  const alerts = () => findAll(root, (node) => node.props.role === "alert").map(textOf);

  click(button(root, "Load the full text"));
  await settle();
  assert.match(alerts().join(), /The text could not be loaded: .*timeout/);
  assert.match(textOf(root), /REPORT-PREVIEW/);
  click(button(root, "Try to load the full text again"));
  await settle();
  assert.match(textOf(root), /and the conclusion/);
  assert.deepEqual(alerts(), []);
  assert.equal(button(root, "Load the full text"), undefined);
  assert.deepEqual(asked, [
    ["child", "m1"],
    ["child", "m1"],
  ]);
});

test("the open task of a subagent that has ended leads to its ledger", (t) => {
  const { document } = stubPage(t);
  const focused: string[] = [];
  Object.assign(document, { getElementById: (id: string) => ({ focus: () => focused.push(id) }) });
  const note = {
    task_id: "job",
    title: "Port the parser",
    status: "in_progress",
    text: "half done",
    next_step: "tests",
  };
  const tabs: string[] = [];
  const events = [
    childEvent("note.recorded", { task_key: "job", status: "in_progress", content: JSON.stringify(note) }),
    childEvent("run.finished", { status: "interrupted" }),
  ];
  const { root, dispose } = mountWith(
    nodes,
    SubagentDetail,
    detail(events, { onTab: (tab: string) => tabs.push(tab) }),
  );
  t.after(dispose);
  click(button(root, "In progress · Port the parser — next: tests"));
  assert.deepEqual(tabs, ["ledger"]);
  const tab = findAll(root, (node) => node.props.role === "tab").find((node) => /Ledger 1/.test(textOf(node)));
  assert.deepEqual(focused, [tab?.props.id]);
});

test("the work of an earlier round is built when somebody opens it", (t) => {
  stubPage(t);
  Object.assign(globalThis, {
    ResizeObserver: class {
      observe() {}
      disconnect() {}
    },
  });
  t.after(() => Reflect.deleteProperty(globalThis, "ResizeObserver"));
  const events = [
    childEvent("message.finalized", { role: "user", text: "first task" }),
    childEvent("tool.state", { call_id: "c1", name: "run_code", state: "completed" }),
    childEvent("message.finalized", { role: "assistant", text: "first conclusion" }),
    childEvent("run.finished", { status: "succeeded" }),
    childEvent("message.finalized", { role: "user", text: "second task" }),
  ];
  const { root, dispose } = mountWith(nodes, SubagentDetail, detail(events));
  t.after(dispose);
  const earlier = findAll(root, (node) => /cs-earlier/.test(node.props.class ?? ""))[0];
  assert.match(textOf(earlier), /Turn 1.*1 tool call/);
  assert.doesNotMatch(textOf(earlier), /first conclusion/);
  earlier.props.onToggle({ currentTarget: { open: true } });
  assert.match(textOf(earlier), /first task.*first conclusion/s);
  earlier.props.onToggle({ currentTarget: { open: false } });
  assert.doesNotMatch(textOf(earlier), /first conclusion/);
});

test("subagent list and detail show thinking effort independently of model tier", (t) => {
  stubPage(t);
  const item = {
    child_id: "child",
    child_session: true,
    state: "running",
    tier: "med",
    model: "claude-opus-5-6",
    thinking: "high",
  };
  const { root: list, dispose: disposeList } = mountWith(nodes, SubagentList, {
    sessionId: "parent",
    items: [item],
    loading: false,
    serverTotal: 1,
    now: 0,
    doneOpen: null,
    onDoneToggle() {},
    onOpen() {},
    memory: { sessionId: "", scrollTop: 0 },
  });
  t.after(disposeList);
  assert.match(textOf(list), /med.*claude-opus-5-6.*Thinking effort: High/);
  const { root, dispose } = mountWith(
    nodes,
    SubagentDetail,
    detail(
      [
        childEvent("run.started", { model: "claude-opus-5-6", tier: "med", thinking: "medium" }),
        childEvent("message.finalized", { role: "assistant", actual_model: "claude-opus-5-6", text: "Working" }),
      ],
      { item },
    ),
  );
  t.after(dispose);
  assert.match(textOf(root), /claude-opus-5-6.*Thinking effort: High/);
});
