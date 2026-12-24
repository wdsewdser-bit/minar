import type { DurableEvent } from "../../types.ts";

export const CONTINUE_TEXT = "继续";

export interface TruncationInfo {
  runId: string;
  reason: string;
}

/** Why a finished run was cut off. The server names the limit in `truncation`; an older log only has the reason. */
export function runTruncationReason(data: Record<string, unknown> | undefined): string | null {
  if (typeof data?.truncation === "string" && data.truncation) return data.truncation;
  return data?.reason === "truncated" ? "truncated" : null;
}

/** 一个回合里最后一次结束是否截断 / Truncation of the last finished run among a turn's events. */
export function turnTruncation(events: readonly DurableEvent[]): TruncationInfo | null {
  for (let i = events.length - 1; i >= 0; i--) {
    const e = events[i];
    if (e.type !== "run.finished") continue;
    const reason = runTruncationReason(e.data);
    return reason ? { runId: e.run_id ?? String(e.data.run_id ?? ""), reason } : null;
  }
  return null;
}

export function truncationLabel(reason: string): string {
  return /max_tokens|max_output_tokens|length/.test(reason) ? "回答到达输出上限被截断" : "回答被截断";
}
