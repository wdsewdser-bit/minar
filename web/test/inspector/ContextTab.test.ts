import assert from "node:assert/strict";
import { test } from "node:test";
import { resolvePromptCacheState } from "../../src/features/usage/promptCache.ts";
import { normalizeSystemHealth } from "../../src/features/usage/systemHealth.ts";
import type { DurableEvent, SessionView } from "../../src/types.ts";
import { htmlOf } from "../helpers/html.ts";
import { findAll, mountServer, mountWith, textOf } from "../helpers/mountNodes.ts";
import { ssrServer } from "../helpers/viteServer.ts";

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

const { load } = await ssrServer();

const { QuotaIndicator } = await load("/src/features/usage/QuotaIndicator.tsx");

const { QuotaDetails } = await load("/src/features/usage/QuotaDetails.tsx");

const { ContextTab } = await load("/src/features/inspector/ContextTab.tsx");

const { load: loadMounted, nodes } = await mountServer();

const { ContextTab: MountedContextTab } = await loadMounted("/src/features/inspector/ContextTab.tsx");

const contextTab = (props: object) => {
  const mounted = mountWith(nodes, MountedContextTab, {
    session: null,
    changedFiles: 0,
    contextUsage: null,
    currentWindow: { number: 3, fromStart: true },
    cacheState: { status: "unknown", remainingMs: null, detailLabel: "—", shortLabel: "—", tone: "muted" },
    turnRunning: false,
    handoffUrgePercent: 65,
    handoffForcePercent: 75,
    ...props,
  });
  return { ...mounted, text: textOf(mounted.root) };
};

test("the quota pill, its details and the context tab never say Cache expired while a turn runs", () => {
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
    cacheState,
    cacheKeepalive: { reason: "turn_running", ttl_secs: 3600 },
    turnRunning: true,
    connection: "connected",
  };

  const indicatorHtml = htmlOf(() => QuotaIndicator(quotaProps));
  const detailsHtml = htmlOf(() => QuotaDetails(quotaProps));
  assert.ok(!indicatorHtml.includes("Expired"), `QuotaIndicator must not show expired: ${indicatorHtml}`);
  assert.ok(!detailsHtml.includes("Expired"), `QuotaDetails must not show expired: ${detailsHtml}`);
  assert.ok(detailsHtml.includes("kept warm by the turn"));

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

  const inspectorHtml = htmlOf(() =>
    ContextTab({
      session: {
        session_id: "s1",
        title: "Live Turn",
        baselineTier: "med",
        activeTier: "med",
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
      changedFiles: 0,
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
      cacheState,
      cacheKeepalive: { reason: "turn_running", ttl_secs: 3600 },
      turnRunning: true,
      activeModelLabel: "gpt-6.3-astra · Medium",
      handoffUrgePercent: 70,
      handoffForcePercent: 88,
      systemHealth: health,
    }),
  );

  assert.ok(
    !inspectorHtml.includes("Cache expired"),
    "the context tab must NEVER show Cache expired during active turn",
  );
  assert.ok(
    inspectorHtml.includes("59:42 · kept warm by the turn"),
    "the context tab must show live countdown + Kept warm by the turn",
  );
  assert.ok(
    inspectorHtml.includes("Reminder at 70% · new window at 88%"),
    "the context tab reflects configurable handoff thresholds",
  );
  assert.ok(
    inspectorHtml.includes("Cache hit rate 80% (whole session)"),
    "the hit rate covers the whole session, not the running turn",
  );
  assert.ok(inspectorHtml.includes("Cache read 94%"), "the turn row keeps the running turn's own rate");
  assert.ok(
    inspectorHtml.includes("Usage of this turn (live)"),
    "the context tab marks in-flight turn usage as real-time",
  );
  assert.ok(inspectorHtml.includes("Server and disks"));
  assert.ok(inspectorHtml.includes("v35"));
  assert.ok(inspectorHtml.includes("Ready for a hot update"));
});

test("the total and the counts are real, a split is not invented", () => {
  const session = { session_id: "s1", ledgerNotes: [{}, {}], messages: [{}, {}, {}], checkpoints: [] };
  const known = contextTab({
    session,
    contextUsage: {
      context_tokens: 100_000,
      context_window: 200_000,
      used_percent: 50,
      source: "reported_canonical",
      provider_id: "p",
      model_id: "m",
      observed_at_ms: 1,
    },
  });
  assert.match(known.text, /100k \/ 200k tokens/);
  assert.doesNotMatch(known.text, /系统指令与工具/);
  assert.equal(findAll(known.root, (node) => node.props.class === "ctx-stack-bar").length, 0);
  known.dispose();
  const unknown = contextTab({ session });
  assert.doesNotMatch(unknown.text, /256k/, "an unknown window is not shown as 256k");
  unknown.dispose();
});
