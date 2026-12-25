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
  type(labelled(root, "搜索模型"), "x-1");
  assert.equal(options(root).length, 11);
  assert.ok(options(root)[2] === eleven, "the row of x-11 is the same one");
  type(labelled(root, "搜索模型"), "no such model");
  assert.equal(options(root).length, 0);
  assert.match(textOf(root), /没有可用模型/);
});

test("the arrow keys and Enter choose a model without leaving the search field", (t) => {
  const chosen: object[] = [];
  const { root } = longList(t, 20, { onModel: (target: object) => chosen.push(target) });
  const search = labelled(root, "搜索模型");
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
  assert.match(textOf(root), /x不可用/);
  assert.equal(options(root)[0].props.disabled, true);
  press(labelled(root, "已启用模型"), "ArrowDown");
  press(labelled(root, "已启用模型"), "Enter");
  assert.deepEqual(chosen, []);
});

test("a provider that works is not called unavailable, whatever text the server sent", (t) => {
  const root = openPanel(t, { providers: [provider({ models: ["x-0"], reason: "HTTP 200" })] });
  assert.equal(labelled(root, "重新检测 x").props.title, "重新检测（当前：可用）");
});

test("a saved thinking level that the model does not offer is named", (t) => {
  const note = (levels: string[], default_thinking: string) =>
    textOf(
      openPanel(t, {
        target: { provider_id: "x", model_id: "x-0", default_thinking },
        pool: [{ provider_id: "x", model_id: "x-0", enabled: true, supported_thinking_levels: levels }],
      }),
    ).match(/当前保存值.*范围内|此模型不支持.*/)?.[0];
  assert.equal(note(["low", "high"], "high"), undefined);
  assert.equal(note(["low", "high"], "medium"), "当前保存值“中”不在此模型支持范围内");
  assert.equal(note(["off"], "off"), "此模型不支持调节思考强度");
  assert.equal(note(["off"], "high"), "此模型不支持调节思考强度（已保存“高”，对此模型不生效）");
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
  assert.deepEqual([high.props.disabled, high.props.title], [true, "未配置"]);
  low.props.onClick();
  button(labelled(root, "会话档位"), "自动").props.onClick();
  assert.deepEqual(chosen, ["low", "auto"]);
});
