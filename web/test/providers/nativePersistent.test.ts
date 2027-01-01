import assert from "node:assert/strict";
import test from "node:test";
import {
  normalizeTarget,
  sessionThinkingChoices,
  thinkingChoices,
  tierThinkingChoices,
} from "../../src/features/providers/providerStatus.ts";
import type { ProviderStatus } from "../../src/rpc/wire.ts";
import { provider } from "../helpers/provider.ts";

const model = "gpt-6.3-astra";
const base = {
  provider_id: "chatgpt",
  kind: "chatgpt",
  available: true,
  models: [model],
  thinking_capabilities: {
    [model]: { effort_levels: ["low", "medium", "high", "xhigh", "max"], native_persistent: true },
  },
} satisfies Partial<ProviderStatus>;
const levels = (p: Partial<ProviderStatus>, target = model) => sessionThinkingChoices(provider(p), target);

test("native Persistent is added alongside Max only on the verified subscription model", () => {
  assert.deepEqual(levels(base), ["low", "medium", "high", "xhigh", "max", "persistent"]);
  assert.equal(thinkingChoices(provider(base), model).at(-1), "max");
  for (const p of [
    { ...base, available: false },
    { ...base, provider_id: "relay" },
    { ...base, kind: "responses" },
    { ...base, thinking_capabilities: { [model]: { effort_levels: ["max", "persistent"] } } },
  ] as Partial<ProviderStatus>[])
    assert.ok(!levels(p).includes("persistent"));
  assert.ok(!levels(base, "gpt-6.2-astra").includes("persistent"));
});

test("explicit tier primary normalization keeps Persistent only on verified native Astra", () => {
  const target = { provider_id: "chatgpt", model_id: model, default_thinking: "persistent" as const };
  const modern = {
    ...base,
    thinking_capabilities: {
      [model]: { ...base.thinking_capabilities[model], native_persistent_tier: true },
    },
  };
  assert.equal(normalizeTarget(target, provider(modern), undefined, true).default_thinking, "persistent");
  assert.notEqual(normalizeTarget(target, provider(base), undefined, true).default_thinking, "persistent");
  assert.ok(sessionThinkingChoices(provider(base), model).includes("persistent"));
  assert.ok(!tierThinkingChoices(provider(base), model).includes("persistent"));
  assert.ok(tierThinkingChoices(provider(modern), model).includes("persistent"));
  assert.notEqual(normalizeTarget(target, provider(base)).default_thinking, "persistent");
  assert.notEqual(
    normalizeTarget(target, provider({ ...base, available: false }), undefined, true).default_thinking,
    "persistent",
  );
});

test("explicit Responses Astra Persistent is enabled only with the new adapter capability", () => {
  const relay = {
    ...base,
    provider_id: "relay",
    kind: "responses",
    thinking_capabilities: {
      [model]: { effort_levels: ["medium", "max"], responses_persistent: true },
    },
  } satisfies Partial<ProviderStatus>;
  assert.deepEqual(levels(relay), ["medium", "max", "persistent"]);
  assert.ok(tierThinkingChoices(provider(relay), model).includes("persistent"));
  assert.ok(!thinkingChoices(provider(relay), model).includes("persistent"));
  assert.ok(!levels({ ...relay, available: false }).includes("persistent"));
  assert.ok(!levels({ ...relay, kind: "chat" }).includes("persistent"));
  assert.ok(!levels(relay, "gpt-6.2-astra").includes("persistent"));
});
