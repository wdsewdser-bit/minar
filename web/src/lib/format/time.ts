import { locale, t } from "../../i18n/translate.ts";
import type { SubagentItem } from "../../types.ts";

/** 45 s, 28 min 25 s, 2 h 3 min. */
export function formatElapsed(seconds: number): string {
  const sec = Math.max(0, Math.floor(seconds));
  if (sec < 60) return t("{sec} s", { sec });
  const min = Math.floor(sec / 60);
  if (min < 60) return t("{min} min {sec} s", { min, sec: sec % 60 });
  return t("{hours} h {min} min", { hours: Math.floor(min / 60), min: min % 60 });
}

/** 42 ms, 1.2 s, and from one minute on as `formatElapsed`. */
export function formatDuration(ms: number): string {
  if (ms >= 60_000) return formatElapsed(ms / 1000);
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)} s` : `${ms} ms`;
}

/** The time that is left, as 04:59. */
export function formatCountdown(ms: number): string {
  const sec = Math.max(0, Math.ceil(ms / 1000));
  return `${String(Math.floor(sec / 60)).padStart(2, "0")}:${String(sec % 60).padStart(2, "0")}`;
}

/** A moment in the time zone of the browser: 14:05, with the date when that is not today. */
export function formatTime(ms: number | null | undefined, now: number = Date.now()): string {
  if (!ms) return "—";
  const at = new Date(ms);
  const today = new Date(now);
  const time = at.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  if (at.toDateString() === today.toDateString()) return time;
  return `${formatDate(at, at.getFullYear() !== today.getFullYear())} ${time}`;
}

const formatDate = (at: Date, withYear = false) =>
  at.toLocaleDateString(locale, { month: "short", day: "numeric", ...(withYear && { year: "numeric" }) });

/** Date and time with seconds, for a tooltip. */
export const formatExactTime = (ms: number) =>
  new Date(ms).toLocaleString(locale, { dateStyle: "medium", timeStyle: "medium", hourCycle: "h23" });

/** just now, 5 min ago, 3 h ago, then the date: short enough for a list row. */
export function relativeTime(atMs: number | undefined, nowMs: number): string {
  if (!atMs) return "";
  const sec = Math.max(0, Math.round((nowMs - atMs) / 1000));
  if (sec < 60) return t("just now");
  if (sec < 3600) return t("{n} min ago", { n: Math.floor(sec / 60) });
  if (sec < 86_400) return t("{n} h ago", { n: Math.floor(sec / 3600) });
  return formatDate(new Date(atMs));
}

export function formatSubagentDuration(
  item: Pick<SubagentItem, "state" | "duration_ms" | "started_at_ms">,
  now: number,
): string {
  if (item.state === "running" && typeof item.started_at_ms === "number") {
    const ms = Math.max(Number(item.duration_ms ?? 0), now - item.started_at_ms);
    return t("for {time}", { time: formatElapsed(ms / 1000) });
  }
  return typeof item.duration_ms === "number" ? formatDuration(item.duration_ms) : "";
}
