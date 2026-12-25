import assert from "node:assert/strict";
import test from "node:test";
import { sessionThinkingChoices, thinkingChoices } from "../../src/features/providers/providerStatus.ts";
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
