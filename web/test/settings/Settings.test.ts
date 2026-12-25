import assert from "node:assert/strict";
import { test } from "node:test";
import { displayAutomationName } from "../../src/features/automations/automationName.ts";
import { FEATURE_FLAGS_META } from "../../src/features/settings/featureMeta.ts";
import { PRESET_FEATURES } from "../../src/state/features.ts";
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
      name: "夜间回归巡检",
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

  assert.equal(displayAutomationName({ name: "Auto Make.fun", template: "auto_makefun" }), "定时自动化任务");
  assert.equal(displayAutomationName({ name: "夜间回归巡检", template: "generic" }), "夜间回归巡检");

  const advancedHtml = htmlOf(() => Settings({ ...baseProps, section: "advanced" }));
  assert.ok(advancedHtml.includes("上下文与换窗"));
  assert.ok(advancedHtml.includes("工具面与安全预检"));
  assert.ok(advancedHtml.includes("二层编译与类型静默预检"));
  assert.ok(advancedHtml.includes("换窗软提醒阈值"));
  assert.ok(advancedHtml.includes("历史图片跨窗留存轮数"));
  assert.ok(!/make\.?fun|autofun/i.test(advancedHtml), "advanced Settings must never render make.fun/autofun");
  const featuresHtml = htmlOf(() => Settings({ ...baseProps, section: "features" }));
  for (const flag of FEATURE_FLAGS_META)
    assert.ok((featuresHtml + advancedHtml).includes(flag.descZh.replaceAll("<", "&lt;")), `${flag.key} is explained`);

  const decisionHtml = htmlOf(() => Settings({ ...baseProps, section: "decision" }));
  assert.ok(decisionHtml.includes("定时自动化任务"));
  assert.ok(decisionHtml.includes("夜间回归巡检"));
  assert.ok(!/make\.?fun|autofun/i.test(decisionHtml), "decision Settings must never render make.fun/autofun");
});
