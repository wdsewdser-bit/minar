import assert from "node:assert/strict";
import { test } from "node:test";
import { cacheCountdown } from "../../src/features/usage/promptCache.ts";
import { formatQuotaPool } from "../../src/features/usage/quota.ts";
import { currentQuotaBuckets } from "../../src/state/selectors.ts";
import type { UsageResult } from "../../src/types.ts";

test("the quota of another provider is not taken for the AGY one", () => {
  const usage = {
    quota_buckets: [
      { quota_bucket_id: "agy:gemini", provider_id: "agy", label: "AGY", windows: [] },
      { quota_bucket_id: "claude:weekly", provider_id: "claude-bridge", label: "Claude", windows: [] },
    ],
    current_provider: {
      provider_id: "claude-bridge",
      provider_class: "claude-bridge",
      quota_bucket_ids: ["claude:weekly"],
      cache_only: false,
      selection_status: "valid",
    },
    cache_ttl_remaining_ms: null,
  } as UsageResult;
  assert.deepEqual(
    currentQuotaBuckets(usage).map((b) => b.quota_bucket_id),
    ["claude:weekly"],
  );
  usage.current_provider = {
    provider_id: "api",
    provider_class: "custom_api",
    quota_bucket_ids: [],
    cache_only: true,
    selection_status: "valid",
  };
  assert.deepEqual(currentQuotaBuckets(usage), []);
});

test("an unavailable quota gives its reason, and an unknown cache is not 00:00", () => {
  assert.match(cacheCountdown(null), /Not available: the cache has not been used yet/);
  assert.equal(cacheCountdown(0), "Cache expired");
  assert.equal(cacheCountdown(61000), "01:01");
  const qb = {
    quota_bucket_id: "agy:gemini",
    provider_id: "agy",
    label: "AGY Gemini",
    windows: [],
    unavailable_reason: "额度查询超时",
  };
  assert.equal(formatQuotaPool(qb), "The quota is not known (you can still chat): 额度查询超时");
});
