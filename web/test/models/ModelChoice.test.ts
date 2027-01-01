import assert from "node:assert/strict";
import { test } from "node:test";
import {
  click,
  findAll,
  labelled,
  type MountedNode,
  mountServer,
  mountWith,
  stubPage,
  textOf,
} from "../helpers/mountNodes.ts";
import { provider } from "../helpers/provider.ts";

const { load, nodes } = await mountServer();
const { ModelChoice } = await load("/src/features/models/ModelChoice.tsx");

const options = (root: MountedNode) => findAll(root, (node) => node.props.role === "option");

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
  click(labelled(root, "Model"));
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
    "Opus 4.6 (claude-opus-4-6) · the saved choice",
    "Fable 5.2 (claude-fable-5-2) · not in the list, added because it is known to work",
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
  assert.deepEqual(texts, ["c · the saved choice", "a"]);
});

test("only a primary tier picker offers verified Persistent", (t) => {
  stubPage(t);
  const model = "gpt-6.3-astra";
  for (const [allowed, modern] of [
    [false, true],
    [true, false],
    [true, true],
  ]) {
    const p = provider({
      provider_id: "chatgpt",
      kind: "chatgpt",
      available: true,
      models: [model],
      thinking_capabilities: {
        [model]: {
          effort_levels: ["medium", "max"],
          native_persistent: true,
          ...(modern ? { native_persistent_tier: true } : {}),
        },
      },
    });
    const mounted = mountWith(nodes, ModelChoice, {
      target: { provider_id: "chatgpt", model_id: model, default_thinking: "medium" },
      providers: [p],
      allowPersistentTier: allowed,
      onChange() {},
      onConfigure() {},
      onRecheck: async () => {},
    });
    t.after(mounted.dispose);
    click(labelled(mounted.root, "Thinking effort"));
    assert.equal(
      options(mounted.root)
        .map(textOf)
        .some((s) => s.includes("Persistent")),
      allowed && modern,
    );
  }
});
