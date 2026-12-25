import assert from "node:assert/strict";
import { test } from "node:test";
import {
  button,
  findAll,
  labelled,
  type MountedNode,
  mountServer,
  mountWith,
  stubPage,
  textOf,
  type,
} from "../helpers/mountNodes.ts";
import { provider } from "../helpers/provider.ts";

const { load, nodes } = await mountServer();
const { ModelThinkingPanel } = await load("/src/features/models/ModelThinkingPanel.tsx");

const options = (root: MountedNode) => findAll(root, (node) => node.props.role === "option");
const press = (node: MountedNode, key: string) => node.props.onKeyDown({ key, preventDefault() {} });

/** The panel of the composer with one provider, no tiers and what the test sets. */
function openPanel(t: Parameters<typeof stubPage>[0], props: object) {
  stubPage(t);
  const { root, dispose } = mountWith(nodes, ModelThinkingPanel, {
    target: { provider_id: "x", model_id: "x-0", default_thinking: "off" },
    providers: [provider({ models: ["x-0"] })],
    tiers: [],
    tierReady: () => true,
    ...props,
  });
  t.after(dispose);
  return root;
}

/** The panel with models "x-0", "x-1" and so on, and how often one of them was read. */
function longList(t: Parameters<typeof stubPage>[0], count: number, props: object = {}) {
  const models = Array.from({ length: count }, (_, i) => `x-${i}`);
  let reads = 0;
  const pool = models.map((model_id) => ({
    provider_id: "x",
    model_id,
    get enabled() {
      reads++;
      return true;
    },
  }));
  return { root: openPanel(t, { providers: [provider({ models })], pool, ...props }), reads: () => reads };
}

test("moving over the model list marks the row without reading all models again", (t) => {
  const { root, reads } = longList(t, 20);
  const [first, second] = options(root);
  const before = reads();
  first.props.onMouseEnter();
  second.props.onMouseEnter();
  assert.deepEqual(
    [first, second].map((row) => / active$/.test(row.props.class)),
    [false, true],
  );
  assert.equal(reads(), before);
});

test("a search in the model list keeps the rows that still match", (t) => {
  const { root } = longList(t, 20);
  const eleven = options(root)[11];
  type(labelled(root, "Search models"), "x-1");
  assert.equal(options(root).length, 11);
  assert.ok(options(root)[2] === eleven, "the row of x-11 is the same one");
  type(labelled(root, "Search models"), "no such model");
  assert.equal(options(root).length, 0);
  assert.match(textOf(root), /No models are available\. /);
});

test("the arrow keys and Enter choose a model without leaving the search field", (t) => {
  const chosen: object[] = [];
  const { root } = longList(t, 20, { onModel: (target: object) => chosen.push(target) });
  const search = labelled(root, "Search models");
  press(search, "Enter");
  assert.deepEqual(chosen, [], "nothing is marked yet");
  type(search, "x-1");
  press(search, "ArrowUp");
  press(search, "Enter");
  press(search, "ArrowDown");
  press(search, "Enter");
  assert.deepEqual(chosen, [
    { provider_id: "x", model_id: "x-19", default_thinking: "off" },
    { provider_id: "x", model_id: "x-1", default_thinking: "off" },
  ]);
});

test("the models of a provider that cannot be used stay in the list, but cannot be chosen", (t) => {
  const chosen: object[] = [];
  const root = openPanel(t, {
    providers: [provider({ models: ["x-0"], available: false, reason: "HTTP 401" })],
    onModel: (target: object) => chosen.push(target),
  });
  assert.match(textOf(root), /xnot available/);
  assert.equal(options(root)[0].props.disabled, true);
  press(labelled(root, "Enabled models"), "ArrowDown");
  press(labelled(root, "Enabled models"), "Enter");
  assert.deepEqual(chosen, []);
});

test("a provider that works is not called unavailable, whatever text the server sent", (t) => {
  const root = openPanel(t, { providers: [provider({ models: ["x-0"], reason: "HTTP 200" })] });
  assert.equal(labelled(root, "Check x again").props.title, "Check again (now: HTTP 200)");
});

test("a saved thinking level that the model does not offer is named", (t) => {
  const note = (levels: string[], default_thinking: string) =>
    textOf(
      openPanel(t, {
        target: { provider_id: "x", model_id: "x-0", default_thinking },
        pool: [{ provider_id: "x", model_id: "x-0", enabled: true, supported_thinking_levels: levels }],
      }),
    ).match(/This model does not support the saved effort “.*?”|The effort of this model cannot be changed.*/)?.[0];
  assert.equal(note(["low", "high"], "high"), undefined);
  assert.equal(note(["low", "high"], "medium"), "This model does not support the saved effort “Medium”");
  assert.equal(note(["off"], "off"), "The effort of this model cannot be changed");
  assert.equal(
    note(["off"], "high"),
    "The effort of this model cannot be changed (saved: “High”, it has no effect here)",
  );
});

test("a tier can be chosen once a model is bound to it", (t) => {
  const chosen: string[] = [];
  const root = openPanel(t, {
    tiers: [
      { tier: "low", primary: { model_id: "small" } },
      { tier: "high", primary: { model_id: "" } },
    ],
    tierReady: (tier: string) => tier === "low",
    tierValue: "low",
    tierAutoEnabled: true,
    onTier: (tier: string) => chosen.push(tier),
  });
  const [low, high] = [button(root, "low"), button(root, "high")];
  assert.deepEqual([low.props.disabled, low.props.title], [false, "small"]);
  assert.deepEqual([high.props.disabled, high.props.title], [true, "Not set up"]);
  low.props.onClick();
  button(labelled(root, "Tier for this session"), "Automatic").props.onClick();
  assert.deepEqual(chosen, ["low", "auto"]);
});
