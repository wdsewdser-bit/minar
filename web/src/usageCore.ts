import type {QuotaBucketStatus, QuotaWindow} from "./types.ts";
export function formatCountdown(ms: number | null): string {
  if (ms === null) return "暂不可用：尚无缓存活动";
  if (ms <= 0) return "缓存已过期";
  const totalSec = Math.ceil(ms / 1000);
  const min = Math.floor(totalSec / 60);
  const sec = totalSec % 60;
  return `${String(min).padStart(2, "0")}:${String(sec).padStart(2, "0")}`;
}

export function quotaWindowLabel(window: QuotaWindow): string {
  const minutes = window.window_minutes;
  if (typeof minutes !== "number" || !Number.isFinite(minutes) || minutes <= 0) return window.id;
  if (minutes % 1440 === 0) return `${minutes / 1440} 天`;
  if (minutes % 60 === 0) return `${minutes / 60} 小时`;
  return `${minutes} 分钟`;
}

export function formatQuotaPool(qb: QuotaBucketStatus): string {
  const first = qb.windows[0];
  if (!first || first.used_percent === undefined) return "额度暂不可用（不代表无法对话）："+(qb.unavailable_reason ?? "尚未取得额度数据");
  return `${Math.round(first.used_percent)}%`;
}

