import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { resolveTheme, zhOnly } from "../src/prefs.ts";
import {
  applyPreset,
  detectPreset,
  FEATURE_FLAGS_META,
  normalizeFeatures,
  PRESET_FEATURES,
  PRESET_META,
} from "../src/settingsCore.ts";
import {
  featurePatch,
  featureSaveRequest,
  looksLikeKey,
  providerPayload,
  runSaveItems,
  summarizeSave,
  usePastedKey,
  validateProviderDraft,
} from "../src/settingsSave.ts";
import { createEmptySession, createInitialState, reduceState } from "../src/stateCore.ts";
import { activityGroup, filterSessions, towerDigest, worstQuotaPercent } from "../src/uiCore.ts";

test("save bar runs every dirty section independently and never reports partial success as saved", async () => {
  const calls: string[] = [];
  const results = await runSaveItems([
    {
      key: "decision",
      label: "决策 API",
      run: async () => {
        calls.push("decision.set");
      },
    },
    {
      key: "tier:low",
      label: "档位 low",
      run: async () => {
        calls.push("tier.set");
        throw new Error("REVISION_CONFLICT");
      },
    },
    {
      key: "features",
      label: "功能开关",
      run: async () => {
        calls.push("features.set");
      },
    },
    {
      key: "provider",
      label: "供应商 x",
      run: async () => {
        calls.push("provider.save");
        return "已保存；检测：可连通";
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
  assert.equal(results[3].message, "已保存；检测：可连通");
  const summary = summarizeSave(results);
  assert.equal(summary.tone, "partial");
  assert.match(summary.text, /部分保存失败/);
  assert.match(summary.text, /档位 low/);
  assert(!/^已保存/.test(summary.text), "partial success must not read as saved");
  assert.equal(summarizeSave(results.filter((r) => r.ok)).tone, "ok");
  assert.equal(summarizeSave(results.filter((r) => !r.ok)).tone, "error");
});

test("decision save errors can be rewritten so secrets never reach the message", async () => {
  const [r] = await runSaveItems([
    {
      key: "decision",
      label: "决策 API",
      run: async () => {
        throw new Error("bad key sk-SECRET");
      },
      describeError: () => "保存失败，请检查连接",
    },
  ]);
  assert.equal(r.ok, false);
  assert(!r.message.includes("SECRET"));
});

test("feature drafts save as a preset only while untouched, otherwise as a minimal patch", () => {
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

test("native provider form accepts a variable name, never a URL-less or key-looking value", () => {
  assert.equal(
    validateProviderDraft({
      id: "my-api",
      url: "https://api.example.com/v1",
      keyEnv: "MY_KEY",
      kind: "chat_completions",
    }),
    null,
  );
  const env = { id: "ds", kind: "anthropic", url: "https://example.test", keyEnv: "sk-fixture" };
  assert.ok(looksLikeKey(env.keyEnv));
  assert.ok(looksLikeKey("a-very-long.key-value"));
  const direct = usePastedKey(env);
  assert.equal(validateProviderDraft(direct), null);
  assert.deepEqual(providerPayload(direct, []), {
    id: "ds",
    kind: "anthropic",
    base_url: env.url,
    api_key_env: "",
    api_key: "sk-fixture",
    models: [],
    custom_models: [],
  });
  const empty = { ...direct, key: "" };
  assert.ok(validateProviderDraft(empty));
  assert.equal(validateProviderDraft({ ...empty, keepKey: true }), null);
  assert.ok(!("api_key" in providerPayload(empty, [])));
  assert.ok(!("api_key" in providerPayload({ ...direct, keyMode: "env", keyEnv: "MY_KEY" }, [])));
  assert.match(validateProviderDraft({ id: "bad id", url: "https://x", keyEnv: "K", kind: "x" })!, /供应商 ID/);
  assert.match(validateProviderDraft({ id: "a", url: "not a url", keyEnv: "K", kind: "x" })!, /URL/);
  assert.match(validateProviderDraft({ id: "a", url: "https://x", keyEnv: "sk-live-123", kind: "x" })!, /变量名/);
});

test("quota indicator shows the most constrained pool, never a sum, and unknown stays unknown", () => {
  assert.equal(
    worstQuotaPercent([{ windows: [{ used_percent: 40 }] }, { windows: [{ used_percent: 75 }] }, undefined]),
    75,
  );
  assert.equal(worstQuotaPercent([{ windows: [] }, undefined]), null);
});

test("tower digest only reports fields that exist", () => {
  const d = towerDigest({
    epoch_no: 3,
    chapter_cards: [1, 2],
    notes: [],
    core_ledger_summary: " 重点 ",
    budget: { total: 3000 },
  });
  assert.deepEqual(
    d.rows.map((r) => r.label),
    ["纪元", "章节卡", "笔记", "预算 · total"],
  );
  assert.equal(d.summary, "重点");
  assert.deepEqual(towerDigest(null), { rows: [], summary: "" });
});

test("session filter combines archive state with title / workspace search", () => {
  const a = { ...createEmptySession("a", "调度器超时"), workspacePath: "D:/repo/alpha" };
  const b = { ...createEmptySession("b", "手机配对"), archived: true };
  const parts = { active: [a], archived: [b] };
  assert.deepEqual(
    filterSessions(parts, "active", "").map((s) => s.session_id),
    ["a"],
  );
  assert.deepEqual(
    filterSessions(parts, "archived", "").map((s) => s.session_id),
    ["b"],
  );
  assert.deepEqual(
    filterSessions(parts, "all", "alpha").map((s) => s.session_id),
    ["a"],
  );
  assert.deepEqual(
    filterSessions(parts, "all", "配对").map((s) => s.session_id),
    ["b"],
  );
  assert.equal(filterSessions(parts, "active", "配对").length, 0, "search stays inside the chosen filter");
  const now = new Date(2026, 10, 17, 12).getTime();
  assert.equal(activityGroup(now - 3600_000, now), "今天");
  assert.equal(activityGroup(now - 86_400_000, now), "昨天");
});

test("Chinese-only display strips the trailing English half but keeps Chinese pairs and raw text", () => {
  assert.equal(zhOnly("没有可回退的内容 / Nothing to revert."), "没有可回退的内容");
  assert.equal(
    zhOnly(
      "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置 / Check provider login and key configuration.",
    ),
    "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置",
  );
  assert.equal(zhOnly("电脑登录 / 手机配对"), "电脑登录 / 手机配对");
  assert.equal(zhOnly("session.revert: path a / b"), "session.revert: path a / b");
  assert.equal(resolveTheme("system", true), "light");
  assert.equal(resolveTheme("dark", true), "dark");
});

test("all HarnessFeatures flags including browser, soft_gate and experimental flags support presets, normalization, and patch read/write", () => {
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
  // AGY 常驻默认开启（vanilla_classic 全关）/ AGY resident on by default except vanilla_classic.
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
  const featuresSectionSrc = readFileSync(new URL("../src/settings/FeaturesSection.tsx", import.meta.url), "utf8");
  assert.ok(featuresSectionSrc.includes("实验功能"), "FeaturesSection.tsx should include 实验功能 group");
  assert.ok(featuresSectionSrc.includes("flag.descZh"), "FeaturesSection.tsx should render flag.descZh");
  const agyResident = FEATURE_FLAGS_META.find((flag) => flag.key === "agy_resident");
  const agyGateway = FEATURE_FLAGS_META.find((flag) => flag.key === "agy_gateway");
  assert.ok(agyResident?.descZh.includes("常驻 AGY 交互进程"), "agy_resident description mismatch");
  assert.ok(agyGateway?.descZh.includes("本地 Gemini 原生网关"), "agy_gateway description mismatch");
  for (const f of FEATURE_FLAGS_META) {
    assert.ok(f.descZh && f.descZh.trim().length > 0, `Missing description for ${f.key}`);
    assert.doesNotMatch(f.descZh, /默认[开关]/, `feature description for ${f.key} must not claim default values`);
  }
  const contextSaver = PRESET_META.find((preset) => preset.id === "ultra_saver");
  assert.equal(contextSaver?.zh, "节省上下文");
  assert.equal(contextSaver?.en, "Context Saver");
  const stripThinking = FEATURE_FLAGS_META.find((flag) => flag.key === "enable_rationale");
  assert.equal(stripThinking?.zh, "回合结束后清掉旧的思考内容");
  assert.equal(stripThinking?.en, "Strip Outdated Thinking");
  assert.match(stripThinking?.descZh ?? "", /在后端支持时，不再把已结束的旧思考带入后续回合/);
  assert.match(stripThinking?.descEn ?? "", /Omit sealed historical thinking from later turns on supported backends/);
  assert.match(stripThinking?.descZh ?? "", /理由始终选填/);
  assert.match(stripThinking?.descEn ?? "", /rationales are always optional/);
  assert.equal(normalizeFeatures({}).soft_gate, true);
  assert.equal(normalizeFeatures({}).enable_browser, true);
});
