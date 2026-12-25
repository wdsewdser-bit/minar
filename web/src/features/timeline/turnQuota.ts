import type { DurableEvent, TurnQuotaReadings } from "../../types.ts";
import { getSessionTimelineProjection } from "./projection.ts";

export const TURN_QUOTA_HINT = "这是账号级读数，包含同时段其他会话的消耗，不等于本回合单独扣除的额度。";

const QUOTA_LABELS: Record<string, string> = {
  five_hour: "5 小时额度",
  seven_day: "周额度",
  seven_day_sonnet: "Sonnet 周额度",
  seven_day_opus: "Opus 周额度",
  seven_day_oauth_apps: "应用周额度",
};

const quotaFormat = new Intl.NumberFormat("zh-CN", { maximumFractionDigits: 2 });

const quotaObject = (value: unknown) => (value ?? {}) as Record<string, unknown>;

function quotaPercent(value: unknown): string {
  const w = quotaObject(value);
  return w.status === "ok" && typeof w.used_percent === "number" && w.used_percent >= 0 && w.used_percent <= 100
    ? quotaFormat.format(w.used_percent) + "%"
    : "—";
}

/** Terminal history includes settled readings; usage.get can fill them after live delivery. */
export function turnQuotaByRun(events: DurableEvent[], latest: TurnQuotaReadings = {}): Map<string, string[]> {
  const proj = getSessionTimelineProjection(events);
  const hasLatest = Object.keys(latest).length > 0;
  if (!hasLatest && proj.quotaDefaultBox.value) return proj.quotaDefaultBox.value;
  const result = new Map<string, string[]>();
  for (const [id, finished] of proj.quotaTerminal) {
    const end = latest[id] ?? (finished.data.quota_reading as Record<string, unknown> | undefined);
    const start = proj.quotaStarts.get(id)?.data;
    if (!end && !start) continue;
    const data = end ?? start;
    const windows = Array.isArray(data?.windows) ? data.windows : [];
    const lines = windows.flatMap((value: unknown) => {
      const w = quotaObject(value);
      if (typeof w.id !== "string" || !Object.hasOwn(QUOTA_LABELS, w.id)) return [];
      const delta = w.delta_percent;
      const reason =
        w.status === "reset"
          ? "窗口已重置"
          : w.status === "stale"
            ? "读数已过期"
            : w.status === "reset_unknown"
              ? "重置时间未知"
              : "缺少读数";
      const change =
        end && w.status === "ok" && typeof delta === "number" && Number.isFinite(delta) && delta >= 0
          ? "+" + quotaFormat.format(delta)
          : reason;
      return [
        QUOTA_LABELS[w.id] +
          "已用 " +
          quotaPercent(end ? w.start : w) +
          "→" +
          quotaPercent(w.end) +
          "（" +
          change +
          "）",
      ];
    });
    result.set(id, lines.length ? lines : ["订阅额度：未取得读数"]);
  }
  if (!hasLatest) proj.quotaDefaultBox.value = result;
  return result;
}
