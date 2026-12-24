export type TimelineMark = "running" | "failed" | "stopped" | "done";
export interface TimelineToolLike {
  state?: unknown;
  final?: unknown;
  duration_ms?: unknown;
  started_at_ms?: unknown;
}

/** 一步工具的状态点，与工具行首的圆点同义 / Mark for one step, same meaning as the row's leading dot. */
export function timelineMark(tool: TimelineToolLike): TimelineMark {
  const state = String(tool.state ?? "running");
  if (tool.final) return "done";
  if (state === "running") return "running";
  if (state === "failed") return "failed";
  return state === "interrupted" || state === "cancelled" || state === "skipped" ? "stopped" : "done";
}

/**
 * 一组工具的紧凑时间线：每步一个点（最多 max 个，多出的记数）和合计耗时，折叠时一眼看出进度和失败 /
 * Compact timeline of a tool group: one mark per step (capped, overflow counted) plus total time.
 */
export function groupTimeline(
  tools: readonly TimelineToolLike[],
  now: number,
  max = 12,
): { marks: TimelineMark[]; more: number; totalMs: number } {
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
