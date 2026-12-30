import assert from "node:assert/strict";
import { test } from "node:test";
import { FEATURE_FLAGS_META, PRESET_META } from "../../src/features/settings/featureMeta.ts";
import { featurePatch, featureSaveRequest } from "../../src/features/settings/settingsSave.ts";
import {
  applyPreset,
  detectPreset,
  normalizeFeatures,
  PRESET_FEATURES,
  validateHandoffThresholds,
} from "../../src/state/features.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";

test("every feature has a value in the presets and is read from any answer", () => {
  assert.equal(PRESET_FEATURES.ultra_saver.enable_browser, true);
  assert.equal(PRESET_FEATURES.ultra_saver.soft_gate, true);
  assert.equal(PRESET_FEATURES.balanced.enable_browser, true);
  assert.equal(PRESET_FEATURES.balanced.soft_gate, false);
  assert.equal(PRESET_FEATURES.vanilla_classic.enable_browser, true);
  assert.equal(PRESET_FEATURES.vanilla_classic.soft_gate, false);

  const experimentalKeys = [
    "targeted_verify",
    "trace_bundling",
    "proof_carrying_patch",
    "receipt_facts",
    "agy_gateway",
  ] as const;
  // AGY resident on by default except vanilla_classic.
  assert.equal(PRESET_FEATURES.ultra_saver.agy_resident, true);
  assert.equal(PRESET_FEATURES.balanced.agy_resident, true);
  assert.equal(PRESET_FEATURES.vanilla_classic.agy_resident, false);
  for (const preset of ["ultra_saver", "balanced", "vanilla_classic"] as const) {
    for (const k of experimentalKeys) {
      assert.equal(PRESET_FEATURES[preset][k], false, `${preset}.${k} should default to false`);
    }
  }

  const sparseFromBackend = {
    enable_browser: true,
    enable_prefetch: false,
    enable_rationale: true,
    enable_rewind_squash: true,
    enable_thinking_tail_strip: true,
    enable_silent_preflight: true,
    enable_skeletal_handoff: true,
    enable_inline_notes: true,
    enable_anti_slump: true,
    anti_slump_mode: "subagent",
    enable_bash_compress: true,
    soft_gate: true,
    tool_surface_mode: "compact_2",
  } as unknown as ReturnType<typeof applyPreset>;

  assert.equal(detectPreset(sparseFromBackend), "ultra_saver");
  assert.deepEqual(featurePatch(sparseFromBackend, applyPreset("ultra_saver")), {});

  const nextState = reduceState(createInitialState(), {
    type: "features.updated",
    features: sparseFromBackend,
  });
  assert.equal(nextState.activePreset, "ultra_saver");
  assert.equal(nextState.features.soft_gate, true);

  const savedWithPrefetch = reduceState(nextState, {
    type: "features.updated",
    features: { ...sparseFromBackend, enable_prefetch: true },
  });
  assert.equal(savedWithPrefetch.features.enable_prefetch, true);
  assert.equal(savedWithPrefetch.activePreset, null);

  for (const key of ["compact_edit_ack", "object_object_hint"] as const) {
    assert.equal(nextState.features[key], false);
    assert.equal(applyPreset("ultra_saver")[key], false);
    assert.equal(applyPreset("balanced")[key], false);
    assert.equal(applyPreset("vanilla_classic")[key], false);
    assert.equal(FEATURE_FLAGS_META.find((flag) => flag.key === key)?.group, "experimental");
  }

  const base = applyPreset("ultra_saver");
  const draft = {
    ...base,
    enable_browser: false,
    soft_gate: false,
    targeted_verify: true,
    trace_bundling: true,
    proof_carrying_patch: true,
    receipt_facts: true,
    agy_resident: false,
    agy_gateway: true,
    compact_edit_ack: true,
    object_object_hint: true,
  };
  const req = featureSaveRequest(base, draft, null);
  assert.deepEqual(req, {
    kind: "patch",
    patch: {
      enable_browser: false,
      soft_gate: false,
      targeted_verify: true,
      trace_bundling: true,
      proof_carrying_patch: true,
      receipt_facts: true,
      agy_resident: false,
      agy_gateway: true,
      compact_edit_ack: true,
      object_object_hint: true,
    },
  });

  const keys = new Set(FEATURE_FLAGS_META.map((f) => f.key));
  for (const k of ["enable_browser", "soft_gate", "agy_resident", ...experimentalKeys]) {
    assert.ok(keys.has(k as any), `FEATURE_FLAGS_META missing ${k}`);
  }
  const agyResident = FEATURE_FLAGS_META.find((flag) => flag.key === "agy_resident");
  const agyGateway = FEATURE_FLAGS_META.find((flag) => flag.key === "agy_gateway");
  assert.ok(
    agyResident?.about.includes(
      "Native AGY sessions that can be reused share one interactive AGY process, so the first word comes sooner. After an error, single runs are used again.",
    ),
    "agy_resident description mismatch",
  );
  assert.ok(
    agyGateway?.about.includes(
      "AGY goes through the local gateway for native Gemini requests, which can send thinking signatures again. A failure of the gateway is shown as an error, the CLI does not take over.",
    ),
    "agy_gateway description mismatch",
  );
  for (const f of FEATURE_FLAGS_META) {
    assert.ok(f.about && f.about.trim().length > 0, `Missing description for ${f.key}`);
    assert.doesNotMatch(f.about, /默认[开关]/, `feature description for ${f.key} must not claim default values`);
  }
  const contextSaver = PRESET_META.find((preset) => preset.id === "ultra_saver");
  assert.equal(contextSaver?.name, "Save context");
  const stripThinking = FEATURE_FLAGS_META.find((flag) => flag.key === "enable_rationale");
  assert.equal(stripThinking?.name, "Drop old thinking after a turn");
  assert.match(
    stripThinking?.about ?? "",
    /Where the channel supports it, the thinking of ended turns is not sent again\. Reasons for tool calls stay optional\./,
  );
  assert.match(
    stripThinking?.about ?? "",
    /Where the channel supports it, the thinking of ended turns is not sent again\. Reasons for tool calls stay optional\./,
  );
  assert.equal(normalizeFeatures({}).soft_gate, true);
  assert.equal(normalizeFeatures({}).enable_browser, true);
});

test("thresholds are checked, and going back to automatic sends null", () => {
  const norm = normalizeFeatures({});
  assert.equal(norm.enable_tier2_preflight, false);
  assert.equal(norm.image_ttl_turns, 3);
  assert.equal(norm.handoff_soft_remind_percent, null);
  assert.equal(norm.handoff_force_percent, null);
  assert.equal(detectPreset(PRESET_FEATURES.ultra_saver), "ultra_saver");

  const saved = { ...PRESET_FEATURES.ultra_saver, handoff_soft_remind_percent: 70, handoff_force_percent: 88 };
  const resetDraft = {
    ...saved,
    handoff_soft_remind_percent: null,
    handoff_force_percent: null,
    enable_tier2_preflight: true,
    image_ttl_turns: 5,
  };
  const patch = featurePatch(saved, resetDraft);
  const wire = JSON.stringify(patch);
  assert.ok(wire.includes('"handoff_soft_remind_percent":null'), `expected explicit null in JSON patch, got ${wire}`);
  assert.ok(wire.includes('"handoff_force_percent":null'), `expected explicit null in JSON patch, got ${wire}`);
  assert.equal(patch.enable_tier2_preflight, true);
  assert.equal(patch.image_ttl_turns, 5);

  assert.equal(validateHandoffThresholds(null, null), null);
  assert.equal(validateHandoffThresholds(70, 88), null);
  assert.ok(validateHandoffThresholds(85, 80) !== null);
  assert.ok(validateHandoffThresholds(5, 90) !== null);
  assert.ok(validateHandoffThresholds(70, 100) !== null);
});

test("the models that get pictures are compared by their names", () => {
  const saved = normalizeFeatures({});
  assert.deepEqual(
    featureSaveRequest(saved, normalizeFeatures({ text_picture_models: [...saved.text_picture_models] }), null),
    null,
  );
  const none = { ...saved, text_picture_models: [] };
  assert.deepEqual(featureSaveRequest(saved, none, null), { kind: "patch", patch: { text_picture_models: [] } });
  assert.equal(detectPreset(none), null);
});

test("the picture styles of the models are compared by what they say", () => {
  const saved = normalizeFeatures({ text_picture_styles: { "gpt-6.3-astra": "roomy" } });
  const same = normalizeFeatures({ text_picture_styles: { "gpt-6.3-astra": "roomy" } });
  assert.equal(featureSaveRequest(saved, same, null), null);
  const text_picture_styles = { "gpt-6.3-astra": "compact" as const };
  const changed = { ...saved, text_picture_styles };
  assert.deepEqual(featureSaveRequest(saved, changed, null), { kind: "patch", patch: { text_picture_styles } });
  assert.deepEqual(normalizeFeatures({}).text_picture_styles, {});
  assert.equal(detectPreset(changed), null);
});
