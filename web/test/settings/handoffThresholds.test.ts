import assert from "node:assert/strict";
import { test } from "node:test";
import { applyPreset, effectiveHandoffPercent, validateHandoffThresholds } from "../../src/state/features.ts";
import { mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";

const { load, nodes } = await mountServer();

const { FeaturesSection } = await load("/src/features/settings/sections/FeaturesSection.tsx");

test("empty thresholds are shown per channel as the server fills them in", () => {
  assert.deepEqual(effectiveHandoffPercent(null, null, true), { urge: 75, force: 90 });
  assert.deepEqual(effectiveHandoffPercent(null, null, false), { urge: 65, force: 75 });
  assert.deepEqual(effectiveHandoffPercent(70, null, false), { urge: 70, force: 75 });
  assert.deepEqual(effectiveHandoffPercent(80, null, false), { urge: 80, force: 90 });
  assert.deepEqual(effectiveHandoffPercent(95, null, true), { urge: 95, force: 99 });
  assert.deepEqual(effectiveHandoffPercent(null, 70, true), { urge: 60, force: 70 });
  assert.deepEqual(effectiveHandoffPercent(null, 15, true), { urge: 10, force: 15 });
  const { root, dispose } = mountWith(nodes, FeaturesSection, {
    query: "换窗阈值",
    features: {
      current: () => applyPreset("balanced"),
      activePreset: () => "balanced",
      unsupported: () => false,
    },
    maxOutput: { available: () => false },
    keepalive: { available: () => false },
  });
  const text = textOf(root);
  assert.match(text, /Claude 75%，其他通道 65%/);
  assert.match(text, /Claude 90%，其他通道 75%/);
  dispose();
});

test("one threshold alone is saved, only a wrong order is refused", () => {
  assert.equal(validateHandoffThresholds(null, 70), null);
  assert.equal(validateHandoffThresholds(92, null), null);
  assert.ok(validateHandoffThresholds(80, 80));
  assert.ok(validateHandoffThresholds(85, 80));
});
