import { formatCountdown } from "../../lib/format/time.ts";
import type { CacheHealthStatus, CacheKeepaliveStatus } from "../../types.ts";

/** The time until the prompt cache expires. */
export function cacheCountdown(ms: number | null): string {
  if (ms === null) return "暂不可用：尚无缓存活动";
  return ms <= 0 ? "缓存已过期" : formatCountdown(ms);
}

/** 本回合最近一次真实请求（context.usage / usage.recorded）的时间 / Last real request in the run. */
export function lastRealRequestAtMs(
  events: readonly { type: string; run_id?: string | null; at_ms?: number }[],
  runId: string | null | undefined,
): number | null {
  if (!runId) return null;
  let last: number | null = null;
  for (const e of events) {
    if (
      (e.type === "context.usage" || e.type === "usage.recorded") &&
      e.run_id === runId &&
      typeof e.at_ms === "number"
    )
      last = Math.max(last ?? 0, e.at_ms);
  }
  return last;
}

export function runCacheRemainingMs(lastAtMs: number | null, ttlSecs: number, nowMs: number): number | null {
  return lastAtMs === null ? null : Math.max(0, lastAtMs + ttlSecs * 1000 - nowMs);
}

const ACTIVE_TURN_ACTIVITY_EVENTS: ReadonlySet<string> = new Set([
  "context.usage",
  "usage.recorded",
  "step.started",
  "message.started",
  "message.part",
  "message.finalized",
  "tool.state",
  "run.started",
]);

function validTs(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

/**
 * Latest real cache-refreshing activity timestamp across durable events, live deltas,
 * and server keepalive/usage payloads.
 */
export function latestCacheActivityAtMs(opts: {
  events?: readonly { type: string; run_id?: string | null; at_ms?: number; data?: Record<string, unknown> }[];
  activeRunId?: string | null;
  turnRunning?: boolean;
  serverLastActivityMs?: number | null;
  contextUsageObservedAtMs?: number | null;
  activeStreamLastDeltaAtMs?: number | null;
}): number | null {
  let latest: number | null = null;
  const bump = (ts: unknown) => {
    const v = validTs(ts);
    if (v !== null) latest = latest === null ? v : Math.max(latest, v);
  };
  bump(opts.serverLastActivityMs);
  bump(opts.contextUsageObservedAtMs);
  if (opts.turnRunning) bump(opts.activeStreamLastDeltaAtMs);

  const events = opts.events;
  if (events && events.length > 0) {
    const runId = opts.activeRunId ?? null;
    for (let i = events.length - 1; i >= 0; i--) {
      const e = events[i];
      const ts = validTs(e.at_ms);
      if (ts === null) continue;
      if (e.type === "context.usage" || e.type === "usage.recorded") {
        // Real metered request — always relevant, especially for active run or just-finished turn.
        if (!runId || e.run_id === runId || !opts.turnRunning) {
          bump(ts);
          break;
        }
      } else if (opts.turnRunning && ACTIVE_TURN_ACTIVITY_EVENTS.has(e.type)) {
        if (!runId || e.run_id === runId) {
          bump(ts);
        }
      }
      if (latest !== null && ts < latest) break;
    }
    if (runId) bump(lastRealRequestAtMs(events, runId));
  }
  return latest;
}

export interface PromptCacheState {
  status: CacheHealthStatus;
  remainingMs: number | null;
  /** Full text for Inspector "保活与缓存守卫" & QuotaDetails popover. */
  detailLabel: string;
  /** Compact text for Sidebar QuotaIndicator pill. */
  shortLabel: string;
  tone: "ok" | "warn" | "muted";
}

export interface ResolvePromptCacheInput {
  turnRunning: boolean;
  /** What is left now: cache_ttl_remaining_ms of usage.get minus the time since that answer; null when unknown. */
  serverRemainingMs: number | null;
  serverCacheStatus?: string | null;
  serverLastActivityMs?: number | null;
  serverTtlMs?: number | null;
  serverExpiresAtMs?: number | null;
  cacheKeepalive?: CacheKeepaliveStatus | null;
  observedAtMs?: number | null;
  events?: readonly { type: string; run_id?: string | null; at_ms?: number; data?: Record<string, unknown> }[];
  activeRunId?: string | null;
  contextUsageObservedAtMs?: number | null;
  activeStreamLastDeltaAtMs?: number | null;
  fallbackTtlSecs?: number | null;
  nowMs: number;
}

/**
 * Unified prompt-cache state resolver shared by the Sidebar QuotaIndicator, QuotaDetails,
 * and WorkbenchInspector Context card.
 *
 * Invariant: While a turn is actively running (`turnRunning` / `reason === "turn_running"` /
 * `cache_status === "active_turn"`), NEVER display contradictory "缓存已过期" / "已过期".
 */
export function resolvePromptCacheState(input: ResolvePromptCacheInput): PromptCacheState {
  const isActiveTurn = Boolean(
    input.turnRunning ||
      input.cacheKeepalive?.turn_running === true ||
      input.cacheKeepalive?.reason === "turn_running" ||
      input.serverCacheStatus === "active_turn" ||
      input.cacheKeepalive?.cache_status === "active_turn",
  );

  const explicitZeroTtl =
    (typeof input.serverTtlMs === "number" && input.serverTtlMs <= 0) ||
    (typeof input.cacheKeepalive?.ttl_ms === "number" && input.cacheKeepalive.ttl_ms <= 0) ||
    (typeof input.cacheKeepalive?.ttl_secs === "number" && input.cacheKeepalive.ttl_secs <= 0);
  const serverExplicitUnknown =
    input.serverCacheStatus === "unknown" || input.cacheKeepalive?.cache_status === "unknown";

  const serverTtlSecs =
    typeof input.serverTtlMs === "number" && Number.isFinite(input.serverTtlMs) && input.serverTtlMs > 0
      ? Math.round(input.serverTtlMs / 1000)
      : typeof input.cacheKeepalive?.ttl_ms === "number" &&
          Number.isFinite(input.cacheKeepalive.ttl_ms) &&
          input.cacheKeepalive.ttl_ms > 0
        ? Math.round(input.cacheKeepalive.ttl_ms / 1000)
        : null;
  const keepaliveTtlSecs =
    typeof input.cacheKeepalive?.ttl_secs === "number" &&
    Number.isFinite(input.cacheKeepalive.ttl_secs) &&
    input.cacheKeepalive.ttl_secs > 0
      ? input.cacheKeepalive.ttl_secs
      : null;
  const rawTtl = keepaliveTtlSecs ?? serverTtlSecs ?? input.fallbackTtlSecs ?? 300;
  const ttlSecs = typeof rawTtl === "number" && Number.isFinite(rawTtl) && rawTtl > 0 ? rawTtl : 300;

  const candidates: number[] = [];
  if (typeof input.serverRemainingMs === "number" && Number.isFinite(input.serverRemainingMs)) {
    if (input.serverRemainingMs > 0 || (!explicitZeroTtl && !serverExplicitUnknown)) {
      candidates.push(Math.max(0, input.serverRemainingMs));
    }
  }
  if (typeof input.serverExpiresAtMs === "number" && Number.isFinite(input.serverExpiresAtMs)) {
    const rem = Math.max(0, input.serverExpiresAtMs - input.nowMs);
    if (rem > 0 || (!explicitZeroTtl && !serverExplicitUnknown)) candidates.push(rem);
  }
  if (typeof input.cacheKeepalive?.remaining_ms === "number" && Number.isFinite(input.cacheKeepalive.remaining_ms)) {
    const elapsed = validTs(input.observedAtMs) !== null ? Math.max(0, input.nowMs - input.observedAtMs!) : 0;
    const rem = Math.max(0, input.cacheKeepalive.remaining_ms - elapsed);
    if (rem > 0 || (!explicitZeroTtl && !serverExplicitUnknown)) candidates.push(rem);
  }
  if (typeof input.cacheKeepalive?.expires_at_ms === "number" && Number.isFinite(input.cacheKeepalive.expires_at_ms)) {
    const rem = Math.max(0, input.cacheKeepalive.expires_at_ms - input.nowMs);
    if (rem > 0 || (!explicitZeroTtl && !serverExplicitUnknown)) candidates.push(rem);
  }

  const latestActivity = latestCacheActivityAtMs({
    events: input.events,
    activeRunId: input.activeRunId,
    turnRunning: isActiveTurn,
    serverLastActivityMs: input.serverLastActivityMs ?? input.cacheKeepalive?.last_activity_ms ?? null,
    contextUsageObservedAtMs: input.contextUsageObservedAtMs,
    activeStreamLastDeltaAtMs: input.activeStreamLastDeltaAtMs,
  });
  if (latestActivity !== null && !explicitZeroTtl) {
    const computed = runCacheRemainingMs(latestActivity, ttlSecs, input.nowMs);
    if (computed !== null && (computed > 0 || !serverExplicitUnknown)) candidates.push(computed);
  }

  if (isActiveTurn) {
    const positive = candidates.filter((v) => v > 0);
    const bestMs = positive.length > 0 ? Math.max(...positive) : null;
    if (bestMs !== null) {
      return {
        status: "active_turn",
        remainingMs: bestMs,
        detailLabel: `${cacheCountdown(bestMs)} · 回合维持中`,
        shortLabel: cacheCountdown(bestMs),
        tone: "ok",
      };
    }
    return {
      status: "active_turn",
      remainingMs: null,
      detailLabel: "回合维持中",
      shortLabel: "维持中",
      tone: "ok",
    };
  }

  if (explicitZeroTtl && !candidates.some((v) => v > 0)) {
    return {
      status: "unknown",
      remainingMs: null,
      detailLabel: "暂不可用：缓存 TTL 未启用",
      shortLabel: "—",
      tone: "muted",
    };
  }

  if (serverExplicitUnknown && !candidates.some((v) => v > 0)) {
    return {
      status: "unknown",
      remainingMs: null,
      detailLabel: cacheCountdown(null),
      shortLabel: "—",
      tone: "muted",
    };
  }

  if (candidates.length > 0) {
    const bestMs = Math.max(...candidates);
    if (bestMs <= 0) {
      return {
        status: "expired",
        remainingMs: 0,
        detailLabel: cacheCountdown(0),
        shortLabel: "已过期",
        tone: "warn",
      };
    }
    return {
      status: "warm",
      remainingMs: bestMs,
      detailLabel: cacheCountdown(bestMs),
      shortLabel: cacheCountdown(bestMs),
      tone: "ok",
    };
  }

  if (input.serverCacheStatus === "expired" || input.cacheKeepalive?.cache_status === "expired") {
    return {
      status: "expired",
      remainingMs: 0,
      detailLabel: cacheCountdown(0),
      shortLabel: "已过期",
      tone: "warn",
    };
  }

  return {
    status: "unknown",
    remainingMs: null,
    detailLabel: cacheCountdown(null),
    shortLabel: "—",
    tone: "muted",
  };
}
