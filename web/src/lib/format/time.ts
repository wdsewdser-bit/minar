import type { SubagentItem } from "../../types.ts";

/** 45 秒, 28 分 25 秒, 2 小时 3 分. */
export function formatElapsed(seconds: number): string {
  const sec = Math.max(0, Math.floor(seconds));
  if (sec < 60) return `${sec} 秒`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min} 分 ${sec % 60} 秒`;
  return `${Math.floor(min / 60)} 小时 ${min % 60} 分`;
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
  const time = at.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
  if (at.toDateString() === today.toDateString()) return time;
  const year = at.getFullYear() === today.getFullYear() ? "" : at.getFullYear() + "年";
  return `${year}${at.getMonth() + 1}月${at.getDate()}日 ${time}`;
}

/** Date and time with seconds, for a tooltip. */
export const formatExactTime = (ms: number) => new Date(ms).toLocaleString("zh-CN", { hourCycle: "h23" });

/** 刚刚, 5 分钟前, 3 小时前, then the date: short enough for a list row. */
export function relativeTime(atMs: number | undefined, nowMs: number): string {
  if (!atMs) return "";
  const sec = Math.max(0, Math.round((nowMs - atMs) / 1000));
  if (sec < 60) return "刚刚";
  if (sec < 3600) return `${Math.floor(sec / 60)} 分钟前`;
  if (sec < 86_400) return `${Math.floor(sec / 3600)} 小时前`;
  const d = new Date(atMs);
  return `${d.getMonth() + 1}月${d.getDate()}日`;
}

export function formatSubagentDuration(
  item: Pick<SubagentItem, "state" | "duration_ms" | "started_at_ms">,
  now: number,
): string {
  if (item.state === "running" && typeof item.started_at_ms === "number") {
    const ms = Math.max(Number(item.duration_ms ?? 0), now - item.started_at_ms);
    return "已 " + formatElapsed(ms / 1000);
  }
  return typeof item.duration_ms === "number" ? formatDuration(item.duration_ms) : "";
}
