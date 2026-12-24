import assert from "node:assert/strict";
import { test } from "node:test";
import { click, findAll, labelled, type MountedNode, mountServer, mountWith, stubPage, textOf } from "./mountNodes.ts";

const { load, nodes } = await mountServer();
const { Select } = await load("/src/ui.tsx");
const { ModelChoice } = await load("/src/ModelChoice.tsx");

const options = (root: MountedNode) => findAll(root, (node) => node.props.role === "option");
const provider = (fields: object) => ({
  provider_id: "x",
  kind: "chat_completions",
  base_url: "",
  api_key_env: "K",
  available: true,
  reason: "ready",
  checked_at_ms: 1,
  key_set: true,
  models_source: "api",
  models: [],
  ...fields,
});

test("a select has its options only while it is open", (t) => {
  stubPage(t);
  const chosen: string[] = [];
  const { root, dispose } = mountWith(nodes, Select, {
    value: "a",
    ariaLabel: "Letter",
    options: [
      { value: "a", label: "A" },
      { value: "b", label: "B", hint: "second" },
    ],
    onChange: (value: string) => chosen.push(value),
  });
  t.after(dispose);
  const trigger = labelled(root, "Letter");
  assert.equal(options(root).length, 0);
  click(trigger);
  assert.deepEqual(options(root).map(textOf), ["A", "Bsecond"]);
  assert.deepEqual(
    options(root).map((option) => option.props["aria-selected"]),
    [true, false],
  );
  click(options(root)[1]);
  assert.deepEqual([chosen, options(root).length, trigger.props["aria-expanded"]], [["b"], 0, false]);
});

/** Opens the model list of a picker and returns the texts of its options. */
function modelList(t: Parameters<typeof stubPage>[0], props: object) {
  stubPage(t);
  const { root, dispose } = mountWith(nodes, ModelChoice, {
    onChange() {},
    onConfigure() {},
    onRecheck: async () => {},
    ...props,
  });
  t.after(dispose);
  click(labelled(root, "模型"));
  return options(root).map(textOf);
}

test("the model list names models known without discovery, and keeps an old saved one", (t) => {
  const texts = modelList(t, {
    target: { provider_id: "x", model_id: "claude-opus-4-6", default_thinking: "high" },
    providers: [
      provider({
        kind: "claude-bridge",
        models: ["claude-fable-5-1", "claude-fable-5-2", "claude-opus-4-6", "claude-opus-5-5", "custom-version"],
        models_supplemental: ["claude-fable-5-2"],
      }),
    ],
  });
  assert.deepEqual(texts, [
    "Opus 4.6 (claude-opus-4-6) · 当前保存值",
    "Fable 5.2 (claude-fable-5-2) · 列表未收录，按已知可用加入",
    "Opus 5.5 (claude-opus-5-5)",
    "custom-version",
  ]);
});

test("the model list shows the enabled models of the pool and marks a saved one outside it", (t) => {
  const texts = modelList(t, {
    target: { provider_id: "x", model_id: "c", default_thinking: "off" },
    providers: [provider({ models: ["a", "b", "c"] })],
    pool: [
      { provider_id: "x", model_id: "a", enabled: true },
      { provider_id: "x", model_id: "b", enabled: false },
    ],
  });
  assert.deepEqual(texts, ["c · 当前保存值", "a"]);
});
