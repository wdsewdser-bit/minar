import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { after, test } from "node:test";
import { renderToString } from "solid-js/web";
import solid from "vite-plugin-solid";
import { detectPreset, normalizeFeatures, PRESET_FEATURES, validateHandoffThresholds } from "../src/settingsCore.ts";
import { featurePatch } from "../src/settingsSave.ts";
import { formatBytes, normalizeSystemHealth, type SystemHealthResponse } from "../src/systemHealth.ts";
import type { DurableEvent, SessionView } from "../src/types.ts";
import { formatCacheDisplay, resolvePromptCacheState } from "../src/usageCore.ts";
import { displayAutomationName, fallbackAutomationsFromMakefun } from "../src/workbenchRpc.ts";
import { createServer } from "./viteServer.ts";

const vite = await createServer({
  configFile: false,
  plugins: [solid({ ssr: true })],
  server: { middlewareMode: true, ws: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  appType: "custom",
});
after(() => vite.close());

const { QuotaIndicator, QuotaDetails } = await vite.ssrLoadModule("/src/TopBar.tsx");
const { WorkbenchInspector } = await vite.ssrLoadModule("/src/WorkbenchInspector.tsx");
const { Settings } = await vite.ssrLoadModule("/src/Settings.tsx");

const strip = (html: string) => html.replace(/<!--.*?-->/gs, "");

function makeEv(type: string, atMs: number, runId: string, data: Record<string, unknown> = {}): DurableEvent {
  return {
    event_id: `ev-${type}-${atMs}`,
    stream_id: "s1",
    seq: "1",
    gseq: "1",
    type,
    event_version: 1,
    at_ms: atMs,
    run_id: runId,
    data,
  };
}

test("active running turn with cache_read > 0 or recent context.usage NEVER shows expired", () => {
  const now = 1_766_000_600_000;
  const events: DurableEvent[] = [
    makeEv("context.usage", now - 15_000, "run-19", {
      context_tokens: 476_000,
      context_window: 1_000_000,
      cache_read_tokens: 447_000,
    }),
  ];

  // Even if server sends stale cache_ttl_remaining_ms = 0 during active turn
  const state = resolvePromptCacheState({
    turnRunning: true,
    serverRemainingMs: 0,
    cacheKeepalive: { state: "stopped", reason: "turn_running", ttl_secs: 3600 },
    events,
    activeRunId: "run-19",
    nowMs: now,
  });

  assert.equal(state.status, "active_turn");
  assert.equal(state.tone, "ok");
  assert.ok(state.remainingMs !== null && state.remainingMs > 3_500_000);
  assert.match(state.detailLabel, /59:45 · 回合维持中/);
  assert.equal(state.shortLabel, "59:45");
  assert.ok(!state.detailLabel.includes("已过期"));
  assert.ok(!state.shortLabel.includes("已过期"));
});

test("active turn before first usage event or during long tool call shows 回合维持中, never 已过期", () => {
  const now = 1_766_000_900_000;

  // Before step 1 finishes: no events yet, stale pre-turn serverRemainingMs = 0
  const freshTurn = resolvePromptCacheState({
    turnRunning: true,
    serverRemainingMs: 0,
    cacheKeepalive: { reason: "turn_running" },
    events: [],
    activeRunId: "run-20",
    nowMs: now,
  });
  assert.equal(freshTurn.status, "active_turn");
  assert.equal(freshTurn.detailLabel, "回合维持中");
  assert.equal(freshTurn.shortLabel, "维持中");
  assert.equal(freshTurn.tone, "ok");

  // Long streaming delta keeps countdown alive even without a new usage.recorded event
  const streamingTurn = resolvePromptCacheState({
    turnRunning: true,
    serverRemainingMs: 0,
    events: [makeEv("step.started", now - 20_000, "run-20")],
    activeRunId: "run-20",
    activeStreamLastDeltaAtMs: now - 3_000,
    fallbackTtlSecs: 300,
    nowMs: now,
  });
  assert.equal(streamingTurn.status, "active_turn");
  assert.ok((streamingTurn.remainingMs ?? 0) >= 296_000);
  assert.match(streamingTurn.detailLabel, /04:57 · 回合维持中/);
});

test("server Wave-2 usage.get & cache_keepalive fields and #68 zero-TTL / unknown guards work accurately", () => {
  const now = 1_766_001_000_000;

  // #68: ChatGPT legacy ttl_secs = 0 / cache_status = "unknown" with serverRemainingMs = 0 MUST NOT show expired
  const zeroTtl = resolvePromptCacheState({
    turnRunning: false,
    serverRemainingMs: 0,
    serverTtlMs: 0,
    cacheKeepalive: { ttl_secs: 0, cache_status: "unknown" },
    nowMs: now,
  });
  assert.equal(zeroTtl.status, "unknown");
  assert.ok(!zeroTtl.detailLabel.includes("已过期"));
  assert.equal(zeroTtl.shortLabel, "—");

  // Server explicit unknown status with 0 remaining_ms does not show expired
  const explicitUnknown = resolvePromptCacheState({
    turnRunning: false,
    serverRemainingMs: 0,
    serverCacheStatus: "unknown",
    nowMs: now,
  });
  assert.equal(explicitUnknown.status, "unknown");
  assert.ok(!explicitUnknown.detailLabel.includes("已过期"));

  // Server active_turn via cache_status / turn_running
  const serverActive = resolvePromptCacheState({
    turnRunning: false,
    serverRemainingMs: null,
    serverCacheStatus: "active_turn",
    serverLastActivityMs: now - 10_000,
    serverTtlMs: 3_600_000,
    nowMs: now,
  });
  assert.equal(serverActive.status, "active_turn");
  assert.match(serverActive.detailLabel, /59:50 · 回合维持中/);

  // Genuinely expired idle session with valid positive TTL
  const expiredIdle = resolvePromptCacheState({
    turnRunning: false,
    serverRemainingMs: 0,
    serverCacheStatus: "expired",
    serverLastActivityMs: now - 600_000,
    serverTtlMs: 300_000,
    nowMs: now,
  });
  assert.equal(expiredIdle.status, "expired");
  assert.equal(expiredIdle.detailLabel, "缓存已过期");
  assert.equal(expiredIdle.shortLabel, "已过期");
  assert.equal(expiredIdle.tone, "warn");

  // Component fallback helper never says expired when turnRunning=true and cacheMs=0
  const fallback = formatCacheDisplay({ cacheMs: 0, turnRunning: true });
  assert.equal(fallback.detailLabel, "回合维持中");
  assert.equal(fallback.shortLabel, "维持中");
});

test("SSR QuotaIndicator, QuotaDetails, and WorkbenchInspector NEVER render 缓存已过期 while turnRunning", () => {
  const now = 1_766_002_000_000;
  const cacheState = resolvePromptCacheState({
    turnRunning: true,
    serverRemainingMs: 0,
    cacheKeepalive: { reason: "turn_running", ttl_secs: 3600 },
    events: [makeEv("context.usage", now - 18_000, "r-live", { cache_read_tokens: 447_000 })],
    activeRunId: "r-live",
    nowMs: now,
  });

  const quotaProps = {
    order: ["gpt:subscription"],
    buckets: {},
    cacheMs: 0, // intentionally pass stale 0 to prove both cacheState and fallback guard work
    cacheState,
    cacheKeepalive: { reason: "turn_running", ttl_secs: 3600 },
    turnRunning: true,
    connection: "connected",
  };

  const indicatorHtml = strip(renderToString(() => QuotaIndicator(quotaProps)));
  const detailsHtml = strip(renderToString(() => QuotaDetails(quotaProps)));
  assert.ok(!indicatorHtml.includes("已过期"), `QuotaIndicator must not show expired: ${indicatorHtml}`);
  assert.ok(!detailsHtml.includes("已过期"), `QuotaDetails must not show expired: ${detailsHtml}`);
  assert.ok(detailsHtml.includes("回合维持中"));

  const health = normalizeSystemHealth({
    ok: true,
    observed_at_ms: now,
    backend_commit: "bbea3ef71234",
    disks: {
      warning_below_threshold: false,
      fail_closed: false,
      volumes: [
        {
          label: "C:",
          role: "data",
          free_bytes: 12 * 1024 ** 3,
          total_bytes: 256 * 1024 ** 3,
          used_percent: 95.3,
          status: "ok",
        },
        {
          label: "D:",
          role: "release+workspace",
          free_bytes: 180 * 1024 ** 3,
          total_bytes: 512 * 1024 ** 3,
          used_percent: 64.8,
          status: "ok",
        },
      ],
    },
    database: {
      db_bytes: 520 * 1024 ** 2,
      wal_bytes: 4 * 1024 ** 2,
      schema_version: 35,
      read_pool_size: 8,
      rpc_read_slots_available: 8,
    },
    hot_deploy_ready: true,
    hot_draining: false,
    hot_deploy_blockers: [],
    running_background_jobs: 1,
    running_daemons: 2,
    running_subagents: 0,
    active_turns: 1,
    active_sessions: 3,
  });

  const inspectorHtml = strip(
    renderToString(() =>
      WorkbenchInspector({
        open: true,
        docked: true,
        tab: "context",
        onTab: () => {},
        onClose: () => {},
        ready: true,
        session: {
          session_id: "s1",
          title: "Live Turn",
          baseline_tier: "med",
          active_tier: "med",
          events: [],
          seenGseqs: {},
          seenEventIds: {},
          liveBlocks: {},
          messages: [],
          activeRunId: "r-live",
          lastSeq: "10",
          pendingPermissions: [],
          ledgerNotes: [],
          pinnedItems: [],
          checkpoints: [],
        } as SessionView,
        diffFiles: [],
        contextUsage: {
          context_tokens: 476_000,
          context_window: 1_000_000,
          used_percent: 47.6,
          source: "reported_canonical",
          provider_id: "chatgpt",
          model_id: "gpt-6.3-astra",
          observed_at_ms: now - 18_000,
        },
        currentWindow: { number: 4, fromStart: true },
        lastRunUsage: {
          input_tokens: 476_000,
          uncached_input_tokens: 29_000,
          output_tokens: 2_900,
          cache_read_tokens: 447_000,
          cache_hit_rate: 0.94,
        },
        isLiveRunUsage: true,
        sessionUsage: {
          input_tokens: 5_000_000,
          uncached_input_tokens: 1_000_000,
          output_tokens: 40_000,
          cache_read_tokens: 4_000_000,
          cache_hit_rate: 0.8,
        },
        cacheMs: 0,
        cacheState,
        cacheKeepalive: { reason: "turn_running", ttl_secs: 3600 },
        turnRunning: true,
        activeModelLabel: "gpt-6.3-astra · 中",
        handoffUrgePercent: 70,
        handoffForcePercent: 88,
        systemHealth: health,
        jobs: [],
        daemons: [],
        daemonLogs: null,
        onCloseDaemonLogs: () => {},
        jobsLoading: false,
        onRefreshJobs: () => {},
        canCancelJob: false,
        onCancelJob: () => {},
        canControlDaemon: false,
        onControlDaemon: () => {},
        subagentCount: 0,
        runningSubagents: 0,
        subagentView: null,
        ledgerCount: 0,
        canUpdateLedger: false,
        onAddLedgerNote: async () => false,
        ledgerView: null,
        automations: [],
        autoLoading: false,
        canSaveAutomation: false,
        canDeleteAutomation: false,
        canRunAutomation: false,
        onRefreshAutomations: () => {},
        onSaveAutomation: async () => false,
        onDeleteAutomation: () => {},
        onRunAutomation: () => {},
        onOpenAutomationSettings: () => {},
        busyAction: "",
      }),
    ),
  );

  assert.ok(!inspectorHtml.includes("缓存已过期"), "Context Inspector must NEVER show 缓存已过期 during active turn");
  assert.ok(inspectorHtml.includes("59:42 · 回合维持中"), "Context Inspector must show live countdown + 回合维持中");
  assert.ok(
    inspectorHtml.includes("70% 软提醒 · 88% 自动换窗"),
    "Context Inspector reflects configurable handoff thresholds",
  );
  assert.ok(
    inspectorHtml.includes("KV-Cache 命中率 80%（本会话累计）"),
    "the hit rate covers the whole session, not the running turn",
  );
  assert.ok(inspectorHtml.includes("缓存读 94%"), "the turn row keeps the running turn's own rate");
  assert.ok(
    inspectorHtml.includes("当前回合用量（实时）"),
    "Context Inspector marks in-flight turn usage as real-time",
  );
  assert.ok(inspectorHtml.includes("宿主运行与磁盘健康"));
  assert.ok(inspectorHtml.includes("v35"));
  assert.ok(inspectorHtml.includes("热更新就绪"));
});

test("system.health normalizes volumes, warning/critical thresholds, SQLite/WAL, and null fallback", () => {
  assert.equal(normalizeSystemHealth(null), null);
  assert.equal(formatBytes(1024 ** 3 * 6.85), "6.85 GB");

  const lowDisk: SystemHealthResponse = {
    ok: false,
    disks: {
      warning_below_threshold: true,
      fail_closed: true,
      volumes: [
        {
          label: "C:",
          role: "data",
          free_bytes: 800 * 1024 ** 2,
          total_bytes: 256 * 1024 ** 3,
          used_percent: 99.7,
          status: "critical",
        },
      ],
    },
    database: {
      db_bytes: 5_400 * 1024 ** 2,
      wal_bytes: 5 * 1024 ** 2,
      schema_version: 35,
      read_pool_size: 8,
      rpc_read_slots_available: 6,
    },
    hot_deploy_ready: false,
    hot_draining: false,
    hot_deploy_blockers: ["1 foreground bash running"],
  };
  const info = normalizeSystemHealth(lowDisk)!;
  assert.equal(info.ok, false);
  assert.equal(info.failClosed, true);
  assert.equal(info.dockSeverity, "critical");
  assert.equal(info.hotDeployReady, false);
  assert.equal(info.schemaVersion, 35);
  assert.match(info.blockingReason ?? "", /1 foreground bash running/);
});

test("Wave-2 HarnessFeatures fields normalize, validate thresholds, and emit explicit null on reset-to-auto", () => {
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

test("Settings v2 SSR renders redesigned sections, unified automations, and zero legacy make.fun/autofun copy", () => {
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
    automations: [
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
    ],
    canSaveAutomation: true,
    canDeleteAutomation: true,
    canRunAutomation: true,
    onSaveAutomation: async () => true,
    onDeleteAutomation: () => {},
    onRunAutomation: () => {},
  };

  assert.equal(displayAutomationName({ name: "Auto Make.fun", template: "auto_makefun" }), "定时自动化任务");
  assert.equal(displayAutomationName({ name: "夜间回归巡检", template: "generic" }), "夜间回归巡检");
  assert.equal(fallbackAutomationsFromMakefun({ enabled: true, limit: 2 })[0].name, "定时自动化任务");

  const advancedHtml = strip(renderToString(() => Settings({ ...baseProps, section: "advanced" })));
  assert.ok(advancedHtml.includes("上下文与换窗"));
  assert.ok(advancedHtml.includes("工具面与安全预检"));
  assert.ok(advancedHtml.includes("二层编译与类型静默预检"));
  assert.ok(advancedHtml.includes("换窗软提醒阈值"));
  assert.ok(advancedHtml.includes("历史图片跨窗留存轮数"));
  assert.ok(!/make\.?fun|autofun/i.test(advancedHtml), "advanced Settings must never render make.fun/autofun");

  const decisionHtml = strip(renderToString(() => Settings({ ...baseProps, section: "decision" })));
  assert.ok(decisionHtml.includes("定时自动化任务"));
  assert.ok(decisionHtml.includes("夜间回归巡检"));
  assert.ok(!/make\.?fun|autofun/i.test(decisionHtml), "decision Settings must never render make.fun/autofun");
});

test("codebase audit (#62): zero user-facing make.fun / autofun / MF · / dev-jargon copy in web/src UI strings", () => {
  const srcRoot = new URL("../src", import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, "$1");
  const files: string[] = [];
  const walk = (dir: string) => {
    for (const entry of readdirSync(dir)) {
      const full = join(dir, entry);
      if (statSync(full).isDirectory()) walk(full);
      else if (/\.(ts|tsx)$/.test(entry)) files.push(full);
    }
  };
  walk(srcRoot);

  const forbidden = [/make\.fun/i, /autofun/i, /MF ·/, /方案\s*A/, /未升级旧后端时自动兼容/];
  for (const file of files) {
    const content = readFileSync(file, "utf8");
    const lines = content.split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      // Allow the single sanitization regex matching legacy server default name in workbenchRpc.ts
      if (line.includes("/^(auto[\\s_-]*make")) continue;
      for (const re of forbidden) {
        assert.ok(!re.test(line), `Forbidden user-facing legacy copy (${re}) in ${file}:${i + 1}: ${line.trim()}`);
      }
    }
  }
});
