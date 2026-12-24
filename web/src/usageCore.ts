import type { CacheHealthStatus, CacheKeepaliveStatus } from "./cacheKeepaliveCore.ts";
import type { CurrentProvider, QuotaBucketStatus, QuotaWindow } from "./types.ts";
export function latestChatGptFast(events: readonly { type: string; data: unknown }[]): boolean {
  for (let i = events.length - 1; i >= 0; i--) {
    const event = events[i];
    if (event.type !== "usage.recorded") continue;
    const usage = event.data as { provider_id?: unknown; requested_service_tier?: unknown } | null;
    if (usage?.provider_id === "chatgpt") return usage.requested_service_tier === "priority";
  }
  return false;
}

export function formatCountdown(ms: number | null): string {
  if (ms === null) return "暂不可用：尚无缓存活动";
  if (ms <= 0) return "缓存已过期";
  const totalSec = Math.ceil(ms / 1000);
  const min = Math.floor(totalSec / 60);
  const sec = totalSec % 60;
  return `${String(min).padStart(2, "0")}:${String(sec).padStart(2, "0")}`;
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
  /** Decayed server remaining ms (from usage.get cache_ttl_remaining_ms / cache_remaining_ms), or null if unknown. */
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
        detailLabel: `${formatCountdown(bestMs)} · 回合维持中`,
        shortLabel: formatCountdown(bestMs),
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
      detailLabel: formatCountdown(null),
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
        detailLabel: formatCountdown(0),
        shortLabel: "已过期",
        tone: "warn",
      };
    }
    return {
      status: "warm",
      remainingMs: bestMs,
      detailLabel: formatCountdown(bestMs),
      shortLabel: formatCountdown(bestMs),
      tone: "ok",
    };
  }

  if (input.serverCacheStatus === "expired" || input.cacheKeepalive?.cache_status === "expired") {
    return {
      status: "expired",
      remainingMs: 0,
      detailLabel: formatCountdown(0),
      shortLabel: "已过期",
      tone: "warn",
    };
  }

  return {
    status: "unknown",
    remainingMs: null,
    detailLabel: formatCountdown(null),
    shortLabel: "—",
    tone: "muted",
  };
}

/** Component-level safe fallback when rendered with primitive props (`cacheMs` + `turnRunning`). */
export function formatCacheDisplay(opts: {
  cacheMs: number | null;
  turnRunning?: boolean;
  cacheState?: PromptCacheState | null;
  cacheKeepalive?: CacheKeepaliveStatus | null;
}): PromptCacheState {
  if (opts.cacheState) return opts.cacheState;
  const active = Boolean(
    opts.turnRunning ||
      opts.cacheKeepalive?.turn_running === true ||
      opts.cacheKeepalive?.reason === "turn_running" ||
      opts.cacheKeepalive?.cache_status === "active_turn",
  );
  if (active) {
    if (opts.cacheMs !== null && opts.cacheMs > 0) {
      return {
        status: "active_turn",
        remainingMs: opts.cacheMs,
        detailLabel: `${formatCountdown(opts.cacheMs)} · 回合维持中`,
        shortLabel: formatCountdown(opts.cacheMs),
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
  const zeroTtl =
    (typeof opts.cacheKeepalive?.ttl_secs === "number" && opts.cacheKeepalive.ttl_secs <= 0) ||
    (typeof opts.cacheKeepalive?.ttl_ms === "number" && opts.cacheKeepalive.ttl_ms <= 0);
  const explicitUnknown = opts.cacheKeepalive?.cache_status === "unknown";
  if (opts.cacheMs === null || ((zeroTtl || explicitUnknown) && opts.cacheMs <= 0)) {
    return {
      status: "unknown",
      remainingMs: null,
      detailLabel: zeroTtl ? "暂不可用：缓存 TTL 未启用" : formatCountdown(null),
      shortLabel: "—",
      tone: "muted",
    };
  }
  if (opts.cacheMs <= 0) {
    return {
      status: "expired",
      remainingMs: 0,
      detailLabel: formatCountdown(0),
      shortLabel: "已过期",
      tone: "warn",
    };
  }
  return {
    status: "warm",
    remainingMs: opts.cacheMs,
    detailLabel: formatCountdown(opts.cacheMs),
    shortLabel: formatCountdown(opts.cacheMs),
    tone: "ok",
  };
}

/** Claude 订阅窗口没有 window_minutes，按已知 id 给中文名 / Chinese names for Claude window ids. */
const WINDOW_NAMES: Record<string, string> = {
  five_hour: "5 小时",
  seven_day: "7 天",
  seven_day_opus: "7 天 · Opus",
  seven_day_sonnet: "7 天 · Sonnet",
  seven_day_oauth_apps: "7 天 · 第三方应用",
};
export function quotaWindowName(id: string): string {
  return WINDOW_NAMES[id] ?? id;
}
export function quotaWindowLabel(window: QuotaWindow): string {
  const minutes = window.window_minutes;
  if (typeof minutes !== "number" || !Number.isFinite(minutes) || minutes <= 0) return quotaWindowName(window.id);
  if (minutes % 1440 === 0) return `${minutes / 1440} 天`;
  if (minutes % 60 === 0) return `${minutes / 60} 小时`;
  return `${minutes} 分钟`;
}

export function formatQuotaPool(qb: QuotaBucketStatus): string {
  const first = qb.windows[0];
  if (!first || first.used_percent === undefined)
    return "额度暂不可用（不代表无法对话）：" + (qb.unavailable_reason ?? "尚未取得额度数据");
  return `${Math.round(first.used_percent)}%`;
}

export interface ExpiringQuotaWindow {
  bucketId: string;
  bucketLabel: string;
  windowId: string;
  windowLabel: string;
  usedPercent: number;
  remainingPercent: number;
  resetAtMs: number;
  periodMinutes: number;
}

function inferWindowPeriodMinutes(window: QuotaWindow): number {
  if (
    typeof window.window_minutes === "number" &&
    Number.isFinite(window.window_minutes) &&
    window.window_minutes > 0
  ) {
    return window.window_minutes;
  }
  if (window.id === "five_hour" || window.id === "5h" || window.id.includes("5h")) return 300;
  if (window.id.startsWith("seven_day") || window.id === "weekly" || window.id.includes("weekly")) return 10080;
  return Number.MAX_SAFE_INTEGER;
}

/** 选出当前会话所用通道中最短周期且含有效剩余%和重置时间的额度窗口；无数据时返回 null。 */
export function selectExpiringQuotaWindow(params: {
  current?: CurrentProvider | null;
  buckets: Record<string, QuotaBucketStatus>;
  nowMs: number;
}): ExpiringQuotaWindow | null {
  const { current, buckets, nowMs } = params;
  if (!current || current.cache_only || !current.quota_bucket_ids.length) return null;
  const candidates: Array<ExpiringQuotaWindow & { secondaryRank: number }> = [];
  for (const bucketId of current.quota_bucket_ids) {
    const qb = buckets[bucketId];
    if (!qb?.windows?.length) continue;
    for (const w of qb.windows) {
      if (typeof w.used_percent !== "number" || !Number.isFinite(w.used_percent)) continue;
      if (typeof w.reset_at_ms !== "number" || !Number.isFinite(w.reset_at_ms) || w.reset_at_ms <= nowMs) continue;
      const usedPercent = Math.min(100, Math.max(0, w.used_percent));
      const remainingPercent = Math.max(0, Math.min(100, Math.round(100 - usedPercent)));
      candidates.push({
        bucketId,
        bucketLabel: qb.label || bucketId,
        windowId: w.id,
        windowLabel: quotaWindowLabel(w),
        usedPercent,
        remainingPercent,
        resetAtMs: w.reset_at_ms,
        periodMinutes: inferWindowPeriodMinutes(w),
        secondaryRank: qb.provider_id === "chatgpt" && w.id.includes(":") ? 1 : 0,
      });
    }
  }
  if (!candidates.length) return null;
  candidates.sort(
    (a, b) => a.secondaryRank - b.secondaryRank || a.periodMinutes - b.periodMinutes || a.resetAtMs - b.resetAtMs,
  );
  const { secondaryRank: _rank, ...best } = candidates[0];
  return best;
}

export function formatQuotaResetClock(resetAtMs: number, nowMs = Date.now()): string {
  const target = new Date(resetAtMs);
  const now = new Date(nowMs);
  const sameDay =
    target.getFullYear() === now.getFullYear() &&
    target.getMonth() === now.getMonth() &&
    target.getDate() === now.getDate();
  return sameDay
    ? target.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit", hour12: false })
    : target.toLocaleString("zh-CN", {
        month: "numeric",
        day: "numeric",
        hour: "2-digit",
        minute: "2-digit",
        hour12: false,
      });
}
