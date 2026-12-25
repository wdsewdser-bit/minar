import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "solid-js/web";
import { quotaWindowLabel, worstQuotaPercent } from "../../src/features/usage/quota.ts";
import { visibleText } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const WARM_CACHE = { status: "warm", remainingMs: 1000, detailLabel: "00:01", shortLabel: "00:01", tone: "ok" };

const { load } = await ssrServer();

const { QuotaIndicator } = await load("/src/features/usage/QuotaIndicator.tsx");

const { QuotaDetails } = await load("/src/features/usage/QuotaDetails.tsx");

test("the quota of the current provider is shown, and only the cache for a custom one", () => {
  const buckets = {
    "agy:gemini": { quota_bucket_id: "agy:gemini", label: "AGY Gemini", windows: [{ id: "w", used_percent: 99 }] },
    "claude:weekly": {
      quota_bucket_id: "claude:weekly",
      label: "Claude",
      windows: [
        { id: "five_hour", used_percent: 35 },
        { id: "seven_day", used_percent: 12 },
      ],
    },
  };
  const base = { order: ["agy:gemini", "claude:weekly"], buckets, cacheState: WARM_CACHE, connection: "connected" };
  const claude = visibleText(
    renderToString(() =>
      QuotaIndicator({
        ...base,
        current: {
          provider_id: "claude-bridge",
          provider_class: "claude-bridge",
          quota_bucket_ids: ["claude:weekly"],
          cache_only: false,
          selection_status: "valid",
        },
      }),
    ),
  );
  assert.match(claude, /Claude/);
  assert.match(claude, /35%/);
  assert(!claude.includes("99%"));
  const custom = visibleText(
    renderToString(() =>
      QuotaIndicator({
        ...base,
        current: {
          provider_id: "x",
          provider_class: "custom_api",
          quota_bucket_ids: [],
          cache_only: true,
          selection_status: "valid",
        },
      }),
    ),
  );
  assert(!/\d+%/.test(custom));
  assert.match(custom, /Cache/);
  const details = visibleText(
    renderToString(() =>
      QuotaDetails({
        ...base,
        current: {
          provider_id: "x",
          provider_class: "custom_api",
          quota_bucket_ids: [],
          cache_only: true,
          selection_status: "valid",
        },
      }),
    ),
  );
  assert.match(details, / has no subscription quota, so only the cache is shown/);
  assert.match(details, /Show every quota/);
  assert.equal(quotaWindowLabel({ id: "five_hour" } as never), "5 hours");
  // Only the AGY reading can be probed on demand.
  const withRefresh = (provider: string, bucket: string, refreshing = false) =>
    visibleText(
      renderToString(() =>
        QuotaDetails({
          ...base,
          refreshing,
          onRefresh() {},
          current: {
            provider_id: provider,
            provider_class: provider,
            quota_bucket_ids: [bucket],
            cache_only: false,
            selection_status: "valid",
          },
        }),
      ),
    );
  assert.match(withRefresh("agy", "agy:gemini"), /Refresh the quota/);
  assert.match(withRefresh("agy", "agy:gemini", true), /Reading…/);
  assert.doesNotMatch(withRefresh("claude-bridge", "claude:weekly"), /Refresh the quota/);
});

test("the fullest pool is shown, never a sum, and unknown stays unknown", () => {
  assert.equal(
    worstQuotaPercent([{ windows: [{ used_percent: 40 }] }, { windows: [{ used_percent: 75 }] }, undefined]),
    75,
  );
  assert.equal(worstQuotaPercent([{ windows: [] }, undefined]), null);
});
