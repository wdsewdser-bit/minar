import assert from "node:assert/strict";
import { test } from "node:test";
import { visionNotice } from "../../src/features/attachments/attachments.ts";
import {
  displayTarget,
  family,
  foldProviderModels,
  modelChoices,
  modelLabel,
  modelOptionLabel,
  modelVisionSupport,
  normalizeTarget,
  thinkingChoices,
} from "../../src/features/providers/providerStatus.ts";
import { explainError } from "../../src/lib/errors.ts";
import type { ProviderStatus } from "../../src/rpc/wire.ts";
import type { ModelPoolItem } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { provider } from "../helpers/provider.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { ModelChoice } = await load("/src/features/models/ModelChoice.tsx");

const p: ProviderStatus = {
  provider_id: "claude-bridge",
  kind: "claude-bridge",
  base_url: "cli://claude",
  api_key_env: "",
  available: true,
  reason: "ready",
  checked_at_ms: 0,
  key_set: true,
  models_source: "sdk",
  models: ["claude-fable-5-1", "claude-haiku-5-5", "claude-fable-5-2"],
  models_supplemental: ["claude-fable-5-2"],
};

const agy: ProviderStatus = {
  provider_id: "agy",
  kind: "agy",
  base_url: "cli://agy",
  api_key_env: "",
  models: ["gemini-4-hydrogen-high", "gemini-4-hydrogen-xhigh", "gemini-4-argon-medium"],
  available: true,
  reason: "ready",
  checked_at_ms: 1,
  models_source: "cli",
  key_set: true,
};

test("web folds -high/-low/-medium variants across providers and keeps non-variant names", () => {
  const custom = provider({
    provider_id: "custom",
    models: ["gemini-4-argon-high", "gemini-4-argon-low", "gemini-4-argon-medium", "model-low", "model-xhigh"],
  });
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
      provider_id: "demo",
      model_id: "gpt-6.2-sol",
      alias: "demo/gpt-6.2-sol",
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
  const demo = provider({ provider_id: "demo", models: ["gpt-6.2-sol"] });
  assert.equal(modelLabel("gpt-6.2-sol", pool, "demo", demo), "GPT-6.2 Sol");
  assert.deepEqual(thinkingChoices(demo, "gpt-6.2-sol", pool), ["off", "low", "medium", "high"]);
  assert.equal(modelVisionSupport(demo, "gpt-6.2-sol", pool), false);
  assert.match(
    visionNotice("responses", "gpt-6.2-sol", modelVisionSupport(demo, "gpt-6.2-sol", pool))!,
    /This model cannot see pictures\. Choose one that can, then send again/,
  );

  const html = htmlOf(() =>
    ModelChoice({
      target: { provider_id: "demo", model_id: "gpt-6.2-sol", default_thinking: "medium" },
      providers: [demo],
      pool,
      onChange: () => {},
      onConfigure: () => {},
      onRecheck: async () => {},
    }),
  );
  assert.match(html, /GPT-6.2 Sol/);
});

test("the models of the SDK and the known ones are offered under their own names", () => {
  const id = modelChoices(p).find((x) => x === "claude-fable-5-2")!;
  assert(id);
  const selected = normalizeTarget({ provider_id: p.provider_id, model_id: id, default_thinking: "low" }, p);
  const saved = JSON.parse(JSON.stringify(selected));
  assert.equal(saved.model_id, "claude-fable-5-2");
  assert.match(modelOptionLabel(id, p), /Fable 5.2.* · not in the list, added because it is known to work/);
  assert.doesNotMatch(modelOptionLabel("claude-fable-5-1", p), /not in the list/);
  assert.doesNotMatch(modelOptionLabel(id, { ...p, models_supplemental: [] }), /not in the list/);
  assert.equal(modelChoices({ ...p, models: [...p.models, id] }).filter((x) => x === id).length, 1);
});

test("five levels of thinking are offered when a model names only some", () => {
  const p = provider({
    kind: "anthropic",
    provider_id: "ds",
    thinking_capabilities: { "deepseek-flash": { effort_levels: ["low", "high", "max"] } },
  });
  assert.deepEqual(thinkingChoices(p, "deepseek-flash"), ["off", "low", "medium", "high", "max"]);
});

test("the family and the level give the AGY model", () => {
  assert.deepEqual(modelChoices(agy), ["gemini-4-hydrogen", "gemini-4-argon"]);
  assert.equal(family("gemini-4-hydrogen-medium"), "gemini-4-hydrogen");
  assert.deepEqual(thinkingChoices(agy, "gemini-4-hydrogen"), ["high", "xhigh", "max"]);
  assert.deepEqual(
    normalizeTarget({ provider_id: "agy", model_id: "gemini-4-hydrogen-medium", default_thinking: "medium" }, agy),
    { provider_id: "agy", model_id: "gemini-4-hydrogen", default_thinking: "high" },
  );
});

test("the levels of an API model come from the server, and an error has a short text", () => {
  assert.deepEqual(thinkingChoices(undefined, "deepseek-v4.1-flash"), ["off", "low", "medium", "high", "max"]);
  assert.ok(!explainError("UNSAFE_REWIND_ANCHOR").includes("UNSAFE"));
  assert.match(explainError("API key missing"), /Providers and accounts/);
  assert.match(
    explainError("REWIND_RECOVERED"),
    /The earlier context is restored in a new session of the backend\. You can go on/,
  );
});
