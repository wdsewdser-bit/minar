import assert from "node:assert/strict";
import test from "node:test";
import { visionNotice } from "../../src/features/attachments/attachments.ts";
import {
  displayTarget,
  foldProviderModels,
  modelChoices,
  modelLabel,
  modelVisionSupport,
  normalizeTarget,
  thinkingChoices,
} from "../../src/features/providers/providerStatus.ts";
import type { ProviderStatus } from "../../src/rpc/wire.ts";
import type { ModelPoolItem } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();
const { ModelChoice } = await load("/src/features/models/ModelChoice.tsx");

test("web folds -high/-low/-medium variants across providers and keeps non-variant names", () => {
  const custom: ProviderStatus = {
    provider_id: "custom",
    kind: "responses",
    base_url: "https://example.test/v1",
    api_key_env: "X",
    models: ["gemini-4-argon-high", "gemini-4-argon-low", "gemini-4-argon-medium", "model-low", "model-xhigh"],
    available: true,
    reason: "ready",
    checked_at_ms: 1,
    models_source: "api",
    key_set: true,
  };
  assert.deepEqual(modelChoices(custom), ["gemini-4-argon", "model-low", "model-xhigh"]);
  assert.deepEqual(thinkingChoices(custom, "gemini-4-argon"), ["low", "medium", "high"]);
  assert.deepEqual(
    normalizeTarget({ provider_id: "custom", model_id: "gemini-4-argon-high", default_thinking: "off" }, custom),
    { provider_id: "custom", model_id: "gemini-4-argon", default_thinking: "low" },
  );
  assert.deepEqual(foldProviderModels(["a-low", "a-medium", "a-high"], "chat_completions"), ["a"]);
  const resolved: ProviderStatus = {
    ...custom,
    folded_models: ["gemini-4-argon", "model-low", "model-xhigh"],
    resolved_model_capabilities: {
      "gemini-4-argon": {
        effort_levels: ["low", "high"],
        default_thinking: "high",
        effort_variants: { low: "gemini-4-argon-low", high: "gemini-4-argon-high" },
      },
      "model-low": { effort_levels: ["off"] },
    },
  };
  assert.deepEqual(modelChoices(resolved), resolved.folded_models);
  assert.deepEqual(thinkingChoices(resolved, "gemini-4-argon"), ["low", "high"]);
  assert.equal(
    normalizeTarget({ provider_id: "custom", model_id: "model-low", default_thinking: "off" }, resolved).model_id,
    "model-low",
  );
  assert.deepEqual(
    displayTarget({ provider_id: "custom", model_id: "gemini-4-argon-high", default_thinking: "off" }, resolved),
    { provider_id: "custom", model_id: "gemini-4-argon", default_thinking: "high" },
  );
});

test("web uses server unified pool capabilities for display name, thinking levels, and vision", () => {
  const pool: ModelPoolItem[] = [
    {
      provider_id: "moyuu",
      model_id: "gpt-6.2-sol",
      alias: "moyuu/gpt-6.2-sol",
      display_name: "GPT-6.2 Sol",
      default_thinking: "medium",
      supported_thinking_levels: ["off", "low", "medium", "high"],
      supports_vision: false,
      context_window: 512000,
      max_output_tokens: 32768,
      default_cache_ttl_secs: 600,
      source: "override",
    },
  ];
  const moyuu: ProviderStatus = {
    provider_id: "moyuu",
    kind: "responses",
    base_url: "https://moyuu.cc/v1",
    api_key_env: "HARNESS_KEY_MOYUU",
    models: ["gpt-6.2-sol"],
    available: true,
    reason: "ready",
    checked_at_ms: 1,
    models_source: "api",
    key_set: true,
  };
  assert.equal(modelLabel("gpt-6.2-sol", pool, "moyuu", moyuu), "GPT-6.2 Sol");
  assert.deepEqual(thinkingChoices(moyuu, "gpt-6.2-sol", pool), ["off", "low", "medium", "high"]);
  assert.equal(modelVisionSupport(moyuu, "gpt-6.2-sol", pool), false);
  assert.match(visionNotice("responses", "gpt-6.2-sol", modelVisionSupport(moyuu, "gpt-6.2-sol", pool))!, /不支持看图/);

  const html = htmlOf(() =>
    ModelChoice({
      target: { provider_id: "moyuu", model_id: "gpt-6.2-sol", default_thinking: "medium" },
      providers: [moyuu],
      pool,
      onChange: () => {},
      onConfigure: () => {},
      onRecheck: async () => {},
    }),
  );
  assert.match(html, /GPT-6.2 Sol/);
});
