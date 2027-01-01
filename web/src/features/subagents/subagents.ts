import { t } from "../../i18n/translate.ts";
import type { SubagentItem } from "../../types.ts";
import { thinkingLabel } from "../models/modelLabels.ts";

/** Display state; a finished child whose result is still queued gets its own state. */
export function subagentDisplayState(
  item: { state: string; result_pending?: boolean } | undefined,
  fallback = "running",
): string {
  const state = item?.state ?? fallback;
  return item?.result_pending === true && state === "completed" ? "pending_delivery" : state;
}

/** Why it failed, for a reader: the prepared failure_reason of the server, else the raw error. */
export function subagentFailureText(
  item: { state?: string; failure_reason?: string | null; error?: string } | undefined,
): string | undefined {
  if (!item) return undefined;
  const reason =
    typeof item.failure_reason === "string" && item.failure_reason.trim() ? item.failure_reason.trim() : undefined;
  const error = typeof item.error === "string" && item.error.trim() ? item.error.trim() : undefined;
  return reason ?? error;
}

/** What the deliver button says while no delivery RPC exists. */
export const DELIVER_AFTER_TURN_HINT = t(
  "The main session gets the result when its turn has ended. To use it at once, stop the turn.",
);

/** One source for the list header and the badge. */
export function splitSubagents(items: readonly SubagentItem[]): { running: SubagentItem[]; finished: SubagentItem[] } {
  const running: SubagentItem[] = [];
  const finished: SubagentItem[] = [];
  for (const item of items) (item.state === "running" ? running : finished).push(item);
  return { running, finished };
}

export const subagentKey = (item: SubagentItem) => item.child_id || item.call_id || "";

export const subagentThinkingText = (thinking?: string) =>
  thinking ? t("Thinking effort") + ": " + thinkingLabel(thinking) : "";

export const modelText = (item: SubagentItem) =>
  [item.tier, item.actual_model ?? item.model, subagentThinkingText(item.thinking)].filter(Boolean).join(" · ");

export const triggerTag = (item: SubagentItem) =>
  item.automatic ? (item.trigger === "prefetch" ? t("Prefetch") : t("Help for the low tier")) : "";

export const residentPhaseLabel = {
  running: t("Running"),
  standby: t("On standby"),
  quota_paused: t("Paused for the quota"),
  released: t("Released"),
} as const;
