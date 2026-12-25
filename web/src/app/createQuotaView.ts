import { createMemo } from "solid-js";
import { getSessionTimelineProjection } from "../features/timeline/projection.ts";
import type { createUsagePolling } from "../features/usage/createUsagePolling.ts";
import type { PromptCacheState } from "../features/usage/promptCache.ts";
import { latestChatGptFast, selectExpiringQuotaWindow } from "../features/usage/quota.ts";
import type { AppState, DurableEvent, SessionView, TierBindingTarget, TurnUsageSummary } from "../types.ts";

const QUOTA_ORDER = ["agy:gemini", "claude:weekly", "gpt:subscription"];

/** What the views of the quotas show, and what the last turn used. */
export function createQuotaView(deps: {
  state: () => AppState;
  running: () => boolean;
  activeSession: () => SessionView | null;
  activeEvents: () => DurableEvent[];
  currentTarget: () => TierBindingTarget;
  usage: ReturnType<typeof createUsagePolling>;
  cacheState: () => PromptCacheState;
}) {
  const { state, running, activeSession, activeEvents, currentTarget, usage } = deps;
  const completedRunUsage = createMemo(() => {
    let last: TurnUsageSummary | undefined;
    for (const u of getSessionTimelineProjection(activeEvents()).turnUsages.values()) last = u;
    return last;
  });
  const liveActiveTurnUsage = createMemo(() => (running() ? (usage.activeTurnUsage() ?? undefined) : undefined));
  const quotaProps = createMemo(() => ({
    current:
      running() || usage.currentProvider()?.provider_id === currentTarget().provider_id
        ? usage.currentProvider()
        : null,
    order: QUOTA_ORDER,
    chatGptFast: latestChatGptFast(activeEvents()),
    buckets: state().quotaBuckets,
    cacheState: deps.cacheState(),
    cacheKeepalive: usage.cacheKeepalive(),
    cacheEvents: activeEvents(),
    turnRunning: running(),
    connection: state().connection.status,
    onRefresh: () => void usage.refreshQuota(),
    refreshing: usage.quotaRefreshing(),
    deviceId: state().connection.device?.id,
  }));
  return {
    quotaProps,
    expiringQuota: () =>
      activeSession()
        ? selectExpiringQuotaWindow({
            current: quotaProps().current,
            buckets: state().quotaBuckets,
            nowMs: usage.nowMs(),
          })
        : null,
    liveActiveTurnUsage,
    lastRunUsage: createMemo(() => liveActiveTurnUsage() ?? completedRunUsage()),
  };
}
