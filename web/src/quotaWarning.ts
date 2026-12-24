import { createWeakAppendCache, runWeakAppendCache } from "./state/cache.ts";
import type { CurrentProvider, DurableEvent, QuotaBucketStatus } from "./types.ts";

/** The server's warning that a subscription window is nearly used up. */
export interface QuotaWarning {
  /** Id of the event: a later warning about the same window is a new one. */
  id: string;
  atMs: number;
  providerId: string;
  window: string;
  usedPercent: number;
  resetAtMs: number;
  message: string;
  /** Subagents that were told to wrap up, and those the notice did not reach. */
  told: string[];
  notReached: string[];
  /** The session itself used this quota, not one of its subagents. */
  own: boolean;
}

/** The field of a quota bucket that holds the current reading of a window. */
const READING_FIELD: Record<string, "five_hour" | "weekly"> = { five_hour: "five_hour", seven_day: "weekly" };

function subagentNames(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value.map((item) => String(item?.name ?? item?.id ?? item ?? "")).filter(Boolean);
}

function parseQuotaWarning(event: DurableEvent, backend: string | undefined): QuotaWarning | null {
  const data = event.data ?? {};
  if (event.type !== "provider.warning" || data.code !== "QUOTA_HIGH") return null;
  if (typeof data.used_percent !== "number" || typeof data.reset_at_ms !== "number") return null;
  const providerId = String(data.provider_id ?? "");
  return {
    id: event.event_id,
    atMs: event.at_ms,
    providerId,
    window: String(data.window ?? ""),
    usedPercent: data.used_percent,
    resetAtMs: data.reset_at_ms,
    message: String(data.message ?? ""),
    told: subagentNames(data.told),
    notReached: subagentNames(data.not_reached),
    own: providerId === backend,
  };
}

const warningsCache = createWeakAppendCache<{
  /** Provider of the latest run. */
  backend: string | undefined;
  latest: QuotaWarning[];
  out: QuotaWarning[];
}>();

/** The latest warning of each provider and window, without those of a provider the session has left. */
export function quotaWarnings(events: DurableEvent[]): QuotaWarning[] {
  return runWeakAppendCache(
    warningsCache,
    events,
    4,
    () => ({ backend: undefined, latest: [], out: [] }),
    (st, event) => {
      if (event.type === "run.started" && typeof event.data?.backend === "string") {
        if (event.data.backend === st.backend) return;
        st.backend = event.data.backend;
      } else {
        const warning = parseQuotaWarning(event, st.backend);
        if (!warning) return;
        const others = st.latest.filter((w) => w.providerId !== warning.providerId || w.window !== warning.window);
        st.latest = [...others, warning];
      }
      // Kept in `latest`: the server warns once per window, so the warning has to come back with the provider.
      st.out = st.latest.filter((w) => !w.own || w.providerId === st.backend);
    },
  ).out;
}

/** What a warning says now, or null when it no longer applies. */
export function currentQuotaWarning(
  warning: QuotaWarning,
  now: { buckets: Record<string, QuotaBucketStatus>; current: CurrentProvider | null; nowMs: number },
): { label: string; usedPercent: number } | null {
  if (warning.resetAtMs <= now.nowMs) return null;
  const ids = now.current?.provider_id === warning.providerId ? now.current.quota_bucket_ids : [];
  const bucket =
    ids.map((id) => now.buckets[id]).find(Boolean) ??
    Object.values(now.buckets).find((b) => b.provider_id === warning.providerId);
  const reading = bucket?.[READING_FIELD[warning.window]];
  const used = (reading?.observed_at_ms ?? 0) > warning.atMs ? reading?.used_percent : undefined;
  // Usage only grows inside a window. A clearly lower reading is another account, or a window that was reset early.
  if (used != null && used < warning.usedPercent - 1) return null;
  return { label: bucket?.label ?? warning.providerId, usedPercent: Math.max(used ?? 0, warning.usedPercent) };
}

/** What the server arranged. Its message starts with the reading, which the headline already gives. */
export function quotaWarningPlan(message: string): string {
  return message.replace(/^订阅额度提醒：/, "").replace(/^(周额度|5 小时额度)已用 [\d.]+%[，。]?/, "");
}
