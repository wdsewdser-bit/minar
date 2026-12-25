import assert from "node:assert/strict";
import { test } from "node:test";
import {
  featurePatch,
  featureSaveRequest,
  runSaveItems,
  summarizeSave,
} from "../../src/features/settings/settingsSave.ts";
import { applyPreset } from "../../src/state/features.ts";

test("every changed section is saved on its own, and a partly failed save says so", async () => {
  const calls: string[] = [];
  const results = await runSaveItems([
    {
      key: "decision",
      label: "Decision API",
      run: async () => {
        calls.push("decision.set");
      },
    },
    {
      key: "tier:low",
      label: "Tier low",
      run: async () => {
        calls.push("tier.set");
        throw new Error("REVISION_CONFLICT");
      },
    },
    {
      key: "features",
      label: "Features",
      run: async () => {
        calls.push("features.set");
      },
    },
    {
      key: "provider",
      label: "供应商 x",
      run: async () => {
        calls.push("provider.save");
        return "Saved. Check: reachable";
      },
    },
  ]);
  assert.deepEqual(
    calls,
    ["decision.set", "tier.set", "features.set", "provider.save"],
    "one failure does not stop the others",
  );
  assert.deepEqual(
    results.map((r) => r.ok),
    [true, false, true, true],
  );
  assert.equal(results[3].message, "Saved. Check: reachable");
  const summary = summarizeSave(results);
  assert.equal(summary.tone, "partial");
  assert.match(summary.text, /3 saved, 1 not saved/);
  assert.match(summary.text, /Tier low/);
  assert(!/^Saved\./.test(summary.text), "partial success must not read as saved");
  assert.equal(summarizeSave(results.filter((r) => r.ok)).tone, "ok");
  assert.equal(summarizeSave(results.filter((r) => !r.ok)).tone, "error");
});

test("the message of a failed save never holds a secret", async () => {
  const [r] = await runSaveItems([
    {
      key: "decision",
      label: "Decision API",
      run: async () => {
        throw new Error("bad key sk-SECRET");
      },
      describeError: () => "Not saved. Check the connection",
    },
  ]);
  assert.equal(r.ok, false);
  assert(!r.message.includes("SECRET"));
});

test("untouched presets are saved as presets, edited ones as the smallest change", () => {
  const saved = applyPreset("balanced");
  const preset = applyPreset("ultra_saver");
  assert.deepEqual(featureSaveRequest(saved, preset, "ultra_saver"), { kind: "preset", preset: "ultra_saver" });
  assert.equal(preset.enable_prefetch, false);
  const tweaked = { ...preset, enable_prefetch: true };
  const req = featureSaveRequest(saved, tweaked, "ultra_saver");
  assert.equal(req?.kind, "patch");
  assert.deepEqual(req && req.kind === "patch" ? req.patch : null, featurePatch(saved, tweaked));
  assert.equal(featureSaveRequest(saved, { ...saved }, null), null, "no change, nothing to save");
});
