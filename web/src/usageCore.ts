import type {QuotaBucketStatus} from "./types.ts";
export function formatCountdown(ms: number | null): string {
  if (ms === null) return "暂不可用：尚无缓存活动";
  if (ms <= 0) return "缓存已过期";
  const totalSec = Math.ceil(ms / 1000);
  const min = Math.floor(totalSec / 60);
  const sec = totalSec % 60;
  return `${String(min).padStart(2, "0")}:${String(sec).padStart(2, "0")}`;
}

export function formatQuotaPool(qb: QuotaBucketStatus): string {
  const first = qb.windows[0];
  if (!first || first.used_percent === undefined) return "额度暂不可用（不代表无法对话）："+(qb.unavailable_reason ?? "尚未取得额度数据");
  return `${Math.round(first.used_percent)}%`;
}

