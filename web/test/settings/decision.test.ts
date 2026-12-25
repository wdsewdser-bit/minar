import assert from "node:assert/strict";
import { test } from "node:test";
import {
  changedDecisionLabels,
  createDecisionWarmer,
  DECISION_WARM_INTERVAL_MS,
  decisionNotice,
  decisionPatch,
  prefetchAutoOffNotice,
} from "../../src/features/settings/cards/decision.ts";
import { saveWithSecret } from "../../src/features/settings/settingsSave.ts";
import type { DecisionSettings } from "../../src/rpc/wire.ts";

const base: DecisionSettings = {
  api_key_env: "GEMINI_API_KEY",
  prefetch_backend: "low",
  prefetch_mode: "agent",
  prefetch_subagent_timeout_ms: 30000,
  prefetch_locate: "local",
  prefetch_threshold: 0.5,
  relevance_threshold: 0.5,
  max_files: 4,
  timeout_ms: 2000,
  configured: false,
  reason: "The key is not set up",
};

test("early stop is opt-in and independent of prefetch; unavailable API warns", () => {
  assert.equal(decisionPatch(base).early_stop, false);
  assert.equal(decisionPatch(base).early_stop_threshold, 0.9);
  assert.equal(decisionPatch({ ...base, early_stop_threshold: 0.95 }).early_stop_threshold, 0.95);
  assert.equal(decisionPatch(base).early_stop_timeout_ms, 6000);
  assert.equal(decisionPatch({ ...base, early_stop: true }).early_stop, true);
  assert.match(decisionNotice({ ...base, early_stop: true })!, /not set up/);
});

test("default low backend never warns about an optional missing key", () => assert.equal(decisionNotice(base), null));

test("selected decision backend reports missing, invalid and successful key states", () => {
  assert.match(decisionNotice({ ...base, prefetch_backend: "gemini" })!, /not set up/);
  assert.match(
    decisionNotice({ ...base, prefetch_backend: "gemini", configured: true, reason: "key 无效（401）" })!,
    /401/,
  );
  assert.equal(decisionNotice({ ...base, prefetch_backend: "gemini", configured: true, reason: null }), null);
  assert.match(decisionNotice({ ...base, prefetch_backend: "gemini", reason: "the call timed out" })!, /timed out/);
});

test("composer focus warms the decision backend at most once per throttle window", async () => {
  let calls = 0;
  let clock = 1_000;
  const warm = createDecisionWarmer(
    async () => {
      calls += 1;
    },
    DECISION_WARM_INTERVAL_MS,
    () => clock,
  );
  assert.equal(warm(), true, "first focus warms");
  assert.equal(warm(), false, "immediate refocus is throttled");
  clock += DECISION_WARM_INTERVAL_MS - 1;
  assert.equal(warm(), false, "still inside the window");
  clock += 1;
  assert.equal(warm(), true, "the window reopens after 30s");
  await Promise.resolve();
  assert.equal(calls, 2);
});

test("warm failures are swallowed so focusing never breaks sending", async () => {
  const warm = createDecisionWarmer(
    () => Promise.reject(new Error("offline")),
    30_000,
    () => 0,
  );
  warm();
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.ok(true);
});

test("settings updates persist only allowed fields, never echo keys or status", () => {
  assert.equal(decisionPatch(base).prefetch_next, false);
  assert.equal(decisionPatch(base).prefetch_cost_gate, true);
  assert.equal(decisionPatch({ ...base, prefetch_next: true, prefetch_cost_gate: false }).prefetch_cost_gate, false);
  const p = decisionPatch(base);
  assert.equal(p.api_key_env, "GEMINI_API_KEY");
  assert.equal(p.prefetch_mode, "agent");
  assert.equal(p.prefetch_subagent_timeout_ms, 30000);
  assert.equal(p.prefetch_locate, "local");
  assert.equal("api_key" in p, false);
  assert.equal("configured" in p, false);
  assert.equal("reason" in p, false);
});

test("auto tier is opt-in, persists conservative policy and warns without API", () => {
  assert.equal(decisionPatch(base).auto_tier, false);
  assert.equal(decisionPatch(base).tier_downgrade_confirmations, 2);
  assert.equal(
    decisionPatch({ ...base, auto_tier: true, tier_downgrade_confirmations: 0 }).tier_downgrade_confirmations,
    0,
  );
  assert.match(decisionNotice({ ...base, auto_tier: true })!, /not set up/);
});

test("relative decision defaults are effort, opt-in shadow and asymmetric confidence", () => {
  const p = decisionPatch(base);
  assert.equal(p.auto_tier_mode, "effort");
  assert.equal(p.auto_tier_shadow, false);
  assert.equal(p.tier_upgrade_threshold, 0.6);
  assert.equal(p.tier_downgrade_threshold, 0.85);
  assert.equal(p.tier_slump_protection_turns, 3);
  assert.equal(p.prefetch_auto_off_window, 50);
});

test("prefetch auto-off exposes status notice and persists window setting", () => {
  assert.equal(prefetchAutoOffNotice(base), null);
  const autoOffBase: DecisionSettings = {
    ...base,
    prefetch_auto_off_window: 25,
    prefetch_auto_off: {
      active: true,
      window: 25,
      samples: 5,
      covered: 1,
      redundant: 2,
      miss: 2,
      net: -3,
      at_ms: 1000,
      reason: "近 5 轮预取净收益为负（覆盖 1 / 重复 2 / 未命中 2，净收益 -3），已自动关闭决策 API 分流",
    },
  };
  assert.match(prefetchAutoOffNotice(autoOffBase)!, /近 5 轮预取净收益为负/);
  assert.equal(decisionPatch(autoOffBase).prefetch_auto_off_window, 25);
});

test("the unsaved changes are named after the settings that differ, not after defaults that the server left out", () => {
  const saved = { ...base, early_stop: undefined, prefetch_cost_gate: undefined };
  assert.deepEqual(changedDecisionLabels({ ...saved, early_stop: false, prefetch_cost_gate: true }, saved), []);
  assert.deepEqual(changedDecisionLabels({ ...saved, early_stop: true, max_files: 9, timeout_ms: 1 }, saved), [
    "Go on once after an early stop",
    "Automation",
  ]);
});

test("a key stays after a failed save, goes after a saved one, and a newer edit survives", async () => {
  let field = "retry";
  const update = (fn: (value: string) => string) => {
    field = fn(field);
  };
  await assert.rejects(
    saveWithSecret(
      field,
      async (key) => {
        assert.equal(field, key);
        throw new Error("offline");
      },
      update,
    ),
    /offline/,
  );
  assert.equal(field, "retry");
  await saveWithSecret(
    field,
    async (key) => {
      assert.equal(key, "retry");
      field = "new";
    },
    update,
  );
  assert.equal(field, "new");
  await saveWithSecret(
    field,
    async (key) => {
      assert.equal(key, "new");
    },
    update,
  );
  assert.equal(field, "");
});
