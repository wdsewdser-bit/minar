import assert from "node:assert/strict";
import test from "node:test";
import { restoreThinking } from "../../src/features/providers/providerStatus.ts";
import type { ProviderStatus } from "../../src/rpc/wire.ts";

const provider = {
  kind: "chatgpt",
  thinking_capabilities: { synthetic: { effort_levels: ["low", "medium", "high", "max"] } },
} as unknown as ProviderStatus;
const t = { provider_id: "chatgpt", model_id: "synthetic", default_thinking: "max" } as const;
test("switching back to a model restores the level last used on it", () => {
  assert.equal(restoreThinking({ ...t }, "medium", provider).default_thinking, "medium");
});
test("a remembered level the model cannot run keeps the normalized level", () => {
  assert.equal(restoreThinking({ ...t }, "persistent", provider).default_thinking, "max");
  assert.equal(restoreThinking({ ...t }, undefined, provider).default_thinking, "max");
});
