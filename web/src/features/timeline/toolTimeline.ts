import { type StateMark, stateMark } from "../../lib/labels.ts";

export interface TimelineToolLike {
  state?: unknown;
  final?: unknown;
  duration_ms?: unknown;
  started_at_ms?: unknown;
}

/** A prefetch that came to a decision is done, whatever its last state says. */
export const timelineMark = (tool: TimelineToolLike): StateMark =>
  tool.final ? "done" : stateMark(String(tool.state ?? "running"));

/**
 * 一组工具的紧凑时间线：每步一个点（最多 max 个，多出的记数）和合计耗时，折叠时一眼看出进度和失败 /
 * Compact timeline of a tool group: one mark per step (capped, overflow counted) plus total time.
 */
export function groupTimeline(
  tools: readonly TimelineToolLike[],
  now: number,
  max = 12,
): { marks: StateMark[]; more: number; totalMs: number } {
  let totalMs = 0;
  for (const tool of tools) {
    const mark = timelineMark(tool);
    const done = typeof tool.duration_ms === "number" ? tool.duration_ms : 0;
    const live =
      mark === "running" && typeof tool.started_at_ms === "number" ? Math.max(0, now - tool.started_at_ms) : 0;
    totalMs += Math.max(done, live);
  }
  const marks = tools.map(timelineMark);
  // 超出上限时保留最近的几步：进行中的总在末尾 / Keep the latest steps; running ones are at the end.
  return { marks: marks.slice(Math.max(0, marks.length - max)), more: Math.max(0, marks.length - max), totalMs };
}
