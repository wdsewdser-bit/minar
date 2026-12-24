import { createEffect, createMemo, createSignal, onCleanup, onMount } from "solid-js";
import { createPoll } from "../../lib/poll.ts";
import { omitKey } from "../../lib/record.ts";
import { visibleClock, visibleTimer } from "../../lib/visibility.ts";
import type { Can } from "../../rpc/can.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { StateAction } from "../../state/actions.ts";
import type {
  AppState,
  CacheKeepaliveStatus,
  ContextUsage,
  CurrentProvider,
  DurableEvent,
  SessionView,
  TierBindingTarget,
  TurnQuotaReadings,
  TurnUsageSummary,
  UsageResult,
} from "../../types.ts";
import { selectContextUsage } from "./contextUsage.ts";
import { type PromptCacheState, resolvePromptCacheState } from "./promptCache.ts";
import { normalizeSystemHealth, type SystemHealthInfo } from "./systemHealth.ts";
import { parseTurnUsage } from "./turnUsage.ts";

interface ServerCacheMeta {
  cacheStatus: string | null;
  lastActivityMs: number | null;
  ttlMs: number | null;
  expiresAtMs: number | null;
  turnRunning: boolean;
}

const EMPTY_CACHE_META: ServerCacheMeta = {
  cacheStatus: null,
  lastActivityMs: null,
  ttlMs: null,
  expiresAtMs: null,
  turnRunning: false,
};

const HEALTH_POLL_MS = 20_000;

export function createUsagePolling(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  can: Can;
  running: () => boolean;
  activeSession: () => SessionView | null;
  activeEvents: () => DurableEvent[];
  currentTarget: () => TierBindingTarget;
}) {
  const [usageRefreshPending, setUsageRefreshPending] = createSignal(false);
  /** 点了“刷新额度”，新读数还没回来 / A manual quota refresh is waiting for its new reading. */
  const [quotaRefreshing, setQuotaRefreshing] = createSignal(false);
  const [cacheKeepalive, setCacheKeepalive] = createSignal<CacheKeepaliveStatus | null>(null);
  const [serverCacheMeta, setServerCacheMeta] = createSignal<ServerCacheMeta>(EMPTY_CACHE_META);
  const [currentProvider, setCurrentProvider] = createSignal<CurrentProvider | null>(null);
  const [usageContext, setUsageContext] = createSignal<{ usage: ContextUsage; revision?: string } | null>(null);
  const [activeTurnUsage, setActiveTurnUsage] = createSignal<TurnUsageSummary | null>(null);
  const [sessionUsage, setSessionUsage] = createSignal<TurnUsageSummary | null>(null);
  const [turnQuotaBySession, setTurnQuotaBySession] = createSignal<Record<string, TurnQuotaReadings>>({});
  const [lastStreamActivityBySession, setLastStreamActivityBySession] = createSignal<Record<string, number>>({});
  const [systemHealth, setSystemHealth] = createSignal<SystemHealthInfo | null>(null);
  const [nowMs, setNowMs] = createSignal(Date.now());
  const [sidebarNowMs, setSidebarNowMs] = createSignal(Date.now());

  const noteStreamActivity = (sessionId: string | undefined, atMs = Date.now()) => {
    if (!sessionId) return;
    setLastStreamActivityBySession((prev) => {
      if ((prev[sessionId] ?? 0) >= atMs - 500) return prev;
      return { ...prev, [sessionId]: atMs };
    });
  };

  const applyUsage = (res: Partial<UsageResult> & { refreshing?: boolean }) => {
    if (!res.refreshing) setQuotaRefreshing(false);
    setCacheKeepalive(res.cache_keepalive ?? null);
    setServerCacheMeta({
      cacheStatus: res.cache_status ?? null,
      lastActivityMs: res.cache_last_activity_ms ?? null,
      ttlMs: res.cache_ttl_ms ?? null,
      expiresAtMs: res.cache_expires_at_ms ?? null,
      turnRunning: !!res.turn_running,
    });
    opts.dispatch({
      type: "usage.updated",
      quotaBuckets: res.quota_buckets,
      cacheTtlRemainingMs: res.cache_ttl_remaining_ms ?? null,
      observedAtMs: Date.now(),
    });
    setCurrentProvider(res.current_provider ?? null);
    setUsageContext(res.context_usage ? { usage: res.context_usage, revision: res.context_usage_view_revision } : null);
    setActiveTurnUsage(res.active_turn_usage ? parseTurnUsage({ usage: res.active_turn_usage }) : null);
    setSessionUsage(res.session_usage ? parseTurnUsage({ usage: res.session_usage }) : null);
    const quota = res.turn_quota;
    if (quota && Object.keys(quota.readings).length) {
      setTurnQuotaBySession((prev) => ({
        ...prev,
        [quota.session_id]: { ...prev[quota.session_id], ...quota.readings },
      }));
    }
  };

  let reading = false;
  let lastReadMs = 0;
  /** Reads the usage of the open session. An answer from before a reconnect or a change of the session is dropped. */
  const readUsage = async (refresh = false) => {
    const connection = opts.client.initResult;
    const sessionId = opts.state().activeSessionId;
    reading = true;
    lastReadMs = Date.now();
    // Whatever asks for a reading from here on needs another one.
    setUsageRefreshPending(false);
    try {
      const res = await opts.client.call("usage.get", {
        session_id: sessionId ?? undefined,
        ...(refresh ? { refresh: true } : {}),
      });
      if (connection !== opts.client.initResult || sessionId !== opts.state().activeSessionId) return;
      applyUsage(res);
      if (res.refreshing || res.turn_quota?.pending) setUsageRefreshPending(true);
    } finally {
      reading = false;
    }
  };

  /** The server keeps quota readings for up to 3 minutes; this asks for a new one now. */
  const refreshQuota = async () => {
    setQuotaRefreshing(true);
    const res = await opts.safeRpc(() => readUsage(true));
    if (!res.ok) setQuotaRefreshing(false);
  };

  const health = createPoll({
    load: () => opts.client.call("system.health"),
    apply: (raw) => {
      setSystemHealth(normalizeSystemHealth(raw));
      return HEALTH_POLL_MS;
    },
  });
  createEffect(() => {
    if (!opts.ready()) setSystemHealth(null);
    if (opts.ready() && opts.can("system.health")) void health.refresh(HEALTH_POLL_MS);
    else health.stop();
  });

  onMount(() => {
    onCleanup(visibleClock(() => setNowMs(Date.now()), 1000));
    onCleanup(visibleClock(() => setSidebarNowMs(Date.now()), 30_000));
    onCleanup(
      visibleTimer(() => {
        if (reading || !opts.client.isConnected) return;
        const pace = opts.running() ? 3_000 : 15_000;
        if (usageRefreshPending() || Date.now() - lastReadMs > pace) void readUsage().catch(() => undefined);
      }, 1000),
    );
  });

  let usageSessionId: string | null | undefined;
  createEffect(() => {
    const id = opts.state().activeSessionId;
    if (id !== usageSessionId) {
      usageSessionId = id;
      setCacheKeepalive(null);
      setServerCacheMeta(EMPTY_CACHE_META);
      setCurrentProvider(null);
      setUsageContext(null);
      setActiveTurnUsage(null);
      setSessionUsage(null);
      setUsageRefreshPending(true);
      opts.dispatch({ type: "usage.updated", cacheTtlRemainingMs: null, observedAtMs: Date.now() });
    }
  });

  // Trigger an immediate refresh when live context.usage advances or running state changes.
  let lastLiveUsageKey = "";
  createEffect(() => {
    const s = opts.activeSession();
    const key = s ? `${s.session_id}:${s.contextUsageSeq ?? ""}:${opts.running() ? 1 : 0}` : "";
    if (key !== lastLiveUsageKey) {
      lastLiveUsageKey = key;
      if (s && opts.ready()) setUsageRefreshPending(true);
    }
  });

  const remainingCacheMs = createMemo(() => {
    const base = opts.state().cacheTtlRemainingMs;
    const obs = opts.state().cacheTtlObservedAtMs;
    if (base === null || obs === null) return null;
    return Math.max(0, base - (nowMs() - obs));
  });

  const modelDefaultTtlSecs = createMemo(() => {
    const t = opts.currentTarget();
    if (!t.provider_id || !t.model_id) return null;
    const item = opts.state().availableModels.find((m) => m.provider_id === t.provider_id && m.model_id === t.model_id);
    return typeof item?.default_cache_ttl_secs === "number" && item.default_cache_ttl_secs > 0
      ? item.default_cache_ttl_secs
      : null;
  });

  const contextUsage = createMemo(() =>
    selectContextUsage(opts.activeSession()?.contextUsage, opts.activeSession()?.contextUsageSeq, usageContext()),
  );

  const promptCacheState = createMemo<PromptCacheState>(() => {
    const s = opts.activeSession();
    const meta = serverCacheMeta();
    const ctx = contextUsage();
    return resolvePromptCacheState({
      turnRunning: opts.running() || meta.turnRunning,
      serverRemainingMs: remainingCacheMs(),
      serverCacheStatus: meta.cacheStatus,
      serverLastActivityMs: meta.lastActivityMs,
      serverTtlMs: meta.ttlMs,
      serverExpiresAtMs: meta.expiresAtMs,
      cacheKeepalive: cacheKeepalive(),
      observedAtMs: opts.state().cacheTtlObservedAtMs,
      events: opts.activeEvents(),
      activeRunId: s?.activeRunId,
      contextUsageObservedAtMs: ctx?.observed_at_ms ?? null,
      activeStreamLastDeltaAtMs: s ? (lastStreamActivityBySession()[s.session_id] ?? null) : null,
      fallbackTtlSecs: modelDefaultTtlSecs(),
      nowMs: nowMs(),
    });
  });

  const purgeUsageCaches = (sid: string) => {
    setTurnQuotaBySession((prev) => omitKey(prev, sid));
    setLastStreamActivityBySession((prev) => omitKey(prev, sid));
  };

  return {
    nowMs,
    sidebarNowMs,
    usageRefreshPending,
    setUsageRefreshPending,
    cacheKeepalive,
    currentProvider,
    usageContext,
    contextUsage,
    activeTurnUsage,
    sessionUsage,
    turnQuotaBySession,
    systemHealth,
    readUsage,
    quotaRefreshing,
    refreshQuota,
    noteStreamActivity,
    remainingCacheMs,
    promptCacheState,
    purgeUsageCaches,
  };
}
