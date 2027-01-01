import assert from "node:assert/strict";
import test from "node:test";
import { renderToString } from "solid-js/web";
import {
  lifetimeCostText,
  lifetimeCounterText,
  lifetimeShortLabel,
  parseLifetimeUsage,
} from "../../src/features/usage/lifetimeUsage.ts";
import type { LifetimeUsage } from "../../src/types.ts";
import { ssrServer } from "../helpers/viteServer.ts";

function fixture(): LifetimeUsage {
  const row = (tokens: number | null, reported_attempts: number) => ({ tokens, reported_attempts });
  return {
    version: 1,
    session_id: "a",
    scope: "session_and_descendants",
    coverage: { total: 3, complete: 2, partial: 1, unknown: 0 },
    totals: {
      total_tokens: row(12500, 2),
      input_uncached: row(1000, 3),
      cache_read: row(10000, 3),
      cache_write: row(1000, 2),
      output: row(500, 3),
      reasoning: row(100, 2),
      cache_write_5m: row(null, 0),
      cache_write_1h: row(null, 0),
      cache_write_30m: row(null, 0),
      cache_write_12h: row(null, 0),
    },
    cost: { usd: 1.25, reported_attempts: 2, stored_attempts: 0, estimated_attempts: 2, inferred_attempts: 1 },
    cost_basis: "stored_or_local_api_equivalent_not_invoice",
    by_model: [],
  };
}

test("lifetime usage accepts only the current session and known contract", () => {
  const u = fixture();
  assert.deepEqual(parseLifetimeUsage(u, "a"), u);
  assert.equal(parseLifetimeUsage(u, "b"), null);
  assert.equal(parseLifetimeUsage({ ...u, version: 2 }, "a"), null);
  assert.equal(parseLifetimeUsage({ ...u, totals: {} }, "a"), null);
  assert.equal(parseLifetimeUsage({ ...u, by_model: [null] }, "a"), null);
});
test("missing writes and costs are not shown as zero; partial receipts show lower bounds", () => {
  const u = fixture();
  assert.equal(lifetimeCounterText({ tokens: null, reported_attempts: 0 }, 3), "Unknown");
  assert.equal(lifetimeCounterText({ tokens: 0, reported_attempts: 3 }, 3), "0");
  assert.equal(lifetimeCounterText(u.totals.total_tokens, 3), "≥12,500");
  assert.equal(lifetimeCostText(u), "≥$1.25");
  assert.equal(lifetimeShortLabel(u), "Session total ≥12.5k · ≥$1.25");
  assert.equal(lifetimeCostText({ ...u, cost: { ...u.cost, usd: null } }), "Unknown");
});

const { load } = await ssrServer();
const { SessionLifetimeUsage } = await load("/src/features/usage/SessionLifetimeUsage.tsx");
test("inspector displays all requested token categories plus cost", () => {
  const html = renderToString(() => SessionLifetimeUsage({ usage: fixture(), onRefresh: () => {} }));
  for (const label of [
    "Session usage, including subagents",
    "Total tokens",
    "Uncached input",
    "Cache read tokens",
    "Cache write tokens",
    "Output tokens",
    "API-equivalent cost",
  ]) {
    assert.ok(html.includes(label), label);
  }
  assert.ok(html.includes("12,500"));
  assert.ok(html.includes("$1.25"));
  assert.ok(html.includes("not the subscription debit"));
});
