import { createEffect, createMemo, createSignal, on, onCleanup, onMount } from "solid-js";
import { omitKey } from "../../lib/record.ts";
import { visibleClock, visibleTimer } from "../../lib/visibility.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { StateAction } from "../../state/actions.ts";
import type { AppState, SessionView, TurnQuotaReadings, TurnUsageSummary, UsageResult } from "../../types.ts";
import { selectContextUsage } from "./contextUsage.ts";
import { createLifetimeUsagePolling } from "./createLifetimeUsagePolling.ts";
import { parseTurnUsage } from "./turnUsage.ts";

const RUNNING_PACE_MS = 3_000;
const IDLE_PACE_MS = 15_000;

const summary = (usage: TurnUsageSummary | null | undefined) => (usage ? parseTurnUsage({ usage }) : null);

/** Reads usage.get for the open session: its quotas, its context and its prompt cache. */
export function createUsagePolling(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  running: () => boolean;
  activeSession: () => SessionView | null;
}) {
  const { client, state, dispatch, running, activeSession } = deps;
  const lifetime = createLifetimeUsagePolling({
    client,
    ready: deps.ready,
    sessionId: () => state().activeSessionId,
    running,
  });
  /** The last answer for the open session. */
  const [answer, setAnswer] = createSignal<Partial<UsageResult>>({});
  /** The user asked for a new reading of the quota and it is not there yet. */
  const [quotaRefreshing, setQuotaRefreshing] = createSignal(false);
  /** The quota before and after each turn, by session. */
  const [turnQuotaBySession, setTurnQuotaBySession] = createSignal<Record<string, TurnQuotaReadings>>({});
  const [nowMs, setNowMs] = createSignal(Date.now());
  const [sidebarNowMs, setSidebarNowMs] = createSignal(Date.now());

  let reading = false;
  let wanted = false;
  let lastReadMs = 0;
  /** Something changed: read again within a second. */
  const readSoon = () => {
    wanted = true;
  };

  /** Reads the usage of the open session. An answer from before a reconnect or a change of the session is dropped. */
  const readUsage = async (refresh = false) => {
    const connection = client.initResult;
    const sessionId = state().activeSessionId;
    reading = true;
    lastReadMs = Date.now();
    // Whatever asks for a reading from here on needs another one.
    wanted = false;
    try {
      const next = await client.call("usage.get", {
        session_id: sessionId ?? undefined,
        ...(refresh ? { refresh: true } : {}),
      });
      if (connection !== client.initResult || sessionId !== state().activeSessionId) return;
      if (!next.refreshing) setQuotaRefreshing(false);
      if (next.refreshing || next.turn_quota?.pending) readSoon();
      setAnswer(next);
      dispatch({
        type: "usage.updated",
        quotaBuckets: next.quota_buckets,
        cacheTtlRemainingMs: next.cache_ttl_remaining_ms ?? null,
        observedAtMs: Date.now(),
      });
      const quota = next.turn_quota;
      if (quota && Object.keys(quota.readings).length)
        setTurnQuotaBySession((prev) => ({
          ...prev,
          [quota.session_id]: { ...prev[quota.session_id], ...quota.readings },
        }));
    } finally {
      reading = false;
    }
  };

  /** The server keeps quota readings for up to 3 minutes; this asks for a new one now. */
  const refreshQuota = async () => {
    setQuotaRefreshing(true);
    const res = await deps.safeRpc(() => readUsage(true));
    if (!res.ok) setQuotaRefreshing(false);
  };

  onMount(() => {
    onCleanup(visibleClock(() => setNowMs(Date.now()), 1000));
    onCleanup(visibleClock(() => setSidebarNowMs(Date.now()), 30_000));
    onCleanup(
      visibleTimer(() => {
        if (reading || !client.isConnected) return;
        const pace = running() ? RUNNING_PACE_MS : IDLE_PACE_MS;
        if (wanted || Date.now() - lastReadMs > pace) void readUsage().catch(() => undefined);
      }, 1000),
    );
  });

  createEffect(
    on(
      () => state().activeSessionId,
      () => {
        setAnswer({});
        dispatch({ type: "usage.updated", cacheTtlRemainingMs: null, observedAtMs: Date.now() });
        readSoon();
      },
    ),
  );

  /** Changes with the context of the open session, and when a turn starts or ends. */
  const progress = createMemo(() => {
    const session = activeSession();
    return session && `${session.session_id}:${session.contextUsageSeq ?? ""}:${running()}`;
  });
  createEffect(
    on(progress, (now) => {
      if (now && deps.ready()) readSoon();
    }),
  );

  const contextUsage = createMemo(() => {
    const { context_usage: usage, context_usage_view_revision: revision } = answer();
    const session = activeSession();
    return selectContextUsage(session?.contextUsage, session?.contextUsageSeq, usage ? { usage, revision } : null);
  });

  return {
    lifetimeUsage: lifetime.value,
    lifetimeLoading: lifetime.loading,
    refreshLifetime: lifetime.refresh,
    nowMs,
    sidebarNowMs,
    answer,
    cacheKeepalive: () => answer().cache_keepalive ?? null,
    currentProvider: () => answer().current_provider ?? null,
    contextUsage,
    activeTurnUsage: createMemo(() => summary(answer().active_turn_usage)),
    sessionUsage: createMemo(() => summary(answer().session_usage)),
    turnQuotaBySession,
    readUsage,
    readSoon,
    quotaRefreshing,
    refreshQuota,
    forgetSession: (sessionId: string) => setTurnQuotaBySession((prev) => omitKey(prev, sessionId)),
  };
}
