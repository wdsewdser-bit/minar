import { t } from "../../i18n/translate.ts";
import type { DurableEvent } from "../../types.ts";

export const CONTINUE_TEXT = t("Continue");

export interface TruncationInfo {
  runId: string;
  reason: string;
}

/** Why a finished run was cut off. The server names the limit in `truncation`; an older log only has the reason. */
export function runTruncationReason(data: Record<string, unknown> | undefined): string | null {
  if (typeof data?.truncation === "string" && data.truncation) return data.truncation;
  return data?.reason === "truncated" ? "truncated" : null;
}

/** Truncation of the last finished run among a turn's events. */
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
  return /max_tokens|max_output_tokens|length/.test(reason)
    ? t("The answer was cut at the output limit")
    : t("The answer was cut");
}
