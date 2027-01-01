import assert from "node:assert/strict";
import { test } from "node:test";
import { displayAutomationName } from "../../src/features/automations/automationName.ts";
import { FEATURE_FLAGS_META } from "../../src/features/settings/featureMeta.ts";
import { PRESET_FEATURES } from "../../src/state/features.ts";
import type { ModelPoolItem } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { ssrServer } from "../helpers/viteServer.ts";

const { load } = await ssrServer();

const { Settings } = await load("/src/features/settings/Settings.tsx");

test("every section shows its cards", () => {
  const tasks = [
    {
      id: "auto-1",
      name: "Auto Make.fun",
      template: "auto_makefun" as const,
      enabled: true,
      schedule: { kind: "hourly" as const },
      concurrency_limit: 2,
      prompt_template: "Run nightly check",
      completion_markers: [],
    },
    {
      id: "auto-2",
      name: "Nightly check",
      template: "generic" as const,
      enabled: false,
      schedule: { kind: "cron" as const, expr: "0 3 * * *" },
      concurrency_limit: 1,
      prompt_template: "Run regression suite",
      completion_markers: [],
    },
  ];
  const baseProps = {
    tiers: [],
    providers: [],
    availableModels: [],
    unsupportedMethods: {},
    advertisedMethods: [
      "features.set",
      "tier.set",
      "automation.list",
      "automation.save",
      "automation.delete",
      "automation.run",
    ],
    features: PRESET_FEATURES.ultra_saver,
    activePreset: "ultra_saver" as const,
    onSection: () => {},
    onRecheck: async () => {},
    onSaveProvider: async () => "",
    onSaveTier: async () => {},
    onSaveFeatures: async () => {},
    setGlobalMaxOutput: async () => {},
    automations: {
      available: () => true,
      items: () => tasks,
      enabledCount: () => 1,
      loading: () => false,
      error: () => "",
      busy: () => "",
      can: () => true,
      refresh: async () => {},
      save: async () => true,
      remove: async () => {},
      run: async () => {},
    },
  };

  assert.equal(displayAutomationName({ name: "Auto Make.fun", template: "auto_makefun" }), "Scheduled automation");
  assert.equal(displayAutomationName({ name: "Nightly check", template: "generic" }), "Nightly check");

  const advancedHtml = htmlOf(() => Settings({ ...baseProps, section: "advanced" }));
  assert.ok(advancedHtml.includes("Context and new windows"));
  assert.ok(advancedHtml.includes("Tools and checks"));
  assert.ok(advancedHtml.includes("Silent check of types and build"));
  assert.ok(advancedHtml.includes("Reminder before a new window"));
  assert.ok(advancedHtml.includes("Turns whose images are kept"));
  assert.ok(!/make\.?fun|autofun/i.test(advancedHtml), "advanced Settings must never render make.fun/autofun");
  const featuresHtml = htmlOf(() => Settings({ ...baseProps, section: "features" }));
  // Some flags are only offered when another one is on.
  const allOffered = { ...PRESET_FEATURES.ultra_saver, text_pictures: true };
  const offeredHtml = htmlOf(() => Settings({ ...baseProps, section: "advanced", features: allOffered }));
  for (const flag of FEATURE_FLAGS_META)
    assert.ok(
      (featuresHtml + advancedHtml + offeredHtml).includes(flag.about.replaceAll("<", "&lt;")),
      `${flag.key} is explained`,
    );

  const withPictures = (text_pictures: boolean, handoff_pictures = false) =>
    htmlOf(() =>
      Settings({
        ...baseProps,
        section: "advanced",
        features: { ...PRESET_FEATURES.ultra_saver, text_pictures, handoff_pictures },
        availableModels: [
          { provider_id: "claude-bridge", model_id: "claude-haiku-5-5[1m]", supports_vision: true },
          { provider_id: "other", model_id: "some-model", supports_vision: true },
          { provider_id: "chatgpt", model_id: "gpt-6.3-astra", supports_vision: true },
          { provider_id: "deepseek", model_id: "deepseek-flash", supports_vision: false },
        ] as ModelPoolItem[],
      }),
    );
  assert.ok(!withPictures(false).includes("Models that get pictures"), "asked only when pictures are on");
  assert.ok(
    withPictures(false, true).includes("Models that get pictures"),
    "handoff pictures can be enabled independently",
  );
  assert.ok(withPictures(false).includes("Compress context handoffs"));
  assert.ok(!withPictures(false).includes("Own programs as pictures"), "offered only when pictures are on");
  assert.ok(withPictures(true).includes("Own programs as pictures"));
  const boxes = withPictures(true).match(/<input[^>]*type="checkbox"[^>]*>[^<]*/g) ?? [];
  assert.equal(boxes.length, 5, "the models of every channel that see images, and the chosen ones");
  assert.equal(boxes.filter((box) => / checked/.test(box)).length, 2);
  const styled = withPictures(true).match(/ title="Style of the pictures for [^"]*/g) ?? [];
  assert.equal(new Set(styled).size, 2, "a model that gets pictures has a choice of their style");

  const decisionHtml = htmlOf(() => Settings({ ...baseProps, section: "decision" }));
  assert.ok(decisionHtml.includes("Scheduled tasks"));
  assert.ok(decisionHtml.includes("Nightly check"));
  assert.ok(!/make\.?fun|autofun/i.test(decisionHtml), "decision Settings must never render make.fun/autofun");
});
