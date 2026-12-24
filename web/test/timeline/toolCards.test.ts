import assert from "node:assert/strict";
import { type TestContext, test } from "node:test";
import { findAll, type MountedNode, mountServer, mountWith, stubPage, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();
const { createSignal } = await load("solid-js");
const { ToolActivity } = await load("/src/features/timeline/ToolActivity.tsx");
const { ToolGroup } = await load("/src/features/timeline/ToolGroup.tsx");

const call = (id: string, data: object = {}) => ({
  type: "tool.state",
  data: { call_id: id, name: "read", state: "completed", ...data },
});
const cards = (root: MountedNode) =>
  findAll(root, (node) => node.tag === "details" && String(node.props.class).includes("tool-card"));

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
