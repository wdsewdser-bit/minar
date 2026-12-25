import { locale, t } from "../../i18n/translate.ts";
import type { DurableEvent, TurnQuotaReadings } from "../../types.ts";
import { getSessionTimelineProjection } from "./projection.ts";

export const TURN_QUOTA_HINT = t(
  "This is the reading of the whole account. It includes other sessions of the same time and is not what this turn alone has used.",
);

const QUOTA_LABELS: Record<string, string> = {
  five_hour: t("5-hour quota"),
  seven_day: t("Weekly quota"),
  seven_day_sonnet: t("Weekly Sonnet quota"),
  seven_day_opus: t("Weekly Opus quota"),
  seven_day_oauth_apps: t("Weekly app quota"),
};

const quotaFormat = new Intl.NumberFormat(locale, { maximumFractionDigits: 2 });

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
          ? t("window was reset")
          : w.status === "stale"
            ? t("reading is out of date")
            : w.status === "reset_unknown"
              ? t("time of the reset unknown")
              : t("no reading");
      const change =
        end && w.status === "ok" && typeof delta === "number" && Number.isFinite(delta) && delta >= 0
          ? "+" + quotaFormat.format(delta)
          : reason;
      return [
        t("{name} used {from}→{to} ({change})", {
          name: QUOTA_LABELS[w.id],
          from: quotaPercent(end ? w.start : w),
          to: quotaPercent(w.end),
          change,
        }),
      ];
    });
    result.set(id, lines.length ? lines : [t("Quota of the subscription: no reading")]);
  }
  if (!hasLatest) proj.quotaDefaultBox.value = result;
  return result;
}
