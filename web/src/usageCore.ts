import type {CurrentProvider, QuotaBucketStatus, QuotaWindow} from "./types.ts";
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
export function lastRealRequestAtMs(events: readonly { type: string; run_id?: string | null; at_ms?: number }[], runId: string | null | undefined): number | null {
  if (!runId) return null;
  let last: number | null = null;
  for (const e of events) {
    if ((e.type === "context.usage" || e.type === "usage.recorded") && e.run_id === runId && typeof e.at_ms === "number") last = Math.max(last ?? 0, e.at_ms);
  }
  return last;
}
export function runCacheRemainingMs(lastAtMs: number | null, ttlSecs: number, nowMs: number): number | null {
  return lastAtMs === null ? null : Math.max(0, lastAtMs + ttlSecs * 1000 - nowMs);
}

/** Claude 订阅窗口没有 window_minutes，按已知 id 给中文名 / Chinese names for Claude window ids. */
const WINDOW_NAMES: Record<string, string> = { five_hour: "5 小时", seven_day: "7 天", seven_day_opus: "7 天 · Opus", seven_day_sonnet: "7 天 · Sonnet", seven_day_oauth_apps: "7 天 · 第三方应用" };
export function quotaWindowLabel(window: QuotaWindow): string {
  const minutes = window.window_minutes;
  if (typeof minutes !== "number" || !Number.isFinite(minutes) || minutes <= 0) return WINDOW_NAMES[window.id] ?? window.id;
  if (minutes % 1440 === 0) return `${minutes / 1440} 天`;
  if (minutes % 60 === 0) return `${minutes / 60} 小时`;
  return `${minutes} 分钟`;
}

export function formatQuotaPool(qb: QuotaBucketStatus): string {
  const first = qb.windows[0];
  if (!first || first.used_percent === undefined) return "额度暂不可用（不代表无法对话）："+(qb.unavailable_reason ?? "尚未取得额度数据");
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
  if (typeof window.window_minutes === "number" && Number.isFinite(window.window_minutes) && window.window_minutes > 0) {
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
  candidates.sort((a, b) =>
    a.secondaryRank - b.secondaryRank
    || a.periodMinutes - b.periodMinutes
    || a.resetAtMs - b.resetAtMs
  );
  const { secondaryRank: _rank, ...best } = candidates[0];
  return best;
}

export function formatQuotaResetClock(resetAtMs: number, nowMs = Date.now()): string {
  const target = new Date(resetAtMs);
  const now = new Date(nowMs);
  const sameDay = target.getFullYear() === now.getFullYear()
    && target.getMonth() === now.getMonth()
    && target.getDate() === now.getDate();
  return sameDay
    ? target.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit", hour12: false })
    : target.toLocaleString("zh-CN", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
}

