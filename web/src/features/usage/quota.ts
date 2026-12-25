import { serverText } from "../../i18n/serverText.ts";
import { count, t } from "../../i18n/translate.ts";
import type { CurrentProvider, QuotaBucketStatus, QuotaWindow } from "../../types.ts";

export function latestChatGptFast(events: readonly { type: string; data: unknown }[]): boolean {
  for (let i = events.length - 1; i >= 0; i--) {
    const event = events[i];
    if (event.type !== "usage.recorded") continue;
    const usage = event.data as { provider_id?: unknown; requested_service_tier?: unknown } | null;
    if (usage?.provider_id === "chatgpt") return usage.requested_service_tier === "priority";
  }
  return false;
}

/** Chinese names for Claude window ids. */
const WINDOW_NAMES: Record<string, string> = {
  five_hour: t("5 hours"),
  seven_day: t("7 days"),
  seven_day_opus: t("7 days · Opus"),
  seven_day_sonnet: t("7 days · Sonnet"),
  seven_day_oauth_apps: t("7 days · other apps"),
};

export function quotaWindowName(id: string): string {
  return WINDOW_NAMES[id] ?? id;
}

export function quotaWindowLabel(window: QuotaWindow): string {
  const minutes = window.window_minutes;
  if (typeof minutes !== "number" || !Number.isFinite(minutes) || minutes <= 0) return quotaWindowName(window.id);
  if (minutes % 1440 === 0) return count(minutes / 1440, "{n} day", "{n} days");
  if (minutes % 60 === 0) return count(minutes / 60, "{n} hour", "{n} hours");
  return count(minutes, "{n} minute", "{n} minutes");
}

export function formatQuotaPool(qb: QuotaBucketStatus): string {
  const first = qb.windows[0];
  if (!first || first.used_percent === undefined)
    return t("The quota is not known (you can still chat): {reason}", {
      reason: serverText(qb.unavailable_reason ?? t("no quota data yet")),
    });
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

/**
 * The shortest quota window of the channel this session uses that has a remaining percentage and a reset
 * time; else null.
 */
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

/** The resident meter shows the most constrained pool, never a sum. */
export function worstQuotaPercent(
  buckets: Array<{ windows: Array<{ used_percent?: number }> } | undefined>,
): number | null {
  let worst: number | null = null;
  for (const bucket of buckets) {
    for (const window of bucket?.windows ?? []) {
      const used = window.used_percent;
      if (typeof used === "number" && Number.isFinite(used)) worst = worst === null ? used : Math.max(worst, used);
    }
  }
  return worst;
}
