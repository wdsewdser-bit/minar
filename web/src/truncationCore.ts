/**
 * 回合被截断的判断集中在这里。后端会在 run.finished 里补截断原因，字段名未定（stop_reason / finish_reason / truncated 之一），
 * 对接时只改这个文件 / Single place that decides whether a finished run was cut off; adapt the field name here.
 */
import type { DurableEvent } from "./types.ts";

/** 表示“输出到上限被截断”的结束原因 / Finish reasons that mean the answer hit an output limit. */
const TRUNCATED_REASONS = new Set([
  "max_tokens",
  "max_output_tokens",
  "length",
  "truncated",
  "output_limit",
  "token_limit",
  "max_turn_tokens",
]);
const REASON_FIELDS = ["truncation", "reason", "stop_reason", "finish_reason", "truncation_reason"] as const;

export const CONTINUE_TEXT = "继续";

export interface TruncationInfo {
  runId: string;
  reason: string;
}

/** 单条 run.finished 是否截断；返回原因（可读文字由调用方决定）/ Whether one run.finished payload reports truncation. */
export function runTruncationReason(data: Record<string, unknown> | undefined): string | null {
  if (!data) return null;
  if (data.truncated === true) {
    const why = REASON_FIELDS.map((key) => data[key]).find((v) => typeof v === "string" && v);
    return typeof why === "string" ? why : "truncated";
  }
  for (const key of REASON_FIELDS) {
    const value = data[key];
    if (typeof value === "string" && TRUNCATED_REASONS.has(value.toLowerCase())) return value;
  }
  return null;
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
  return /max_tokens|max_output_tokens|length|output_limit|token_limit/i.test(reason)
    ? "回答到达输出上限被截断"
    : "回答被截断";
}
