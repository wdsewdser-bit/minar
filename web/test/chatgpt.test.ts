import assert from "node:assert/strict";
import test from "node:test";
import { chatGptAuthorizationUrl } from "../src/chatgptCore.ts";
import { normalizeTarget, type ProviderStatus, thinkingChoices } from "../src/providerCore.ts";
import { currentQuotaBuckets } from "../src/stateCore.ts";
import type { QuotaWindow, UsageResult } from "../src/types.ts";
import { worstQuotaPercent } from "../src/uiCore.ts";
import { quotaWindowLabel } from "../src/usageCore.ts";

test("ChatGPT authorization opens only the audited HTTPS issuer, without credentials", () => {
  assert.equal(chatGptAuthorizationUrl("https://auth.openai.com/codex/device"), "https://auth.openai.com/codex/device");
  for (const url of [
    "javascript:alert(1)",
    "http://auth.openai.com",
    "https://evil.test",
    "https://user:secret@auth.openai.com",
    undefined,
  ])
    assert.throws(() => chatGptAuthorizationUrl(url));
});
test("quota labels use actual duration, including free 30-day and nonstandard windows", () => {
  const window = (minutes: number): QuotaWindow => ({
    id: "dynamic",
    window_minutes: minutes,
    source: "chatgpt",
    observed_at_ms: 1,
  });
  assert.equal(quotaWindowLabel(window(300)), "5 小时");
  assert.equal(quotaWindowLabel(window(10080)), "7 天");
  assert.equal(quotaWindowLabel(window(43200)), "30 天");
  assert.equal(quotaWindowLabel(window(90)), "90 分钟");
  assert.equal(quotaWindowLabel({ ...window(0), id: "unknown" }), "unknown");
});
test("resident quota indicator considers every returned window and does not add them", () => {
  assert.equal(
    worstQuotaPercent([{ windows: [{ used_percent: 1 }, { used_percent: 92 }] }, { windows: [{ used_percent: 30 }] }]),
    92,
  );
  assert.equal(worstQuotaPercent([{ windows: [] }, { windows: [{ used_percent: NaN }] }]), null);
});
test("ChatGPT settings expose only model-advertised efforts and normalize unsupported off", () => {
  const provider = {
    kind: "chatgpt",
    thinking_capabilities: { synthetic: { effort_levels: ["low", "medium", "high", "max"] } },
  } as unknown as ProviderStatus;
  assert.deepEqual(thinkingChoices(provider, "synthetic"), ["low", "medium", "high", "max"]);
  assert.equal(
    normalizeTarget({ provider_id: "chatgpt", model_id: "synthetic", default_thinking: "off" }, provider)
      .default_thinking,
    "low",
  );
});
test("max follows the existing high-effort picker rules", () => {
  const claude = { kind: "claude-bridge", models: [] } as unknown as ProviderStatus;
  const gpt = { kind: "responses", models: [] } as unknown as ProviderStatus;
  assert.deepEqual(thinkingChoices(claude, "claude-opus-5-5").slice(-2), ["xhigh", "max"]);
  assert.deepEqual(thinkingChoices(gpt, "gpt-6-sol").slice(-2), ["xhigh", "max"]);
  assert.ok(!thinkingChoices(claude, "claude-haiku-5-5").includes("max"));
  const limited = {
    ...gpt,
    resolved_model_capabilities: { older: { effort_levels: ["medium", "xhigh"], default_thinking: "medium" } },
  } as ProviderStatus;
  assert.deepEqual(thinkingChoices(limited, "older"), ["medium", "xhigh", "max"]);
  assert.equal(
    normalizeTarget({ provider_id: "gpt", model_id: "older", default_thinking: "max" }, limited).default_thinking,
    "max",
  );
});
test("ui2 current-provider selection uses the single GPT bucket and keeps arbitrary windows", () => {
  const window = {
    id: "43200m",
    window_minutes: 43200,
    used_percent: 1,
    reset_at_ms: 1900000000000,
    observed_at_ms: 1,
    source: "chatgpt:/wham/usage",
  };
  const usage = {
    current_provider: {
      provider_id: "chatgpt",
      provider_class: "gpt",
      quota_bucket_ids: ["gpt:subscription"],
      cache_only: false,
      selection_status: "valid",
    },
    quota_buckets: [
      { quota_bucket_id: "claude:weekly", provider_id: "claude-bridge", label: "Claude", windows: [] },
      {
        quota_bucket_id: "gpt:subscription",
        provider_id: "chatgpt",
        provider_class: "gpt",
        label: "GPT",
        windows: [window],
        five_hour: { used_percent: null, reset_at_ms: null, observed_at_ms: null },
        weekly: { used_percent: null, reset_at_ms: null, observed_at_ms: null },
      },
    ],
  } as UsageResult;
  const buckets = currentQuotaBuckets(usage);
  assert.equal(buckets.length, 1);
  assert.equal(buckets[0].quota_bucket_id, "gpt:subscription");
  assert.equal(quotaWindowLabel(buckets[0].windows[0]), "30 天");
  assert.equal(buckets[0].five_hour?.used_percent, null);
});
