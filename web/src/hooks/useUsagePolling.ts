import { createEffect, createMemo, createSignal, onCleanup, onMount } from "solid-js";
import type { SafeRpc } from "../appRpc.ts";
import type { CacheKeepaliveStatus } from "../cacheKeepaliveCore.ts";
import type { HarnessRpcClient } from "../rpc.tsx";
import type { StateAction } from "../state.tsx";
import { fetchSystemHealthRpc, normalizeSystemHealth, type SystemHealthInfo } from "../systemHealth.ts";
import { parseTurnUsage, selectContextUsage } from "../turnCore.ts";
import type {
  AppState,
  ContextUsage,
  CurrentProvider,
  DurableEvent,
  QuotaBucketStatus,
  SessionView,
  TierBindingTarget,
  TurnQuotaReadings,
  TurnUsageSummary,
  UsageResult,
} from "../types.ts";
import { type PromptCacheState, resolvePromptCacheState } from "../usageCore.ts";
import { visibleClock, visibleTimer } from "../visibility.ts";
import { supportsRpcMethod } from "../workbenchRpc.ts";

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

export function useUsagePolling(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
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
    const ka = res.cache_keepalive ?? null;
    setCacheKeepalive(ka);
    setServerCacheMeta({
      cacheStatus:
        typeof res.cache_status === "string"
          ? res.cache_status
          : typeof ka?.cache_status === "string"
            ? ka.cache_status
            : null,
      lastActivityMs:
        typeof res.cache_last_activity_ms === "number"
          ? res.cache_last_activity_ms
          : typeof res.last_activity_ms === "number"
            ? res.last_activity_ms
            : typeof ka?.last_activity_ms === "number"
              ? ka.last_activity_ms
              : null,
      ttlMs:
        typeof res.cache_ttl_ms === "number"
          ? res.cache_ttl_ms
          : typeof res.ttl_ms === "number"
            ? res.ttl_ms
            : typeof ka?.ttl_ms === "number"
              ? ka.ttl_ms
              : null,
      expiresAtMs:
        typeof res.cache_expires_at_ms === "number"
          ? res.cache_expires_at_ms
          : typeof ka?.expires_at_ms === "number"
            ? ka.expires_at_ms
            : null,
      turnRunning: res.turn_running === true || ka?.turn_running === true,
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

  const fetchUsageOnce = async (connection = opts.client.initResult, refresh = false) => {
    const usageSession = opts.state().activeSessionId;
    const res = await opts.client.call<
      Partial<UsageResult> & {
        quota_buckets?: QuotaBucketStatus[];
        refreshing?: boolean;
      }
    >("usage.get", { session_id: usageSession ?? undefined, ...(refresh ? { refresh: true } : {}) });
    if (connection !== opts.client.initResult || usageSession !== opts.state().activeSessionId) return;
    if (res?.refreshing || res?.turn_quota?.pending) setUsageRefreshPending(true);
    if (res) {
      applyUsage(res);
      const serverRem =
        typeof res.cache_ttl_remaining_ms === "number"
          ? res.cache_ttl_remaining_ms
          : typeof res.cache_remaining_ms === "number"
            ? res.cache_remaining_ms
            : typeof res.remaining_ms === "number"
              ? res.remaining_ms
              : null;
      opts.dispatch({
        type: "usage.updated",
        quotaBuckets: res.quota_buckets,
        cacheTtlRemainingMs: serverRem,
        observedAtMs: Date.now(),
      });
    }
  };

  /** 额度读数平时最多缓存 3 分钟，这里要服务端马上重新读 / Quota readings are cached for up to 3 minutes; this asks for a new one now. */
  const refreshQuota = async () => {
    setQuotaRefreshing(true);
    const res = await opts.safeRpc(() => fetchUsageOnce(opts.client.initResult, true));
    if (!res.ok) setQuotaRefreshing(false);
  };

  const hasSystemHealth = createMemo(() =>
    supportsRpcMethod(
      opts.state().connection.advertisedMethods,
      opts.state().connection.unsupportedMethods,
      "system.health",
    ),
  );

  let healthBusy = false;
  const pollSystemHealth = async () => {
    if (!opts.ready() || !hasSystemHealth() || healthBusy) return;
    const connection = opts.client.initResult;
    healthBusy = true;
    try {
      const raw = await fetchSystemHealthRpc(opts.client);
      if (connection !== opts.client.initResult) return;
      setSystemHealth(normalizeSystemHealth(raw));
    } catch {
      // Graceful fallback on older servers or transient disconnect.
    } finally {
      healthBusy = false;
    }
  };

  createEffect(() => {
    if (!opts.ready() || !hasSystemHealth()) {
      if (!opts.ready()) setSystemHealth(null);
      return;
    }
    void pollSystemHealth();
    const stop = visibleTimer(() => void pollSystemHealth(), 20_000);
    onCleanup(stop);
  });

  onMount(() => {
    let usageBusy = false;
    let lastUsagePoll = 0;
    onCleanup(visibleClock(() => setNowMs(Date.now()), 1000));
    onCleanup(visibleClock(() => setSidebarNowMs(Date.now()), 30_000));
    const timer = visibleTimer(() => {
      const pollIntervalMs = opts.running() ? 3_000 : 15_000;
      if (
        opts.client.isConnected &&
        (usageRefreshPending() || Date.now() - lastUsagePoll > pollIntervalMs) &&
        !usageBusy
      ) {
        usageBusy = true;
        lastUsagePoll = Date.now();
        const usageSession = opts.state().activeSessionId;
        const usageConnection = opts.client.initResult;
        void opts.client
          .call<
            Partial<UsageResult> & {
              quota_buckets?: QuotaBucketStatus[];
              refreshing?: boolean;
            }
          >("usage.get", { session_id: usageSession ?? undefined })
          .then((res) => {
            if (usageConnection !== opts.client.initResult || usageSession !== opts.state().activeSessionId) return;
            applyUsage(res);
            const serverRem =
              typeof res.cache_ttl_remaining_ms === "number"
                ? res.cache_ttl_remaining_ms
                : typeof res.cache_remaining_ms === "number"
                  ? res.cache_remaining_ms
                  : typeof res.remaining_ms === "number"
                    ? res.remaining_ms
                    : null;
            opts.dispatch({
              type: "usage.updated",
              quotaBuckets: res.quota_buckets,
              cacheTtlRemainingMs: serverRem,
              observedAtMs: Date.now(),
            });
            setUsageRefreshPending(!!(res.refreshing || res.turn_quota?.pending));
          })
          .catch(() => setUsageRefreshPending(false))
          .finally(() => {
            usageBusy = false;
          });
      }
    }, 1000);
    onCleanup(timer);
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
    setTurnQuotaBySession((prev) => {
      if (!(sid in prev)) return prev;
      const next = { ...prev };
      delete next[sid];
      return next;
    });
    setLastStreamActivityBySession((prev) => {
      if (!(sid in prev)) return prev;
      const next = { ...prev };
      delete next[sid];
      return next;
    });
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
    hasSystemHealth,
    pollSystemHealth,
    applyUsage,
    fetchUsageOnce,
    quotaRefreshing,
    refreshQuota,
    noteStreamActivity,
    remainingCacheMs,
    promptCacheState,
    purgeUsageCaches,
  };
}
