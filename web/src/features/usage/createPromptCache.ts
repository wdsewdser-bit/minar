import { createMemo, createSignal } from "solid-js";
import { omitKey } from "../../lib/record.ts";
import type { AppState, DurableEvent, SessionView, TierBindingTarget } from "../../types.ts";
import type { createUsagePolling } from "./createUsagePolling.ts";
import { resolvePromptCacheState } from "./promptCache.ts";

/** What is left of the prompt cache of the open session. It counts down between two answers of the server. */
export function createPromptCache(deps: {
  state: () => AppState;
  running: () => boolean;
  activeSession: () => SessionView | null;
  activeEvents: () => DurableEvent[];
  currentTarget: () => TierBindingTarget;
  usage: Pick<ReturnType<typeof createUsagePolling>, "answer" | "contextUsage" | "nowMs">;
}) {
  const { state, usage } = deps;
  /** When text arrived last, by session. */
  const [lastDeltaMs, setLastDeltaMs] = createSignal<Record<string, number>>({});

  const modelTtlSecs = createMemo(() => {
    const { provider_id, model_id } = deps.currentTarget();
    return state().availableModels.find((m) => m.provider_id === provider_id && m.model_id === model_id)
      ?.default_cache_ttl_secs;
  });

  const cacheState = createMemo(() => {
    const session = deps.activeSession();
    const answer = usage.answer();
    return resolvePromptCacheState({
      turnRunning: deps.running() || !!answer.turn_running,
      serverRemainingMs: state().cacheTtlRemainingMs,
      serverCacheStatus: answer.cache_status,
      serverLastActivityMs: answer.cache_last_activity_ms,
      serverTtlMs: answer.cache_ttl_ms,
      serverExpiresAtMs: answer.cache_expires_at_ms,
      cacheKeepalive: answer.cache_keepalive,
      observedAtMs: state().cacheTtlObservedAtMs,
      events: deps.activeEvents(),
      activeRunId: session?.activeRunId,
      contextUsageObservedAtMs: usage.contextUsage()?.observed_at_ms,
      activeStreamLastDeltaAtMs: session && lastDeltaMs()[session.session_id],
      fallbackTtlSecs: modelTtlSecs(),
      nowMs: usage.nowMs(),
    });
  });

  return {
    cacheState,
    /** Twice a second is enough for a countdown in seconds. */
    noteStreamActivity: (sessionId: string) => {
      const now = Date.now();
      if ((lastDeltaMs()[sessionId] ?? 0) < now - 500) setLastDeltaMs((prev) => ({ ...prev, [sessionId]: now }));
    },
    forgetSession: (sessionId: string) => setLastDeltaMs((prev) => omitKey(prev, sessionId)),
  };
}
