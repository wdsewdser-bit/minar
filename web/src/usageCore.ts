import type {QuotaBucketStatus, QuotaWindow} from "./types.ts";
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

