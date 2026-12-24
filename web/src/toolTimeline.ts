import type { DurableEvent } from "./types.ts";

// A consultation starts before run.started, so run_id cannot identify its turn.
// Anchor the whole call lifecycle to the durable input.enqueued event instead.
export function toolEventsForMessage(events: DurableEvent[], messageId: string): DurableEvent[] {
  let owner = "";
  const owners = new Map<string, string>();
  const inputs = new Map<string, string>();
  return [...events]
    .sort((a, b) =>
      BigInt(a.seq ?? "0") < BigInt(b.seq ?? "0") ? -1 : BigInt(a.seq ?? "0") > BigInt(b.seq ?? "0") ? 1 : 0,
    )
    .filter((e) => {
      if (e.type === "input.enqueued") {
        owner = String(e.data.message_id ?? e.data.input_id ?? "");
        if (typeof e.data.input_id === "string") inputs.set(e.data.input_id, owner);
      }
      // Timing has no tool call; input_id also keeps a late completion on its own turn.
      if (
        e.type === "prefetch.timing" ||
        ((e.type === "prefetch.completed" ||
          e.type === "prefetch.timeout" ||
          e.type === "prefetch.cost_estimate" ||
          e.type === "prefetch.auto_off") &&
          typeof e.data.input_id === "string")
      )
        return inputs.get(String(e.data.input_id)) === messageId;
      if (e.type === "tier.decision")
        return e.data.message_id === messageId || inputs.get(String(e.data.input_id)) === messageId;
      const call = e.data.call_id;
      if (
        typeof call !== "string" ||
        !(e.type === "tool.state" || e.type === "prefetch.progress" || e.type.startsWith("subagent."))
      )
        return false;
      if (!owners.has(call)) owners.set(call, owner);
      return owners.get(call) === messageId;
    });
}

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
