import { serverText } from "../../i18n/serverText.ts";
import { createFoldCache, foldEvents } from "../../state/foldEvents.ts";
import type { DurableEvent, QuotaBucketStatus } from "../../types.ts";

/** What became of the notice that asks a running subagent to finish its work. */
export type ChildNoticeState = "told" | "not_reached" | "overdue";

export interface QuotaChild {
  id: string;
  name: string;
  state: ChildNoticeState;
}

/** The server's warning that a subscription window is nearly used up. */
export interface QuotaWarning {
  /** Id of the event: a later warning about the same window is a new one. */
  id: string;
  atMs: number;
  providerId: string;
  /** The bucket that holds the current reading. Empty in events from before version 1.0. */
  bucketId: string;
  window: string;
  usedPercent: number;
  resetAtMs: number;
  message: string;
  /** The running subagents that use this quota. */
  children: QuotaChild[];
  /** The session itself used this quota, not one of its subagents. */
  own: boolean;
}

/** The field of a quota bucket that holds the current reading of a window. */
const READING_FIELD: Record<string, "five_hour" | "weekly"> = { five_hour: "five_hour", seven_day: "weekly" };

function parseQuotaWarning(event: DurableEvent, backend: string | undefined): QuotaWarning | null {
  const data = event.data ?? {};
  const aboutChild = data.code === "QUOTA_CHILD_NOTICE";
  if (event.type !== "provider.warning" || !(aboutChild || data.code === "QUOTA_HIGH")) return null;
  if (typeof data.used_percent !== "number" || typeof data.reset_at_ms !== "number") return null;
  const providerId = String(data.provider_id ?? "");
  return {
    id: event.event_id,
    atMs: event.at_ms,
    providerId,
    bucketId: String(data.quota_bucket_id ?? ""),
    window: String(data.window ?? ""),
    usedPercent: data.used_percent,
    resetAtMs: data.reset_at_ms,
    message: aboutChild ? "" : String(data.message ?? ""),
    children: aboutChild
      ? [{ id: String(data.child_id), name: String(data.child_name), state: data.state as ChildNoticeState }]
      : [],
    own: !aboutChild && providerId === backend,
  };
}

const sameWindow = (a: QuotaWarning, b: QuotaWarning) =>
  a.providerId === b.providerId && a.bucketId === b.bucketId && a.window === b.window;

/** The server reports the session and each of its subagents in separate events, in any order. */
function joinWarnings(known: QuotaWarning | undefined, next: QuotaWarning): QuotaWarning {
  // A window that was still open at the time of the new event is the same window.
  if (!known || known.resetAtMs <= next.atMs) return next;
  const [child] = next.children;
  if (!child) return { ...next, children: known.children };
  return { ...known, children: [...known.children.filter((c) => c.id !== child.id), child] };
}

const warningsCache = createFoldCache<{
  /** Provider of the latest run. */
  backend: string | undefined;
  latest: QuotaWarning[];
  out: QuotaWarning[];
}>();

/** The latest warning of each bucket and window, without those of a provider the session has left. */
export function quotaWarnings(events: DurableEvent[]): QuotaWarning[] {
  return foldEvents(
    warningsCache,
    4,
    events,
    () => ({ backend: undefined, latest: [], out: [] }),
    (st, event) => {
      if (event.type === "run.started" && typeof event.data?.backend === "string") {
        if (event.data.backend === st.backend) return;
        st.backend = event.data.backend;
      } else {
        const warning = parseQuotaWarning(event, st.backend);
        if (!warning) return;
        const known = st.latest.find((w) => sameWindow(w, warning));
        st.latest = [...st.latest.filter((w) => w !== known), joinWarnings(known, warning)];
      }
      // Kept in `latest`: the server warns once per window, so the warning has to come back with the provider.
      st.out = st.latest.filter((w) => !w.own || w.providerId === st.backend);
    },
  ).out;
}

/** What a warning says now, or null when it no longer applies. */
export function currentQuotaWarning(
  warning: QuotaWarning,
  now: { buckets: Record<string, QuotaBucketStatus>; nowMs: number },
): { label: string; usedPercent: number } | null {
  if (warning.resetAtMs <= now.nowMs) return null;
  const bucket: QuotaBucketStatus | undefined = now.buckets[warning.bucketId];
  const reading = bucket?.[READING_FIELD[warning.window]];
  const used = (reading?.observed_at_ms ?? 0) > warning.atMs ? reading?.used_percent : undefined;
  // Usage only grows inside a window. A clearly lower reading is another account, or a window that was reset early.
  if (used != null && used < warning.usedPercent - 1) return null;
  return { label: bucket?.label ?? warning.providerId, usedPercent: Math.max(used ?? 0, warning.usedPercent) };
}

/** What the server arranged. Its message starts with the reading, which the headline already gives. */
export function quotaWarningPlan(message: string): string {
  const plan = serverText(message)
    .replace(/^(?:Subscription: |订阅额度提醒：)/, "")
    .replace(/^(?:(?:weekly|5-hour) quota [\d.]+% used[;.] ?|(?:周额度|5 小时额度)已用 [\d.]+%[，；。]?)/, "");
  return plan.charAt(0).toUpperCase() + plan.slice(1);
}
